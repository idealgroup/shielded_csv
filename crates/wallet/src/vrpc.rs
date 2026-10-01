//! HTTP client for a vRPC's REST API (served by `glass_node::vrpc`).
//!
//! A thin wrapper over the shared [`HttpClient`]: the
//! vRPC is untrusted, so responses are self-verifying — [`VrpcClient::root`]
//! returns a validator-signed root and [`VrpcClient::non_inclusion`] a proof
//! that verifies against it. A caller pins the validator's public key and
//! checks it — see [`NonInclusionResponse::verify`].

use crate::rpc::{BlockPublications, HttpClient, PublicationLocation};
use crate::transport::SharedTransport;
use glass_core::claim::sigil::Nullifier;
use glass_core::ledger::{SignedRoot, StateRoot};
use glass_core::vrpc::{
    InclusionResponse, NonInclusionResponse, RangeNonInclusionResponse, RootConsistencyResponse,
};

pub use crate::rpc::ClientError;

/// A thin HTTP client for a vRPC endpoint.
#[derive(Debug, Clone)]
pub struct VrpcClient {
    http: HttpClient,
}

impl VrpcClient {
    /// A client targeting `base_url`, e.g. `http://127.0.0.1:8090`.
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
    /// (`GET /publication/{hex}`); `Ok(None)` if the vRPC has not indexed
    /// it (HTTP 404).
    pub async fn publication(
        &self,
        nullifier: &Nullifier,
    ) -> Result<Option<PublicationLocation>, ClientError> {
        self.http.publication(nullifier).await
    }

    /// The publications of the block whose commit produced `root`
    /// (`GET /publications/{root}`); `Ok(None)` if the vRPC has not indexed
    /// it (HTTP 404).
    pub async fn publications_at(
        &self,
        root: &StateRoot,
    ) -> Result<Option<BlockPublications>, ClientError> {
        self.http.publications_at(root).await
    }

    /// Fetch a non-inclusion proof for `nullifier`
    /// (`GET /non-inclusion/{hex}`). The response self-verifies against its
    /// signed root via [`NonInclusionResponse::verify`].
    pub async fn non_inclusion(
        &self,
        nullifier: &Nullifier,
    ) -> Result<NonInclusionResponse, ClientError> {
        self.http
            .get_one(&format!("non-inclusion/{}", hex::encode(nullifier.0)))
            .await
    }

    /// Fetch a range non-inclusion proof: `nullifier` was absent across every
    /// nullifier-bearing block from the account anchor root `anchor` to the
    /// tip (`GET /non-inclusion-range/{hex}/{anchor}`). `Ok(None)` if the
    /// anchor is not in the vRPC's history or an older hop is pruned beyond
    /// its retention (HTTP 404) — the caller falls back to an archive. The
    /// response self-verifies via [`RangeNonInclusionResponse::verify`].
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

    /// Fetch a range non-inclusion proof from `anchor` ending at the root
    /// `end`, under which it verifies
    /// (`GET /non-inclusion-range/{hex}/{anchor}/{end}`); `Ok(None)` as for
    /// [`Self::range_non_inclusion`], or if `end` precedes `anchor`.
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

    /// Fetch an inclusion proof that `nullifier`'s sigil was accepted
    /// (`GET /inclusion/{hex}`). `Ok(None)` if the vRPC does not hold the
    /// nullifier (HTTP 404) — never spent, or beyond the retained blocks
    /// (fall back to an archive). The response self-verifies via
    /// [`InclusionResponse::verify`].
    pub async fn inclusion(
        &self,
        nullifier: &Nullifier,
    ) -> Result<Option<InclusionResponse>, ClientError> {
        self.http
            .get_optional(&format!("inclusion/{}", hex::encode(nullifier.0)))
            .await
    }

    /// Fetch a root-consistency proof between two roots
    /// (`GET /consistency-roots/{from}/{to}`). `Ok(None)` if either root is not in
    /// the vRPC's history (HTTP 404) — the caller falls back to an archive.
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
    use super::*;
    use glass_core::testing::{bundle, sigil, validator_key};
    use glass_core::vrpc::{Vrpc, VrpcConfig};
    use glass_node::testing::spawn_router;
    use glass_node::vrpc as server;
    use secp256k1::XOnlyPublicKey;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    /// Spin up a real vRPC server on an ephemeral port and return its base URL
    /// and validator key.
    async fn spawn_vrpc() -> (String, XOnlyPublicKey) {
        let validator = validator_key(3);
        let pubkey = validator.public();
        let mut vrpc = Vrpc::new(
            VrpcConfig {
                window_blocks: 4,
                retention_blocks: 8,
            },
            validator,
        );
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);

