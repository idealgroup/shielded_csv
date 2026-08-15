//! The per-block Merkle tree over one block's accepted sigils.
//!
//! Each nullifier-bearing block commits its sigils to a fixed binary Merkle
//! tree whose leaves are [`inclusion_leaf`](crate::claim::sigil::inclusion_leaf)
//! digests in accepted order. The root goes into that block's history leaf,
//! so proving a sigil landed is a path here plus a path in the history MMR —
//! the second of which binds the block ordinal, giving the proof an
//! authenticated position in block history.
//!
//! # Shape
//!
//! Levels are folded pairwise with [`hash_pair`]; a level of odd width promotes
//! its last node unchanged rather than duplicating it, so a leaf sequence and
//! its shape determine one root.
//!
//! [`BlockTreeProof`] carries the leaf count, which with the index selects the
//! fold schedule a path is checked against. It is a shape hint, not a binding:
//! counts that fold a given path identically are interchangeable and attest the
//! same leaf. What binds is the root — a path that re-folds to it opens exactly
//! the leaf at its index, whatever count was claimed.
//!
//! Promotion is safe against the shape ambiguity duplicate-the-odd-node admits:
//! leaves are `hash_bytes` digests and internal nodes are `hash_pair` digests,
//! which the hash tags keep apart, so passing a promoted internal node off as a
//! leaf (or the reverse) means finding a sigil across that tag separation.
//!
//! Both the fold and the promotion rule are consensus format.

use serde::{Deserialize, Serialize};

use crate::hash::{Digest, ZERO_DIGEST, hash_pair};

/// A Merkle path from one leaf to the block's sigil root.
///
/// `leaf_count` fixes the tree's shape, and `index` the leaf's position within
/// it; `siblings` holds one digest per level that had a sibling to merge with,
/// bottom-up. Levels where the node was promoted contribute nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockTreeProof {
    /// The leaf's 0-based position in the block, in accepted order.
    pub index: u32,
    /// The number of sigils the block accepted.
    pub leaf_count: u32,
    /// Sibling digests, bottom-up.
    pub siblings: Vec<Digest>,
}

/// The block's sigil root: the fold of `leaves` in order.
///
/// A block with no accepted sigils has no history leaf, so the empty root is
/// only ever the placeholder [`ZERO_DIGEST`]; a single sigil roots as itself.
pub fn root(leaves: &[Digest]) -> Digest {
    if leaves.is_empty() {
        return ZERO_DIGEST;
    }
    let mut level = leaves.to_vec();
    while level.len() > 1 {
        level = fold(&level);
    }
    level[0]
}

/// The path proving `leaves[index]` is in the tree `leaves` roots to.
/// `None` if `index` is out of range.
pub fn prove(leaves: &[Digest], index: usize) -> Option<BlockTreeProof> {
    if index >= leaves.len() {
        return None;
    }
    let mut siblings = Vec::new();
    let mut level = leaves.to_vec();
    let mut position = index;
    while level.len() > 1 {
        // The odd node at the end of an odd-width level has no sibling and is
        // promoted, so it contributes no digest to the path.
        let sibling = position ^ 1;
        if sibling < level.len() {
            siblings.push(level[sibling]);
        }
        position /= 2;
        level = fold(&level);
    }
    Some(BlockTreeProof {
        index: index as u32,
        leaf_count: leaves.len() as u32,
        siblings,
    })
}

/// Verify that `leaf` sits at `proof.index` in a block of `proof.leaf_count`
/// sigils rooting to `root`.
pub fn verify(root: &Digest, leaf: &Digest, proof: &BlockTreeProof) -> bool {
    let (index, leaf_count) = (proof.index as u64, proof.leaf_count as u64);
    if index >= leaf_count {
        return false;
    }
    let mut node = *leaf;
    let mut position = index;
    let mut width = leaf_count;
    let mut siblings = proof.siblings.iter();
    while width > 1 {
        if position ^ 1 < width {
            let Some(sibling) = siblings.next() else {
                return false;
            };
            node = if position % 2 == 0 {
                hash_pair(&node, sibling)
            } else {
                hash_pair(sibling, &node)
            };
        }
        position /= 2;
        width = width.div_ceil(2);
    }
    // A path with digests to spare describes a different tree than the one the
    // leaf count fixes.
    siblings.next().is_none() && node == *root
}

/// Fold one level into its parent: pairs merge, a trailing odd node promotes.
fn fold(level: &[Digest]) -> Vec<Digest> {
    level
        .chunks(2)
        .map(|pair| match pair {
            [left, right] => hash_pair(left, right),
            [odd] => *odd,
            _ => unreachable!("chunks(2) yields one or two items"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hash_bytes;

    fn leaves(n: usize) -> Vec<Digest> {
        (0..n).map(|i| hash_bytes(&[i as u8])).collect()
    }

    #[test]
    fn every_leaf_proves_at_every_width() {
        // Odd widths exercise promotion at more than one level.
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
        assert!(proof.siblings.is_empty());
        assert!(verify(&leaves[0], &leaves[0], &proof));
    }

    #[test]
    fn empty_blocks_root_to_the_placeholder() {
        assert_eq!(root(&[]), ZERO_DIGEST);
    }

    #[test]
    fn a_proof_does_not_verify_at_another_position() {
        let leaves = leaves(6);
        let root = root(&leaves);
        let mut proof = prove(&leaves, 2).expect("in range");
        assert!(verify(&root, &leaves[2], &proof));

        // The same path re-labelled as another leaf's.
        proof.index = 3;
        assert!(!verify(&root, &leaves[2], &proof));
        assert!(!verify(&root, &leaves[3], &proof));
    }

    #[test]
    fn a_promoted_node_cannot_pose_as_a_leaf() {
        // With three sigils, leaf 2 is promoted to the top level. Claiming the
        // block held four sigils rebuilds a different shape, so the recovered
        // root no longer matches.
        let leaves = leaves(3);
        let root = root(&leaves);
        let mut proof = prove(&leaves, 2).expect("in range");
        proof.leaf_count = 4;
        assert!(!verify(&root, &leaves[2], &proof));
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
    fn a_count_that_refolds_the_path_fails() {
        // Counts are a shape hint: one that gives the path a different number
        // of levels leaves siblings over or short, so the fold misses the root.
        let leaves = leaves(5);
        let root = root(&leaves);
        for count in [2u32, 3, 4] {
            let mut proof = prove(&leaves, 1).expect("in range");
            proof.leaf_count = count;
            assert!(!verify(&root, &leaves[1], &proof), "count {count}");
        }
    }

    #[test]
    fn extra_or_missing_siblings_fail() {
        let leaves = leaves(8);
        let root = root(&leaves);

        let mut long = prove(&leaves, 5).expect("in range");
        long.siblings.push([0xaa; 32]);
        assert!(!verify(&root, &leaves[5], &long));

        let mut short = prove(&leaves, 5).expect("in range");
        short.siblings.pop();
        assert!(!verify(&root, &leaves[5], &short));
    }

    #[test]
    fn reordering_sigils_changes_the_root() {
        let leaves = leaves(4);
        let mut swapped = leaves.clone();
        swapped.swap(0, 1);
        assert_ne!(root(&leaves), root(&swapped));
    }

    #[test]
    fn the_fold_is_pinned() {
        // Consensus format: two sigils merge with `hash_pair`, and a third
        // promotes unchanged before merging at the level above.
        let leaves = leaves(3);
        let merged = hash_pair(&leaves[0], &leaves[1]);
        assert_eq!(root(&leaves[..2]), merged);
        assert_eq!(root(&leaves), hash_pair(&merged, &leaves[2]));
    }
}
