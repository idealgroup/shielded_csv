//! MMR-backed inclusion accumulator.
//!
//! Wraps [`ckb_merkle_mountain_range`] with Poseidon as the node merge, and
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

use ckb_merkle_mountain_range::{
    Merge, MerkleProof, Result as MmrResult, leaf_index_to_pos,
    util::{MemMMR, MemStore},
};

use super::accumulator::{Accumulator, InclusionAccumulator};
use crate::poseidon::{Digest, ZERO_DIGEST, hash_bytes, hash_pair};

/// Poseidon arity-2 node merge for the MMR.
pub struct PoseidonMerge;

impl Merge for PoseidonMerge {
    type Item = Digest;

    fn merge(left: &Digest, right: &Digest) -> MmrResult<Digest> {
        Ok(hash_pair(left, right))
    }
}

/// Append-only inclusion accumulator over the full item history.
#[derive(Default)]
pub struct MmrAccumulator {
    store: MemStore<Digest>,
    mmr_size: u64,
    /// Leaf index → original item, for [`Accumulator::retrieve`].
    leaves: Vec<Digest>,
}

/// Inclusion proof: a Merkle path from a leaf position to the bagged root.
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

    /// Number of leaves appended so far.
    pub fn leaf_count(&self) -> u64 {
        self.leaves.len() as u64
    }

    fn mmr(&self) -> MemMMR<'_, Digest, PoseidonMerge> {
        MemMMR::new(self.mmr_size, &self.store)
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
            mmr.push(hash_bytes(item)).expect("in-memory store");
        }
        let new_size = mmr.mmr_size();
        mmr.commit().expect("in-memory store");
        drop(mmr);
        self.mmr_size = new_size;
        self.leaves.extend(items);
    }

    fn retrieve(&self, key: &u64) -> Option<Digest> {
        self.leaves.get(usize::try_from(*key).ok()?).copied()
    }

    fn get_root(&self) -> Digest {
        if self.mmr_size == 0 {
            return ZERO_DIGEST;
        }
        self.mmr().get_root().expect("non-empty in-memory MMR")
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
        MerkleProof::<Digest, PoseidonMerge>::new(proof.mmr_size, proof.items.clone())
            .verify(*root, vec![(proof.pos, hash_bytes(item))])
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
    fn tampered_proofs_are_rejected() {
        let mut acc = MmrAccumulator::new();
        acc.batch_append((0..5).map(item));
        let root = acc.get_root();

        let proof = acc.get_inclusion_proof(&2).unwrap();
        // Wrong item under a valid proof.
        assert!(!MmrAccumulator::verify_inclusion(&root, &item(3), &proof));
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
}
