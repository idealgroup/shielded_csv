//! SMT-backed non-inclusion accumulator.
//!
//! Wraps [`sparse_merkle_tree`] with the Poseidon hasher and implements
//! [`Accumulator`] + [`NonInclusionAccumulator`] + [`RemovableAccumulator`].
//! This is the structure a full node / validator maintains over the
//! nullifiers of the last `B` DA blocks: new nullifiers are appended as
//! blocks arrive, and nullifiers of blocks that age out of the window are
//! removed again (removal = updating the key back to the zero value).
//!
//! Items are addressed by `key_of(item)`, the Poseidon hash of the item,
//! which uniformises tree paths regardless of the item encoding and lets a
//! client derive the lookup key from the nullifier alone.
//!
//! Note: the all-zero item is indistinguishable from an absent leaf and must
//! not be inserted. Real items are hashes / public keys, so this is
//! unreachable in practice; `append` asserts it anyway.

use sparse_merkle_tree::{H256, MerkleProof, SparseMerkleTree, default_store::DefaultStore};

use super::accumulator::{Accumulator, NonInclusionAccumulator, RemovableAccumulator};
use crate::poseidon::{Digest, PoseidonSmtHasher, hash_bytes};

type Smt = SparseMerkleTree<PoseidonSmtHasher, H256, DefaultStore<H256>>;

/// Derive the SMT key under which `item` is stored.
pub fn key_of(item: &Digest) -> Digest {
    hash_bytes(item)
}

fn to_h256(d: &Digest) -> H256 {
    (*d).into()
}

fn to_digest(h: &H256) -> Digest {
    let mut d = [0u8; 32];
    d.copy_from_slice(h.as_slice());
    d
}

/// Non-inclusion accumulator over a removable set of items (e.g. the
/// nullifiers of the last `B` blocks).
#[derive(Default)]
pub struct SmtAccumulator {
    tree: Smt,
}

/// Proof that no item is stored under a key: a Merkle path showing the key's
/// leaf is the zero value under the claimed root.
pub struct SmtNonInclusionProof {
    proof: MerkleProof,
}

impl SmtAccumulator {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Accumulator for SmtAccumulator {
    type Item = Digest;
    /// Poseidon hash of the item; see [`key_of`].
    type Key = Digest;
    type Root = Digest;

    fn append(&mut self, item: Digest) -> Digest {
        assert_ne!(
            item, [0u8; 32],
            "the all-zero item is reserved for absent leaves"
        );
        let root = self
            .tree
            .update(to_h256(&key_of(&item)), to_h256(&item))
            .expect("in-memory store");
        to_digest(root)
    }

    fn extend<I: IntoIterator<Item = Digest>>(&mut self, items: I) -> Digest {
        let mut root = self.get_root();
        for item in items {
            root = self.append(item);
        }
        root
    }

    fn retrieve(&self, key: &Digest) -> Option<Digest> {
        let value = self.tree.get(&to_h256(key)).expect("in-memory store");
        if value == H256::zero() {
            None
        } else {
            Some(to_digest(&value))
        }
    }

    fn get_root(&self) -> Digest {
        to_digest(self.tree.root())
    }
}

impl RemovableAccumulator for SmtAccumulator {
    fn remove(&mut self, key: &Digest) -> Digest {
        let root = self
            .tree
            .update(to_h256(key), H256::zero())
            .expect("in-memory store");
        to_digest(root)
    }
}

impl NonInclusionAccumulator for SmtAccumulator {
    type NonInclusionProof = SmtNonInclusionProof;

    fn get_non_inclusion_proof(&self, key: &Digest) -> SmtNonInclusionProof {
        let proof = self
            .tree
            .merkle_proof(vec![to_h256(key)])
            .expect("in-memory store");
        SmtNonInclusionProof { proof }
    }

    fn verify_non_inclusion(root: &Digest, key: &Digest, proof: &SmtNonInclusionProof) -> bool {
        proof
            .proof
            .clone()
            .verify::<PoseidonSmtHasher>(&to_h256(root), vec![(to_h256(key), H256::zero())])
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::poseidon::ZERO_DIGEST;

    fn item(i: u8) -> Digest {
        hash_bytes(&[i])
    }

    #[test]
    fn empty_root_is_zero() {
        assert_eq!(SmtAccumulator::new().get_root(), ZERO_DIGEST);
    }

    #[test]
    fn append_retrieve_remove_round_trip() {
        let mut acc = SmtAccumulator::new();
        let root_after_insert = acc.append(item(1));
        assert_ne!(root_after_insert, ZERO_DIGEST);
        assert_eq!(acc.retrieve(&key_of(&item(1))), Some(item(1)));

        let root_after_remove = acc.remove(&key_of(&item(1)));
        assert_eq!(root_after_remove, ZERO_DIGEST);
        assert_eq!(acc.retrieve(&key_of(&item(1))), None);
    }

    #[test]
    fn non_inclusion_proofs() {
        let mut acc = SmtAccumulator::new();
        let root = acc.extend((0..5).map(item));

        // Absent key: proof verifies.
        let absent = key_of(&item(42));
        let proof = acc.get_non_inclusion_proof(&absent);
        assert!(SmtAccumulator::verify_non_inclusion(&root, &absent, &proof));

        // Present key: its "non-inclusion proof" must not verify.
        let present = key_of(&item(3));
        let proof = acc.get_non_inclusion_proof(&present);
        assert!(!SmtAccumulator::verify_non_inclusion(
            &root, &present, &proof
        ));

        // Absent-key proof against the wrong root must not verify.
        let proof = acc.get_non_inclusion_proof(&absent);
        assert!(!SmtAccumulator::verify_non_inclusion(
            &ZERO_DIGEST,
            &absent,
            &proof
        ));
    }

    #[test]
    fn sliding_window_semantics() {
        // Insert a nullifier, prove it is present (non-inclusion fails),
        // age it out of the window, prove non-inclusion succeeds again.
        let mut acc = SmtAccumulator::new();
        acc.extend((0..4).map(item));
        let key = key_of(&item(0));

        let root = acc.get_root();
        let proof = acc.get_non_inclusion_proof(&key);
        assert!(!SmtAccumulator::verify_non_inclusion(&root, &key, &proof));

        // Block containing item(0) falls out of the B-block window.
        let root = acc.remove(&key);
        let proof = acc.get_non_inclusion_proof(&key);
        assert!(SmtAccumulator::verify_non_inclusion(&root, &key, &proof));

        // The other nullifiers are unaffected.
        assert_eq!(acc.retrieve(&key_of(&item(2))), Some(item(2)));
    }

    #[test]
    fn root_is_insertion_order_independent() {
        let mut a = SmtAccumulator::new();
        a.extend([item(1), item(2), item(3)]);
        let mut b = SmtAccumulator::new();
        b.extend([item(3), item(1), item(2)]);
        assert_eq!(a.get_root(), b.get_root());

        // And removal returns to the same root as never having inserted.
        let mut c = SmtAccumulator::new();
        c.extend([item(1), item(2), item(3), item(4)]);
        c.remove(&key_of(&item(4)));
        assert_eq!(a.get_root(), c.get_root());
    }
}
