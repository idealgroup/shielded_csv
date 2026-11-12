//! Node store for the window SMT that keeps one entry per leaf and per fork.
//!
//! [`sparse_merkle_tree`]'s `DefaultStore` writes a [`BranchNode`] for every
//! one of the 256 levels on a leaf's path, about 40 KB per leaf. The crate's
//! `merge` already compresses a chain of single-child branches into one
//! `MergeWithZero` value, so below the highest fork a chain's nodes are a pure
//! function of the one leaf or fork under it. [`CompactStore`] keeps the leaves
//! and only the branches whose two children are both non-zero (the forks,
//! `leaves - 1` of them) and derives every other branch on read. Roots, proofs
//! and hash preimages are those of `DefaultStore`.
//!
//! A leaf's [`H256`] order is its path order (bit 255 first), so a subtree is a
//! contiguous range of the leaf map.
//!
//! Derivation is sound in the middle of the crate's `update`, which writes the
//! leaf first and then, for each height from 0 up, reads the branch on the
//! updated key's path and writes it back: every fork strictly below the height
//! being read, on the updated key's side, was already written by that walk,
//! and the crate uses only the sibling side of what is read, whose subtree the
//! update does not touch.

use std::collections::{BTreeMap, HashMap};

use sparse_merkle_tree::{
    BranchKey, BranchNode, H256,
    error::Error,
    merge::{MergeValue, merge},
    traits::{StoreReadOps, StoreWriteOps},
};

use crate::hash::KeccakSmtHasher;

#[derive(Default)]
pub struct CompactStore {
    leaves: BTreeMap<H256, H256>,
    /// Only branches whose two children are both non-zero.
    forks: HashMap<BranchKey, BranchNode>,
}

impl CompactStore {
    pub fn leaves(&self) -> impl Iterator<Item = (&H256, &H256)> {
        self.leaves.iter()
    }

    pub fn forks(&self) -> impl Iterator<Item = (&BranchKey, &BranchNode)> {
        self.forks.iter()
    }

    /// The merged value at `height` of the subtree whose keys agree with
    /// `node_key` above `height` and have bit `height` equal to `right`: the
    /// value the crate keeps as that side of the branch `(height, node_key)`.
    fn child(&self, height: u8, node_key: &H256, right: bool) -> MergeValue {
        let mut low = *node_key;
        if right {
            low.set_bit(height);
        }
        let mut high: [u8; 32] = low.into();
        let (bytes, bits) = ((height / 8) as usize, height % 8);
        high[..bytes].fill(0xff);
        if bits > 0 {
            high[bytes] |= (1 << bits) - 1;
        }

        let mut leaves = self.leaves.range(low..=H256::from(high));
        let Some((first, value)) = leaves.next() else {
            return MergeValue::zero();
        };
        match leaves.next_back() {
            None => chain(MergeValue::from_h256(*value), first, 0, height),
            Some((last, _)) => {
                let fork_height = first.fork_height(last);
                debug_assert!(fork_height < height);
                let fork_key = first.parent_path(fork_height);
                let fork = self
                    .forks
                    .get(&BranchKey::new(fork_height, fork_key))
                    .expect("two leaves under a node have a fork between them");
                let fork_value =
                    merge::<KeccakSmtHasher>(fork_height, &fork_key, &fork.left, &fork.right);
                chain(fork_value, first, fork_height + 1, height)
            }
        }
    }
}

