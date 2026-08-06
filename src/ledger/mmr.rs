//! MMR-backed inclusion accumulator.
//!
//! Wraps [`ckb_merkle_mountain_range`] with SHA-256 as the node merge, and
//! implements [`Accumulator`] + [`InclusionAccumulator`]. The MMR is
//! append-only over the *entire* history of valid items, so it deliberately
//! does not implement `RemovableAccumulator` or `NonInclusionAccumulator`.
//!
//! Items are addressed by their leaf index (insertion order). Leaves are
//! domain-separated from internal nodes: a leaf is `hash_bytes(item)`
//! (length-prefixed absorption) while internal nodes use the arity-2
//! `hash_pair`.
//!
//! The store is in-memory; demo grade. Storage errors are impossible with
//! [`MemStore`], so the infallible trait surface is honest here.

use std::io;
use std::path::Path;

use ckb_merkle_mountain_range::{
    Error as MmrError, MMR, MMRStoreReadOps, MMRStoreWriteOps, Merge, MerkleProof,
    Result as MmrResult, leaf_index_to_mmr_size, leaf_index_to_pos, util::MemStore,
};
use serde::{Deserialize, Serialize};

use super::accumulator::{Accumulator, InclusionAccumulator};
use super::store::FileStore;
use crate::hash::{Digest, ZERO_DIGEST, hash_bytes, hash_pair};

/// SHA-256 arity-2 node merge for the MMR.
pub struct Sha256Merge;

impl Merge for Sha256Merge {
    type Item = Digest;

    fn merge(left: &Digest, right: &Digest) -> MmrResult<Digest> {
        Ok(hash_pair(left, right))
    }
}

/// A flat file of 32-byte [`Digest`]s — the disk backing for both the MMR's
/// node store and its leaf store.
type DigestFile = FileStore<32>;

fn io_to_mmr(e: io::Error) -> MmrError {
    MmrError::StoreError(e.to_string())
}

impl MMRStoreReadOps<Digest> for &DigestFile {
    fn get_elem(&self, pos: u64) -> MmrResult<Option<Digest>> {
        self.read_at(pos).map_err(io_to_mmr)
    }
}

impl MMRStoreWriteOps<Digest> for &DigestFile {
    fn append(&mut self, pos: u64, elems: Vec<Digest>) -> MmrResult<()> {
        self.write_at(pos, &elems).map_err(io_to_mmr)
    }
}

/// The MMR node store: in-memory (default) or a flat file (archival).
enum NodeStore {
    Mem(MemStore<Digest>),
    File(DigestFile),
}

impl MMRStoreReadOps<Digest> for &NodeStore {
    fn get_elem(&self, pos: u64) -> MmrResult<Option<Digest>> {
        match self {
            NodeStore::Mem(s) => s.get_elem(pos),
            NodeStore::File(s) => s.get_elem(pos),
        }
    }
}

impl MMRStoreWriteOps<Digest> for &NodeStore {
    fn append(&mut self, pos: u64, elems: Vec<Digest>) -> MmrResult<()> {
        match self {
            NodeStore::Mem(s) => {
                let mut store = s;
                store.append(pos, elems)
            }
            NodeStore::File(s) => {
                let mut store = s;
                store.append(pos, elems)
            }
        }
    }
}

impl NodeStore {
    /// Truncate the node store to `nodes` elements. Only meaningful for the
    /// file backing (the in-memory store is never reloaded from disk).
    fn truncate(&self, nodes: u64) {
        if let NodeStore::File(store) = self {
            store.truncate(nodes).expect("truncate mmr nodes");
        }
    }
}

/// The raw-item store (leaf index → original item), for [`Accumulator::retrieve`]:
/// in-memory (default) or a flat file (archival).
#[derive(Debug)]
enum LeafStore {
    Mem(Vec<Digest>),
    File(DigestFile),
}

impl LeafStore {
    fn len(&self) -> u64 {
        match self {
            LeafStore::Mem(v) => v.len() as u64,
            LeafStore::File(s) => s.count(),
        }
    }

    fn get(&self, index: u64) -> Option<Digest> {
        match self {
            LeafStore::Mem(v) => v.get(usize::try_from(index).ok()?).copied(),
            LeafStore::File(s) => s.read_at(index).ok().flatten(),
        }
    }

