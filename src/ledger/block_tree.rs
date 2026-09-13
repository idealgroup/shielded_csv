//! The per-block Merkle tree over one block's accepted sigils.
//!
//! Each nullifier-bearing block commits its sigils to a complete binary Merkle
//! tree ([`crate::merkle`]) whose leaves are
//! [`inclusion_leaf`](crate::claim::sigil::inclusion_leaf) digests in accepted
//! order. The root goes into that block's history leaf, so proving a sigil
//! landed is a path here plus a path in the history MMR — the second of which
//! binds the block ordinal, giving the proof an authenticated position in
//! block history.
//!
//! A block with no accepted sigils has no history leaf, so the empty root is
//! only ever the placeholder all-zero digest.
//!
//! The construction is consensus format.

pub use crate::merkle::{prove, root, verify};

/// A Merkle path from one sigil's leaf to its block's sigil root: `index` is
/// the leaf's position in the block and `leaf_count` the block's sigil count.
pub type BlockTreeProof = crate::merkle::MerkleProof;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::{ZERO_DIGEST, hash_bytes, hash_pair};

    #[test]
    fn empty_blocks_root_to_the_placeholder() {
        assert_eq!(root(&[]), ZERO_DIGEST);
    }

    /// Consensus format: two sigils merge with `hash_pair`.
    #[test]
    fn the_merge_is_the_tagged_node_hash() {
        let leaves = [hash_bytes(&[0]), hash_bytes(&[1])];
        assert_eq!(root(&leaves), hash_pair(&leaves[0], &leaves[1]));
        let proof = prove(&leaves, 1).expect("in range");
        assert!(verify(&root(&leaves), &leaves[1], &proof));
    }
}
