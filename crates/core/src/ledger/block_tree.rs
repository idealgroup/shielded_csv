//! The per-block Merkle tree over one block's accepted sigils.
//!
//! Each nullifier-bearing block commits its sigils to a complete binary Merkle
//! tree whose leaves are [`inclusion_leaf`](crate::claim::sigil::inclusion_leaf)
//! digests in accepted order. The root goes into that block's history leaf, so
//! proving a sigil landed is a path here plus a path in the history MMR — the
//! second of which binds the block ordinal, giving the proof an authenticated
//! position in block history.
//!
//! The tree itself is [`merkle_cbt`]'s complete binary Merkle tree, with no
//! duplicated trailing node. Leaves are `hash_bytes` digests and internal
//! nodes are `hash_pair` digests, which the hash tags keep apart.
//!
//! The block's sigil root is the tree's root **bound to the leaf count**:
//!
//! ```text
//! sigil_root = H(0x2b ‖ leaf_count_le ‖ tree_root)   // 1 + 4 + 32 = 37 bytes
//! ```
//!
//! under the tag [`tag::SIGIL_ROOT`]. The tree's own root does not fix the
//! count. A path is laid out by its leaf's node in the tree's heap, node
//! `n − 1 + i` for leaf `i` of `n`, and several `(i, n)` pairs share a node,
//! so without the count a proof could restate a sigil's position and its
//! block's size. With it, a proof's `leaf_count` has to be the block's, and
//! the path then fixes `index`. It is the same binding the MMR root makes
//! of its own leaf count.
//!
//! A block with no accepted sigils has no history leaf, so the empty root is
//! only ever the placeholder all-zero digest.
//!
//! The construction is consensus format.

use merkle_cbt::{CBMT, MerkleProof as CbmtProof, merkle_tree::Merge};
use serde::{Deserialize, Serialize};

use super::accumulator::{Accumulator, InclusionAccumulator};
use super::mmr::KeccakMerge;
use crate::hash::{Digest, Untagged, ZERO_DIGEST, hash, hash_pair};
use crate::resource::id::tag;

/// Trees merge nodes with the same tagged [`hash_pair`] as the history MMR,
/// so one merge serves every accumulator.
impl Merge for KeccakMerge {
    type Item = Digest;

    fn merge(left: &Digest, right: &Digest) -> Digest {
        hash_pair(left, right)
    }
}

type Cbmt = CBMT<Digest, KeccakMerge>;

/// A Merkle path from one sigil's leaf to its block's sigil root.
///
/// `index` is the leaf's position in the block and `leaf_count` the block's
/// sigil count; together they place the leaf in the tree, which is stored as
/// a heap of `2n-1` nodes with leaf `i` at node `n-1+i`. `lemmas` are the
/// sibling digests the path folds against. The sigil root binds
/// `leaf_count`, and under a given count each `index` is its own node, so
/// restating any of the three recomputes another root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockTreeProof {
    /// The leaf's 0-based position in the block, in accepted order.
    pub index: u32,
    /// The number of sigils the block accepted.
    pub leaf_count: u32,
    /// Sibling digests along the path to the root.
    pub lemmas: Vec<Digest>,
}

impl BlockTreeProof {
    /// The leaf's index in the tree's heap-ordered node array.
    fn node_index(&self) -> Option<u32> {
        (self.index < self.leaf_count).then(|| (self.leaf_count - 1).checked_add(self.index))?
    }
}

/// A tree root bound to its leaf count: the sigil root of a block of
/// `leaf_count` sigils whose tree roots to `tree_root`. **Consensus format.**
fn bound_root(leaf_count: u32, tree_root: &Digest) -> Digest {
    let mut preimage = [0u8; 37];
    preimage[0] = tag::SIGIL_ROOT.0;
    preimage[1..5].copy_from_slice(&leaf_count.to_le_bytes());
    preimage[5..].copy_from_slice(tree_root);
    hash(Untagged, &[&preimage])
}