    fn extend(&mut self, items: &[Digest]) {
        match self {
            LeafStore::Mem(v) => v.extend_from_slice(items),
            LeafStore::File(s) => s.write_at(s.count(), items).expect("leaf store append"),
        }
    }

    fn truncate(&mut self, leaves: u64) {
        match self {
            LeafStore::Mem(v) => v.truncate(leaves as usize),
            LeafStore::File(s) => s.truncate(leaves).expect("truncate mmr leaves"),
        }
    }
}

/// Append-only inclusion accumulator over the full item history.
///
/// Backed either in memory (the default) or on disk via
/// [`MmrAccumulator::open`] — the latter is what an archival node uses to keep
/// the full history off RAM.
pub struct MmrAccumulator {
    store: NodeStore,
    /// Leaf index → original item, for [`Accumulator::retrieve`].
    leaves: LeafStore,
    mmr_size: u64,
}

impl Default for MmrAccumulator {
    fn default() -> Self {
        Self {
            store: NodeStore::Mem(MemStore::default()),
            leaves: LeafStore::Mem(Vec::new()),
            mmr_size: 0,
        }
    }
}

/// Inclusion proof: a Merkle path from a leaf position to the bagged root.
/// Plain data (positions + sibling hashes), so it serialises directly for the
/// wire and verifies standalone via [`MmrAccumulator::verify_inclusion`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MmrInclusionProof {
    /// MMR node position of the proven leaf.
    pos: u64,
    /// MMR size the proof was generated against.
    mmr_size: u64,
    /// Sibling/peak hashes on the path to the root.
    items: Vec<Digest>,
}

impl MmrAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Open (creating if absent) a disk-backed MMR under `dir`, reconstructing
    /// its size from the existing `mmr_nodes`/`mmr_leaves` files. Used by
    /// archival nodes to keep the full history on disk rather than in RAM.
    pub fn open(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let store = DigestFile::open(&dir.join("mmr_nodes"))?;
        let leaves = DigestFile::open(&dir.join("mmr_leaves"))?;
        let mmr_size = store.count();
        Ok(Self {
            store: NodeStore::File(store),
            leaves: LeafStore::File(leaves),
            mmr_size,
        })
    }

    /// Number of leaves appended so far.
    pub fn leaf_count(&self) -> u64 {
        self.leaves.len()
    }

    /// Number of MMR nodes (positions) currently stored.
    pub fn node_count(&self) -> u64 {
        self.mmr_size
    }

    /// Truncate the MMR back to `leaves` leaves / `nodes` nodes, discarding
    /// anything appended past a checkpoint (crash-consistency on reopen).
    pub fn truncate(&mut self, leaves: u64, nodes: u64) {
        self.store.truncate(nodes);
        self.leaves.truncate(leaves);
        self.mmr_size = nodes;
    }

    fn mmr(&self) -> MMR<Digest, Sha256Merge, &NodeStore> {
        MMR::new(self.mmr_size, &self.store)
    }
}

impl Accumulator for MmrAccumulator {
    type Item = Digest;
    /// Leaf index, in insertion order.
    type Key = u64;
    type Root = Digest;

    fn append(&mut self, item: Digest) {
        self.batch_append([item]);
    }

    fn batch_append<I: IntoIterator<Item = Digest>>(&mut self, items: I) {
        let items: Vec<Digest> = items.into_iter().collect();
        let mut mmr = self.mmr();
        for item in &items {
            mmr.push(hash_bytes(item)).expect("mmr store append");
        }
        let new_size = mmr.mmr_size();
        mmr.commit().expect("mmr store commit");
        drop(mmr);
        self.mmr_size = new_size;
        self.leaves.extend(&items);
    }

    fn retrieve(&self, key: &u64) -> Option<Digest> {
        self.leaves.get(*key)
    }

    fn get_root(&self) -> Digest {
        if self.mmr_size == 0 {
            return ZERO_DIGEST;
        }
        self.mmr().get_root().expect("non-empty MMR")
    }
}

impl InclusionAccumulator for MmrAccumulator {
    type InclusionProof = MmrInclusionProof;

