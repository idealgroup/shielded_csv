//! SMT-backed non-inclusion accumulator.
//!
//! Wraps [`sparse_merkle_tree`] with the crate's Keccak hasher and implements
//! [`Accumulator`] + [`NonInclusionAccumulator`] + [`RemovableAccumulator`].
//! This is the structure a full node / validator maintains over the
//! nullifiers of the last `B` DA blocks: new nullifiers are appended as
//! blocks arrive, and nullifiers of blocks that age out of the window are
//! removed again (removal = updating the key back to the zero value).
//!
//! Items are addressed by `key_of(item)`, the hash of the item,
//! which uniformises tree paths regardless of the item encoding and lets a
//! client derive the lookup key from the nullifier alone.
//!
//! Note: the all-zero item is indistinguishable from an absent leaf and must
//! not be inserted. Real items are hashes / public keys, so this is
//! unreachable in practice; `append` asserts it anyway.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sparse_merkle_tree::{
    BranchKey, BranchNode, CompiledMerkleProof, H256, MerkleProof, SparseMerkleTree,
    merge::MergeValue, traits::StoreWriteOps,
};

use super::accumulator::{Accumulator, NonInclusionAccumulator, RemovableAccumulator};
use super::compact_store::CompactStore;
use crate::hash::{Digest, KeccakSmtHasher, hash_bytes};
use crate::resource::id::tag;

type Smt = SparseMerkleTree<KeccakSmtHasher, H256, CompactStore>;

