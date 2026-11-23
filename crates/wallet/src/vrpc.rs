//! HTTP client for a vRPC's REST API (served by `glass_node::vrpc`).
//!
//! A thin wrapper over the shared [`HttpClient`]: the vRPC is untrusted and
//! unsigned, so a response is a hash-only proof under the root it names —
//! see [`NonInclusionResponse::verify`]. It comes in an [`AttestedResponse`] with the
//! consensus the vRPC runs, which the client refuses unless it is the
//! wallet's, and the validator's signature over that root when the vRPC had
//! it to relay; a caller has the root attested by the validator it pins
//! either way ([`crate::validator::ValidatorClient::attest_relayed`]).

use crate::rpc::{BlockPublications, HttpClient, PublicationLocation};
use crate::transport::SharedTransport;
use glass_core::claim::sigil::Nullifier;
use glass_core::ledger::StateRoot;
use glass_core::parameters::Consensus;
use glass_core::validator::AttestedResponse;
use glass_core::vrpc::{
    CandidateExpiryResponse, InclusionResponse, InclusionStart, NonInclusionResponse,
    RangeNonInclusionResponse, RootConsistencyResponse,
};

pub use crate::rpc::ClientError;

/// A thin HTTP client for a vRPC endpoint, pinned to the wallet's
/// consensus.
#[derive(Debug, Clone)]
pub struct VrpcClient {
    http: HttpClient,
    consensus: Consensus,
}

impl VrpcClient {
    /// A client targeting `base_url`, e.g. `http://127.0.0.1:8090`, that
    /// accepts only proofs served under `consensus`.
    pub fn new(base_url: impl Into<String>, consensus: Consensus) -> Self {
        Self {
            http: HttpClient::new(base_url),
            consensus,
        }
    }

