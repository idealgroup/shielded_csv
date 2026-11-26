//! MMR-backed inclusion accumulator — the backing of the ledger's history MMR.
//!
//! Wraps [`ckb_merkle_mountain_range`] with the crate's Keccak `hash_pair` as the node merge, and
//! implements [`Accumulator`] + [`InclusionAccumulator`]. The MMR is
//! append-only over the *entire* history of valid items, so it deliberately
//! does not implement `RemovableAccumulator` or `NonInclusionAccumulator`.
//!
//! Items are addressed by their leaf index (insertion order). Leaves are
//! domain-separated from internal nodes: a leaf is a tagged `hash_bytes` of
//! the item ([`leaf_hash`]) while internal nodes use the arity-2 `hash_pair`.
//!
//! The root the accumulator exposes is the bagged peaks **bound to the leaf
//! count** ([`bound_root`]). Bagging alone does not fix the count: peaks are
//! bagged with the same `hash_pair` as internal nodes, and a verifier takes
//! the sibling digests from the proof, so a leaf's path laid out as another
//! MMR size — the leaf at another ordinal, or an older leaf as the newest —
//! reconstructs the very same bagged digest. Every ordinal a proof names
//! (`pos` and `mmr_size`) is only as trustworthy as the root's binding of the
//! count, and the spec requires accumulator encodings to bind their lengths
//! and indices.
//!
//! The store is in-memory by default; [`MmrAccumulator::open`] backs it with
//! flat files instead, which is how an archival node keeps the full history
//! off RAM.

use std::io;
use std::path::Path;

use ckb_merkle_mountain_range::{
    Error as MmrError, MMR, MMRStoreReadOps, MMRStoreWriteOps, Merge, MerkleProof,
    Result as MmrResult,
    helper::{get_peak_map, get_peaks, pos_height_in_tree},
    leaf_index_to_mmr_size, leaf_index_to_pos,
    util::MemStore,
};
use serde::{Deserialize, Serialize};

use super::accumulator::{Accumulator, AppendOnlyAccumulator, InclusionAccumulator, TruncateError};
use super::store::FileStore;
use crate::hash::{Digest, ZERO_DIGEST, hash_bytes, hash_pair};
use crate::resource::id::tag;

/// Keccak arity-2 node merge for the MMR.
pub struct KeccakMerge;

impl Merge for KeccakMerge {
    type Item = Digest;

    fn merge(left: &Digest, right: &Digest) -> MmrResult<Digest> {
        Ok(hash_pair(left, right))
    }
}

/// An item's leaf in the MMR: `H(0x2a ‖ item)`, under the tag
/// [`tag::MMR_LEAF`]. **Consensus format.**
fn leaf_hash(item: &Digest) -> Digest {
    let mut preimage = [0u8; 33];
    preimage[0] = tag::MMR_LEAF;
    preimage[1..].copy_from_slice(item);
    hash_bytes(&preimage)
}

/// The root of a non-empty MMR: its bagged peaks bound to its leaf count,
///
/// ```text
/// root = H(0x0d ‖ leaf_count_le ‖ bagged_peaks)   // 1 + 8 + 32 = 41 bytes
/// ```
///
/// Without the count, the bagged digest alone is ambiguous about size and
/// position (see the module docs): a proof's `mmr_size`, and with it the
/// ordinal of the leaf it opens, would be the prover's to choose. **This
/// preimage and its ordering are consensus format**: it is what the
/// validator signs and what every account state and coin proof names.
fn bound_root(leaf_count: u64, bagged: &Digest) -> Digest {
    let mut preimage = [0u8; 41];
    preimage[0] = tag::MMR_ROOT;
    preimage[1..9].copy_from_slice(&leaf_count.to_le_bytes());
    preimage[9..].copy_from_slice(bagged);
    hash_bytes(&preimage)
}

/// The leaf count of the MMR with exactly `mmr_size` nodes, or `None` when no
/// MMR has that many nodes. `mmr_size` arrives on the wire inside every
/// proof, so a verifier derives the count from it here rather than taking
/// either on trust: the count then goes into [`bound_root`], which the
/// trusted root has to match.
fn leaf_count_of_size(mmr_size: u64) -> Option<u64> {
    if mmr_size == 0 {
        return Some(0);
    }
    let leaf_count = get_peak_map(mmr_size);
    ((1..u64::MAX / 2).contains(&leaf_count) && leaf_index_to_mmr_size(leaf_count - 1) == mmr_size)
        .then_some(leaf_count)
}