/// Derive the SMT key under which `item` is stored: `H(0x29 ‖ item)`, under
/// the tag [`tag::SMT_KEY`]. **Consensus format.**
pub fn key_of(item: &Digest) -> Digest {
    let mut preimage = [0u8; 33];
    preimage[0] = tag::SMT_KEY;
    preimage[1..].copy_from_slice(item);
    hash_bytes(&preimage)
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
#[derive(Debug, Clone)]
pub struct SmtNonInclusionProof {
    proof: MerkleProof,
}

impl SmtNonInclusionProof {
    /// Compile to the wire-serializable form for `key` (the key this proof was
    /// requested for). The rich [`MerkleProof`] is not serialisable; its
    /// compiled program is a plain byte string that verifies standalone via
    /// [`SmtAccumulator::verify_compiled_non_inclusion`]. Consumes the proof.
    pub fn compile(self, key: &Digest) -> CompiledNonInclusionProof {
        let compiled = self
            .proof
            .compile(vec![to_h256(key)])
            .expect("a single-key non-inclusion proof compiles");
        CompiledNonInclusionProof(compiled.into())
    }
}

/// The wire form of a [`SmtNonInclusionProof`]: the compiled Merkle-proof
/// program. Serialisable (unlike the rich proof) and verified against a root
/// and key with [`SmtAccumulator::verify_compiled_non_inclusion`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledNonInclusionProof(pub Vec<u8>);

/// The wire form of an SMT *membership* proof: shows an item IS stored in the
/// window (`key_of(item)` maps to `item`), the inclusion counterpart of
/// [`CompiledNonInclusionProof`]. Verified against a root and the item with
/// [`SmtAccumulator::verify_compiled_inclusion`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledInclusionProof(pub Vec<u8>);

impl SmtAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Preview ordered key/value updates without changing or copying the live
    /// tree. A zero value deletes its key; the last update to a key wins. A
    /// multiproof supplies the unchanged siblings of the affected leaves, so
    /// replacement values reproduce exactly the root of the updated tree.
    pub(crate) fn root_after_updates(
        &self,
        updates: impl IntoIterator<Item = (Digest, Digest)>,
    ) -> Digest {
        let mut replacements = BTreeMap::new();
        for (key, value) in updates {
            replacements.insert(to_h256(&key), to_h256(&value));
        }
        if replacements.is_empty() {
            return self.get_root();
        }
        let proof = self
            .tree
            .merkle_proof(replacements.keys().copied().collect())
            .expect("in-memory store");
        let root = proof
            .compute_root::<KeccakSmtHasher>(replacements.into_iter().collect())
            .expect("proof from this tree over the same changed keys");
        to_digest(&root)
    }

    /// Store `value` under `key`: the primitive every insertion goes
    /// through. [`Accumulator::append`] stores an item under the hash of
    /// itself, so a verifier derives both from the item alone; a set keyed
    /// by one field of what it holds — an account's received coins, keyed
    /// by identifier and holding the whole coin's leaf — supplies both.
    /// `value` must not be the all-zero digest, which marks an absent key.
    pub fn insert(&mut self, key: &Digest, value: &Digest) {
        assert_ne!(
            *value, [0u8; 32],
            "the all-zero value is reserved for absent leaves"
        );
        self.tree
            .update(to_h256(key), to_h256(value))
            .expect("in-memory store");
    }

    /// The root the tree rooting to `root` has once `key` is set to `value`,
    /// given `proof` shows `key` absent from it: the same path recomputed
    /// with the new leaf. `None` if `proof` does not show `key` absent under
    /// `root`, or `value` is the all-zero digest that marks an absent key.
    /// This is how a party holding only a root updates it.
    pub fn root_after_insert(
        root: &Digest,
        key: &Digest,
        value: &Digest,
        proof: &CompiledNonInclusionProof,
    ) -> Option<Digest> {
        if *value == [0u8; 32] || !Self::verify_compiled_non_inclusion(root, key, proof) {
            return None;
        }
        CompiledMerkleProof(proof.0.clone())
            .compute_root::<KeccakSmtHasher>(vec![(to_h256(key), to_h256(value))])
            .ok()
            .map(|h| to_digest(&h))
    }

    /// Verify a [`CompiledNonInclusionProof`]: recompute the root assuming
    /// `key` maps to the zero (absent) value and compare it to `root`.
    pub fn verify_compiled_non_inclusion(
        root: &Digest,
        key: &Digest,
        proof: &CompiledNonInclusionProof,
    ) -> bool {
        CompiledMerkleProof(proof.0.clone())
            .verify::<KeccakSmtHasher>(&to_h256(root), vec![(to_h256(key), H256::zero())])
            .unwrap_or(false)
    }

    /// Prove `item` is stored in the window, or `None` if it is not. The
    /// verifier derives both the key and the leaf value from the item alone,
    /// so the proof carries only the Merkle path.
    pub fn compiled_inclusion_proof(&self, item: &Digest) -> Option<CompiledInclusionProof> {
        let key = key_of(item);
        (self.retrieve(&key)? == *item).then(|| {
            let compiled = self
                .tree
                .merkle_proof(vec![to_h256(&key)])
                .expect("in-memory store")
                .compile(vec![to_h256(&key)])
                .expect("a single-key membership proof compiles");
            CompiledInclusionProof(compiled.into())
        })
    }

    /// Verify a [`CompiledInclusionProof`]: recompute the root assuming
    /// `key_of(item)` maps to `item` and compare it to `root`.
    pub fn verify_compiled_inclusion(
        root: &Digest,
        item: &Digest,
        proof: &CompiledInclusionProof,
    ) -> bool {
        CompiledMerkleProof(proof.0.clone())
            .verify::<KeccakSmtHasher>(
                &to_h256(root),
                vec![(to_h256(&key_of(item)), to_h256(item))],
            )
            .unwrap_or(false)
    }
}

/// Serde mirror of the crate's [`MergeValue`] (which carries no serde impls),
/// for snapshot files.
#[derive(Serialize, Deserialize)]
enum MergeValueRepr {
    Value([u8; 32]),
    MergeWithZero {
        base_node: [u8; 32],
        zero_bits: [u8; 32],
        zero_count: u8,
    },
}

impl From<&MergeValue> for MergeValueRepr {
    fn from(value: &MergeValue) -> Self {
        match value {
            MergeValue::Value(v) => Self::Value(to_digest(v)),
            MergeValue::MergeWithZero {
                base_node,
                zero_bits,
                zero_count,
            } => Self::MergeWithZero {
                base_node: to_digest(base_node),
                zero_bits: to_digest(zero_bits),
                zero_count: *zero_count,
            },
        }
    }
}

