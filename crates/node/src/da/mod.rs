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
    fn publish(
        &self,
        data: &[u8],
    ) -> impl Future<Output = Result<Self::Handle, Self::Error>> + Send;

    /// Whether the backend still has the publication behind `handle`:
    /// confirmed on the best chain or pending. `false` once a reorganisation
    /// disconnected it and it did not return, or if it was never relayed.
    fn known(
        &self,
        handle: &Self::Handle,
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
    ) -> impl Future<Output = Result<Self::Handle, Self::Error>> + Send {
        (**self).publish(data)
    }

    fn known(
        &self,
        handle: &Self::Handle,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        (**self).known(handle)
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