/// Bag `peaks` (left to right) into one digest exactly as the MMR does:
/// right to left, `hash_pair(right, left)`.
fn bag(mut peaks: Vec<Digest>) -> Option<Digest> {
    while peaks.len() > 1 {
        let right = peaks.pop()?;
        let left = peaks.pop()?;
        peaks.push(hash_pair(&right, &left));
    }
    peaks.pop()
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

    /// The leaves at `from..to`, in one read; `None` unless the store holds
    /// them all.
    fn range(&self, from: u64, to: u64) -> Option<Vec<Digest>> {
        let count = usize::try_from(to.checked_sub(from)?).ok()?;
        let leaves = match self {
            LeafStore::Mem(v) => {
                let from = usize::try_from(from).ok()?;
                v.get(from..from.checked_add(count)?)?.to_vec()
            }
            LeafStore::File(s) => s.read_range(from, count).ok()?,
        };
        (leaves.len() == count).then_some(leaves)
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

/// An independent in-memory copy, nothing hashed. A disk-backed accumulator
/// ([`Self::open`]) is read into memory: the copy shares no file with it and
/// writes none. Panics if those files cannot be read.
impl Clone for MmrAccumulator {
    fn clone(&self) -> Self {
        let read = |file: &DigestFile, count: u64| {
            file.read_range(0, count as usize)
                .expect("an open MMR's files are readable")
        };
        let store = match &self.store {
            NodeStore::Mem(store) => store.clone(),
            NodeStore::File(file) => {
                let store = MemStore::default();
                (&store)
                    .append(0, read(file, self.mmr_size))
                    .expect("in-memory store");
                store
            }
        };
        let leaves = match &self.leaves {
            LeafStore::Mem(leaves) => leaves.clone(),
            LeafStore::File(file) => read(file, file.count()),
        };
        Self {
            store: NodeStore::Mem(store),
            leaves: LeafStore::Mem(leaves),
            mmr_size: self.mmr_size,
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

/// Test-only ordinal surgery on an inclusion proof: the same sibling digests
/// presented as the proof for a leaf at a *different* ordinal. It models the
/// one thing an attacker controls on the wire — the `pos`/`mmr_size` a proof
/// claims — and is how the forgeries in `the_root_binds_the_ordinal_a_proof_names`
/// and the publication-relation regression test are built. The root's binding
/// of the leaf count is what defeats it.
#[cfg(test)]
impl MmrInclusionProof {
    pub(crate) fn relabelled(&self, new_leaf_index: u64) -> Self {
        Self {
            pos: leaf_index_to_pos(new_leaf_index),
            mmr_size: leaf_index_to_mmr_size(new_leaf_index),
            items: self.items.clone(),
        }
    }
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
            mmr.push(leaf_hash(item)).expect("mmr store append");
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
        bound_root(
            self.leaf_count(),
            &self.mmr().get_root().expect("non-empty MMR"),
        )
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

    /// The root ([`bound_root`]): [`ZERO_DIGEST`] for no leaves, else exactly
    /// what the full accumulator's [`Accumulator::get_root`] gives over the
    /// same leaves.
    pub fn root(&self) -> Digest {
        if self.mmr_size == 0 {
            return ZERO_DIGEST;
        }
        let store = self.store();
        let bagged = MMR::<Digest, KeccakMerge, &MemStore<Digest>>::new(self.mmr_size, &store)
            .get_root()
            .expect("peaks are a complete node set for the root");
        bound_root(self.leaf_count(), &bagged)
    }

    /// The peaks after appending `item` as the next leaf, hashed as
    /// [`Accumulator::append`] hashes it.
    pub fn append(&self, item: &Digest) -> Self {
        let store = self.store();
        let mut mmr = MMR::<Digest, KeccakMerge, &MemStore<Digest>>::new(self.mmr_size, &store);
        mmr.push(leaf_hash(item)).expect("peaks suffice to append");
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
        Some(bound_root(
            leaf_count,
            &view.get_root().expect("non-empty MMR"),
        ))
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

    /// The proof's `mmr_size` names a leaf count, and the root has to bind
    /// that very count over the bagged digest the path reconstructs: a path
    /// laid out as another size fails here, however its siblings are
    /// chosen.
    fn verify_inclusion(root: &Digest, item: &Digest, proof: &MmrInclusionProof) -> bool {
        let Some(leaf_count) = leaf_count_of_size(proof.mmr_size) else {
            return false;
        };
        if leaf_count == 0 || proof.pos >= proof.mmr_size {
            return false;
        }
        MerkleProof::<Digest, KeccakMerge>::new(proof.mmr_size, proof.items.clone())
            .calculate_root(vec![(proof.pos, leaf_hash(item))])
            .map(|bagged| bound_root(leaf_count, &bagged) == *root)
            .unwrap_or(false)
    }

    /// A leaf's position is the size of the MMR it was appended to, so the
    /// leaf count of that size is its index. A position that is no leaf's,
    /// or a leaf too far out to index, states none.
    fn proven_index(proof: &MmrInclusionProof) -> Option<u64> {
        leaf_count_of_size(proof.pos)
    }
}

/// An append-only *consistency* proof between two states of this MMR: that a
/// prior root is a genuine ancestor of the current root, extended by exactly
/// the appended `incremental` leaves. The prior size is implicit (recovered
/// from the peaks + `incremental`), so there is no `prev_leaves` field. Plain
/// data (serialises for the wire) verified standalone with
/// [`MmrAccumulator::verify_consistency`]. Its default is the proof that a
/// root extends itself, no leaves appended: it verifies exactly when the two
/// roots are equal, so a caller with nothing to chain passes it rather than
/// no proof at all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MmrConsistencyProof {
    /// MMR size the proof was generated against (the current size).
    mmr_size: u64,
    /// Sibling/peak hashes proving the prior peaks live in the current MMR.
    items: Vec<Digest>,
    /// The leaf *node values* appended since `prev_leaves` (as stored in the
    /// MMR, i.e. [`leaf_hash`] of the item), oldest first.
    incremental: Vec<Digest>,
}

/// Everything a consistency proof takes from an MMR's stores
/// ([`MmrAccumulator::consistency_parts`]), with the hashing still to do
/// ([`Self::into_proof`]). The two are apart so that a node serving the
/// proof from a ledger other services are using reads under the ledger's
/// lock and hashes after letting it go: the proof carries one hash per
/// appended leaf, so the hashing is as long as the history proved. Its
/// default is the parts of the proof that a root extends itself
/// ([`MmrConsistencyProof::default`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConsistencyParts {
    mmr_size: u64,
    items: Vec<Digest>,
    /// The leaves appended over the range, as appended, oldest first.
    leaves: Vec<Digest>,
}

impl ConsistencyParts {
    /// The proof: each appended leaf hashed to the node value the MMR
    /// stores for it.
    pub fn into_proof(self) -> MmrConsistencyProof {
        MmrConsistencyProof {
            mmr_size: self.mmr_size,
            items: self.items,
            incremental: self.leaves.iter().map(leaf_hash).collect(),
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
        self.consistency_parts(from_leaves, to_leaves)
            .map(ConsistencyParts::into_proof)
    }

    /// What [`Self::consistency_proof_between`] reads from the stores, with
    /// no hashing done: the appended leaves in one read, and the paths that
    /// place them. `None` as there.
    pub fn consistency_parts(&self, from_leaves: u64, to_leaves: u64) -> Option<ConsistencyParts> {
        if from_leaves >= to_leaves || to_leaves > self.leaf_count() {
            return None;
        }
        let leaves = self.leaves.range(from_leaves, to_leaves)?;
        let positions: Vec<u64> = (from_leaves..to_leaves).map(leaf_index_to_pos).collect();
        // A view of the MMR at the historical `to_leaves` size: the store
        // holds every node, so a smaller size simply ignores later ones.
        let to_size = leaf_index_to_mmr_size(to_leaves - 1);
        let view: MMR<Digest, KeccakMerge, &NodeStore> = MMR::new(to_size, &self.store);
        let proof = view.gen_proof(positions).expect("valid positions");
        Some(ConsistencyParts {
            mmr_size: proof.mmr_size(),
            items: proof.proof_items().to_vec(),
            leaves,
        })
    }
}

/// The history and an account's sent coins are this MMR
/// ([`super::accumulator::History`], [`super::accumulator::SentCoins`]); its
/// frontier is its peaks.
impl AppendOnlyAccumulator for MmrAccumulator {
    type ExtensionProof = MmrConsistencyProof;
    type Frontier = MmrPeaks;
    type ExtensionParts = ConsistencyParts;

    fn leaf_count(&self) -> u64 {
        MmrAccumulator::leaf_count(self)
    }

    fn get_root_as_of(&self, count: u64) -> Option<Digest> {
        self.root_at_leaf_count(count)
    }

    fn get_extension_parts(&self, from: u64, to: u64) -> Option<ConsistencyParts> {
        self.consistency_parts(from, to)
    }

    fn finish_extension(parts: ConsistencyParts) -> MmrConsistencyProof {
        parts.into_proof()
    }

    /// A [`MmrConsistencyProof`]: that `new_root` (the current, trusted
    /// root) extends `prev_root` by the proof's appended leaves.
    ///
    /// Both roots bind their leaf counts ([`bound_root`]), and both counts
    /// come from the proof: the new one from its `mmr_size`, the prior one
    /// by subtracting the leaves appended. The prior peaks are read off the
    /// proof items and bagged, and the appended leaves are placed at the
    /// positions those counts give them, the same construction as
    /// `MerkleProof::verify_incremental`, which this reproduces so each
    /// bagged digest can be bound to its count before the comparison.
    fn verified_extension(
        new_root: &Digest,
        prev_root: &Digest,
        proof: &MmrConsistencyProof,
    ) -> Option<u64> {
        // An unchanged root is trivially consistent (no blocks since).
        if new_root == prev_root {
            return proof.incremental.is_empty().then_some(0);
        }
        let new_count = leaf_count_of_size(proof.mmr_size)?;
        let appended = proof.incremental.len() as u64;
        if appended == 0 || appended >= new_count {
            return None;
        }
        let prev_count = new_count - appended;
        if bound_root(prev_count, &prior_bagged_root(proof, prev_count)?) != *prev_root {
            return None;
        }
        let leaves = proof
            .incremental
            .iter()
            .enumerate()
            .map(|(index, leaf)| (leaf_index_to_pos(prev_count + index as u64), *leaf))
            .collect();
        MerkleProof::<Digest, KeccakMerge>::new(proof.mmr_size, proof.items.clone())
            .calculate_root(leaves)
            .ok()
            .filter(|bagged| bound_root(new_count, bagged) == *new_root)
            .map(|_| appended)
    }

    /// The proof's size has to be exactly the size an MMR has right after
    /// its leaf. The size is trustworthy because the root binds the leaf
    /// count it implies ([`bound_root`]); bagging the peaks alone would not,
    /// since a path can be laid out as another size and reconstruct the same
    /// bagged digest from prover-chosen siblings. A proof for an older leaf
    /// carries the current (larger) size and fails here.
    fn proves_newest(proof: &MmrInclusionProof) -> bool {
        Self::proven_index(proof)
            .is_some_and(|index| proof.mmr_size == leaf_index_to_mmr_size(index))
    }

    fn frontier(&self) -> MmrPeaks {
        self.peaks()
    }

    fn frontier_root(frontier: &MmrPeaks) -> Digest {
        frontier.root()
    }

    fn frontier_len(frontier: &MmrPeaks) -> u64 {
        frontier.leaf_count()
    }

    fn get_inclusion_proof_as_of(&self, index: u64, count: u64) -> Option<MmrInclusionProof> {
        self.inclusion_proof_as_of(index, count)
    }

    fn truncate_to(&mut self, count: u64) -> Result<(), TruncateError> {
        self.truncate(count, 2 * count - u64::from(count.count_ones()))
            .map_err(|_| TruncateError)
    }

    fn root_after_append(
        root: &Digest,
        item: &Digest,
        frontier: &MmrPeaks,
    ) -> Option<(Digest, MmrPeaks)> {
        (frontier.root() == *root).then(|| {
            let next = frontier.append(item);
            (next.root(), next)
        })
    }
}

/// The bagged root of the MMR at `prev_count` leaves, read off a consistency
/// proof's items: one item per prior peak, in the order
/// `MMR::gen_proof` lays them out — the peaks the extension keeps, then
/// those it merged, reversed — or `None` when the item count does not fit
/// `prev_count`.
fn prior_bagged_root(proof: &MmrConsistencyProof, prev_count: u64) -> Option<Digest> {
    let prev_peaks = get_peaks(leaf_index_to_mmr_size(prev_count - 1));
    if prev_peaks.len() != proof.items.len() {
        return None;
    }
    let current_peaks = get_peaks(proof.mmr_size);
    let reverse_from = prev_peaks
        .iter()
        .enumerate()
        .find(|(i, position)| {
            current_peaks
                .get(*i)
                .is_some_and(|current| position < &current)
        })
        .map(|(i, _)| i)
        .unwrap_or(prev_peaks.len() - 1);
    let mut peaks = proof.items[..reverse_from].to_vec();
    peaks.extend(proof.items[reverse_from..].iter().rev());
    bag(peaks)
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

    /// A node of the honest tree over leaves `lo..hi` (a power-of-two span).
    fn node(lo: u8, hi: u8) -> Digest {
        if hi - lo == 1 {
            return leaf_hash(&item(lo));
        }
        let mid = lo + (hi - lo) / 2;
        hash_pair(&node(lo, mid), &node(mid, hi))
    }

    /// A proof names its leaf's ordinal through `pos` and `mmr_size`, and the
    /// root has to bind both. Bagging alone does not: each layout below
    /// reconstructs the honest *bagged* digest from the honest leaf and
    /// sibling digests lifted from the honest tree, and verified as a tip
    /// proof before the root bound the leaf count. The ordinals these would
    /// forge are the ones every range, publication and anchor check reads.
    #[test]
    fn the_root_binds_the_ordinal_a_proof_names() {
        // The tip of a 3-leaf MMR, claimed as the tip at ordinal 4, 8, 16 or
        // 1024: the honest 2-leaf peak stands in for a taller first peak.
        let mut acc = MmrAccumulator::new();
        acc.batch_append((0..3).map(item));
        let root = acc.get_root();
        assert!(MmrAccumulator::verify_tip_inclusion(
            &root,
            &item(2),
            2,
            &acc.tip_inclusion_proof(2).unwrap()
        ));
        for claimed in [4u64, 8, 16, 1024] {
            let forged = MmrInclusionProof {
                pos: leaf_index_to_pos(claimed),
                mmr_size: leaf_index_to_mmr_size(claimed),
                items: vec![node(0, 2)],
            };
            assert!(!MmrAccumulator::verify_tip_inclusion(
                &root,
                &item(2),
                claimed,
                &forged
            ));
            assert!(!MmrAccumulator::verify_inclusion_at(
                &root,
                &item(2),
                claimed,
                &forged
            ));
        }

        // Leaf 5 of 7 — not the tip — claimed as the tip at ordinal 11 of 12:
        // the honest bag of the two right peaks poses as a height-2 peak.
        let mut acc = MmrAccumulator::new();
        acc.batch_append((0..7).map(item));
        let root = acc.get_root();
        assert!(!MmrAccumulator::verify_tip_inclusion(
            &root,
            &item(5),
            5,
            &acc.get_inclusion_proof(&5).unwrap()
        ));
        let siblings = [node(0, 4), node(4, 5), node(6, 7)];
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let forged = MmrInclusionProof {
                pos: leaf_index_to_pos(11),
                mmr_size: leaf_index_to_mmr_size(11),
                items: order.iter().map(|&i| siblings[i]).collect(),
            };
            assert!(!MmrAccumulator::verify_tip_inclusion(
                &root,
                &item(5),
                11,
                &forged
            ));
        }

        // The tip of 9, claimed as the tip at ordinal 2 of 3: the honest
        // 8-leaf peak poses as a 2-leaf one.
        let mut acc = MmrAccumulator::new();
        acc.batch_append((0..9).map(item));
        let root = acc.get_root();
        let forged = MmrInclusionProof {
            pos: leaf_index_to_pos(2),
            mmr_size: leaf_index_to_mmr_size(2),
            items: vec![node(0, 8)],
        };
        assert!(!MmrAccumulator::verify_tip_inclusion(
            &root,
            &item(8),
            2,
            &forged
        ));
        // The honest proof still names ordinal 8.
        assert!(MmrAccumulator::verify_tip_inclusion(
            &root,
            &item(8),
            8,
            &acc.tip_inclusion_proof(8).unwrap()
        ));
    }

    /// A proof whose `mmr_size` is no MMR's size is refused outright, and a
    /// consistency proof cannot claim more appended leaves than the size
    /// holds.
    #[test]
    fn malformed_sizes_are_rejected() {
        assert_eq!(leaf_count_of_size(0), Some(0));
        assert_eq!(leaf_count_of_size(1), Some(1));
        assert_eq!(leaf_count_of_size(2), None);
        assert_eq!(leaf_count_of_size(3), Some(2));
        assert_eq!(leaf_count_of_size(4), Some(3));
        assert_eq!(leaf_count_of_size(5), None);
        assert_eq!(leaf_count_of_size(6), None);
        assert_eq!(leaf_count_of_size(7), Some(4));
        assert_eq!(leaf_count_of_size(u64::MAX), None);

        let mut acc = MmrAccumulator::new();
        acc.batch_append((0..4).map(item));
        let prev_root = acc.get_root();
        acc.batch_append((4..7).map(item));
        let new_root = acc.get_root();
        let proof = acc.consistency_proof_between(4, 7).unwrap();
        let mut too_many = proof.clone();
        too_many.incremental = (0..7).map(|i| leaf_hash(&item(i))).collect();
        assert!(!MmrAccumulator::verify_consistency(
            &new_root, &prev_root, &too_many
        ));
        let mut bad_size = proof;
        bad_size.mmr_size += 1;
        assert!(!MmrAccumulator::verify_consistency(
            &new_root, &prev_root, &bad_size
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
        // root. (A tampered `mmr_size` is `the_root_binds_the_ordinal_a_proof_names`.)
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