    fn get_inclusion_proof(&self, key: &u64) -> Option<MmrInclusionProof> {
        if *key >= self.leaf_count() {
            return None;
        }
        let pos = leaf_index_to_pos(*key);
        let proof = self.mmr().gen_proof(vec![pos]).expect("valid position");
        Some(MmrInclusionProof {
            pos,
            mmr_size: proof.mmr_size(),
            items: proof.proof_items().to_vec(),
        })
    }

    fn verify_inclusion(root: &Digest, item: &Digest, proof: &MmrInclusionProof) -> bool {
        MerkleProof::<Digest, Sha256Merge>::new(proof.mmr_size, proof.items.clone())
            .verify(*root, vec![(proof.pos, hash_bytes(item))])
            .unwrap_or(false)
    }
}

/// An append-only *consistency* proof between two states of this MMR: that a
/// prior root is a genuine ancestor of the current root, extended by exactly
/// the appended `incremental` leaves. The prior size is implicit (recovered
/// from the peaks + `incremental`), so there is no `prev_leaves` field. Plain
/// data (serialises for the wire) verified standalone with
/// [`MmrAccumulator::verify_consistency`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MmrConsistencyProof {
    /// MMR size the proof was generated against (the current size).
    mmr_size: u64,
    /// Sibling/peak hashes proving the prior peaks live in the current MMR.
    items: Vec<Digest>,
    /// The leaf *node values* appended since `prev_leaves` (as stored in the
    /// MMR, i.e. `hash_bytes(item)`), oldest first.
    incremental: Vec<Digest>,
}

impl MmrAccumulator {
    /// Prove the MMR at `to_leaves` leaves is an append-only extension of its
    /// state at `from_leaves` leaves. Proving to a *specific* (possibly
    /// historical) `to_leaves` — rather than always the current tip — lets a
    /// client pin the target to a root it already trusts (e.g. the one a
    /// response is signed against), so a concurrently advancing ledger cannot
    /// race the check. `None` if the range is empty or out of the retained
    /// history (`from_leaves >= to_leaves`, or `to_leaves` beyond the tip).
    pub fn consistency_proof_between(
        &self,
        from_leaves: u64,
        to_leaves: u64,
    ) -> Option<MmrConsistencyProof> {
        if from_leaves >= to_leaves || to_leaves > self.leaf_count() {
            return None;
        }
        let positions: Vec<u64> = (from_leaves..to_leaves).map(leaf_index_to_pos).collect();
        let incremental: Vec<Digest> = (from_leaves..to_leaves)
            .map(|index| hash_bytes(&self.retrieve(&index).expect("retained leaf")))
            .collect();
        // A view of the MMR at the historical `to_leaves` size: the store
        // holds every node, so a smaller size simply ignores later ones.
        let to_size = leaf_index_to_mmr_size(to_leaves - 1);
        let view: MMR<Digest, Sha256Merge, &NodeStore> = MMR::new(to_size, &self.store);
        let proof = view.gen_proof(positions).expect("valid positions");
        Some(MmrConsistencyProof {
            mmr_size: proof.mmr_size(),
            items: proof.proof_items().to_vec(),
            incremental,
        })
    }

    /// Like [`InclusionAccumulator::verify_inclusion`], but additionally binds
    /// the proof to a specific `leaf_index`: the item must sit at exactly that
    /// insertion-order position, not merely somewhere in the tree. Used where
    /// the position itself carries meaning — an SMT-history ordinal a
    /// [`RangeNonInclusion`](super::RangeNonInclusion)'s coverage math depends
    /// on — so an untrusted server cannot pass off a proof for a leaf at a
    /// different position.
    pub fn verify_inclusion_at(
        root: &Digest,
        item: &Digest,
        leaf_index: u64,
        proof: &MmrInclusionProof,
    ) -> bool {
        // `leaf_index` is an attacker-controlled wire field; `leaf_index_to_pos`
        // computes ~`2 * leaf_index`, which overflows near `u64::MAX` (a panic
        // under overflow-checks). A genuine leaf index is astronomically below
        // this bound, and a wrong-but-in-bounds index still fails the position/
        // root check below.
        if leaf_index >= u64::MAX / 2 {
            return false;
        }
        proof.pos == leaf_index_to_pos(leaf_index)
            && <Self as InclusionAccumulator>::verify_inclusion(root, item, proof)
    }