        let base = spawn_router(server::router(
            Arc::new(Mutex::new(vrpc)),
            Default::default(),
        ))
        .await;
        (base, pubkey)
    }

    #[tokio::test]
    async fn round_trips_root_and_non_inclusion_over_http() {
        let (base, validator) = spawn_vrpc().await;
        let client = VrpcClient::new(base);

        // The signed root round-trips and binds to the validator.
        let root = client.root().await.unwrap();
        assert!(root.verify());
        assert_eq!(root.validator, validator);

        // An unseen nullifier verifies; a spent one does not.
        let unseen = client.non_inclusion(&sigil(2).nullifier()).await.unwrap();
        assert!(unseen.verify(&validator, &sigil(2).nullifier()));
        let spent = client.non_inclusion(&sigil(1).nullifier()).await.unwrap();
        assert!(!spent.verify(&validator, &sigil(1).nullifier()));

        // A proof is worthless pinned to the wrong validator key.
        let other = validator_key(4).public();
        assert!(!unseen.verify(&other, &sigil(2).nullifier()));

        // Inclusion: the spent nullifier proves acceptance; an unseen one 404s.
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
        // A vRPC at several nullifier-bearing blocks (B = 4, ample retention).
        let validator = validator_key(3);
        let vpub = validator.public();
        let mut vrpc = Vrpc::new(
            VrpcConfig {
                window_blocks: 4,
                retention_blocks: 64,
            },
            validator,
        );
        for i in 1..=6u128 {
            vrpc.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let fresh = sigil(99).nullifier();
        let empty = StateRoot::genesis();

        let base = spawn_router(server::router(
            Arc::new(Mutex::new(vrpc)),
            Default::default(),
        ))
        .await;
        let client = VrpcClient::new(base);

        // The range from the start of history to the tip round-trips and
        // self-verifies for the caller's known window B = 4.
        let response = client
            .range_non_inclusion(&fresh, &empty)
            .await
            .unwrap()
            .unwrap();
        assert!(response.verify(&vpub, &fresh, &empty, 4));
        // An anchor the ledger never had is out of range → 404 (None).
        assert!(
            client
                .range_non_inclusion(&fresh, &StateRoot([9u8; 32]))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn root_consistency_round_trips_and_advances_a_wallet_anchor() {
        use crate::Wallet;

        // A vRPC at 3 nullifier-bearing blocks, and a wallet anchored to the
        // root as of block 1.
        let validator = validator_key(3);
        let mut vrpc = Vrpc::new(
            VrpcConfig {
                window_blocks: 2,
                retention_blocks: 8,
            },
            validator,
        );
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);
        let root_at_1 = vrpc.non_inclusion(sigil(99).nullifier()).signed_root.root;
        vrpc.ingest_block(2, [bundle(&[sigil(2)])]);
        vrpc.ingest_block(3, [bundle(&[sigil(3)])]);
        let root_at_3 = vrpc.non_inclusion(sigil(99).nullifier()).signed_root.root;

        let mut rng: rand::rngs::StdRng = rand::make_rng();
        let mut wallet = Wallet::generate(&mut rng);
        let from_genesis = vrpc
            .root_consistency_between(&StateRoot::genesis(), &root_at_1)
            .unwrap();
        wallet
            .try_advance_anchor(root_at_1, &from_genesis.proof)
            .unwrap();

        let base = spawn_router(server::router(
            Arc::new(Mutex::new(vrpc)),
            Default::default(),
        ))
        .await;
        let client = VrpcClient::new(base);

        // Fetch the consistency proof over HTTP and advance the wallet's anchor
        // to the block-3 root — a genuine append-only successor.
        let consistency = client
            .root_consistency_between(&root_at_1, &root_at_3)
            .await
            .unwrap()
            .unwrap();
        wallet
            .try_advance_anchor(root_at_3, &consistency.proof)
            .unwrap();
        assert_eq!(wallet.ledger_state(), root_at_3);

        // A forged target root the proof does not attest is refused.
        let forged = StateRoot([9u8; 32]);
        assert!(
            wallet
                .clone()
                .try_advance_anchor(forged, &consistency.proof)
                .is_err()
        );
    }
}