/// `node` merged up from height `from` to `to` with a zero sibling at each
/// step, on the side `key` takes there. A `Value` is hashed once by the
/// crate's `merge`; merging a `MergeWithZero` with zero only sets the step's
/// bit in `zero_bits` (when the node is the right child) and counts it, so
/// the remaining steps are applied at once instead of one `merge` per height.
fn chain(node: MergeValue, key: &H256, mut from: u8, to: u8) -> MergeValue {
    let mut node = node;
    if from < to && matches!(node, MergeValue::Value(_)) {
        let parent_key = key.parent_path(from);
        node = if key.is_right(from) {
            merge::<KeccakSmtHasher>(from, &parent_key, &MergeValue::zero(), &node)
        } else {
            merge::<KeccakSmtHasher>(from, &parent_key, &node, &MergeValue::zero())
        };
        from += 1;
    }
    match &mut node {
        MergeValue::MergeWithZero {
            zero_bits,
            zero_count,
            ..
        } if from < to => {
            let key_bytes: [u8; 32] = (*key).into();
            let mut bits: [u8; 32] = (*zero_bits).into();
            for byte in from / 8..=(to - 1) / 8 {
                let start = from.saturating_sub(byte * 8).min(8) as u32;
                let end = (to - byte * 8).min(8) as u32;
                let mask = ((1u16 << end) - 1) & !((1u16 << start) - 1);
                bits[byte as usize] |= key_bytes[byte as usize] & mask as u8;
            }
            *zero_bits = bits.into();
            *zero_count = zero_count.wrapping_add(to - from);
        }
        _ => {}
    }
    node
}

impl StoreReadOps<H256> for CompactStore {
    fn get_branch(&self, branch_key: &BranchKey) -> Result<Option<BranchNode>, Error> {
        if let Some(fork) = self.forks.get(branch_key) {
            return Ok(Some(fork.clone()));
        }
        let left = self.child(branch_key.height, &branch_key.node_key, false);
        let right = self.child(branch_key.height, &branch_key.node_key, true);
        Ok((!left.is_zero() || !right.is_zero()).then_some(BranchNode { left, right }))
    }

    fn get_leaf(&self, leaf_key: &H256) -> Result<Option<H256>, Error> {
        Ok(self.leaves.get(leaf_key).copied())
    }
}

impl StoreWriteOps<H256> for CompactStore {
    fn insert_branch(&mut self, branch_key: BranchKey, branch: BranchNode) -> Result<(), Error> {
        // A removal can turn a fork back into a chain, and the crate then
        // writes the single-child node over it.
        if branch.left.is_zero() || branch.right.is_zero() {
            self.forks.remove(&branch_key);
        } else {
            self.forks.insert(branch_key, branch);
        }
        Ok(())
    }

    fn insert_leaf(&mut self, leaf_key: H256, leaf: H256) -> Result<(), Error> {
        self.leaves.insert(leaf_key, leaf);
        Ok(())
    }

    fn remove_branch(&mut self, branch_key: &BranchKey) -> Result<(), Error> {
        self.forks.remove(branch_key);
        Ok(())
    }

    fn remove_leaf(&mut self, leaf_key: &H256) -> Result<(), Error> {
        self.leaves.remove(leaf_key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use sparse_merkle_tree::{CompiledMerkleProof, SparseMerkleTree, default_store::DefaultStore};

    use super::*;

    type Reference = SparseMerkleTree<KeccakSmtHasher, H256, DefaultStore<H256>>;
    type Compact = SparseMerkleTree<KeccakSmtHasher, H256, CompactStore>;

    /// xorshift64*: a deterministic stream, enough to scatter keys.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn h256(&mut self) -> H256 {
            let mut bytes = [0u8; 32];
            for chunk in bytes.chunks_mut(8) {
                chunk.copy_from_slice(&self.next().to_le_bytes());
            }
            bytes.into()
        }
    }

    /// The key with exactly the given tree bits set.
    fn key(bits: &[u8]) -> H256 {
        let mut key = H256::zero();
        for bit in bits {
            key.set_bit(*bit);
        }
        key
    }

    fn value(i: u8) -> H256 {
        let mut bytes = [0u8; 32];
        bytes[0] = i;
        bytes[31] = 1;
        bytes.into()
    }

    fn update(reference: &mut Reference, compact: &mut Compact, key: H256, value: H256) {
        reference.update(key, value).unwrap();
        compact.update(key, value).unwrap();
        assert_eq!(reference.root(), compact.root());
        let store = compact.store();
        assert_eq!(
            store.forks.len(),
            store.leaves.len().saturating_sub(1),
            "one fork per leaf but one"
        );
    }

