//! MMR-backed inclusion accumulator — the backing of the ledger's history MMR.
//!
//! Wraps [`ckb_merkle_mountain_range`] with the crate's Keccak `hash_pair` as the node merge, and
//! implements [`Accumulator`] + [`InclusionAccumulator`]. The MMR is
//! append-only over the *entire* history of valid items, so it deliberately
//! does not implement `RemovableAccumulator` or `NonInclusionAccumulator`.
//!
//! Items are addressed by their leaf index (insertion order). Leaves are
//! domain-separated from internal nodes: a leaf is `hash_bytes(item)`
//! (length-prefixed absorption) while internal nodes use the arity-2
//! `hash_pair`.
//!
//! The store is in-memory by default; [`MmrAccumulator::open`] backs it with
//! flat files instead, which is how an archival node keeps the full history
//! off RAM.

use std::io;
use std::path::Path;

use ckb_merkle_mountain_range::{
    Error as MmrError, MMR, MMRStoreReadOps, MMRStoreWriteOps, Merge, MerkleProof,
    Result as MmrResult,
    helper::{get_peaks, pos_height_in_tree},
    leaf_index_to_mmr_size, leaf_index_to_pos,
    util::MemStore,
};
use serde::{Deserialize, Serialize};

use super::accumulator::{Accumulator, InclusionAccumulator};
use super::store::FileStore;
use crate::hash::{Digest, ZERO_DIGEST, hash_bytes, hash_pair};

/// Keccak arity-2 node merge for the MMR.
pub struct KeccakMerge;

impl Merge for KeccakMerge {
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
    fn truncate(&self, nodes: u64) -> io::Result<()> {
        if let NodeStore::File(store) = self {
            store.truncate(nodes)?;
        }
        Ok(())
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

    fn truncate(&mut self, leaves: u64) -> io::Result<()> {
        match self {
            LeafStore::Mem(v) => v.truncate(leaves as usize),
            LeafStore::File(s) => s.truncate(leaves)?,
        }
        Ok(())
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

    pub(crate) fn check_files(dir: &Path, leaves: u64, nodes: u64) -> io::Result<()> {
        let expected = leaves
            .checked_mul(2)
            .and_then(|twice| twice.checked_sub(u64::from(leaves.count_ones())));
        if expected != Some(nodes) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "history checkpoint has inconsistent MMR leaf and node counts; \
                 this data directory cannot be resumed — re-sync into a fresh directory",
            ));
        }
        DigestFile::check_file_prefix(&dir.join("mmr_nodes"), nodes)?;
        DigestFile::check_file_prefix(&dir.join("mmr_leaves"), leaves)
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
    pub fn truncate(&mut self, leaves: u64, nodes: u64) -> io::Result<()> {
        let expected_nodes = leaves
            .checked_mul(2)
            .and_then(|twice| twice.checked_sub(u64::from(leaves.count_ones())));
        if expected_nodes != Some(nodes) || leaves > self.leaf_count() || nodes > self.mmr_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "history checkpoint is inconsistent with its MMR files; \
                 this data directory cannot be resumed — re-sync into a fresh directory",
            ));
        }
        // Check both files before truncating either one.
        if let NodeStore::File(store) = &self.store {
            store.check_prefix(nodes)?;
        }
        if let LeafStore::File(store) = &self.leaves {
            store.check_prefix(leaves)?;
        }
        self.store.truncate(nodes)?;
        self.leaves.truncate(leaves)?;
        self.mmr_size = nodes;
        Ok(())
    }

    fn mmr(&self) -> MMR<Digest, KeccakMerge, &NodeStore> {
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

/// An MMR reduced to its peaks: the root in the one form that still admits
/// an append. Bagging the peaks gives the root ([`Self::root`]), and
/// appending a leaf merges it with the peaks of equal height and nothing
/// else ([`Self::append`]), so a party holding only this — an account state,
/// a relation — can advance the accumulator without the leaves.
///
/// Serialises as the MMR size plus the peak digests, `O(log n)` for `n`
/// leaves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MmrPeaks {
    mmr_size: u64,
    peaks: Vec<Digest>,
}

impl Default for MmrPeaks {
    fn default() -> Self {
        Self::empty()
    }
}

impl MmrPeaks {
    /// The peaks of an MMR with no leaves.
    pub fn empty() -> Self {
        Self {
            mmr_size: 0,
            peaks: Vec::new(),
        }
    }

    /// The number of leaves appended: every peak of height `h` covers `2^h`.
    pub fn leaf_count(&self) -> u64 {
        get_peaks(self.mmr_size)
            .into_iter()
            .map(|pos| 1u64 << pos_height_in_tree(pos))
            .sum()
    }

