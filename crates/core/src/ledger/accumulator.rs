//! An append-only authenticated accumulator.
//!
//! The accumulator is split across three traits so that nodes can implement
//! only the capabilities they support:
//!
//! - [`Accumulator`]: the shared append-only machinery (append, retrieve,
//!   root). Every accumulator implements this.
//! - [`InclusionAccumulator`]: proves and verifies that an item is included.
//! - [`NonInclusionAccumulator`]: proves and verifies that no item exists for
//!   a key, and inserts under a key proven absent.
//! - [`AppendOnlyAccumulator`]: an inclusion accumulator a verifier follows
//!   from root to root: one root extends another, the proven leaf is the
//!   newest, and a root advances by an append given the tree's frontier.
//! - [`RemovableAccumulator`]: undoes its newest insert.
//!
//! A node that can only serve inclusion proofs implements `Accumulator +
//! InclusionAccumulator` and simply omits `NonInclusionAccumulator`; the type
//! system then prevents callers from asking it for a non-inclusion proof.
//!
//! The verifier-side methods take roots and proofs, never a tree, so a party
//! holding only a root checks and advances it. The proof system and the
//! wallet name the trees they use by role ([`History`], [`PendingCoins`],
//! [`Finalisations`], [`ReceivedCoins`], [`Window`], [`BlockSigils`]) and call these traits on
//! the role; each role is an alias, so a tree is swapped by implementing the
//! traits for another type and changing its alias. Every role is one of the
//! fixed-depth 4-ary trees of [`super::tree`], at its depth from
//! [`crate::parameters`].

use super::tree::{CountedTree, IndexedTree, Tree};
use crate::parameters::{
    FINALISATIONS_DEPTH, LEDGER_DEPTH, PENDING_DEPTH, RECEIVED_DEPTH, SIGIL_DEPTH, WINDOW_DEPTH,
};

/// Shared append-only machinery and the associated types common to every
/// accumulator. Items are addressed by a [`Self::Key`] (e.g. a hashed public
/// key) for (non-)inclusion lookups.
pub trait Accumulator {
    /// The items being accumulated (e.g. a sigil / account state
    /// commitment).
    type Item;

    /// The key by which an item is addressed.
    type Key;

    /// A succinct commitment to the entire accumulator state.
    type Root;

    /// Append a single item. Read the new commitment with
    /// [`Accumulator::get_root`].
    fn append(&mut self, item: Self::Item);

    /// Append a batch of items.
    ///
    /// Equivalent to calling [`Accumulator::append`] for each item. Named
    /// `batch_append` rather than `extend` to avoid clashing with the standard
    /// [`Extend`] trait.
    fn batch_append<I: IntoIterator<Item = Self::Item>>(&mut self, items: I);

    /// Retrieve the item stored under `key`, if one exists.
    fn retrieve(&self, key: &Self::Key) -> Option<Self::Item>;

    /// The current root commitment.
    fn get_root(&self) -> Self::Root;
}

/// An accumulator that can prove and verify inclusion of an item.
pub trait InclusionAccumulator: Accumulator {
    /// Proof that an item is included under a given [`Accumulator::Root`].
    type InclusionProof;

    /// Produce an inclusion proof for the item stored under `key`.
    ///
    /// Returns `None` if no item is stored under `key`.
    fn get_inclusion_proof(&self, key: &Self::Key) -> Option<Self::InclusionProof>;

    /// Verify an inclusion proof: that `item` is committed under `root`.
    fn verify_inclusion(root: &Self::Root, item: &Self::Item, proof: &Self::InclusionProof)
    -> bool;

    /// The insertion-order index of the leaf `proof` opens, as the proof
    /// states it. A proof that
    /// [`Self::verify_inclusion`] accepts under a root opens its item at
    /// this index of the tree that root commits to.
    fn proven_index(proof: &Self::InclusionProof) -> u64;

    /// Whether `proof` opens `item` under `root` at exactly `index`, not
    /// merely somewhere in the tree.
    fn verify_inclusion_at(
        root: &Self::Root,
        item: &Self::Item,
        index: u64,
        proof: &Self::InclusionProof,
    ) -> bool {
        Self::proven_index(proof) == index && Self::verify_inclusion(root, item, proof)
    }
}

