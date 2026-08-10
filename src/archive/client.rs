//! HTTP client for an archive's REST API (see [`crate::archive::server`]).
//!
//! A thin wrapper over the shared [`HttpClient`](crate::rpc::HttpClient): the
//! archive is untrusted, so responses are self-verifying — the inclusion proof
//! verifies against a validator-signed root, and the caller pins the
//! validator's public key — see [`ArchiveInclusionResponse::verify`].

use crate::archive::ArchiveInclusionResponse;
use crate::hash::Digest;
use crate::ledger::{HistoryPoint, SignedRoot};
use crate::rpc::{ClientError, HttpClient};
use crate::vrpc::{
    HistoricalNonInclusionResponse, RangeNonInclusionResponse, RootConsistencyResponse,
};

/// A thin HTTP client for an archive endpoint.
#[derive(Debug, Clone)]
pub struct ArchiveClient {
    http: HttpClient,
}

impl ArchiveClient {
    /// A client targeting `base_url`, e.g. `http://127.0.0.1:8100`.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            http: HttpClient::new(base_url),
        }
    }

    /// Fetch the current validator-signed state root (`GET /root`). The caller
    /// should check [`SignedRoot::verify`] and that the validator is expected.
    pub async fn root(&self) -> Result<SignedRoot, ClientError> {
        self.http.root().await
    }

    /// Fetch a full-history inclusion proof for `nullifier`
    /// (`GET /inclusion/{hex}`). `Ok(None)` if the nullifier was never
    /// accepted (HTTP 404). The response self-verifies via
    /// [`ArchiveInclusionResponse::verify`].
    pub async fn inclusion(
        &self,
        nullifier: &Digest,
    ) -> Result<Option<ArchiveInclusionResponse>, ClientError> {
        self.http
            .get_optional(&format!("inclusion/{}", hex::encode(nullifier)))
            .await
    }

    /// Fetch a historical non-inclusion proof over any past block
    /// (`GET /non-inclusion/{hex}/{height}`). `Ok(None)` if that height bears
    /// no nullifiers (HTTP 404).
    pub async fn historical_non_inclusion(
        &self,
        nullifier: &Digest,
        height: u32,
    ) -> Result<Option<HistoricalNonInclusionResponse>, ClientError> {
        self.http
            .get_optional(&format!(
                "non-inclusion/{}/{height}",
                hex::encode(nullifier)
            ))
            .await
    }

    /// Fetch a range non-inclusion proof over any gap
    /// (`GET /non-inclusion-range/{hex}/{from}/{to}`). Because the archive
    /// retains everything, this covers a client dormant longer than a vRPC's
    /// retention `B'`. `Ok(None)` if the range is empty/out of range (HTTP 404).
    pub async fn range_non_inclusion(
        &self,
        nullifier: &Digest,
        from: HistoryPoint,
        to: HistoryPoint,
    ) -> Result<Option<RangeNonInclusionResponse>, ClientError> {
        self.http
            .get_optional(&format!(
                "non-inclusion-range/{}/{from}/{to}",
                hex::encode(nullifier)
            ))
            .await
    }

    /// Fetch a root-consistency proof over any gap (`GET /consistency/{from}/{to}`).
    pub async fn root_consistency(
        &self,
        from_leaves: u64,
        to_leaves: u64,
    ) -> Result<Option<RootConsistencyResponse>, ClientError> {
        self.http
            .get_optional(&format!("consistency/{from_leaves}/{to_leaves}"))
            .await
    }
}

#[cfg(test)]
mod tests {
    /// Shorthand for [`HistoryPoint::at_leaf_count`].
    fn at(leaves: u64) -> HistoryPoint {
        HistoryPoint::at_leaf_count(leaves)
    }

    use std::sync::Arc;

    use tokio::sync::Mutex;

    use super::*;
    use crate::archive::{Archive, server};
    use crate::testing::{bundle, sigil, spawn_router, validator_key};

    /// Spin up a real archive server on an ephemeral port and return its base
    /// URL and validator key.
    async fn spawn_archive() -> (String, secp256k1::XOnlyPublicKey) {
        let validator = validator_key(3);
        let pubkey = validator.public();
        let mut archive = Archive::new(4, validator);
        archive.ingest_block(1, [bundle(&[sigil(1)])]);

        let base = spawn_router(server::router(Arc::new(Mutex::new(archive)))).await;
        (base, pubkey)
    }

    #[tokio::test]
    async fn round_trips_root_and_inclusion_over_http() {
        let (base, validator) = spawn_archive().await;
        let client = ArchiveClient::new(base);

        // The signed root round-trips and binds to the validator.
        let root = client.root().await.unwrap();
        assert!(root.verify());
        assert_eq!(root.validator, validator);

        // An archived nullifier proves inclusion; an unknown one 404s.
        let included = client.inclusion(&sigil(1).nullifier()).await.unwrap();
        assert!(included.unwrap().verify(&validator, &sigil(1).nullifier()));
        assert!(
            client
                .inclusion(&sigil(2).nullifier())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn range_non_inclusion_round_trips_over_http() {
        // An archive at ten nullifier-bearing blocks (B = 2, retains all).
        let validator = validator_key(3);
        let vpub = validator.public();
        let mut archive = Archive::new(2, validator);
        for i in 1..=10u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let fresh = sigil(99).nullifier();
        let leaves = archive
            .inclusion(sigil(1).nullifier())
            .unwrap()
            .history_leaves; // 10

        let base = spawn_router(server::router(Arc::new(Mutex::new(archive)))).await;
        let client = ArchiveClient::new(base);

        // The archive tiles the whole gap from the very first leaf to the tip
        // — the dormant-client (> B') path — and it self-verifies for B = 2.
        let response = client
            .range_non_inclusion(&fresh, at(1), at(leaves))
            .await
            .unwrap()
            .unwrap();
        assert!(response.verify(&vpub, &fresh, at(1), at(leaves), 2));
    }
}
