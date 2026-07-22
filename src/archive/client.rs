//! HTTP client for an archive's REST API (see [`crate::archive::server`]).
//!
//! A thin wrapper over the shared [`HttpClient`](crate::rpc::HttpClient): the
//! archive is untrusted, so responses are self-verifying — the inclusion proof
//! verifies against a validator-signed root, and the caller pins the
//! validator's public key — see [`ArchiveInclusionResponse::verify`].

use crate::archive::ArchiveInclusionResponse;
use crate::ledger::SignedRoot;
use crate::poseidon::Digest;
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
        from_leaves: u64,
        to_leaves: u64,
    ) -> Result<Option<RangeNonInclusionResponse>, ClientError> {
        self.http
            .get_optional(&format!(
                "non-inclusion-range/{}/{from_leaves}/{to_leaves}",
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
    use std::sync::Arc;

    use secp256k1::SecretKey;
    use tokio::sync::Mutex;

    use super::*;
    use crate::archive::{Archive, server};
    use crate::claim::sigil::{AccountStateCommitment, Sigil, encode_bundle};
    use crate::ledger::ValidatorKey;
    use crate::resource::id::IDSeed;

    fn sigil(i: u128) -> Sigil {
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&i.to_le_bytes());
        let seed = IDSeed(bytes);
        seed.derive_privkey()
            .sign_account_state(&AccountStateCommitment::dummy(i))
    }

    /// Spin up a real archive server on an ephemeral port and return its base
    /// URL and validator key.
    async fn spawn_archive() -> (String, secp256k1::XOnlyPublicKey) {
        let validator = ValidatorKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap());
        let pubkey = validator.public();
        let mut archive = Archive::new(4, validator);
        archive.ingest_block(1, [encode_bundle(&[sigil(1)])]);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(archive));
        tokio::spawn(async move {
            axum::serve(listener, server::router(shared)).await.unwrap();
        });
        (format!("http://{addr}"), pubkey)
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
        let validator = ValidatorKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap());
        let vpub = validator.public();
        let mut archive = Archive::new(2, validator);
        for i in 1..=10u128 {
            archive.ingest_block(i as u32, [encode_bundle(&[sigil(i)])]);
        }
        let fresh = sigil(99).nullifier();
        let leaves = archive
            .inclusion(sigil(1).nullifier())
            .unwrap()
            .history_leaves; // 10

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shared = Arc::new(Mutex::new(archive));
        tokio::spawn(async move {
            axum::serve(listener, server::router(shared)).await.unwrap();
        });
        let client = ArchiveClient::new(format!("http://{addr}"));

        // The archive tiles the whole gap from the very first leaf to the tip
        // — the dormant-client (> B') path — and it self-verifies for B = 2.
        let response = client
            .range_non_inclusion(&fresh, 1, leaves)
            .await
            .unwrap()
            .unwrap();
        assert!(response.verify(&vpub, &fresh, 1, 2));
    }
}