/// An append-only inclusion accumulator whose root binds its leaf count,
/// verified from root to root: a later root extends an earlier one, an
/// opening is of the newest leaf, and a root advances by an append.
///
/// An append needs the tree's *frontier* (the path of its first free position)
/// beside the root, and determines the root. The prover keeps it; a party
/// whose state holds only the frontier appends through it.
pub trait AppendOnlyAccumulator: InclusionAccumulator {
    /// Proof that one root extends another by appended leaves, a root
    /// itself by none among them. A tree with a capacity may have none over
    /// itself once full, when the proof names the free position after the
    /// newest leaf ([`CountedTree`]): extensions that end at a full
    /// tree from a smaller one have one.
    type ExtensionProof;
    /// What an append needs beside the root; its default is the empty
    /// tree's.
    type Frontier: Default;

    /// The number of leaves in this tree.
    fn leaf_count(&self) -> u64;

    /// The root this tree had after its first `count` leaves; `None` if it
    /// holds fewer.
    fn get_root_as_of(&self, count: u64) -> Option<Self::Root>;

    /// Proof that the tree after its first `to` leaves extends the tree
    /// after its first `from`; `None` unless
    /// `from <= to <= ` [`Self::leaf_count`], and `None` for `from` a full
    /// tree's count where there is no proof over a full tree
    /// ([`Self::ExtensionProof`]).
    fn get_extension_proof(&self, from: u64, to: u64) -> Option<Self::ExtensionProof>;

    /// The number of leaves `new_root` extends `prev_root` by, if `proof`
    /// shows it an append-only extension of it; `Some(0)` for a root over
    /// itself.
    fn verified_extension(
        new_root: &Self::Root,
        prev_root: &Self::Root,
        proof: &Self::ExtensionProof,
    ) -> Option<u64>;

    /// Whether `proof` shows `new_root` an append-only extension of
    /// `prev_root`: [`Self::verified_extension`] without the count.
    fn verify_consistency(
        new_root: &Self::Root,
        prev_root: &Self::Root,
        proof: &Self::ExtensionProof,
    ) -> bool {
        Self::verified_extension(new_root, prev_root, proof).is_some()
    }

    /// Whether the leaf `proof` opens is the newest leaf of the tree it
    /// opens under, as the proof states the tree's size. The root binds the
    /// size, so this holds of the root once [`Self::verify_inclusion`] does.
    fn proves_newest(proof: &Self::InclusionProof) -> bool;

    /// The extension of a root over itself, from the opening of its newest
    /// leaf `leaf`; `None` unless [`Self::proves_newest`] holds of it, and
    /// `None` for a full tree's root where there is no proof over a full tree
    /// ([`Self::ExtensionProof`]), however valid the opening. It verifies
    /// under the root the opening does.
    fn reflexive_extension(
        newest: &Self::InclusionProof,
        leaf: &Self::Item,
    ) -> Option<Self::ExtensionProof>;

    /// Whether `proof` opens `item` under `root` at `index` as the newest
    /// leaf of the tree `root` commits to.
    fn verify_tip_inclusion(
        root: &Self::Root,
        item: &Self::Item,
        index: u64,
        proof: &Self::InclusionProof,
    ) -> bool {
        Self::proves_newest(proof) && Self::verify_inclusion_at(root, item, index, proof)
    }

    /// The frontier of this tree.
    fn frontier(&self) -> Self::Frontier;

    /// Inclusion of leaf `index` in this tree as it stood after its first
    /// `count` leaves, so that it verifies under the root of that time.
    /// `None` unless `index < count` and the tree holds `count` leaves.
    fn get_inclusion_proof_as_of(&self, index: u64, count: u64) -> Option<Self::InclusionProof>;

    /// Drop every leaf after the first `count`. An error if the tree holds
    /// fewer, or its storage cannot be cut back.
    fn truncate_to(&mut self, count: u64) -> Result<(), TruncateError>;
}

/// [`AppendOnlyAccumulator::truncate_to`] could not cut the tree back.
#[derive(Debug)]
pub struct TruncateError;

/// An accumulator whose newest insert can be undone: what an account takes
/// back a receive its proof refused with.
pub trait RemovableAccumulator: Accumulator {
    /// Remove the item stored under `key`, the newest inserted. Read the new
    /// commitment with [`Accumulator::get_root`].
    fn remove(&mut self, key: &Self::Key);
}

/// An accumulator that can prove and verify non-inclusion of a key.
pub trait NonInclusionAccumulator: Accumulator {
    /// Proof that no item exists for a given [`Accumulator::Key`] under a
    /// given [`Accumulator::Root`].
    type NonInclusionProof;

