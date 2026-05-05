//! Publish data on-chain so it becomes part of the public record.
//!
//! The [`Publisher`] trait abstracts over the underlying protocol (Bitcoin,
//! etc.) so the rest of the system only depends on the ability to publish
//! and later retrieve arbitrary byte payloads.

#[cfg(feature = "bitcoin")]
pub mod bitcoin;

use std::future::Future;

/// A unique identifier for a publication on the underlying protocol.
pub trait PublicationId: Clone + core::fmt::Debug {}

/// Publish arbitrary data on-chain.
pub trait Publisher {
    type Id: PublicationId;
    type Error: core::fmt::Debug;

    /// Publish `data` and return an identifier that can be used to look it up.
    fn publish(&self, data: &[u8]) -> impl Future<Output = Result<Self::Id, Self::Error>> + Send;
}