    /// An in-memory node store holding just the peaks at their positions:
    /// all [`MMR::push`] reads to merge a new leaf, and all
    /// [`MMR::get_root`] reads to bag.
    fn store(&self) -> MemStore<Digest> {
        let store = MemStore::default();
        for (pos, peak) in get_peaks(self.mmr_size).into_iter().zip(&self.peaks) {
            (&store).append(pos, vec![*peak]).expect("in-memory store");
        }
        store
    }

    /// The bagged root: [`ZERO_DIGEST`] for no leaves, else exactly what the
    /// full accumulator's [`Accumulator::get_root`] gives over the same
    /// leaves.
    pub fn root(&self) -> Digest {
        if self.mmr_size == 0 {
            return ZERO_DIGEST;
        }
        let store = self.store();
        MMR::<Digest, KeccakMerge, &MemStore<Digest>>::new(self.mmr_size, &store)
            .get_root()
            .expect("peaks are a complete node set for the root")
    }

    /// The peaks after appending `item` as the next leaf, hashed as
    /// [`Accumulator::append`] hashes it.
    pub fn append(&self, item: &Digest) -> Self {
        let store = self.store();
        let mut mmr = MMR::<Digest, KeccakMerge, &MemStore<Digest>>::new(self.mmr_size, &store);
        mmr.push(hash_bytes(item)).expect("peaks suffice to append");
        let mmr_size = mmr.mmr_size();
        mmr.commit().expect("in-memory store");
        let peaks = get_peaks(mmr_size)
            .into_iter()
            .map(|pos| {
                (&store)
                    .get_elem(pos)
                    .expect("in-memory store")
                    .expect("a peak was just written")
            })
            .collect();
        Self { mmr_size, peaks }
    }
}

impl MmrAccumulator {
    /// This accumulator reduced to its peaks ([`MmrPeaks`]).
    pub fn peaks(&self) -> MmrPeaks {
        let peaks = get_peaks(self.mmr_size)
            .into_iter()
            .map(|pos| {
                (&self.store)
                    .get_elem(pos)
                    .expect("node store")
                    .expect("a peak is a stored node")
            })
            .collect();
        MmrPeaks {
            mmr_size: self.mmr_size,
            peaks,
        }
    }

    /// The root this MMR had right after exactly `leaf_count` leaves had been
    /// appended — a historical view over the same (unpruned, append-only)
    /// node store [`consistency_proof_between`](Self::consistency_proof_between)
    /// already relies on, not a separate computation: a smaller MMR size
    /// simply ignores the store's later nodes. [`ZERO_DIGEST`] for
    /// `leaf_count == 0`; `None` if `leaf_count` is beyond what has actually
    /// been appended.
    pub fn root_at_leaf_count(&self, leaf_count: u64) -> Option<Digest> {
        if leaf_count > self.leaf_count() {
            return None;
        }
        if leaf_count == 0 {
            return Some(ZERO_DIGEST);
        }
        let size = leaf_index_to_mmr_size(leaf_count - 1);
        let view: MMR<Digest, KeccakMerge, &NodeStore> = MMR::new(size, &self.store);
        Some(view.get_root().expect("non-empty MMR"))
    }

    /// Inclusion of leaf `leaf_index` as the **newest** leaf of this MMR: a
    /// path generated against the MMR as it stood right after that leaf was
    /// appended, so it verifies under
    /// [`root_at_leaf_count`](Self::root_at_leaf_count)`(leaf_index + 1)` by
    /// [`Self::verify_tip_inclusion`]. `None` if there is no such leaf.
    pub fn tip_inclusion_proof(&self, leaf_index: u64) -> Option<MmrInclusionProof> {
        self.inclusion_proof_as_of(leaf_index, leaf_index + 1)
    }