    /// Proof that a key is absent and of what storing an item under it
    /// writes, from which a root alone advances
    /// ([`Self::root_after_insert`]).
    type InsertProof;

    /// Produce a non-inclusion proof for `key`; one that does not verify if
    /// `key` holds an item.
    fn get_non_inclusion_proof(&self, key: &Self::Key) -> Self::NonInclusionProof;

    /// Verify a non-inclusion proof: that no item for `key` is committed under
    /// `root`.
    fn verify_non_inclusion(
        root: &Self::Root,
        key: &Self::Key,
        proof: &Self::NonInclusionProof,
    ) -> bool;

    /// Store `item` under `key`.
    fn insert(&mut self, key: &Self::Key, item: &Self::Item);

    /// Produce the proof of storing an item under `key`; one that does not
    /// verify if `key` holds an item. `None` if no item can be stored.
    fn get_insert_proof(&self, key: &Self::Key) -> Option<Self::InsertProof>;

    /// The root after storing an item under `key` in the tree `root` commits
    /// to, at `count`, the next free position, which the caller holds beside
    /// the root; `None` if `proof` does not show `key` absent under `root`,
    /// does not store at `count`, or no item can be stored. This is how a
    /// party holding only a root and its count inserts.
    fn root_after_insert(
        root: &Self::Root,
        count: u64,
        key: &Self::Key,
        proof: &Self::InsertProof,
    ) -> Option<Self::Root>;
}

/// The ledger's history: one leaf per nullifier-bearing block, whose root
/// the validator signs ([`super::StateRoot`]).
pub type History = CountedTree<LEDGER_DEPTH>;
/// An opening of a block's leaf in [`History`].
pub type HistoryOpening = <History as InclusionAccumulator>::InclusionProof;
/// Proof that one history root extends another: a prefix proof.
pub type HistoryExtension = <History as AppendOnlyAccumulator>::ExtensionProof;

/// An account's pending tree: the coins sent since its last finalisation,
/// in sending order, one leaf a coin
/// ([`crate::claim::coin::Coin::outgoing_leaf`]).
pub type PendingCoins = CountedTree<PENDING_DEPTH>;
/// An opening of a sent coin's leaf in [`PendingCoins`].
pub type PendingOpening = <PendingCoins as InclusionAccumulator>::InclusionProof;
/// What appending to [`PendingCoins`] needs beside its root.
pub type PendingFrontier = <PendingCoins as AppendOnlyAccumulator>::Frontier;

/// An account's finalisations, one leaf a ratchet
/// ([`crate::account::Finalisation::leaf`]).
pub type Finalisations = CountedTree<FINALISATIONS_DEPTH>;
/// An opening of a finalisation in [`Finalisations`].
pub type FinalisationOpening = <Finalisations as InclusionAccumulator>::InclusionProof;
/// What appending to [`Finalisations`] needs beside its root.
pub type FinalisationsFrontier = <Finalisations as AppendOnlyAccumulator>::Frontier;

/// An account's received coins, keyed by coin ID
/// ([`crate::claim::coin::Coin::id`]) itself, in arrival order.
pub type ReceivedCoins = IndexedTree<RECEIVED_DEPTH>;
/// Proof that a coin ID is absent from [`ReceivedCoins`], and of
/// the insert that receives it.
pub type ReceivedAbsence = <ReceivedCoins as NonInclusionAccumulator>::InsertProof;

/// The window as of one block: each nullifier with an entry in its last `B`
/// blocks, in the order they were accepted, with the head of its list
/// (`docs/shielded-csv-sigil-mac.md` §4).
pub type Window = IndexedTree<WINDOW_DEPTH>;
/// The window leaf that holds a nullifier: the gap it lies in when absent,
/// its own leaf when present. [`Window::sighting`] reads it under a root;
/// [`NonInclusionAccumulator::get_non_inclusion_proof`] makes it.
pub type WindowSighting = <Window as NonInclusionAccumulator>::NonInclusionProof;

/// What a [`WindowSighting`] shows of a nullifier under a window root
/// (`docs/shielded-csv-sigil-mac.md` §6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Sighting {
    /// No leaf has the nullifier as its key.
    Absent,
    /// The nullifier's leaf, with the head of its list.
    Present { head: crate::hash::Digest },
}

/// One block's sigil records, in accepted order.
pub type BlockSigils = Tree<SIGIL_DEPTH>;
/// An opening of a sigil record in [`BlockSigils`].
pub type SigilOpening = <BlockSigils as InclusionAccumulator>::InclusionProof;
