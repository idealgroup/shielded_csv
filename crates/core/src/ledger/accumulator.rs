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
//!
//! A node that can only serve inclusion proofs implements `Accumulator +
//! InclusionAccumulator` and simply omits `NonInclusionAccumulator`; the type
//! system then prevents callers from asking it for a non-inclusion proof.
//!
//! The verifier-side methods take roots and proofs, never a tree, so a party
//! holding only a root checks and advances it. The proof system and the
//! wallet name the trees they use by role ([`History`], [`SentCoins`],
//! [`ReceivedCoins`], [`Window`], [`BlockSigils`]) and call these traits on
//! the role; each role is an alias, so a tree is swapped by implementing the
//! traits for another type and changing its alias.

use super::block_tree::BlockTree;
use super::mmr::MmrAccumulator;
use super::smt::SmtAccumulator;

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
    /// states it, or `None` if it states none. A proof that
    /// [`Self::verify_inclusion`] accepts under a root opens its item at
    /// this index of the tree that root commits to.
    fn proven_index(proof: &Self::InclusionProof) -> Option<u64>;

    /// Whether `proof` opens `item` under `root` at exactly `index`, not
    /// merely somewhere in the tree.
    fn verify_inclusion_at(
        root: &Self::Root,
        item: &Self::Item,
        index: u64,
        proof: &Self::InclusionProof,
    ) -> bool {
        Self::proven_index(proof) == Some(index) && Self::verify_inclusion(root, item, proof)
    }
}

/// An append-only inclusion accumulator whose root binds its leaf count,
/// verified from root to root: a later root extends an earlier one, an
/// opening is of the newest leaf, and a root advances by an append.
///
/// An append needs the tree's *frontier* (its newest path, or its peaks)
/// beside the root. The prover keeps it; a party whose state holds only the
/// root takes it as a witness, which [`Self::root_after_append`] checks
/// against the root.
pub trait AppendOnlyAccumulator: InclusionAccumulator {
    /// Proof that one root extends another by appended leaves; its default
    /// is the proof that a root extends itself by none.
    type ExtensionProof: Default;
    /// What an append needs beside the root; its default is the empty
    /// tree's.
    type Frontier: Default;
    /// What an extension proof takes from the tree, with the work that
    /// needs no tree still to do ([`Self::finish_extension`]); its default
    /// is the parts of the proof of no leaves.
    type ExtensionParts: Default;

    /// The number of leaves in this tree.
    fn leaf_count(&self) -> u64;

    /// The root this tree had after its first `count` leaves; `None` if it
    /// holds fewer.
    fn get_root_as_of(&self, count: u64) -> Option<Self::Root>;

    /// The parts of the proof that the tree after its first `to` leaves
    /// extends the tree after its first `from`; `None` unless
    /// `from < to <= ` [`Self::leaf_count`].
    fn get_extension_parts(&self, from: u64, to: u64) -> Option<Self::ExtensionParts>;

    /// The extension proof `parts` are of.
    fn finish_extension(parts: Self::ExtensionParts) -> Self::ExtensionProof;

    /// Proof that the tree after its first `to` leaves extends the tree
    /// after its first `from`; `None` as [`Self::get_extension_parts`].
    fn get_extension_proof(&self, from: u64, to: u64) -> Option<Self::ExtensionProof> {
        self.get_extension_parts(from, to)
            .map(Self::finish_extension)
    }

    /// The number of leaves `new_root` extends `prev_root` by, if `proof`
    /// shows it an append-only extension of it; `Some(0)` for equal roots
    /// and the proof of no leaves.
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

    /// The root of the tree `frontier` is the frontier of.
    fn frontier_root(frontier: &Self::Frontier) -> Self::Root;

    /// The number of leaves in the tree `frontier` is the frontier of.
    fn frontier_len(frontier: &Self::Frontier) -> u64;

    /// Inclusion of leaf `index` in this tree as it stood after its first
    /// `count` leaves, so that it verifies under the root of that time.
    /// `None` unless `index < count` and the tree holds `count` leaves.
    fn get_inclusion_proof_as_of(&self, index: u64, count: u64) -> Option<Self::InclusionProof>;

    /// Drop every leaf after the first `count`. An error if the tree holds
    /// fewer, or its storage cannot be cut back.
    fn truncate_to(&mut self, count: u64) -> Result<(), TruncateError>;

    /// The root after appending `item` to the tree `root` commits to, and
    /// the frontier after it, given `frontier`, that tree's frontier; `None`
    /// if `frontier` is not the frontier of the tree `root` commits to.
    fn root_after_append(
        root: &Self::Root,
        item: &Self::Item,
        frontier: &Self::Frontier,
    ) -> Option<(Self::Root, Self::Frontier)>;
}

