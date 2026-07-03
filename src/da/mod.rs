//! Data-availability layer for published nullifiers.
//!
//! The [`NullifierDa`] trait abstracts over the underlying backend (Bitcoin
//! signet via Taproot annexes, etc.).

pub mod mutinynet;

use std::fmt::Debug;
use std::future::Future;

/// A handle to a publication on the underlying backend, used to locate the
/// data again.
pub trait Handle: Clone + Debug {}

/// Publish nullifier data on a backend and read it back.
pub trait NullifierDa {
    type Handle: Handle;
    type Error: Debug;

    /// Publish `data` and return a handle locating it.
    fn publish(&self, data: &[u8]) -> impl Future<Output = Result<Self::Handle, Self::Error>> + Send;

    /// Scan the backend for all published payloads, in publication order.
    fn scan(&self) -> impl Future<Output = Result<Vec<Vec<u8>>, Self::Error>> + Send;

    /// Retrieve the payload for a specific [`Handle`].
    fn retrieve(
        &self,
        handle: &Self::Handle,
    ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send;
}
