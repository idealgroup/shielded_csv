//! The per-block Merkle tree over one block's accepted sigils.
//!
//! Each nullifier-bearing block commits its sigils to a complete binary Merkle
//! tree whose leaves are [`inclusion_leaf`](crate::claim::sigil::inclusion_leaf)
//! digests in accepted order. The root goes into that block's history leaf, so
//! proving a sigil landed is a path here plus a path in the history MMR — the
//! second of which binds the block ordinal, giving the proof an authenticated
//! position in block history.
//!
//! The tree itself is [`merkle_cbt`]'s complete binary Merkle tree. Its shape
//! is fixed by the leaf count, with no duplicated trailing node, so distinct
//! leaf sequences cannot collide on a root. Leaves are `hash_bytes` digests and
//! internal nodes are `hash_pair` digests, which the hash tags keep apart. A
//! block with no accepted sigils has no history leaf, so the empty root is
//! only ever the placeholder all-zero digest.
//!
//! The construction is consensus format.

use merkle_cbt::{CBMT, MerkleProof as CbmtProof, merkle_tree::Merge};
use serde::{Deserialize, Serialize};

use super::mmr::KeccakMerge;
use crate::hash::{Digest, hash_pair};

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
/// sibling digests the path folds against. Restating any of the three folds
/// a different path, so the recomputed root diverges.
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

/// The block's sigil root: the tree over `leaves`, the all-zero digest for
/// a block with none.
pub fn root(leaves: &[Digest]) -> Digest {
    Cbmt::build_merkle_root(leaves)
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

/// Verify that `leaf` sits at `proof.index` in the tree rooting to `root`.
pub fn verify(root: &Digest, leaf: &Digest, proof: &BlockTreeProof) -> bool {
    let Some(node) = proof.node_index() else {
        return false;
    };
    CbmtProof::<Digest, KeccakMerge>::new(vec![node], proof.lemmas.clone()).verify(root, &[*leaf])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::{ZERO_DIGEST, hash_bytes};

    fn leaves(n: usize) -> Vec<Digest> {
        (0..n).map(|i| hash_bytes(&[i as u8])).collect()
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

    #[test]
    fn a_lone_sigil_roots_as_itself() {
        let leaves = leaves(1);
        assert_eq!(root(&leaves), leaves[0]);
        let proof = prove(&leaves, 0).expect("in range");
        assert!(verify(&leaves[0], &leaves[0], &proof));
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

    #[test]
    fn a_leaf_from_another_block_cannot_be_proven() {
        let leaves = leaves(6);
        let root = root(&leaves);
        let foreign = hash_bytes(b"a sigil this block never accepted");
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

    /// Consensus format: two sigils merge with `hash_pair`.
    #[test]
    fn the_merge_is_the_tagged_node_hash() {
        let leaves = leaves(2);
        assert_eq!(root(&leaves), hash_pair(&leaves[0], &leaves[1]));
    }
}