/// [`AppendOnlyAccumulator::truncate_to`] could not cut the tree back.
#[derive(Debug)]
pub struct TruncateError;

/// An accumulator that supports removing previously appended items.
///
/// Needed by nodes that maintain a sliding window of recent items (e.g. the
/// non-inclusion set over the last `B` DA blocks): when a block ages out of
/// the window, its items are removed. Append-only structures (e.g. an MMR)
/// simply do not implement this.
pub trait RemovableAccumulator: Accumulator {
    /// Remove the item stored under `key`. Removing a key that holds no item is
    /// a no-op. Read the new commitment with [`Accumulator::get_root`].
    fn remove(&mut self, key: &Self::Key);

    /// The root after removing the item under each key of `removed`, then
    /// appending each item of `added`, without changing this tree.
    fn get_root_after<R, A>(&self, removed: R, added: A) -> Self::Root
    where
        R: IntoIterator<Item = Self::Key>,
        A: IntoIterator<Item = Self::Item>;
}

/// An accumulator that can prove and verify non-inclusion of a key.
pub trait NonInclusionAccumulator: Accumulator {
    /// Proof that no item exists for a given [`Accumulator::Key`] under a
    /// given [`Accumulator::Root`].
    type NonInclusionProof;

    /// Produce a non-inclusion proof for `key`.
    fn get_non_inclusion_proof(&self, key: &Self::Key) -> Self::NonInclusionProof;

    /// Verify a non-inclusion proof: that no item for `key` is committed under
    /// `root`.
    fn verify_non_inclusion(
        root: &Self::Root,
        key: &Self::Key,
        proof: &Self::NonInclusionProof,
    ) -> bool;

    /// The key [`Accumulator::append`] stores `item` under, and the key a
    /// caller proves the absence of an item by.
    fn key_of(item: &Self::Item) -> Self::Key;

    /// Store `item` under `key`, where [`Accumulator::append`] stores an item
    /// under [`Self::key_of`] of itself.
    fn insert(&mut self, key: &Self::Key, item: &Self::Item);

    /// The root after storing `item` under `key` in the tree `root` commits
    /// to, given `proof` that `key` is absent from it; `None` if `proof` does
    /// not show `key` absent under `root`, or `item` cannot be stored. This
    /// is how a party holding only a root inserts.
    fn root_after_insert(
        root: &Self::Root,
        key: &Self::Key,
        item: &Self::Item,
        proof: &Self::NonInclusionProof,
    ) -> Option<Self::Root>;
}

/// The ledger's history: one leaf per nullifier-bearing block, whose root
/// the validator signs ([`super::StateRoot`]).
pub type History = MmrAccumulator;
/// An opening of a block's leaf in [`History`].
pub type HistoryOpening = <History as InclusionAccumulator>::InclusionProof;
/// Proof that one history root extends another.
pub type HistoryExtension = <History as AppendOnlyAccumulator>::ExtensionProof;
/// What a [`HistoryExtension`] takes from the history.
pub type HistoryExtensionParts = <History as AppendOnlyAccumulator>::ExtensionParts;

/// An account's sent coins, in sending order: one leaf a coin
/// ([`crate::claim::coin::Coin::outgoing_leaf`]).
pub type SentCoins = MmrAccumulator;
/// An opening of a sent coin's leaf in [`SentCoins`].
pub type SentOpening = <SentCoins as InclusionAccumulator>::InclusionProof;
/// What appending to [`SentCoins`] needs beside its root.
pub type SentFrontier = <SentCoins as AppendOnlyAccumulator>::Frontier;

/// An account's received coins, keyed by identifier: each coin's leaf
/// ([`crate::claim::coin::Coin::received_leaf`]) under the key of its
/// identifier.
pub type ReceivedCoins = SmtAccumulator;
/// Proof that a coin identifier is absent from [`ReceivedCoins`].
pub type ReceivedAbsence = <ReceivedCoins as NonInclusionAccumulator>::NonInclusionProof;

/// The window of the last `B` blocks' nullifiers, as of one block.
pub type Window = SmtAccumulator;
/// Proof that a nullifier is absent from a [`Window`].
pub type WindowAbsence = <Window as NonInclusionAccumulator>::NonInclusionProof;

/// One block's sigil records.
pub type BlockSigils = BlockTree;
/// An opening of a sigil record in [`BlockSigils`].
pub type SigilOpening = <BlockSigils as InclusionAccumulator>::InclusionProof;