    /// Inclusion of leaf `leaf_index` in this MMR as it stood after
    /// `leaf_count` leaves — a path that verifies under
    /// [`root_at_leaf_count`](Self::root_at_leaf_count)`(leaf_count)` rather
    /// than the current root, so a proof can be served against a historical
    /// root a client already holds. `None` unless
    /// `leaf_index < leaf_count <= self.leaf_count()`.
    pub fn inclusion_proof_as_of(
        &self,
        leaf_index: u64,
        leaf_count: u64,
    ) -> Option<MmrInclusionProof> {
        if leaf_index >= leaf_count || leaf_count > self.leaf_count() {
            return None;
        }
        let pos = leaf_index_to_pos(leaf_index);
        let size = leaf_index_to_mmr_size(leaf_count - 1);
        let view: MMR<Digest, KeccakMerge, &NodeStore> = MMR::new(size, &self.store);
        let proof = view.gen_proof(vec![pos]).expect("valid position");
        Some(MmrInclusionProof {
            pos,
            mmr_size: proof.mmr_size(),
            items: proof.proof_items().to_vec(),
        })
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
        MerkleProof::<Digest, KeccakMerge>::new(proof.mmr_size, proof.items.clone())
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

impl MmrConsistencyProof {
    /// The proof that a root extends itself: no leaves appended. Verifies
    /// under [`MmrAccumulator::verify_consistency`] exactly when the two
    /// roots are equal, so a caller with nothing to chain passes this rather
    /// than no proof at all.
    pub fn identity() -> Self {
        Self {
            mmr_size: 0,
            items: Vec::new(),
            incremental: Vec::new(),
        }
    }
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
        let view: MMR<Digest, KeccakMerge, &NodeStore> = MMR::new(to_size, &self.store);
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
    /// the position itself carries meaning — a history ordinal a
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

    /// Like [`Self::verify_inclusion_at`], additionally requiring `leaf_index`
    /// to be the **newest** leaf of the MMR `root` commits to: the proof's size
    /// must be exactly the size an MMR has right after that leaf. The size is
    /// trustworthy because verification bags peaks per the claimed size — a
    /// wrong size reconstructs a different peak structure, so matching `root`
    /// would take a hash collision. A proof for an older leaf carries the
    /// current (larger) size and fails here.
    pub fn verify_tip_inclusion(
        root: &Digest,
        item: &Digest,
        leaf_index: u64,
        proof: &MmrInclusionProof,
    ) -> bool {
        leaf_index < u64::MAX / 2
            && proof.mmr_size == leaf_index_to_mmr_size(leaf_index)
            && Self::verify_inclusion_at(root, item, leaf_index, proof)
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
        MerkleProof::<Digest, KeccakMerge>::new(proof.mmr_size, proof.items.clone())
            .verify_incremental(*new_root, *prev_root, proof.incremental.clone())
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(i: u8) -> Digest {
        hash_bytes(&[i])
    }

    #[test]
    fn empty_root_is_zero() {
        assert_eq!(MmrAccumulator::new().get_root(), ZERO_DIGEST);
        assert_eq!(MmrPeaks::empty().root(), ZERO_DIGEST);
        assert_eq!(MmrPeaks::empty().leaf_count(), 0);
    }

    /// Appending through the peaks alone tracks the full accumulator leaf
    /// for leaf: same peaks, same root, same count, at every size.
    #[test]
    fn peaks_append_matches_the_full_accumulator() {
        let mut acc = MmrAccumulator::new();
        let mut peaks = MmrPeaks::empty();
        for i in 0..40u8 {
            acc.append(item(i));
            peaks = peaks.append(&item(i));
            assert_eq!(peaks, acc.peaks(), "after {} leaves", i + 1);
            assert_eq!(peaks.root(), acc.get_root(), "after {} leaves", i + 1);
            assert_eq!(peaks.leaf_count(), u64::from(i) + 1);
        }
        // A different leaf sequence gives different peaks.
        assert_ne!(
            MmrPeaks::empty().append(&item(1)),
            MmrPeaks::empty().append(&item(2))
        );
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
    fn verify_tip_inclusion_accepts_only_the_newest_leaf() {
        let mut acc = MmrAccumulator::new();
        acc.batch_append((0..7).map(item));
        let root = acc.get_root();

        // The newest leaf (index 6) passes the tip check…
        let tip = acc.get_inclusion_proof(&6).unwrap();
        assert!(MmrAccumulator::verify_tip_inclusion(
            &root,
            &item(6),
            6,
            &tip
        ));
        // …an older leaf verifies at its index but is not the tip…
        let old = acc.get_inclusion_proof(&2).unwrap();
        assert!(MmrAccumulator::verify_inclusion_at(
            &root,
            &item(2),
            2,
            &old
        ));
        assert!(!MmrAccumulator::verify_tip_inclusion(
            &root,
            &item(2),
            2,
            &old
        ));
        // …and after another append the old tip proof no longer verifies at
        // all against the new root.
        acc.append(item(7));
        assert!(!MmrAccumulator::verify_tip_inclusion(
            &acc.get_root(),
            &item(6),
            6,
            &tip
        ));
        assert!(!MmrAccumulator::verify_tip_inclusion(
            &root,
            &item(6),
            u64::MAX,
            &tip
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
