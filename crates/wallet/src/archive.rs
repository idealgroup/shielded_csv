//! HTTP client for an archive's REST API (served by `shielded_csv_node::archive`).
//!
//! A thin wrapper over the shared [`HttpClient`]: the archive is untrusted
//! and unsigned, so a response is a hash-only proof under the root it names
//! — see [`InclusionResponse::verify`]. It comes in an [`AttestedResponse`] with the
//! consensus the archive runs, which the client refuses unless it is the
//! wallet's, and the validator's signature over that root when the archive
//! had it to relay; a caller has the root attested by the validator it pins
//! either way ([`crate::validator::ValidatorClient::attest_relayed`]).

use crate::rpc::{BlockPublications, ClientError, HttpClient, PublicationLocation};
use crate::transport::SharedTransport;
use std::num::NonZeroU32;

use shielded_csv_core::claim::sigil::Nullifier;
use shielded_csv_core::claim::sigil::list::Entry;
use shielded_csv_core::ledger::StateRoot;
use shielded_csv_core::parameters::Consensus;
use shielded_csv_core::validator::AttestedResponse;
use shielded_csv_core::vrpc::{
    CandidateExpiryResponse, LandingResponse, ListResponse, RangeNonInclusionResponse,
    RootConsistencyResponse, SightingResponse,
};
use shielded_csv_core::vrpc::{InclusionResponse, InclusionStart, TipResponse};

/// A thin HTTP client for an archive endpoint, pinned to the wallet's
/// consensus.
#[derive(Debug, Clone)]
pub struct ArchiveClient {
    http: HttpClient,
    consensus: Consensus,
}

impl ArchiveClient {
    /// A client targeting `base_url`, e.g. `http://127.0.0.1:8100`, that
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

    /// The archive's current root (`GET /tip`), with the attestation it
    /// relays. `Ok(None)` from an archive that does not serve the route.
    pub async fn tip(&self) -> Result<Option<AttestedResponse<TipResponse>>, ClientError> {
        self.http
            .get_attested_optional("tip", &self.consensus)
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

    /// Fetch the expiry evidence of a candidate anchored at `anchor`
    /// ([`shielded_csv_core::vrpc::candidate_expiry`],
    /// `GET /non-inclusion-range/{hex}/{anchor}/deadline`).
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

    /// Fetch a full-history inclusion proof for `nullifier`
    /// (`GET /inclusion/{hex}`). `Ok(None)` if the nullifier was never
    /// accepted (HTTP 404). The response verifies under the root it names via
    /// [`InclusionResponse::verify`].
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

    /// Fetch a range non-inclusion proof from the account anchor root
    /// `anchor` to the tip over any gap, the dormant client's fallback past a
    /// vRPC's retention `B'` (`GET /non-inclusion-range/{hex}/{anchor}`);
    /// with `max_tiles`, at most that many tiles, ending at the root the
    /// response names. `Ok(None)` if the range is empty/out of range (HTTP 404).
    pub async fn range_non_inclusion(
        &self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        max_tiles: Option<NonZeroU32>,
    ) -> Result<Option<AttestedResponse<RangeNonInclusionResponse>>, ClientError> {
        self.http
            .get_attested_optional(
                &format!(
                    "non-inclusion-range/{}/{}{}",
                    hex::encode(nullifier.0),
                    hex::encode(anchor.digest()),
                    max_tiles.map_or(String::new(), |max| format!("?max_tiles={max}")),
                ),
                &self.consensus,
            )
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

    /// [`HttpClient::window_sighting`] from the archive, at any block.
    pub async fn window_sighting(
        &self,
        nullifier: &Nullifier,
        ordinal: u64,
        end: &StateRoot,
    ) -> Result<Option<AttestedResponse<SightingResponse>>, ClientError> {
        self.http
            .window_sighting(nullifier, ordinal, end, &self.consensus)
            .await
    }

    /// [`HttpClient::landing`] from the archive, from any block.
    pub async fn landing(
        &self,
        nullifier: &Nullifier,
        entry: &Entry,
        after: &StateRoot,
    ) -> Result<Option<AttestedResponse<LandingResponse>>, ClientError> {
        self.http
            .landing(nullifier, entry, after, &self.consensus)
            .await
    }

    /// [`HttpClient::list`] from the archive, from any block.
    pub async fn list(
        &self,
        nullifier: &Nullifier,
        first: u64,
    ) -> Result<Option<ListResponse>, ClientError> {
        self.http.list(nullifier, first, &self.consensus).await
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

    use std::sync::Arc;

    use tokio::sync::Mutex;

    use super::*;
    use shielded_csv_core::archive::Archive;
    use shielded_csv_core::parameters::MAX_ANCHOR_AGE;
    use shielded_csv_core::testing::{bundle, sigil};
    use shielded_csv_node::archive as server;
    use shielded_csv_node::testing::spawn_router;

    /// Spin up a real archive server on an ephemeral port and return its base
    /// URL.
    async fn spawn_archive() -> String {
        let mut archive = Archive::new_for_testing(4);
        archive.ingest_block(1, [bundle(&[sigil(1)])]);

        spawn_router(server::router(
            Arc::new(Mutex::new(archive)),
            Default::default(),
            Default::default(),
        ))
        .await
    }

    #[tokio::test]
    async fn round_trips_inclusion_over_http() {
        let client = ArchiveClient::new(spawn_archive().await, Consensus::new(MAX_ANCHOR_AGE, 4));

        // An archived nullifier proves inclusion; an unknown one 404s.
        let included = client.inclusion(&sigil(1).nullifier()).await.unwrap();
        assert!(included.unwrap().response.verify(&sigil(1).nullifier()));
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
        let mut archive = Archive::new_for_testing(2);
        for i in 1..=10u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let fresh = sigil(99).nullifier();

        let base = spawn_router(server::router(
            Arc::new(Mutex::new(archive)),
            Default::default(),
            Default::default(),
        ))
        .await;
        let client = ArchiveClient::new(base, Consensus::new(MAX_ANCHOR_AGE, 2));

        // The archive tiles the whole gap from the very first leaf to the tip
        // — the dormant-client (> B') path — and it verifies for B = 2.
        let response = client
            .range_non_inclusion(&fresh, &StateRoot::genesis(), None)
            .await
            .unwrap()
            .unwrap()
            .response;
        assert!(response.verify(&fresh, &StateRoot::genesis(), 2));
        assert_eq!(response.range.tiles.len(), 6);
        // A page of two tiles ends at the root after the second, short of
        // the tip, and verifies under it.
        let page = client
            .range_non_inclusion(&fresh, &StateRoot::genesis(), NonZeroU32::new(2))
            .await
            .unwrap()
            .unwrap()
            .response;
        assert_eq!(page.range.tiles.len(), 2);
        assert_ne!(page.root, response.root);
        assert!(page.verify(&fresh, &StateRoot::genesis(), 2));
    }
}
