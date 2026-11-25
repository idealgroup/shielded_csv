//! Data-availability layer for published nullifiers.
//!
//! The [`NullifierDa`] trait abstracts over the underlying backend (Bitcoin
//! signet via Taproot annexes or commit-reveal witnesses, etc.).

pub mod annex;
pub mod envelope;
pub mod memory;
pub mod network;

use std::fmt::Debug;
use std::future::Future;

use serde::{Serialize, de::DeserializeOwned};

/// Publish nullifier data on a backend and read it back.
pub trait NullifierDa {
    /// A handle to a publication on the underlying backend, used to locate the
    /// data again.
    /// Serialisable, so a publisher can keep it across restarts.
    type Handle: Clone + Debug + PartialEq + Serialize + DeserializeOwned;
    type Error: Debug;
    /// Pull-based block scanner this backend produces; see [`scanner`].
    ///
    /// [`scanner`]: NullifierDa::scanner
    type Scanner: NullifierScanner<Error = Self::Error>;

    /// Whether the best chain this backend reports can fall behind blocks it
    /// reported before and catch up again: a networked backend failing over to
    /// a lagging replica, or reindexing. On a backend that cannot, a chain
    /// ending below the blocks a node scanned is a different chain.
    const MAY_LAG: bool;

    /// Publish `data` and return a handle locating it.
    ///
    /// `generation` names the requested landing: the caller keeps it
    /// durably, gives it again for every retry of that landing, and gives a
    /// new one when the same bytes must land again. A backend that keeps
    /// what it published carries a retry on through what it sent for that
    /// generation, never through what it sent for an earlier one, and
    /// answers with the handle of a transaction still on its way rather
    /// than publishing the bytes again; see [`generation`](Self::generation).
    fn publish(
        &self,
        data: &[u8],
        generation: u64,
    ) -> impl Future<Output = Result<Self::Handle, Self::Error>> + Send;

    /// The generation `handle`, as a scanned block names it (see
    /// [`ScannedBlock::publications`]), carrying `data`, was published for,
    /// if this backend still knows: a caller attributes a landing of an
    /// earlier generation to that one, not to a newer generation of the same
    /// bytes. A handle can name carriers of other bytes too, as a txid does
    /// across witnesses, so the answer is for `data`. `None` by default.
    fn generation(&self, handle: &str, data: &[u8]) -> Option<u64> {
        let _ = (handle, data);
        None
    }

    /// The caller has durably recorded which generation the carrier
    /// `handle` of `data` (as [`generation`](Self::generation) takes them)
    /// belongs to, as scanned at DA height `height`, and so no longer needs
    /// this backend to say.
    /// The word is for `data` alone: a handle can name carriers of other
    /// bytes, whose landing it says nothing of. A backend
    /// that keeps what it published may forget that publication from now
    /// on, once this carrier's landing is deep enough; until then a retry
    /// still finds it. Nothing by default.
    fn recorded(&self, handle: &str, data: &[u8], height: u32) {
        let _ = (handle, data, height);
    }

    /// The handle a scanned block's name for a carrier (see
    /// [`ScannedBlock::publications`]) stands for, where the two are the
    /// same thing: a caller can then ask about a carrier it learned of only
    /// by scanning it. `None` by default.
    fn handle_of(&self, scanned: &str) -> Option<Self::Handle> {
        let _ = scanned;
        None
    }

    /// The carriers, as `(handle, data)`, [`recorded`](Self::recorded) holds
    /// the word of, so a caller can withdraw any whose scan no longer stands
    /// (see [`revoked`](Self::revoked)). None by default.
    fn recorded_handles(&self) -> Vec<(String, Vec<u8>)> {
        Vec::new()
    }

    /// A reorganisation dropped the caller's scan of `handle` carrying
    /// `data`, which it had [`recorded`](Self::recorded): the word no longer
    /// stands. Nothing by default.
    fn revoked(&self, handle: &str, data: &[u8]) {
        let _ = (handle, data);
    }

    /// The carriers, as `(handle, data)`, this backend holds that
    /// [`recorded`](Self::recorded) has not been told of, so a caller that
    /// has recorded one of their landings can say so again: as when the
    /// backend could not keep the last word, or the caller stopped before
    /// giving it. None by default.
    fn unrecorded(&self) -> Vec<(String, Vec<u8>)> {
        Vec::new()
    }

    /// Whether the caller is to write nothing an older build could not read
    /// beside this backend's state yet: its directory is one such a build
    /// used, still to be accepted for this one (see
    /// [`AnnexDa::keep_records`](crate::da::annex::AnnexDa::keep_records)),
    /// so that build can still run on it. `false` by default.
    fn migrating(&self) -> bool {
        false
    }