    /// Verify a [`MmrConsistencyProof`]: that `new_root` (the current,
    /// trusted root) extends `prev_root` by an append-only sequence.
    pub fn verify_consistency(
        new_root: &Digest,
        prev_root: &Digest,
        proof: &MmrConsistencyProof,
    ) -> bool {
        // An unchanged root is trivially consistent (no blocks since).
        if new_root == prev_root {
            return proof.incremental.is_empty();
        }
        MerkleProof::<Digest, Sha256Merge>::new(proof.mmr_size, proof.items.clone())
            .verify_incremental(*new_root, *prev_root, proof.incremental.clone())
            .unwrap_or(false)
    }
}

/// The inclusion MMR reduced to its **peaks**: the O(log n) state that is
/// sufficient to keep appending and to produce the same root as a full
/// [`MmrAccumulator`], without storing any interior node or leaf.
///
/// This is what lets a *pruned* node (the vRPC shape) maintain the spec's
/// "every full node maintains the append-only MMR" without archival storage:
/// its signed [`StateRoot`](super::StateRoot) then commits to the inclusion
/// accumulator like everyone else's, and only proof *service* stays archival.
/// It deliberately cannot produce inclusion or consistency proofs — those need
/// the discarded nodes — so it implements neither accumulator trait.
///
/// Append is the binary-counter carry: a new leaf is a height-0 peak, and
/// equal-height neighbours merge until heights are strictly decreasing —
/// exactly the peaks the full MMR would have, so the bagged root matches
/// (asserted leaf-for-leaf in the tests). Bagging follows the wrapped
/// library's order: fold the peaks right to left, merged peak as the *left*
/// operand.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeakMmr {
    /// Peak digests, leftmost (highest) first, strictly decreasing height.
    /// The heights themselves are implicit in `leaf_count`'s binary digits.
    peaks: Vec<Digest>,
    leaf_count: u64,
}

impl PeakMmr {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of leaves appended so far.
    pub fn leaf_count(&self) -> u64 {
        self.leaf_count
    }

    /// Append one item (the leaf node is `hash_bytes(item)`, as in
    /// [`MmrAccumulator`]'s `append`).
    pub fn append(&mut self, item: Digest) {
        let mut node = hash_bytes(&item);
        // One merge per trailing 1-bit of the leaf count: each is an existing
        // peak of the same height as the subtree grown so far.
        let mut count = self.leaf_count;
        while count & 1 == 1 {
            let left = self.peaks.pop().expect("a trailing 1-bit implies a peak");
            node = hash_pair(&left, &node);
            count >>= 1;
        }
        self.peaks.push(node);
        self.leaf_count += 1;
    }

    pub fn batch_append<I: IntoIterator<Item = Digest>>(&mut self, items: I) {
        for item in items {
            self.append(item);
        }
    }

