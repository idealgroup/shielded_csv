//! HTTP client for an archive's REST API (served by `glass_node::archive`).
//!
//! A thin wrapper over the shared [`HttpClient`]: the
//! archive is untrusted, so responses are self-verifying — the inclusion proof
//! verifies against a validator-signed root, and the caller pins the
//! validator's public key — see [`InclusionResponse::verify`].

use crate::rpc::{BlockPublications, ClientError, HttpClient, PublicationLocation};
use crate::transport::SharedTransport;
use glass_core::claim::sigil::Nullifier;
use glass_core::ledger::{SignedRoot, StateRoot};
use glass_core::vrpc::InclusionResponse;
use glass_core::vrpc::{RangeNonInclusionResponse, RootConsistencyResponse};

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

    /// A client targeting `base_url` over `transport`.
    pub fn with_transport(base_url: impl Into<String>, transport: SharedTransport) -> Self {
        Self {
            http: HttpClient::with_transport(base_url, transport),
        }
    }

    /// Fetch the current validator-signed state root (`GET /root`). The caller
    /// should check [`SignedRoot::verify`] and that the validator is expected.
    pub async fn root(&self) -> Result<SignedRoot, ClientError> {
        self.http.root().await
    }

    /// Where the sigil with `nullifier` sits on the DA layer
    /// (`GET /publication/{hex}`); `Ok(None)` if the archive has not indexed
    /// it (HTTP 404).
    pub async fn publication(
        &self,
        nullifier: &Nullifier,
    ) -> Result<Option<PublicationLocation>, ClientError> {
        self.http.publication(nullifier).await
    }

    /// The publications of the block whose commit produced `root`
    /// (`GET /publications/{root}`); `Ok(None)` if the archive has not indexed
    /// it (HTTP 404).
    pub async fn publications_at(
        &self,
        root: &StateRoot,
    ) -> Result<Option<BlockPublications>, ClientError> {
        self.http.publications_at(root).await
    }

    /// Fetch a full-history inclusion proof for `nullifier`
    /// (`GET /inclusion/{hex}`). `Ok(None)` if the nullifier was never
    /// accepted (HTTP 404). The response self-verifies via
    /// [`InclusionResponse::verify`].
    pub async fn inclusion(
        &self,
        nullifier: &Nullifier,
    ) -> Result<Option<InclusionResponse>, ClientError> {
        self.http
            .get_optional(&format!("inclusion/{}", hex::encode(nullifier.0)))
            .await
    }

    /// retention `B'`. `Ok(None)` if the range is empty/out of range (HTTP 404).
    pub async fn range_non_inclusion(
        &self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
    ) -> Result<Option<RangeNonInclusionResponse>, ClientError> {
        self.http
            .get_optional(&format!(
                "non-inclusion-range/{}/{}",
                hex::encode(nullifier.0),
                hex::encode(anchor.digest())
            ))
            .await
    }

    /// Fetch a range non-inclusion proof from `anchor` ending at, and
    /// verifying under, the root `end`
    /// (`GET /non-inclusion-range/{hex}/{anchor}/{end}`).
    pub async fn range_non_inclusion_as_of(
        &self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> Result<Option<RangeNonInclusionResponse>, ClientError> {
        self.http
            .get_optional(&format!(
                "non-inclusion-range/{}/{}/{}",
                hex::encode(nullifier.0),
                hex::encode(anchor.digest()),
                hex::encode(end.digest())
            ))
            .await
    }

    /// Fetch a root-consistency proof between two roots
    /// (`GET /consistency-roots/{from}/{to}`); `Ok(None)` if either root is
    /// unknown to the archive (HTTP 404).
    pub async fn root_consistency_between(
        &self,
        from: &StateRoot,
        to: &StateRoot,
    ) -> Result<Option<RootConsistencyResponse>, ClientError> {
        self.http
            .get_optional(&format!(
                "consistency-roots/{}/{}",
                hex::encode(from.digest()),
                hex::encode(to.digest())
            ))
            .await
    }
}

#[cfg(test)]
mod tests {

    use std::sync::Arc;

    use tokio::sync::Mutex;

    use super::*;
    use glass_core::archive::Archive;
    use glass_core::testing::{bundle, sigil, validator_key};
    use glass_node::archive as server;
    use glass_node::testing::spawn_router;

    /// Spin up a real archive server on an ephemeral port and return its base
    /// URL and validator key.
    async fn spawn_archive() -> (String, secp256k1::XOnlyPublicKey) {
        let validator = validator_key(3);
        let pubkey = validator.public();
        let mut archive = Archive::new(4, validator);
        archive.ingest_block(1, [bundle(&[sigil(1)])]);

        let base = spawn_router(server::router(
            Arc::new(Mutex::new(archive)),
            Default::default(),
        ))
        .await;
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

        let base = spawn_router(server::router(
            Arc::new(Mutex::new(archive)),
            Default::default(),
        ))
        .await;
        let client = ArchiveClient::new(base);

        // The archive tiles the whole gap from the very first leaf to the tip
        // — the dormant-client (> B') path — and it self-verifies for B = 2.
        let response = client
            .range_non_inclusion(&fresh, &StateRoot::genesis())
            .await
            .unwrap()
            .unwrap();
        assert!(response.verify(&vpub, &fresh, &StateRoot::genesis(), 2));
    }
}