    /// A client targeting `base_url` over `transport`.
    pub fn with_transport(
        base_url: impl Into<String>,
        consensus: Consensus,
        transport: SharedTransport,
    ) -> Self {
        Self {
            http: HttpClient::with_transport(base_url, transport),
            consensus,
        }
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
    pub async fn publication_at(
        &self,
        nullifier: &Nullifier,
        root: Option<&StateRoot>,
    ) -> Result<Option<PublicationLocation>, ClientError> {
        self.http.publication_at(nullifier, root).await
    }

    pub async fn publications_at(
        &self,
        root: &StateRoot,
    ) -> Result<Option<BlockPublications>, ClientError> {
        self.http.publications_at(root).await
    }

    /// Fetch a non-inclusion proof for `nullifier`
    /// (`GET /non-inclusion/{hex}`). The response verifies under the root it
    /// names via [`NonInclusionResponse::verify`].
    pub async fn non_inclusion(
        &self,
        nullifier: &Nullifier,
    ) -> Result<AttestedResponse<NonInclusionResponse>, ClientError> {
        self.http
            .get_attested(
                &format!("non-inclusion/{}", hex::encode(nullifier.0)),
                &self.consensus,
            )
            .await
    }

    /// Fetch a range non-inclusion proof: `nullifier` was absent across every
    /// nullifier-bearing block from the account anchor root `anchor` to the
    /// tip (`GET /non-inclusion-range/{hex}/{anchor}`). `Ok(None)` if the
    /// anchor is not in the vRPC's history or an older hop is pruned beyond
    /// its retention (HTTP 404) — the caller falls back to an archive. The
    /// response verifies under the root it names via
    /// [`RangeNonInclusionResponse::verify`].
    pub async fn range_non_inclusion(
        &self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
    ) -> Result<Option<AttestedResponse<RangeNonInclusionResponse>>, ClientError> {
        self.http
            .get_attested_optional(
                &format!(
                    "non-inclusion-range/{}/{}",
                    hex::encode(nullifier.0),
                    hex::encode(anchor.digest())
                ),
                &self.consensus,
            )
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
    ) -> Result<Option<AttestedResponse<RangeNonInclusionResponse>>, ClientError> {
        self.http
            .get_attested_optional(
                &format!(
                    "non-inclusion-range/{}/{}/{}",
                    hex::encode(nullifier.0),
                    hex::encode(anchor.digest()),
                    hex::encode(end.digest())
                ),
                &self.consensus,
            )
            .await
    }

    /// Fetch the first publication from a root-qualified lower bound.
    pub async fn inclusion_from(
        &self,
        nullifier: &Nullifier,
        start: InclusionStart,
    ) -> Result<Option<AttestedResponse<InclusionResponse>>, ClientError> {
        self.http
            .get_attested_optional(
                &format!(
                    "inclusion/{}/{}?inclusive={}",
                    hex::encode(nullifier.0),
                    hex::encode(start.root().digest()),
                    matches!(start, InclusionStart::At(_)),
                ),
                &self.consensus,
            )
            .await
    }

    /// Fetch absence from the blocks after `anchor` through this candidate's
    /// last admissible block (`GET /non-inclusion-range/{hex}/{anchor}/deadline`).
    pub async fn candidate_expiry(
        &self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
    ) -> Result<Option<AttestedResponse<CandidateExpiryResponse>>, ClientError> {
        self.http
            .get_attested_optional(
                &format!(
                    "non-inclusion-range/{}/{}/deadline",
                    hex::encode(nullifier.0),
                    hex::encode(anchor.digest()),
                ),
                &self.consensus,
            )
            .await
    }

    /// Fetch an inclusion proof that `nullifier`'s sigil was accepted
    /// (`GET /inclusion/{hex}`). `Ok(None)` if the vRPC does not hold the
    /// nullifier (HTTP 404) — never spent, or beyond the retained blocks
    /// (fall back to an archive). The response verifies under the root it
    /// names via [`InclusionResponse::verify`].
    pub async fn inclusion(
        &self,
        nullifier: &Nullifier,
    ) -> Result<Option<AttestedResponse<InclusionResponse>>, ClientError> {
        self.http
            .get_attested_optional(
                &format!("inclusion/{}", hex::encode(nullifier.0)),
                &self.consensus,
            )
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

    /// [`Self::root_consistency_between`] over at most `max_leaves` blocks
    /// ([`HttpClient::root_consistency_within`](crate::rpc::HttpClient::root_consistency_within)).
    pub async fn root_consistency_within(
        &self,
        from: &StateRoot,
        to: &StateRoot,
        max_leaves: u64,
    ) -> Result<crate::rpc::BoundedConsistency, ClientError> {
        self.http
            .root_consistency_within(from, to, max_leaves)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_core::parameters::{ConsensusMismatch, MAX_ANCHOR_AGE};
    use glass_core::testing::{bundle, sigil};
    use glass_core::vrpc::{Vrpc, VrpcConfig};
    use glass_node::testing::spawn_router;
    use glass_node::vrpc as server;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    /// Spin up a real vRPC server on an ephemeral port and return its base
    /// URL.
    async fn spawn_vrpc() -> String {
        let mut vrpc = Vrpc::new_for_testing(VrpcConfig {
            uniqueness_window: 4,
            max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
            retention: 8,
        });
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);

        spawn_router(server::router(
            Arc::new(Mutex::new(vrpc)),
            Default::default(),
            Default::default(),
        ))
        .await
    }

    #[tokio::test]
    async fn round_trips_non_inclusion_and_inclusion_over_http() {
        let base = spawn_vrpc().await;
        let consensus = Consensus::new(MAX_ANCHOR_AGE, 4);
        let client = VrpcClient::new(&base, consensus);

        // An unseen nullifier verifies; a spent one does not. A vRPC with no
        // validator to relay serves its proofs unsigned.
        let unseen = client.non_inclusion(&sigil(2).nullifier()).await.unwrap();
        assert!(unseen.response.verify(&sigil(2).nullifier()));
        assert!(unseen.attestation.is_none());
        let spent = client.non_inclusion(&sigil(1).nullifier()).await.unwrap();
        assert!(!spent.response.verify(&sigil(1).nullifier()));

        // Inclusion: the spent nullifier proves acceptance; an unseen one 404s.
        let included = client.inclusion(&sigil(1).nullifier()).await.unwrap();
        assert!(included.unwrap().response.verify(&sigil(1).nullifier()));
        assert!(
            client
                .inclusion(&sigil(2).nullifier())
                .await
                .unwrap()
                .is_none()
        );

        // A client on another consensus refuses every proof the vRPC serves
        // under its own, before looking at it.
        let elsewhere = Consensus {
            version: consensus.version + 1,
            ..consensus
        };
        let stranger = VrpcClient::new(&base, elsewhere);
        assert!(matches!(
            stranger.non_inclusion(&sigil(2).nullifier()).await,
            Err(ClientError::OtherConsensus(ConsensusMismatch { ours, theirs }))
                if ours == elsewhere && theirs == consensus
        ));
        assert!(matches!(
            stranger.inclusion(&sigil(1).nullifier()).await,
            Err(ClientError::OtherConsensus(_))
        ));
    }

    #[tokio::test]
    async fn range_non_inclusion_round_trips_over_http() {
        // A vRPC at several nullifier-bearing blocks (B = 4, ample retention).
        let mut vrpc = Vrpc::new_for_testing(VrpcConfig {
            uniqueness_window: 4,
            max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
            retention: 64,
        });
        for i in 1..=6u128 {
            vrpc.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let fresh = sigil(99).nullifier();
        let empty = StateRoot::genesis();

        let base = spawn_router(server::router(
            Arc::new(Mutex::new(vrpc)),
            Default::default(),
            Default::default(),
        ))
        .await;
        let client = VrpcClient::new(base, Consensus::new(MAX_ANCHOR_AGE, 4));

        // The range from the start of history to the tip round-trips and
        // verifies for the caller's known window B = 4.
        let response = client
            .range_non_inclusion(&fresh, &empty)
            .await
            .unwrap()
            .unwrap()
            .response;
        assert!(response.verify(&fresh, &empty, 4));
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
        let mut vrpc = Vrpc::new_for_testing(VrpcConfig {
            uniqueness_window: 2,
            max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
            retention: 8,
        });
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);
        let root_at_1 = vrpc.non_inclusion(sigil(99).nullifier()).root;
        vrpc.ingest_block(2, [bundle(&[sigil(2)])]);
        vrpc.ingest_block(3, [bundle(&[sigil(3)])]);
        let root_at_3 = vrpc.non_inclusion(sigil(99).nullifier()).root;

        let mut rng: rand::rngs::StdRng = rand::make_rng();
        let mut wallet = Wallet::generate(&mut rng);
        let from_genesis = vrpc
            .root_consistency_between(&StateRoot::genesis(), &root_at_1)
            .unwrap();
        wallet
            .update_ledger_state(root_at_1, &from_genesis.proof)
            .unwrap();

        let base = spawn_router(server::router(
            Arc::new(Mutex::new(vrpc)),
            Default::default(),
            Default::default(),
        ))
        .await;
        let client = VrpcClient::new(base, Consensus::new(MAX_ANCHOR_AGE, 2));

        // Fetch the consistency proof over HTTP and advance the wallet's anchor
        // to the block-3 root — a genuine append-only successor.
        let consistency = client
            .root_consistency_between(&root_at_1, &root_at_3)
            .await
            .unwrap()
            .unwrap();
        wallet
            .update_ledger_state(root_at_3, &consistency.proof)
            .unwrap();
        assert_eq!(wallet.ledger_state(), root_at_3);

        // A caller that takes only a short extension is refused a longer
        // one rather than sent it.
        use crate::rpc::BoundedConsistency;
        assert_eq!(
            client
                .root_consistency_within(&root_at_1, &root_at_3, 2)
                .await
                .unwrap(),
            BoundedConsistency::Proof(consistency.proof.clone())
        );
        assert_eq!(
            client
                .root_consistency_within(&root_at_1, &root_at_3, 1)
                .await
                .unwrap(),
            BoundedConsistency::TooFar
        );
        assert_eq!(
            client
                .root_consistency_within(&StateRoot([9u8; 32]), &root_at_3, 1)
                .await
                .unwrap(),
            BoundedConsistency::Unknown
        );

        // A forged target root the proof does not attest is refused.
        let forged = StateRoot([9u8; 32]);
        assert!(
            wallet
                .clone()
                .update_ledger_state(forged, &consistency.proof)
                .is_err()
        );
    }
}