impl From<&MergeValueRepr> for MergeValue {
    fn from(repr: &MergeValueRepr) -> Self {
        match repr {
            MergeValueRepr::Value(v) => Self::Value(to_h256(v)),
            MergeValueRepr::MergeWithZero {
                base_node,
                zero_bits,
                zero_count,
            } => Self::MergeWithZero {
                base_node: to_h256(base_node),
                zero_bits: to_h256(zero_bits),
                zero_count: *zero_count,
            },
        }
    }
}

/// The snapshot file body: the root plus every stored tree node, so a
/// materialized SMT can be reloaded without re-hashing anything. Node order is
/// sorted for deterministic bytes (the in-memory store is a hash map).
#[derive(Serialize, Deserialize)]
struct SnapshotRepr {
    root: [u8; 32],
    /// `(key, value)` leaves.
    leaves: Vec<([u8; 32], [u8; 32])>,
    /// `(height, node_key, left, right)` fork nodes: the branches with two
    /// non-zero children. Loading also accepts a snapshot that lists every
    /// branch and keeps only the forks.
    branches: Vec<(u8, [u8; 32], MergeValueRepr, MergeValueRepr)>,
}

impl SmtAccumulator {
    /// Serialize the materialized tree — root and every stored node — so a
    /// snapshot can be persisted and later reloaded via
    /// [`Self::from_snapshot_bytes`] without re-inserting (and re-
    /// hashing) its items. Reloading is orders of magnitude cheaper than a
    /// rebuild: inserts cost dozens of hashes each; a reload hashes only
    /// one value per leaf and two per fork, for the store's read caches.
    pub fn to_snapshot_bytes(&self) -> Vec<u8> {
        let store = self.tree.store();
        let mut leaves: Vec<([u8; 32], [u8; 32])> = store
            .leaves()
            .map(|(key, value)| (to_digest(key), to_digest(value)))
            .collect();
        leaves.sort_unstable_by_key(|(key, _)| *key);
        let mut branches: Vec<(u8, [u8; 32], MergeValueRepr, MergeValueRepr)> = store
            .forks()
            .map(|(key, node)| {
                (
                    key.height,
                    to_digest(&key.node_key),
                    (&node.left).into(),
                    (&node.right).into(),
                )
            })
            .collect();
        branches.sort_unstable_by_key(|(height, node_key, ..)| (*height, *node_key));
        crate::wire::encode(&SnapshotRepr {
            root: self.get_root(),
            leaves,
            branches,
        })
    }

    /// Reconstruct a materialized tree from [`Self::to_snapshot_bytes`] bytes,
    /// or `None` if they don't decode. The claimed root is *not* re-derived
    /// from the nodes — the caller must authenticate it externally (against a
    /// recorded history leaf); undetected node corruption only yields proofs
    /// that fail to verify client-side. Fork positions must exactly match the
    /// splits implied by the leaves; an invalid topology is refused before
    /// any proof can read it.
    pub fn from_snapshot_bytes(bytes: &[u8]) -> Option<Self> {
        let repr: SnapshotRepr = crate::wire::decode_exact(bytes)?;
        let mut store = CompactStore::default();
        for (key, value) in &repr.leaves {
            store
                .insert_leaf(to_h256(key), to_h256(value))
                .expect("in-memory store");
        }
        for (height, node_key, left, right) in &repr.branches {
            store
                .insert_branch(
                    BranchKey::new(*height, to_h256(node_key)),
                    BranchNode {
                        left: left.into(),
                        right: right.into(),
                    },
                )
                .expect("in-memory store");
        }
        store.is_complete().then(|| Self {
            tree: Smt::new(to_h256(&repr.root), store),
        })
    }
}

impl Accumulator for SmtAccumulator {
    type Item = Digest;
    /// hash of the item; see [`key_of`].
    type Key = Digest;
    type Root = Digest;

    fn append(&mut self, item: Digest) {
        self.insert(&key_of(&item), &item);
    }