    /// Whether the backend still has the publication of `data` behind
    /// `handle`: confirmed on the best chain or pending. `false` once a
    /// reorganisation disconnected it and it did not return, if it was never
    /// relayed, or if what the handle names carries other bytes.
    fn known(
        &self,
        handle: &Self::Handle,
        data: &[u8],
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Height of the best chain's tip; `None` while the chain has no block.
    fn tip_height(&self) -> impl Future<Output = Result<Option<u32>, Self::Error>> + Send;

    /// Hash of the block at `height` on the best chain; `None` above its tip.
    /// What a scanner compares its trail against to find a reorganisation's
    /// fork point.
    fn block_hash(
        &self,
        height: u32,
    ) -> impl Future<Output = Result<Option<[u8; 32]>, Self::Error>> + Send;

    /// Build a stateful, pull-based scanner that yields published blocks one at
    /// a time, starting from `from_height`. The caller owns the cursor and
    /// drives it by repeatedly calling [`NullifierScanner::next_block`].
    fn scanner(&self, from_height: u32) -> Self::Scanner;
}

/// A shared reference to a backend is itself a backend (all methods take
/// `&self`), so a component that owns a `NullifierDa` (e.g. a publisher) can
/// share one instance with other users of the backend.
impl<D: NullifierDa + Sync> NullifierDa for &D {
    type Handle = D::Handle;
    type Error = D::Error;
    type Scanner = D::Scanner;

    const MAY_LAG: bool = D::MAY_LAG;

    fn publish(
        &self,
        data: &[u8],
        generation: u64,
    ) -> impl Future<Output = Result<Self::Handle, Self::Error>> + Send {
        (**self).publish(data, generation)
    }

    fn generation(&self, handle: &str, data: &[u8]) -> Option<u64> {
        (**self).generation(handle, data)
    }

    fn revoked(&self, handle: &str, data: &[u8]) {
        (**self).revoked(handle, data)
    }

    fn handle_of(&self, scanned: &str) -> Option<Self::Handle> {
        (**self).handle_of(scanned)
    }

    fn recorded_handles(&self) -> Vec<(String, Vec<u8>)> {
        (**self).recorded_handles()
    }

    fn recorded(&self, handle: &str, data: &[u8], height: u32) {
        (**self).recorded(handle, data, height)
    }

    fn unrecorded(&self) -> Vec<(String, Vec<u8>)> {
        (**self).unrecorded()
    }

    fn migrating(&self) -> bool {
        (**self).migrating()
    }

    fn known(
        &self,
        handle: &Self::Handle,
        data: &[u8],
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        (**self).known(handle, data)
    }

    fn tip_height(&self) -> impl Future<Output = Result<Option<u32>, Self::Error>> + Send {
        (**self).tip_height()
    }

    fn block_hash(
        &self,
        height: u32,
    ) -> impl Future<Output = Result<Option<[u8; 32]>, Self::Error>> + Send {
        (**self).block_hash(height)
    }

    fn scanner(&self, from_height: u32) -> Self::Scanner {
        (**self).scanner(from_height)
    }
}

/// A stateful, pull-based scanner over a backend's blocks, produced by
/// [`NullifierDa::scanner`]. Each [`next_block`](NullifierScanner::next_block)
/// call yields the next block, with or without publications, awaiting it if
/// it has not been produced yet, so a consumer can simply loop.
pub trait NullifierScanner {
    type Error: Debug;
    /// Per-block result yielded by [`next_block`](NullifierScanner::next_block).
    type Block: ScannedBlock;

    /// Return the block at the next height, waiting until it is available.
    /// The cursor advances only past successfully scanned blocks.
    fn next_block(&mut self) -> impl Future<Output = Result<Self::Block, Self::Error>> + Send;

    /// Return the block at the next height if it has been mined, `None`
    /// otherwise — without waiting, so a caller can check the chain between
    /// attempts without ever abandoning a block half-scanned.
    fn try_next_block(
        &mut self,
    ) -> impl Future<Output = Result<Option<Self::Block>, Self::Error>> + Send;
}

/// What a scan loop needs from a scanned block: where it sits, what it
/// extends, and the publications it carries.
pub trait ScannedBlock {
    fn height(&self) -> u32;
    fn hash(&self) -> [u8; 32];
    /// The parent's hash: a mismatch with the previously scanned block is a
    /// reorganisation.
    fn prev_hash(&self) -> [u8; 32];
    /// The publications, in block order, as (handle, payload).
    fn publications(&self) -> Vec<(String, Vec<u8>)>;
}
