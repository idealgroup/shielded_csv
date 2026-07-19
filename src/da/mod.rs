//! Data-availability layer for published nullifiers.
//!
//! The [`NullifierDa`] trait abstracts over the underlying backend (Bitcoin
//! signet via Taproot annexes, etc.).

pub mod memory;
pub mod mutinynet;
pub mod network;

use std::fmt::Debug;
use std::future::Future;

/// A handle to a publication on the underlying backend, used to locate the
/// data again.
pub trait Handle: Clone + Debug {}

/// Publish nullifier data on a backend and read it back.
pub trait NullifierDa {
    type Handle: Handle;
    type Error: Debug;
    /// Pull-based block scanner this backend produces; see [`scanner`].
    ///
    /// [`scanner`]: NullifierDa::scanner
    type Scanner: NullifierScanner<Error = Self::Error>;

    /// Publish `data` and return a handle locating it.
    fn publish(
        &self,
        data: &[u8],
    ) -> impl Future<Output = Result<Self::Handle, Self::Error>> + Send;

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

    fn publish(
        &self,
        data: &[u8],
    ) -> impl Future<Output = Result<Self::Handle, Self::Error>> + Send {
        (**self).publish(data)
    }

    fn scanner(&self, from_height: u32) -> Self::Scanner {
        (**self).scanner(from_height)
    }
}

/// A stateful, pull-based scanner over a backend's published blocks, produced by
/// [`NullifierDa::scanner`]. Each [`next_block`](NullifierScanner::next_block)
/// call yields the next block carrying publications, awaiting it if it has not
/// been produced yet, so a consumer can simply loop.
pub trait NullifierScanner {
    type Error: Debug;
    /// Per-block result yielded by [`next_block`](NullifierScanner::next_block):
    /// a block's publications plus whatever block metadata the backend exposes.
    type Block;

    /// Return the next block carrying at least one publication, waiting until it
    /// is available. The cursor advances only past successfully scanned blocks.
    fn next_block(&mut self) -> impl Future<Output = Result<Self::Block, Self::Error>> + Send;
}
