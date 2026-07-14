//! An append-only authenticated accumulator.
//!
//! The accumulator is split across three traits so that nodes can implement
//! only the capabilities they support:
//!
//! - [`Accumulator`]: the shared append-only machinery (append, retrieve,
//!   root). Every accumulator implements this.
//! - [`InclusionAccumulator`]: proves and verifies that an item is included.
//! - [`NonInclusionAccumulator`]: proves and verifies that no item exists for
//!   a key.
//!
//! A node that can only serve inclusion proofs implements `Accumulator +
//! InclusionAccumulator` and simply omits `NonInclusionAccumulator`; the type
//! system then prevents callers from asking it for a non-inclusion proof.

/// Shared append-only machinery and the associated types common to every
/// accumulator. Items are addressed by a [`Self::Key`] (e.g. a hashed public
/// key) for (non-)inclusion lookups.
pub trait Accumulator {
    /// The items being accumulated (e.g. a tachygram / account state
    /// commitment).
    type Item;

    /// The key by which an item is addressed.
    type Key;

    /// A succinct commitment to the entire accumulator state.
    type Root;

    /// Append a single item, returning the resulting root.
    fn append(&mut self, item: Self::Item) -> Self::Root;

    /// Append a batch of items, returning the resulting root.
    ///
    /// Equivalent to calling [`Accumulator::append`] for each item, but
    /// implementations may commit a single new root for the whole batch.
    fn extend<I: IntoIterator<Item = Self::Item>>(&mut self, items: I) -> Self::Root;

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
}

/// An accumulator that supports removing previously appended items.
///
/// Needed by nodes that maintain a sliding window of recent items (e.g. the
/// non-inclusion set over the last `B` DA blocks): when a block ages out of
/// the window, its items are removed. Append-only structures (e.g. an MMR)
/// simply do not implement this.
pub trait RemovableAccumulator: Accumulator {
    /// Remove the item stored under `key`, returning the resulting root.
    ///
    /// Removing a key that holds no item is a no-op and returns the current
    /// root.
    fn remove(&mut self, key: &Self::Key) -> Self::Root;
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
}