    /// Both trees prove `key` identically, and the compiled proof verifies
    /// against the root with the leaf the trees hold.
    fn check_proof(reference: &Reference, compact: &Compact, key: H256) {
        let proof = reference.merkle_proof(vec![key]).unwrap();
        assert_eq!(proof, compact.merkle_proof(vec![key]).unwrap());
        let leaf = reference.get(&key).unwrap();
        assert_eq!(compact.get(&key).unwrap(), leaf);
        let compiled = CompiledMerkleProof(proof.compile(vec![key]).unwrap().into());
        assert!(
            compiled
                .verify::<KeccakSmtHasher>(reference.root(), vec![(key, leaf)])
                .unwrap()
        );
    }

    #[test]
    fn matches_the_default_store_through_inserts_and_removals() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut reference = Reference::default();
        let mut compact = Compact::default();
        let keys: Vec<H256> = (0..3000).map(|_| rng.h256()).collect();
        for k in &keys {
            update(&mut reference, &mut compact, *k, rng.h256());
        }
        for k in keys.iter().step_by(2) {
            update(&mut reference, &mut compact, *k, H256::zero());
        }
        // Removed keys come back with new values.
        for k in keys.iter().step_by(6) {
            update(&mut reference, &mut compact, *k, rng.h256());
        }

        for k in keys.iter().take(400) {
            check_proof(&reference, &compact, *k);
        }
        for _ in 0..200 {
            check_proof(&reference, &compact, rng.h256());
        }
        let several: Vec<H256> = keys.iter().step_by(700).copied().collect();
        assert_eq!(
            reference.merkle_proof(several.clone()).unwrap(),
            compact.merkle_proof(several).unwrap()
        );
    }

    #[test]
    fn keys_sharing_long_prefixes() {
        let keys = [
            key(&[]),
            key(&[0]),
            key(&[1]),
            key(&[0, 1]),
            key(&[254]),
            key(&[255]),
            key(&[254, 255]),
            key(&[0, 255]),
            key(&[1, 254]),
            key(&[127]),
            key(&[128]),
        ];
        let mut reference = Reference::default();
        let mut compact = Compact::default();
        for (i, k) in keys.iter().enumerate() {
            update(&mut reference, &mut compact, *k, value(i as u8));
            for k in &keys {
                check_proof(&reference, &compact, *k);
            }
        }
        for k in keys
            .iter()
            .rev()
            .step_by(2)
            .chain(keys.iter().skip(1).step_by(2))
        {
            update(&mut reference, &mut compact, *k, H256::zero());
            for k in &keys {
                check_proof(&reference, &compact, *k);
            }
        }
        assert!(compact.is_empty());
    }

    #[test]
    fn removing_down_to_nothing() {
        let a = key(&[255, 200, 99]);
        let b = key(&[255, 200, 99, 7]);
        let c = key(&[255, 200, 99, 7, 3]);
        let mut reference = Reference::default();
        let mut compact = Compact::default();
        for (i, k) in [a, b, c].iter().enumerate() {
            update(&mut reference, &mut compact, *k, value(i as u8));
        }
        assert_eq!(compact.store().forks.len(), 2);

        // The middle leaf goes: its fork turns back into a chain.
        update(&mut reference, &mut compact, b, H256::zero());
        assert_eq!(compact.store().forks.len(), 1);
        for k in [a, b, c] {
            check_proof(&reference, &compact, k);
        }

        update(&mut reference, &mut compact, a, H256::zero());
        assert!(compact.store().forks.is_empty());
        for k in [a, b, c] {
            check_proof(&reference, &compact, k);
        }
        let mut alone = Reference::default();
        alone.update(c, value(2)).unwrap();
        assert_eq!(compact.root(), alone.root());

        update(&mut reference, &mut compact, c, H256::zero());
        assert!(compact.root().is_zero());
        assert!(compact.store().forks.is_empty());
        assert!(compact.store().leaves.is_empty());
    }

    /// 100,000 leaves cost 99,999 forks. Run with `--ignored`.
    #[test]
    #[ignore]
    fn one_fork_per_leaf_but_one_at_scale() {
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let mut tree = Compact::default();
        for _ in 0..100_000 {
            tree.update(rng.h256(), rng.h256()).unwrap();
        }
        let store = tree.store();
        assert_eq!(store.forks.len(), store.leaves.len() - 1);
    }
}