    fn batch_append<I: IntoIterator<Item = Digest>>(&mut self, items: I) {
        for item in items {
            self.append(item);
        }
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
    fn remove(&mut self, key: &Digest) {
        self.tree
            .update(to_h256(key), H256::zero())
            .expect("in-memory store");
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
            .verify::<KeccakSmtHasher>(&to_h256(root), vec![(to_h256(key), H256::zero())])
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::ZERO_DIGEST;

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
        acc.append(item(1));
        let root_after_insert = acc.get_root();
        assert_ne!(root_after_insert, ZERO_DIGEST);
        assert_eq!(acc.retrieve(&key_of(&item(1))), Some(item(1)));

        acc.remove(&key_of(&item(1)));
        let root_after_remove = acc.get_root();
        assert_eq!(root_after_remove, ZERO_DIGEST);
        assert_eq!(acc.retrieve(&key_of(&item(1))), None);
    }

    #[test]
    fn root_preview_orders_updates_without_changing_the_live_tree() {
        let mut live = SmtAccumulator::new();
        let mut expected = SmtAccumulator::new();
        for item in (1..=3).map(item) {
            live.append(item);
            expected.append(item);
        }
        let before = live.to_snapshot_bytes();
        let updates = [
            (key_of(&item(1)), ZERO_DIGEST),
            (key_of(&item(4)), item(4)),
            (key_of(&item(1)), item(5)),
            (key_of(&item(4)), ZERO_DIGEST),
            (key_of(&item(4)), item(6)),
            (key_of(&item(7)), ZERO_DIGEST),
        ];
        for (key, value) in updates {
            if value == ZERO_DIGEST {
                expected.remove(&key);
            } else {
                expected.insert(&key, &value);
            }
        }
        assert_eq!(live.root_after_updates(updates), expected.get_root());
        assert_eq!(live.to_snapshot_bytes(), before);
        assert_eq!(live.root_after_updates([]), live.get_root());

        let empty = SmtAccumulator::new();
        let changes = [
            (key_of(&item(1)), ZERO_DIGEST),
            (key_of(&item(2)), item(2)),
            (key_of(&item(2)), ZERO_DIGEST),
        ];
        assert_eq!(empty.root_after_updates(changes), ZERO_DIGEST);
        assert_eq!(empty.get_root(), ZERO_DIGEST);
    }

    fn check_root_previews(seeds: &[(Digest, Digest)], updates: &[(Digest, Digest)]) {
        use sparse_merkle_tree::default_store::DefaultStore;

        let mut live = SmtAccumulator::new();
        let mut materialized = SmtAccumulator::new();
        let mut reference =
            SparseMerkleTree::<KeccakSmtHasher, H256, DefaultStore<H256>>::default();
        for (key, value) in seeds {
            live.insert(key, value);
            materialized.insert(key, value);
            reference.update(to_h256(key), to_h256(value)).unwrap();
        }
        let before = live.to_snapshot_bytes();
        let mut prefix = Vec::new();
        for (key, value) in updates {
            prefix.push((*key, *value));
            if *value == ZERO_DIGEST {
                materialized.remove(key);
            } else {
                materialized.insert(key, value);
            }
            reference.update(to_h256(key), to_h256(value)).unwrap();
            let preview = live.root_after_updates(prefix.iter().copied());
            assert_eq!(preview, materialized.get_root());
            assert_eq!(preview, to_digest(reference.root()));
            assert_eq!(live.to_snapshot_bytes(), before);
        }
    }

    #[test]
    fn root_previews_match_materialized_stores_when_shared_paths_collapse() {
        let key = |bits: &[u8]| {
            let mut key = H256::zero();
            for bit in bits {
                key.set_bit(*bit);
            }
            to_digest(&key)
        };
        let keys = [
            key(&[]),
            key(&[0]),
            key(&[1]),
            key(&[0, 1]),
            key(&[127]),
            key(&[128]),
            key(&[254]),
            key(&[255]),
            key(&[254, 255]),
        ];
        let seeds: Vec<_> = keys
            .iter()
            .enumerate()
            .map(|(i, key)| (*key, item(i as u8 + 1)))
            .collect();
        let mut updates = vec![
            (keys[3], ZERO_DIGEST),
            (key(&[0, 1, 2]), item(20)),
            (keys[0], item(21)),
            (key(&[3, 4]), ZERO_DIGEST),
        ];
        updates.extend(keys.iter().map(|key| (*key, ZERO_DIGEST)));
        updates.extend([
            (key(&[0, 1, 2]), ZERO_DIGEST),
            (keys[0], ZERO_DIGEST),
            (keys[0], item(22)),
            (keys[1], item(23)),
            (keys[0], ZERO_DIGEST),
            (keys[0], item(24)),
            (keys[1], item(25)),
        ]);
        check_root_previews(&seeds, &updates);
        check_root_previews(&[], &updates);
    }

    #[test]
    fn root_previews_match_materialized_stores_for_scattered_updates() {
        let keys: Vec<_> = (0u64..64).map(|i| hash_bytes(&i.to_le_bytes())).collect();
        let seeds: Vec<_> = keys[..32]
            .iter()
            .enumerate()
            .map(|(i, key)| (*key, item(i as u8 + 1)))
            .collect();
        let updates: Vec<_> = (0..128)
            .map(|i| {
                let value = if i % 3 == 0 {
                    ZERO_DIGEST
                } else {
                    item(i as u8 + 32)
                };
                (keys[(i * 37 + 11) % keys.len()], value)
            })
            .collect();
        check_root_previews(&seeds, &updates);
    }

    #[test]
    fn non_inclusion_proofs() {
        let mut acc = SmtAccumulator::new();
        acc.batch_append((0..5).map(item));
        let root = acc.get_root();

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
    fn compiled_non_inclusion_proofs_match_the_rich_proof() {
        let mut acc = SmtAccumulator::new();
        acc.batch_append((0..5).map(item));
        let root = acc.get_root();

        // Absent key: the compiled proof verifies against the root, and
        // survives a serde round-trip (the wire path).
        let absent = key_of(&item(42));
        let compiled = acc.get_non_inclusion_proof(&absent).compile(&absent);
        let bytes = bincode::serde::encode_to_vec(&compiled, bincode::config::standard()).unwrap();
        let (compiled, _): (CompiledNonInclusionProof, _) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        assert!(SmtAccumulator::verify_compiled_non_inclusion(
            &root, &absent, &compiled
        ));

        // Present key: its compiled "non-inclusion" proof must not verify.
        let present = key_of(&item(3));
        let compiled = acc.get_non_inclusion_proof(&present).compile(&present);
        assert!(!SmtAccumulator::verify_compiled_non_inclusion(
            &root, &present, &compiled
        ));

        // Absent-key proof against the wrong root must not verify.
        let compiled = acc.get_non_inclusion_proof(&absent).compile(&absent);
        assert!(!SmtAccumulator::verify_compiled_non_inclusion(
            &ZERO_DIGEST,
            &absent,
            &compiled
        ));
    }

    #[test]
    fn compiled_inclusion_proofs() {
        let mut acc = SmtAccumulator::new();
        acc.batch_append((0..5).map(item));
        let root = acc.get_root();

        // A stored item proves membership, across a serde round-trip.
        let compiled = acc.compiled_inclusion_proof(&item(3)).unwrap();
        let bytes = bincode::serde::encode_to_vec(&compiled, bincode::config::standard()).unwrap();
        let (compiled, _): (CompiledInclusionProof, _) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        assert!(SmtAccumulator::verify_compiled_inclusion(
            &root,
            &item(3),
            &compiled
        ));

        // The proof binds to its item and root.
        assert!(!SmtAccumulator::verify_compiled_inclusion(
            &root,
            &item(4),
            &compiled
        ));
        assert!(!SmtAccumulator::verify_compiled_inclusion(
            &ZERO_DIGEST,
            &item(3),
            &compiled
        ));

        // An absent item has no membership proof, including after removal.
        assert!(acc.compiled_inclusion_proof(&item(42)).is_none());
        acc.remove(&key_of(&item(3)));
        assert!(acc.compiled_inclusion_proof(&item(3)).is_none());
    }

    #[test]
    fn snapshot_bytes_round_trip_without_rehashing() {
        let mut acc = SmtAccumulator::new();
        acc.batch_append((0..5).map(item));
        let root = acc.get_root();

        let bytes = acc.to_snapshot_bytes();
        // Deterministic encoding (the store is a hash map; the snapshot sorts).
        assert_eq!(bytes, acc.to_snapshot_bytes());

        // The restored tree carries the same root and serves both proof kinds.
        let restored = SmtAccumulator::from_snapshot_bytes(&bytes).unwrap();
        assert_eq!(restored.get_root(), root);
        let absent = key_of(&item(42));
        let proof = restored.get_non_inclusion_proof(&absent).compile(&absent);
        assert!(SmtAccumulator::verify_compiled_non_inclusion(
            &root, &absent, &proof
        ));
        let membership = restored.compiled_inclusion_proof(&item(3)).unwrap();
        assert!(SmtAccumulator::verify_compiled_inclusion(
            &root,
            &item(3),
            &membership
        ));

        // And it stays a live accumulator: appending on top matches the
        // original tree evolved the same way.
        let mut evolved = SmtAccumulator::from_snapshot_bytes(&bytes).unwrap();
        evolved.append(item(9));
        acc.append(item(9));
        assert_eq!(evolved.get_root(), acc.get_root());

        // Garbage does not decode.
        assert!(SmtAccumulator::from_snapshot_bytes(&[0xde, 0xad]).is_none());
    }

    #[test]
    fn snapshot_listing_every_branch_loads_as_forks_only() {
        use sparse_merkle_tree::default_store::DefaultStore;

        let mut acc = SmtAccumulator::new();
        acc.batch_append((0..5).map(item));
        let root = acc.get_root();

        // What a `DefaultStore` tree wrote: a branch node at every level.
        let mut full: SparseMerkleTree<KeccakSmtHasher, H256, DefaultStore<H256>> =
            SparseMerkleTree::default();
        for i in 0..5 {
            full.update(to_h256(&key_of(&item(i))), to_h256(&item(i)))
                .unwrap();
        }
        assert_eq!(to_digest(full.root()), root);
        let mut leaves: Vec<([u8; 32], [u8; 32])> = full
            .store()
            .leaves_map()
            .iter()
            .map(|(key, value)| (to_digest(key), to_digest(value)))
            .collect();
        leaves.sort_unstable();
        let branches: Vec<_> = full
            .store()
            .branches_map()
            .iter()
            .map(|(key, node)| {
                (
                    key.height,
                    to_digest(&key.node_key),
                    (&node.left).into(),
                    (&node.right).into(),
                )
            })
            .collect();
        assert!(branches.len() > 5 * 200);
        let old = crate::wire::encode(&SnapshotRepr {
            root,
            leaves,
            branches,
        });

        let restored = SmtAccumulator::from_snapshot_bytes(&old).unwrap();
        assert_eq!(restored.get_root(), root);
        let absent = key_of(&item(42));
        let proof = restored.get_non_inclusion_proof(&absent).compile(&absent);
        assert!(SmtAccumulator::verify_compiled_non_inclusion(
            &root, &absent, &proof
        ));
        let membership = restored.compiled_inclusion_proof(&item(3)).unwrap();
        assert!(SmtAccumulator::verify_compiled_inclusion(
            &root,
            &item(3),
            &membership
        ));

        // Only the four forks stay, so it saves as a native snapshot does.
        assert_eq!(restored.to_snapshot_bytes(), acc.to_snapshot_bytes());
        assert!(restored.to_snapshot_bytes().len() < old.len() / 10);
    }

    #[test]
    fn snapshot_without_its_forks_is_refused() {
        let mut acc = SmtAccumulator::new();
        acc.batch_append((0..5).map(item));
        let full: SnapshotRepr = crate::wire::decode_exact(&acc.to_snapshot_bytes()).unwrap();
        assert!(full.leaves.len() >= 2 && !full.branches.is_empty());

        let no_branches = crate::wire::encode(&SnapshotRepr {
            root: full.root,
            leaves: full.leaves.clone(),
            branches: Vec::new(),
        });
        assert!(SmtAccumulator::from_snapshot_bytes(&no_branches).is_none());

        let mut missing_one = full;
        missing_one.branches.pop();
        let missing_one = crate::wire::encode(&missing_one);
        assert!(SmtAccumulator::from_snapshot_bytes(&missing_one).is_none());
    }

    #[test]
    fn snapshot_with_correct_fork_count_but_wrong_positions_is_refused() {
        let mut acc = SmtAccumulator::new();
        for i in [0, 1, 128, 129] {
            let mut key = [0; 32];
            key[0] = i;
            acc.insert(&key, &hash_bytes(&[i]));
        }
        // Two low forks, in different prefixes, plus their shared ancestor.
        // Moving one preserves the count and the claimed (authenticated) root.
        for wrong_height in [false, true] {
            let mut repr: SnapshotRepr =
                crate::wire::decode_exact(&acc.to_snapshot_bytes()).unwrap();
            assert_eq!(repr.branches.len(), repr.leaves.len() - 1);
            assert_eq!(repr.branches[0].0, 0);
            if wrong_height {
                repr.branches[0].0 = 1;
            } else {
                // Still a canonical parent path, but not a fork of these leaves.
                repr.branches[0].1[0] = 4;
            }
            assert!(SmtAccumulator::from_snapshot_bytes(&crate::wire::encode(&repr)).is_none());
        }
    }

    #[test]
    fn malformed_snapshot_topology_rebuilds_or_returns_unavailable() {
        use crate::ledger::{Archival, Ledger, LedgerConfig, StateRoot};
        use crate::testing::{bundle, sigil};

        for retention in [2, u32::MAX] {
            let dir = std::env::temp_dir().join(format!(
                "smt-topology-recovery-{}-{retention}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let config = LedgerConfig {
                retention,
                persist_snapshots: true,
                ..LedgerConfig::new(2)
            };
            let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            for i in 1..=8 {
                node.commit_block(i, [i as u8; 32], [bundle(&[sigil(i as u128)])])
                    .unwrap();
            }
            let path = dir.join("snapshots/0000000000000003.smt");
            let (height, sigil_root, bytes): (u32, Digest, Vec<u8>) =
                crate::wire::decode_exact(&std::fs::read(&path).unwrap()).unwrap();
            let mut repr: SnapshotRepr = crate::wire::decode_exact(&bytes).unwrap();
            assert_eq!(repr.branches.len(), 1);
            // A parent path always clears bit 0. Keep the root and fork count.
            repr.branches[0].1[0] ^= 1;
            let bad = crate::wire::encode(&repr);
            assert!(SmtAccumulator::from_snapshot_bytes(&bad).is_none());
            std::fs::write(path, crate::wire::encode(&(height, sigil_root, bad))).unwrap();

            let fresh = sigil(99).nullifier();
            let range = node.range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root());
            if retention == 2 {
                assert!(range.is_none(), "the damaged snapshot is outside retention");
            } else {
                assert!(range.unwrap().verify(
                    &node.root().digest(),
                    &fresh,
                    &StateRoot::genesis(),
                    2
                ));
            }
            drop(node);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn empty_and_single_leaf_snapshots_remain_valid() {
        let mut acc = SmtAccumulator::new();
        for populated in [false, true] {
            if populated {
                acc.append(item(1));
            }
            let restored = SmtAccumulator::from_snapshot_bytes(&acc.to_snapshot_bytes()).unwrap();
            let absent = key_of(&item(2));
            let proof = restored.get_non_inclusion_proof(&absent).compile(&absent);
            assert!(SmtAccumulator::verify_compiled_non_inclusion(
                &acc.get_root(),
                &absent,
                &proof
            ));
        }
    }

    #[test]
    fn root_is_insertion_order_independent() {
        let mut a = SmtAccumulator::new();
        a.batch_append([item(1), item(2), item(3)]);
        let mut b = SmtAccumulator::new();
        b.batch_append([item(3), item(1), item(2)]);
        assert_eq!(a.get_root(), b.get_root());

        // And removal returns to the same root as never having inserted.
        let mut c = SmtAccumulator::new();
        c.batch_append([item(1), item(2), item(3), item(4)]);
        c.remove(&key_of(&item(4)));
        assert_eq!(a.get_root(), c.get_root());
    }
}