/// The block's sigil root: the tree over `leaves` bound to their count, the
/// all-zero digest for a block with none.
///
/// # Panics
/// If there are more than `u32::MAX` leaves, which no block holds.
pub fn root(leaves: &[Digest]) -> Digest {
    if leaves.is_empty() {
        return ZERO_DIGEST;
    }
    let count = u32::try_from(leaves.len()).expect("a block's sigils fit a u32 count");
    bound_root(count, &Cbmt::build_merkle_root(leaves))
}

/// The path proving `leaves[index]` is in the tree `leaves` roots to.
/// `None` if `index` is out of range.
pub fn prove(leaves: &[Digest], index: usize) -> Option<BlockTreeProof> {
    let index = u32::try_from(index).ok()?;
    if index as usize >= leaves.len() {
        return None;
    }
    let proof = Cbmt::build_merkle_proof(leaves, &[index])?;
    Some(BlockTreeProof {
        index,
        leaf_count: leaves.len() as u32,
        lemmas: proof.lemmas().to_vec(),
    })
}

/// One block's sigil tree, over its leaves in accepted order: the
/// [`Accumulator`] form of [`root`] and [`prove`], so a verifier opens a
/// sigil ([`InclusionAccumulator::verify_inclusion`]) through the
/// accumulator traits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockTree(pub Vec<Digest>);

impl Accumulator for BlockTree {
    type Item = Digest;
    /// The leaf's position in the block.
    type Key = u64;
    type Root = Digest;

    fn append(&mut self, item: Digest) {
        self.0.push(item);
    }

    fn batch_append<I: IntoIterator<Item = Digest>>(&mut self, items: I) {
        self.0.extend(items);
    }

    fn retrieve(&self, key: &u64) -> Option<Digest> {
        self.0.get(usize::try_from(*key).ok()?).copied()
    }

    fn get_root(&self) -> Digest {
        root(&self.0)
    }
}

impl InclusionAccumulator for BlockTree {
    type InclusionProof = BlockTreeProof;

    fn get_inclusion_proof(&self, key: &u64) -> Option<BlockTreeProof> {
        prove(&self.0, usize::try_from(*key).ok()?)
    }

    /// That `leaf` sits at `proof.index` among the `proof.leaf_count` sigils
    /// of the block whose sigil root is `root`.
    fn verify_inclusion(root: &Digest, leaf: &Digest, proof: &BlockTreeProof) -> bool {
        let Some(node) = proof.node_index() else {
            return false;
        };
        CbmtProof::<Digest, KeccakMerge>::new(vec![node], proof.lemmas.clone())
            .root(&[*leaf])
            .is_some_and(|tree_root| bound_root(proof.leaf_count, &tree_root) == *root)
    }