    /// The bagged root; [`ZERO_DIGEST`] when empty. Equals
    /// [`MmrAccumulator::get_root`] over the same appends.
    pub fn get_root(&self) -> Digest {
        let mut peaks = self.peaks.iter().rev();
        let Some(&rightmost) = peaks.next() else {
            return ZERO_DIGEST;
        };
        peaks.fold(rightmost, |bagged, left| hash_pair(&bagged, left))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(i: u8) -> Digest {
        hash_bytes(&[i])
    }

    #[test]
    fn peaks_only_mmr_matches_the_full_mmr_root_at_every_size() {
        let mut full = MmrAccumulator::new();
        let mut peaks = PeakMmr::new();
        assert_eq!(peaks.get_root(), full.get_root());
        // Every size up to a few complete-tree boundaries (128 = 2^7), so
        // single-peak, two-peak, and maximal-peak-count shapes are all hit.
        for i in 0..=130u8 {
            full.append(item(i));
            peaks.append(item(i));
            assert_eq!(peaks.leaf_count(), full.leaf_count());
            assert_eq!(
                peaks.get_root(),
                full.get_root(),
                "roots diverged at {} leaves",
                i as u64 + 1
            );
        }

        // The peaks state survives a serde round-trip (the sidecar path).
        let bytes = bincode::serde::encode_to_vec(&peaks, bincode::config::standard()).unwrap();
        let (reloaded, _): (PeakMmr, _) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        assert_eq!(reloaded, peaks);
        assert_eq!(reloaded.get_root(), full.get_root());
    }

    #[test]
    fn empty_root_is_zero() {
        assert_eq!(MmrAccumulator::new().get_root(), ZERO_DIGEST);
    }

    #[test]
    fn consistency_proofs_bind_append_only_extension() {
        let mut acc = MmrAccumulator::new();
        acc.batch_append((0..4).map(item));
        let prev_root = acc.get_root();

        // Extend by three leaves; the proof shows prev_root is an ancestor.
        acc.batch_append((4..7).map(item));
        let new_root = acc.get_root();
        let proof = acc.consistency_proof_between(4, 7).unwrap();
        assert!(MmrAccumulator::verify_consistency(
            &new_root, &prev_root, &proof
        ));

        // A forged prior root (a different history) is rejected...
        assert!(!MmrAccumulator::verify_consistency(
            &new_root,
            &item(99),
            &proof
        ));
        // ...as is a stale "new" root that does not actually extend prev
        // (regression: prev is not an ancestor of an *older* root).
        let mut older = MmrAccumulator::new();
        older.batch_append((0..2).map(item));
        assert!(!MmrAccumulator::verify_consistency(
            &older.get_root(),
            &prev_root,
            &proof
        ));
        // ...and a tampered `incremental` body (a wrong appended leaf value, or
        // an extra element) breaks the extension.
        let mut wrong_leaf = proof.clone();
        wrong_leaf.incremental[0] = item(123);
        assert!(!MmrAccumulator::verify_consistency(
            &new_root,
            &prev_root,
            &wrong_leaf
        ));
        let mut extra_leaf = proof.clone();
        extra_leaf.incremental.push(item(200));
        assert!(!MmrAccumulator::verify_consistency(
            &new_root,
            &prev_root,
            &extra_leaf
        ));

        // An unchanged root is trivially consistent (no blocks since).
        let same = acc.consistency_proof_between(7, 7);
        assert!(same.is_none());
        assert!(MmrAccumulator::verify_consistency(
            &new_root,
            &new_root,
            &MmrConsistencyProof {
                mmr_size: 0,
                items: vec![],
                incremental: vec![]
            }
        ));

        // Survives a serde round-trip (the wire path).
        let bytes = bincode::serde::encode_to_vec(&proof, bincode::config::standard()).unwrap();
        let (wire, _): (MmrConsistencyProof, _) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        assert!(MmrAccumulator::verify_consistency(
            &new_root, &prev_root, &wire
        ));
    }

    #[test]
    fn append_retrieve_and_prove() {
        let mut acc = MmrAccumulator::new();
        for i in 0..7 {
            acc.append(item(i));
        }
        let root = acc.get_root();
        assert_eq!(acc.retrieve(&3), Some(item(3)));
        assert_eq!(acc.retrieve(&7), None);

        for i in 0..7u64 {
            let proof = acc.get_inclusion_proof(&i).expect("leaf exists");
            assert!(MmrAccumulator::verify_inclusion(
                &root,
                &item(i as u8),
                &proof
            ));
        }
        assert!(acc.get_inclusion_proof(&7).is_none());
    }

    #[test]
    fn verify_inclusion_at_binds_the_leaf_index() {
        let mut acc = MmrAccumulator::new();
        acc.batch_append((0..7).map(item));
        let root = acc.get_root();

        let proof = acc.get_inclusion_proof(&2).unwrap();
        // The right tree, right item, right index verifies…
        assert!(MmrAccumulator::verify_inclusion_at(
            &root,
            &item(2),
            2,
            &proof
        ));
        // …but the same proof must not pass for a *different* claimed index
        // (this is what a range's coverage math relies on).
        assert!(!MmrAccumulator::verify_inclusion_at(
            &root,
            &item(2),
            3,
            &proof
        ));
        assert!(!MmrAccumulator::verify_inclusion_at(
            &root,
            &item(2),
            0,
            &proof
        ));
        // An adversarial huge index is rejected, not a panic (the position map
        // would overflow near u64::MAX under overflow-checks).
        assert!(!MmrAccumulator::verify_inclusion_at(
            &root,
            &item(2),
            u64::MAX,
            &proof
        ));
    }

    #[test]
    fn tampered_proofs_are_rejected() {
        let mut acc = MmrAccumulator::new();
        acc.batch_append((0..5).map(item));
        let root = acc.get_root();

        let proof = acc.get_inclusion_proof(&2).unwrap();
        // Wrong item under a valid proof.
        assert!(!MmrAccumulator::verify_inclusion(&root, &item(3), &proof));
        // Tampered `pos`: the Merkle path is position-specific, so the same
        // siblings against a different leaf position reconstruct a different
        // root. (A tampered `mmr_size` that still reconstructs the same root is
        // harmless — same root, same commitment — so it is not asserted here.)
        let mut wrong_pos = proof.clone();
        wrong_pos.pos += 1;
        assert!(!MmrAccumulator::verify_inclusion(
            &root,
            &item(2),
            &wrong_pos
        ));
        // Wrong root.
        assert!(!MmrAccumulator::verify_inclusion(
            &ZERO_DIGEST,
            &item(2),
            &proof
        ));
        // Corrupted path.
        let mut bad = MmrInclusionProof {
            pos: proof.pos,
            mmr_size: proof.mmr_size,
            items: proof.items.clone(),
        };
        if let Some(first) = bad.items.first_mut() {
            first[0] ^= 1;
        }
        assert!(!MmrAccumulator::verify_inclusion(&root, &item(2), &bad));
    }

    #[test]
    fn old_proofs_fail_against_new_root_but_leaf_stays_provable() {
        let mut acc = MmrAccumulator::new();
        acc.batch_append((0..4).map(item));
        let old_root = acc.get_root();
        let old_proof = acc.get_inclusion_proof(&1).unwrap();
        assert!(MmrAccumulator::verify_inclusion(
            &old_root,
            &item(1),
            &old_proof
        ));

        acc.append(item(4));
        let new_root = acc.get_root();
        assert_ne!(old_root, new_root);
        // The old proof still verifies against the root it was made for,
        // and a fresh proof covers the new root.
        assert!(MmrAccumulator::verify_inclusion(
            &old_root,
            &item(1),
            &old_proof
        ));
        let new_proof = acc.get_inclusion_proof(&1).unwrap();
        assert!(MmrAccumulator::verify_inclusion(
            &new_root,
            &item(1),
            &new_proof
        ));
    }

    #[test]
    fn batch_append_matches_sequential_appends() {
        let mut a = MmrAccumulator::new();
        a.batch_append((0..6).map(item));
        let root_batch = a.get_root();
        let mut b = MmrAccumulator::new();
        for i in 0..6 {
            b.append(item(i));
        }
        let root_seq = b.get_root();
        assert_eq!(root_batch, root_seq);
    }

    #[test]
    fn disk_backed_mmr_survives_reopen() {
        let dir = std::env::temp_dir().join("scsv_mmr_reopen_test");
        let _ = std::fs::remove_dir_all(&dir);

        // A disk-backed MMR matches the in-memory one, node for node.
        let (root, proof) = {
            let mut disk = MmrAccumulator::open(&dir).unwrap();
            disk.batch_append((0..5).map(item));
            let mut mem = MmrAccumulator::new();
            mem.batch_append((0..5).map(item));
            assert_eq!(disk.get_root(), mem.get_root());

            let root = disk.get_root();
            let proof = disk.get_inclusion_proof(&2).unwrap();
            assert!(MmrAccumulator::verify_inclusion(&root, &item(2), &proof));
            (root, proof)
        };

        // Reopen from disk: size, leaves, root, and fresh proofs all survive,
        // and a proof made before reopening still verifies.
        let disk = MmrAccumulator::open(&dir).unwrap();
        assert_eq!(disk.leaf_count(), 5);
        assert_eq!(disk.get_root(), root);
        assert_eq!(disk.retrieve(&2), Some(item(2)));
        let reopened_proof = disk.get_inclusion_proof(&2).unwrap();
        assert!(MmrAccumulator::verify_inclusion(
            &disk.get_root(),
            &item(2),
            &reopened_proof
        ));
        assert!(MmrAccumulator::verify_inclusion(&root, &item(2), &proof));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