    fn proven_index(proof: &BlockTreeProof) -> Option<u64> {
        Some(u64::from(proof.index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaves(n: usize) -> Vec<Digest> {
        (0..n).map(|i| hash(Untagged, &[&[i as u8]])).collect()
    }

    // The module's functions under names a test's locals do not shadow.
    fn leaves_of(n: usize) -> Vec<Digest> {
        leaves(n)
    }

    fn verify(root: &Digest, leaf: &Digest, proof: &BlockTreeProof) -> bool {
        BlockTree::verify_inclusion(root, leaf, proof)
    }

    fn root_of(leaves: &[Digest]) -> Digest {
        root(leaves)
    }

    #[test]
    fn every_leaf_proves_at_every_width() {
        for count in 1..=17usize {
            let leaves = leaves(count);
            let root = root(&leaves);
            for index in 0..count {
                let proof = prove(&leaves, index).expect("in range");
                assert!(
                    verify(&root, &leaves[index], &proof),
                    "leaf {index} of {count}"
                );
            }
            assert_eq!(prove(&leaves, count), None);
        }
    }

    /// A block of one sigil roots to that sigil's leaf bound to the count
    /// one, not to the bare leaf.
    #[test]
    fn a_lone_sigil_roots_to_its_counted_leaf() {
        let leaves = leaves(1);
        let root = root(&leaves);
        assert_eq!(root, bound_root(1, &leaves[0]));
        assert_ne!(root, leaves[0]);
        let proof = prove(&leaves, 0).expect("in range");
        assert!(verify(&root, &leaves[0], &proof));
        assert!(!verify(&leaves[0], &leaves[0], &proof));
    }

    #[test]
    fn empty_blocks_root_to_the_placeholder() {
        assert_eq!(root(&[]), ZERO_DIGEST);
        assert_eq!(prove(&[], 0), None);
    }

    #[test]
    fn a_proof_does_not_verify_at_another_position() {
        let leaves = leaves(6);
        let root = root(&leaves);
        let mut proof = prove(&leaves, 2).expect("in range");
        assert!(verify(&root, &leaves[2], &proof));

        proof.index = 3;
        assert!(!verify(&root, &leaves[2], &proof));
        assert!(!verify(&root, &leaves[3], &proof));
    }

    /// A path is laid out by the leaf's node in the tree's heap, `n - 1 + i`,
    /// which several `(index, leaf_count)` pairs share: leaf 1 of 4, leaf 2
    /// of 3 and leaf 0 of 5 are all node 4. The root binds the count, so a
    /// proof restated as another pair does not verify.
    #[test]
    fn a_proof_does_not_verify_under_another_leaf_count() {
        let leaves = leaves(4);
        let root = root(&leaves);
        let proof = prove(&leaves, 1).expect("in range");
        assert!(verify(&root, &leaves[1], &proof));
        for (index, leaf_count) in [(2, 3), (0, 5)] {
            let restated = BlockTreeProof {
                index,
                leaf_count,
                ..proof.clone()
            };
            assert!(
                !verify(&root, &leaves[1], &restated),
                "as leaf {index} of {leaf_count}"
            );
        }
        // Nor does a tree of another size share the root of its first
        // leaves' subtree.
        for count in 1..=9usize {
            let all = leaves_of(count);
            for shorter in 1..count {
                assert_ne!(root_of(&all), root_of(&all[..shorter]));
            }
        }
    }

    #[test]
    fn a_leaf_from_another_block_cannot_be_proven() {
        let leaves = leaves(6);
        let root = root(&leaves);
        let foreign = hash(Untagged, &[b"a sigil this block never accepted"]);
        for index in 0..leaves.len() {
            let proof = prove(&leaves, index).expect("in range");
            assert!(!verify(&root, &foreign, &proof), "at index {index}");
        }
    }

    #[test]
    fn tampered_lemmas_fail() {
        let leaves = leaves(8);
        let root = root(&leaves);

        let mut flipped = prove(&leaves, 5).expect("in range");
        flipped.lemmas[0][0] ^= 1;
        assert!(!verify(&root, &leaves[5], &flipped));

        let mut short = prove(&leaves, 5).expect("in range");
        short.lemmas.pop();
        assert!(!verify(&root, &leaves[5], &short));
    }

    #[test]
    fn reordering_sigils_changes_the_root() {
        let leaves = leaves(4);
        let mut swapped = leaves.clone();
        swapped.swap(0, 1);
        assert_ne!(root(&leaves), root(&swapped));
    }

    /// Consensus format: two sigils merge with `hash_pair`, and the root
    /// is that merge under the tag, with the count as four little-endian
    /// bytes.
    #[test]
    fn the_root_is_the_counted_tagged_merge() {
        let leaves = leaves(2);
        let mut preimage = vec![tag::SIGIL_ROOT.0];
        preimage.extend_from_slice(&2u32.to_le_bytes());
        preimage.extend_from_slice(&hash_pair(&leaves[0], &leaves[1]));
        assert_eq!(root(&leaves), hash(Untagged, &[&preimage]));
    }
}
