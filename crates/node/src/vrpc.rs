//! The vRPC's read-only REST API.
//!
//! Ingesting scanned DA blocks into the ledger is driven separately (by the
//! `node` binary), so the API layer only needs shared read access to the
//! [`VrpcService`].
//!
//! Every route that reads the ledger does it off the async runtime
//! ([`crate::rpc::reading`]; [`crate::rpc::proving`] for the proofs as long
//! as the history they span: range non-inclusion, consistency), from the
//! service's ledger and not under the service's own lock, which the scan
//! loop also takes.
//!
//! Each proof that names a root is served inside an
//! [`AttestedResponse`](shielded_csv_core::validator::AttestedResponse) carrying the validator's
//! signature over that root when the node has it ([`Attestations`]); a
//! consistency proof names no root and is served bare.
//!
//! Routes:
//! - `GET /health`                 — liveness probe.
//! - `GET /status`                 — consensus, DA marker and tip height (JSON).
//! - `GET /non-inclusion/{hex}`    — an `AttestedResponse<`[`NonInclusionResponse`](shielded_csv_core::vrpc::NonInclusionResponse)`>`
//!   for a nullifier given as 64 hex chars (bincode).
//! - `GET /non-inclusion-range/{hex}/{anchor}` — an
//!   `AttestedResponse<`[`RangeNonInclusionResponse`](shielded_csv_core::vrpc::RangeNonInclusionResponse)`>`
//!   tiling history from the account anchor root `anchor` (hex) to the tip
//!   (bincode); 404 if the anchor is unknown or an older hop is pruned.
//!   With `?max_tiles=N` the range ends at the ledger right after the block
//!   of its `N`-th tile when the tip is further, the root the response
//!   names (400 for `0` or a malformed value).
//! - `GET /non-inclusion-range/{hex}/{anchor}/{end}` — the same, ending at
//!   the root `end` (hex) and verifying under it.
//! - `GET /non-inclusion-range/{hex}/{anchor}/deadline` — an
//!   `AttestedResponse<`[`CandidateExpiryResponse`](shielded_csv_core::vrpc::CandidateExpiryResponse)`>`:
//!   the expiry evidence of a sigil anchored at `anchor`
//!   (`docs/shielded-csv-sigil-mac.md` §10 item 12), under the tip's root
//!   while the tip is at most `B` blocks past the anchor and the root
//!   after that block once it is further; 404 while the tip is before the
//!   last admissible block or once what it takes has left retention.
//! - `GET /inclusion/{hex}`        — an `AttestedResponse<`[`InclusionResponse`](shielded_csv_core::vrpc::InclusionResponse)`>`
//!   proving the nullifier's sigil was accepted, within the retained blocks
//!   (bincode); 404 past them (fall back to an archive).
//! - `GET /window/{hex}/{ordinal}/{end}` — an
//!   `AttestedResponse<`[`SightingResponse`](shielded_csv_core::vrpc::SightingResponse)`>`:
//!   the window leaf holding the nullifier as of the block at history
//!   `ordinal`, its path under the root `end` (hex; bincode); 404 if `end`
//!   is not in this ledger's history, the block is not under it, or its
//!   window is out of reach.
//! - `GET /list/{hex}/{first}` — an
//!   `AttestedResponse<`[`ListResponse`](shielded_csv_core::vrpc::ListResponse)`>`:
//!   the nullifier's list entries in every block from history ordinal
//!   `first` to the tip, with the tip's window leaf (bincode); 404 unless
//!   every block from `first` is retained.
//! - `GET /landing/{hex}/{d}/{t}/{after}` — an
//!   `AttestedResponse<`[`LandingResponse`](shielded_csv_core::vrpc::LandingResponse)`>`:
//!   where the pair `(d, t)` (hex) first landed under the nullifier after
//!   the root `after` (hex): the published sigil's record, its path in its
//!   block's sigil tree, the block as the newest of the root it names, and
//!   `rest` (bincode); 404 while it has not landed, 410 if a block after
//!   `after` has left the retained blocks (fall back to an archive).
//! - `GET /consistency-roots/{from}/{to}` — a
//!   [`RootConsistencyResponse`](shielded_csv_core::vrpc::RootConsistencyResponse) proving
//!   root `to` an append-only extension of root `from` (both hex; bincode);
//!   404 if either is not in this vRPC's history, 422 if they are further
//!   apart than `?max_leaves=`.
//! - `GET /publication/{hex}`, `GET /publications/{root}` — where a sigil
//!   and a root's block sit on the DA layer (JSON); see
//!   [`PublicationIndex`].

use std::sync::{Arc, OnceLock};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::publications::PublicationIndex;
use crate::rpc::{
    self, ConsistencyQuery, ProofState, RangeQuery, parse_nullifier, proving, reading,
};
use crate::validator::Attestations;
use shielded_csv_core::claim::sigil::Nullifier;
use shielded_csv_core::ledger::{SharedLedger, SigilStore, StateRoot};
use shielded_csv_core::parameters::Consensus;
use shielded_csv_core::vrpc::{self, NonInclusionResponse, VrpcService};

#[derive(Serialize)]
struct StatusResponse {
    /// The consensus rules' version.
    consensus_version: u32,
    /// The consensus uniqueness window `B`, in nullifier-bearing blocks.
    uniqueness_window: u32,
    /// The consensus maximum anchor age `A`, in nullifier-bearing blocks.
    max_anchor_age: u32,
    /// The sequencing mode: `"l1"` or `"validator"`.
    sequencing: &'static str,
    /// The DA txid marker the node scans for (hex).
    marker: &'static str,
    /// First DA height configured for a fresh ledger, inclusive.
    scan_start_height: Option<u32>,
    /// Last ingested DA height, or `null` before the first block.
    tip_height: Option<u32>,
}

/// The router's state: the service, and where it gets roots signed.
struct VrpcState<S: SigilStore> {
    vrpc: Arc<Mutex<VrpcService<S>>>,
    attestations: Attestations,
    /// The consensus the ledger runs, once read: it never changes.
    consensus: Arc<OnceLock<Consensus>>,
}

impl<S: SigilStore> Clone for VrpcState<S> {
    fn clone(&self) -> Self {
        Self {
            vrpc: self.vrpc.clone(),
            attestations: self.attestations.clone(),
            consensus: self.consensus.clone(),
        }
    }
}

impl<S: SigilStore + Send + 'static> ProofState for VrpcState<S> {
    type Store = S;
    type Ledger = SharedLedger<S>;

    /// The ledger the service serves from.
    async fn ledger(&self) -> SharedLedger<S> {
        self.vrpc.lock().await.ledger().clone()
    }

    /// The response, carrying the consensus the ledger runs.
    async fn serve<T: Serialize + Sync>(&self, response: &T, root: &StateRoot) -> Response {
        let consensus = match self.consensus.get() {
            Some(consensus) => *consensus,
            None => {
                let ledger = self.ledger().await;
                let read = reading(move || ledger.lock().unwrap().config().consensus).await;
                *self.consensus.get_or_init(|| read)
            }
        };
        self.attestations.serve(response, root, consensus).await
    }
}

/// Build the vRPC API router over a shared [`VrpcService`] of either ledger
/// shape (pruned `Vrpc` or `FullVrpc`), the node's publication index, and
/// where it gets the roots its proofs name signed.
pub fn router<S>(
    vrpc: Arc<Mutex<VrpcService<S>>>,
    index: PublicationIndex,
    attestations: Attestations,
) -> Router
where
    S: SigilStore + Send + 'static,
{
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status::<S>))
        .route("/non-inclusion/{nullifier}", get(non_inclusion::<S>))
        .route(
            "/non-inclusion-range/{nullifier}/{anchor}/{end}",
            get(range_non_inclusion_as_of::<S>),
        )
        .route(
            "/non-inclusion-range/{nullifier}/{anchor}",
            get(range_non_inclusion::<S>),
        )
        .route("/inclusion/{nullifier}", get(inclusion::<S>))
        .route("/inclusion/{nullifier}/{anchor}", get(inclusion_from::<S>))
        .route(
            "/non-inclusion-range/{nullifier}/{anchor}/deadline",
            get(candidate_expiry::<S>),
        )
        .route(
            "/window/{nullifier}/{ordinal}/{end}",
            get(rpc::window_sighting::<VrpcState<S>>),
        )
        .route("/list/{nullifier}/{first}", get(rpc::list::<VrpcState<S>>))
        .route(
            "/landing/{nullifier}/{d}/{t}/{after}",
            get(rpc::landing::<VrpcState<S>>),
        )
        .route(
            "/consistency-roots/{from}/{to}",
            get(consistency_roots::<S>),
        )
        .with_state(VrpcState {
            vrpc,
            attestations,
            consensus: Arc::default(),
        })
        .merge(index.router())
        .layer(crate::rpc::timeout())
        .layer(crate::rpc::cors())
}

/// Bind `addr` and serve the vRPC API until the process exits.
pub async fn serve<S>(
    vrpc: Arc<Mutex<VrpcService<S>>>,
    index: PublicationIndex,
    attestations: Attestations,
    addr: &str,
) -> std::io::Result<()>
where
    S: SigilStore + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind(addr).await?;
    crate::rpc::serve(listener, router(vrpc, index, attestations)).await
}

async fn health() -> &'static str {
    "OK"
}

async fn status<S>(State(state): State<VrpcState<S>>) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let ledger = state.ledger().await;
    let (config, tip_height) = reading(move || {
        let ledger = ledger.lock().unwrap();
        (*ledger.config(), ledger.last_height())
    })
    .await;
    Json(StatusResponse {
        consensus_version: config.consensus.version,
        uniqueness_window: config.consensus.uniqueness_window,
        max_anchor_age: config.consensus.max_anchor_age,
        sequencing: config.consensus.sequencing.name(),
        marker: config.marker,
        scan_start_height: config.scan_start_height,
        tip_height,
    })
}

async fn non_inclusion<S>(
    State(state): State<VrpcState<S>>,
    Path(nullifier): Path<String>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let nullifier = match parse_nullifier(&nullifier) {
        Ok(nullifier) => Nullifier(nullifier),
        Err(response) => return response,
    };
    let ledger = state.ledger().await;
    let response = reading(move || {
        let ledger = ledger.lock().unwrap();
        NonInclusionResponse {
            nullifier,
            proof: ledger.tip_non_inclusion(&nullifier),
            root: ledger.root(),
            tip_height: ledger.last_height(),
        }
    })
    .await;
    state.serve(&response, &response.root).await
}

async fn range_non_inclusion<S>(
    State(state): State<VrpcState<S>>,
    Path((nullifier, anchor)): Path<(String, String)>,
    Query(query): Query<RangeQuery>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let (nullifier, anchor) = match (parse_nullifier(&nullifier), parse_nullifier(&anchor)) {
        (Ok(nullifier), Ok(anchor)) => (Nullifier(nullifier), StateRoot(anchor)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let ledger = state.ledger().await;
    let max_tiles = query.max_tiles;
    let response =
        proving(move || vrpc::range_non_inclusion_to_tip(&ledger, nullifier, &anchor, max_tiles))
            .await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "the anchor is not in this ledger's history, there is no block to range over, or an \
             older hop is pruned beyond retention (try an archive)",
        )
            .into_response(),
    }
}

async fn range_non_inclusion_as_of<S>(
    State(state): State<VrpcState<S>>,
    Path((nullifier, anchor, end)): Path<(String, String, String)>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let (nullifier, anchor, end) = match (
        parse_nullifier(&nullifier),
        parse_nullifier(&anchor),
        parse_nullifier(&end),
    ) {
        (Ok(nullifier), Ok(anchor), Ok(end)) => {
            (Nullifier(nullifier), StateRoot(anchor), StateRoot(end))
        }
        (Err(response), _, _) | (_, Err(response), _) | (_, _, Err(response)) => return response,
    };
    let ledger = state.ledger().await;
    let response =
        proving(move || vrpc::range_non_inclusion(&ledger, nullifier, &anchor, Some(&end))).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "a root is not in this ledger's history, the end precedes the anchor, or an older \
             hop is pruned beyond retention (try an archive)",
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct InclusionQuery {
    #[serde(default)]
    inclusive: bool,
}

async fn inclusion_from<S>(
    State(state): State<VrpcState<S>>,
    Path((nullifier, anchor)): Path<(String, String)>,
    Query(query): Query<InclusionQuery>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let (nullifier, anchor) = match (parse_nullifier(&nullifier), parse_nullifier(&anchor)) {
        (Ok(nullifier), Ok(anchor)) => (Nullifier(nullifier), StateRoot(anchor)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let start = if query.inclusive {
        vrpc::InclusionStart::At(anchor)
    } else {
        vrpc::InclusionStart::After(anchor)
    };
    let ledger = state.ledger().await;
    let response = reading(move || vrpc::recent_inclusion_from(&ledger, nullifier, start)).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "no publication available from that root",
        )
            .into_response(),
    }
}

async fn candidate_expiry<S>(
    State(state): State<VrpcState<S>>,
    Path((nullifier, anchor)): Path<(String, String)>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let (nullifier, anchor) = match (parse_nullifier(&nullifier), parse_nullifier(&anchor)) {
        (Ok(nullifier), Ok(anchor)) => (Nullifier(nullifier), StateRoot(anchor)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let ledger = state.ledger().await;
    let response = proving(move || vrpc::candidate_expiry(&ledger, nullifier, &anchor)).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (StatusCode::NOT_FOUND, "no expiry evidence available").into_response(),
    }
}

async fn inclusion<S>(
    State(state): State<VrpcState<S>>,
    Path(nullifier): Path<String>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let nullifier = match parse_nullifier(&nullifier) {
        Ok(nullifier) => Nullifier(nullifier),
        Err(response) => return response,
    };
    let ledger = state.ledger().await;
    let response = reading(move || vrpc::recent_inclusion(&ledger, nullifier)).await;
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "nullifier is not in the retained window",
        )
            .into_response(),
    }
}

async fn consistency_roots<S>(
    State(state): State<VrpcState<S>>,
    Path((from, to)): Path<(String, String)>,
    Query(query): Query<ConsistencyQuery>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let (from, to) = match (parse_nullifier(&from), parse_nullifier(&to)) {
        (Ok(from), Ok(to)) => (StateRoot(from), StateRoot(to)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let ledger = state.ledger().await;
    let max_leaves = query.max_leaves();
    let proof = proving(move || vrpc::root_consistency(&ledger, &from, &to, max_leaves)).await;
    crate::rpc::consistency(proof, " (try an archive)")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::testing::health;
    use shielded_csv_core::ledger::LedgerRef;
    use shielded_csv_core::testing::{bundle, sigil, test_vrpc};
    use shielded_csv_core::vrpc::{ListResponse, SightingResponse};

    /// `?max_tiles=` on the range to the tip, on the vRPC and the archive:
    /// a range the tip is more tiles away for ends at the ledger right
    /// after the block of its last tile allowed, the root the response
    /// names; a cap it fits, or none, is the range to the tip; `0` and a
    /// value that is not a count are refused with `400`.
    #[tokio::test]
    async fn the_range_to_the_tip_takes_a_tile_cap() {
        use shielded_csv_core::validator::AttestedResponse;
        use shielded_csv_core::vrpc::RangeNonInclusionResponse;
        // Twelve blocks under windows of 8: a grid tile at ordinal 7 and
        // the tip's at 12.
        let mut service = test_vrpc();
        for i in 1..=12u128 {
            service.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let ledger = service.ledger().clone();
        let (tip, page_end) = {
            let ledger = ledger.lock().unwrap();
            (ledger.root(), ledger.root_after(7).unwrap())
        };
        let genesis = StateRoot::genesis();
        let fresh = sigil(999).nullifier();
        let service = Arc::new(Mutex::new(service));
        let serve = |router: Router| async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(crate::rpc::serve(listener, router));
            url
        };
        let vrpc = serve(router(
            service.clone(),
            Default::default(),
            Default::default(),
        ))
        .await;
        let archive = serve(crate::archive::router(
            service.clone(),
            Default::default(),
            Default::default(),
        ))
        .await;
        let client = reqwest::Client::new();
        for base in [&vrpc, &archive] {
            let route = format!(
                "{base}/non-inclusion-range/{}/{}",
                hex::encode(fresh.0),
                hex::encode(genesis.digest())
            );
            let get = |query: &'static str| {
                let (client, url) = (client.clone(), format!("{route}{query}"));
                async move {
                    let response = client.get(url).send().await.unwrap();
                    let status = response.status().as_u16();
                    let body = response.bytes().await.unwrap();
                    (status, body)
                }
            };
            let range = |body: &[u8]| {
                shielded_csv_core::wire::decode_exact::<AttestedResponse<RangeNonInclusionResponse>>(body)
                    .unwrap()
                    .response
            };
            for (query, root, tiles) in [
                ("", tip, 2),
                ("?max_tiles=2", tip, 2),
                ("?max_tiles=5", tip, 2),
                ("?max_tiles=1", page_end, 1),
            ] {
                let (status, body) = get(query).await;
                assert_eq!(status, 200, "{base}{query}");
                let range = range(&body);
                assert_eq!(range.root, root, "{base}{query}");
                assert_eq!(range.range.tiles.len(), tiles, "{base}{query}");
                assert!(range.verify(&fresh, &genesis, 8));
            }
            for query in [
                "?max_tiles=0",
                "?max_tiles=many",
                "?max_tiles=-1",
                "?max_tiles=",
            ] {
                assert_eq!(get(query).await.0, 400, "{base}{query}");
            }
        }
    }

    /// Two pairs under one key in block 1 and a third in block 3: the
    /// window route serves each block's leaf for the key under the root it
    /// names, and the list route the entries from a block on with the tip's
    /// leaf; both verify, and a root or a block the ledger lacks is `404`.
    #[tokio::test]
    async fn the_window_and_list_routes_serve_a_keys_entries() {
        use shielded_csv_core::claim::sigil::list;
        use shielded_csv_core::ledger::accumulator::Sighting;
        use shielded_csv_core::validator::AttestedResponse;
        let mut service = test_vrpc();
        let key = shielded_csv_core::resource::id::PrivateKey(
            secp256k1::SecretKey::from_slice(&[3; 32]).unwrap(),
        );
        let mac = |t: u8| {
            key.sign_account_state(
                &shielded_csv_core::claim::sigil::AccountStateCommitment([1; 32]),
                &LedgerRef::genesis(),
                [t; 16],
            )
        };
        let nullifier = mac(1).nullifier();
        assert_eq!(
            service
                .ingest_block(1, [bundle(&[mac(1), mac(2)])])
                .accepted,
            2
        );
        service.ingest_block(2, [bundle(&[sigil(1)])]);
        assert_eq!(
            service
                .ingest_block(3, [bundle(&[mac(3), mac(1)])])
                .accepted,
            1
        );
        let tip = service.ledger().lock().unwrap().root();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let service = Arc::new(Mutex::new(service));
        tokio::spawn(crate::rpc::serve(
            listener,
            router(service, Default::default(), Default::default()),
        ));
        let get = |path: String| {
            let url = format!("{base}{path}");
            async move {
                let response = reqwest::get(url).await.unwrap();
                let status = response.status().as_u16();
                (status, response.bytes().await.unwrap())
            }
        };
        let hex_nf = hex::encode(nullifier.0);

        let (status, body) = get(format!("/list/{hex_nf}/1")).await;
        assert_eq!(status, 200);
        let listed = shielded_csv_core::wire::decode_exact::<AttestedResponse<ListResponse>>(&body)
            .unwrap()
            .response;
        assert_eq!(listed.root, tip);
        assert_eq!(listed.blocks.len(), 2);
        assert!(listed.verify(&nullifier, &list::EMPTY));
        let after_first = list::extend(&list::EMPTY, &listed.blocks[..1]);
        assert_eq!(get(format!("/list/{hex_nf}/9")).await.0, 404);

        let sighting = |ordinal: u64, end: StateRoot| {
            get(format!(
                "/window/{hex_nf}/{ordinal}/{}",
                hex::encode(end.digest())
            ))
        };
        let (status, body) = sighting(1, tip).await;
        assert_eq!(status, 200);
        let seen =
            shielded_csv_core::wire::decode_exact::<AttestedResponse<SightingResponse>>(&body)
                .unwrap()
                .response;
        assert_eq!(
            seen.verify(&nullifier),
            Some((1, Sighting::Present { head: after_first }))
        );
        let (status, body) = sighting(0, tip).await;
        assert_eq!(status, 200);
        let seen =
            shielded_csv_core::wire::decode_exact::<AttestedResponse<SightingResponse>>(&body)
                .unwrap()
                .response;
        assert_eq!(seen.verify(&nullifier), Some((0, Sighting::Absent)));
        assert_eq!(sighting(4, tip).await.0, 404);
        assert_eq!(sighting(1, StateRoot([9; 32])).await.0, 404);
        assert_eq!(get(format!("/window/{hex_nf}/one/{hex_nf}")).await.0, 400);
    }

    /// A pair in block 1, then nineteen blocks more: a vRPC retaining one
    /// window of 8 no longer serves the list from block 1 or the window at
    /// it, and the archive serves both, by the same routes, under the tip
    /// and under the root of block 1, where the list verifies.
    #[tokio::test]
    async fn the_archive_serves_the_list_and_window_a_pruned_vrpc_has_let_go() {
        use shielded_csv_core::archive::Archive;
        use shielded_csv_core::claim::sigil::list;
        use shielded_csv_core::ledger::accumulator::Sighting;
        use shielded_csv_core::validator::AttestedResponse;
        let mut pruned = vrpc::Vrpc::new_for_testing(vrpc::VrpcConfig {
            uniqueness_window: 8,
            max_anchor_age: shielded_csv_core::parameters::MAX_ANCHOR_AGE,
            retention: 8,
        });
        let mut archive = Archive::new_for_testing(8);
        let key = shielded_csv_core::resource::id::PrivateKey(
            secp256k1::SecretKey::from_slice(&[3; 32]).unwrap(),
        );
        let pair = key.sign_account_state(
            &shielded_csv_core::claim::sigil::AccountStateCommitment([1; 32]),
            &LedgerRef::genesis(),
            [1; 16],
        );
        let nullifier = pair.nullifier();
        for height in 1..=20u32 {
            let block = if height == 1 {
                bundle(&[pair])
            } else {
                bundle(&[sigil(height.into())])
            };
            assert_eq!(pruned.ingest_block(height, [&block]).accepted, 1);
            assert_eq!(archive.ingest_block(height, [&block]).accepted, 1);
        }
        let (tip, landed) = {
            let ledger = archive.ledger();
            (ledger.root(), ledger.root_after(1).unwrap())
        };
        assert_eq!(pruned.ledger().lock().unwrap().root(), tip);
        let serve = |router: Router| async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(crate::rpc::serve(listener, router));
            url
        };
        let pruned = serve(router(
            Arc::new(Mutex::new(pruned)),
            Default::default(),
            Default::default(),
        ))
        .await;
        let archive = serve(crate::archive::router(
            Arc::new(Mutex::new(archive)),
            Default::default(),
            Default::default(),
        ))
        .await;
        let hex_nf = hex::encode(nullifier.0);
        let get = |url: String| async move {
            let response = reqwest::get(url).await.unwrap();
            let status = response.status().as_u16();
            (status, response.bytes().await.unwrap())
        };
        let list_route = |base: &str| format!("{base}/list/{hex_nf}/1");
        let window_route = |base: &str, end: StateRoot| {
            format!("{base}/window/{hex_nf}/1/{}", hex::encode(end.digest()))
        };

        assert_eq!(get(list_route(&pruned)).await.0, 404);
        let (status, body) = get(list_route(&archive)).await;
        assert_eq!(status, 200);
        let listed = shielded_csv_core::wire::decode_exact::<AttestedResponse<ListResponse>>(&body)
            .unwrap()
            .response;
        assert_eq!(listed.root, tip);
        assert_eq!(listed.blocks.len(), 1);
        assert_eq!(listed.blocks[0].ordinal, 1);
        let head = list::extend(&list::EMPTY, &listed.blocks);

        let mut sightings = Vec::new();
        for end in [tip, landed] {
            assert_eq!(get(window_route(&pruned, end)).await.0, 404);
            let (status, body) = get(window_route(&archive, end)).await;
            assert_eq!(status, 200);
            let seen =
                shielded_csv_core::wire::decode_exact::<AttestedResponse<SightingResponse>>(&body)
                    .unwrap()
                    .response;
            assert_eq!(seen.root, end);
            assert_eq!(
                seen.verify(&nullifier),
                Some((1, Sighting::Present { head }))
            );
            sightings.push(seen.proof);
        }
        // The list from the archive, its tip the landing block's leaf under
        // the root of that block: what the wallet checks (`WatchList`).
        let attested = ListResponse {
            tip: sightings.pop().unwrap(),
            root: landed,
            ..listed
        };
        assert!(attested.verify(&nullifier, &list::EMPTY));
    }

    /// A pair under one key in block 1 and another in block 16, of twenty:
    /// asked by pair after a root, a vRPC retaining 8 blocks answers for
    /// block 16 and `410` for block 1, which the archive answers from its
    /// sigil log, by the same route; a pair that never landed is `404` from
    /// both, as is a root the ledger never had.
    #[tokio::test]
    async fn the_landing_is_served_by_pair_from_a_retained_block_or_the_archive() {
        use shielded_csv_core::archive::Archive;
        use shielded_csv_core::claim::sigil::list::Entry;
        use shielded_csv_core::validator::AttestedResponse;
        use shielded_csv_core::vrpc::LandingResponse;
        let mut pruned = vrpc::Vrpc::new_for_testing(vrpc::VrpcConfig {
            uniqueness_window: 8,
            max_anchor_age: shielded_csv_core::parameters::MAX_ANCHOR_AGE,
            retention: 8,
        });
        let mut archive = Archive::new_for_testing(8);
        let key = shielded_csv_core::resource::id::PrivateKey(
            secp256k1::SecretKey::from_slice(&[3; 32]).unwrap(),
        );
        let mac = |t: u8, anchor: LedgerRef| {
            key.sign_account_state(
                &shielded_csv_core::claim::sigil::AccountStateCommitment([1; 32]),
                &anchor,
                [t; 16],
            )
        };
        let nullifier = mac(1, LedgerRef::genesis()).nullifier();
        for height in 1..=20u32 {
            let block = match height {
                1 => bundle(&[mac(1, LedgerRef::genesis())]),
                16 => bundle(&[mac(2, archive.ledger().tip())]),
                _ => bundle(&[sigil(height.into())]),
            };
            assert_eq!(pruned.ingest_block(height, [&block]).accepted, 1);
            assert_eq!(archive.ingest_block(height, [&block]).accepted, 1);
        }
        let ledger = archive.ledger();
        let entry_at =
            |ordinal| ledger.list_blocks(&nullifier, ordinal, ordinal).unwrap()[0].entries[0];
        let (first, second) = (entry_at(1), entry_at(16));
        let (genesis, kept) = (StateRoot::genesis(), ledger.root_after(14).unwrap());
        let roots = [
            ledger.root_after(1).unwrap(),
            ledger.root_after(16).unwrap(),
        ];
        let serve = |router: Router| async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(crate::rpc::serve(listener, router));
            url
        };
        let pruned = serve(router(
            Arc::new(Mutex::new(pruned)),
            Default::default(),
            Default::default(),
        ))
        .await;
        let archive = serve(crate::archive::router(
            Arc::new(Mutex::new(archive)),
            Default::default(),
            Default::default(),
        ))
        .await;
        let landing = |base: &str, entry: Entry, after: StateRoot| {
            let url = format!(
                "{base}/landing/{}/{}/{}/{}",
                hex::encode(nullifier.0),
                hex::encode(entry.d),
                hex::encode(entry.t),
                hex::encode(after.digest())
            );
            async move {
                let response = reqwest::get(url).await.unwrap();
                let status = response.status().as_u16();
                let body = response.bytes().await.unwrap();
                let landed = (status == 200).then(|| {
                    shielded_csv_core::wire::decode_exact::<AttestedResponse<LandingResponse>>(
                        &body,
                    )
                    .unwrap()
                    .response
                });
                (status, landed)
            }
        };
        let found = |(status, landed): (u16, Option<LandingResponse>), entry, ordinal| {
            assert_eq!(status, 200);
            let landed = landed.unwrap();
            assert!(landed.verify(&nullifier, &entry));
            assert_eq!(landed.inclusion.block.ordinal, ordinal);
            assert_eq!(landed.root, roots[usize::from(ordinal == 16)]);
        };
        found(landing(&pruned, second, kept).await, second, 16);
        found(landing(&archive, second, kept).await, second, 16);
        assert_eq!(landing(&pruned, first, genesis).await.0, 410);
        found(landing(&archive, first, genesis).await, first, 1);
        let stranger = Entry {
            d: [9; 32],
            t: [9; 16],
        };
        assert_eq!(landing(&pruned, stranger, kept).await.0, 404);
        assert_eq!(landing(&archive, stranger, genesis).await.0, 404);
        assert_eq!(landing(&archive, first, roots[0]).await.0, 404);
        assert_eq!(landing(&pruned, second, StateRoot([9; 32])).await.0, 404);
        // A tag of other than 32 hex characters is refused before any read:
        // the landed pair's own tag padded to 32 bytes, or cut to 15.
        let t = hex::encode(second.t);
        for t in [format!("{t}{}", "00".repeat(16)), t[..30].to_owned()] {
            let url = format!(
                "{pruned}/landing/{}/{}/{t}/{}",
                hex::encode(nullifier.0),
                hex::encode(second.d),
                hex::encode(kept.digest())
            );
            assert_eq!(reqwest::get(url).await.unwrap().status().as_u16(), 400);
        }
    }

    /// A route that reads the ledger waits for it, and hashes, off the
    /// runtime's threads. With the ledger held, as it is while a block is
    /// committed, and a single runtime thread, every such route of the
    /// vRPC, the archive and the validator is asked; `/health` is still
    /// answered, where a handler that locked the ledger itself would have
    /// the only thread stopped until the ledger came free. Once it does,
    /// every request is served.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn ledger_routes_do_not_stop_the_runtime_while_the_ledger_is_held() {
        // Twelve blocks: more than one window of 8, and all within the 16
        // the fixture retains, so each route has a proof to serve.
        let mut service = test_vrpc();
        for i in 1..=12u128 {
            service.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let ledger = service.ledger().clone();
        let tip = hex::encode(ledger.lock().unwrap().root().digest());
        let genesis = hex::encode(StateRoot::genesis().digest());
        let landed = hex::encode(sigil(1).nullifier().0);
        let fresh = hex::encode(sigil(999).nullifier().0);
        let service = Arc::new(Mutex::new(service));
        let serve = |router: Router| async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(crate::rpc::serve(listener, router));
            url
        };
        let vrpc = serve(router(
            service.clone(),
            Default::default(),
            Default::default(),
        ))
        .await;
        let archive = serve(crate::archive::router(
            service.clone(),
            Default::default(),
            Default::default(),
        ))
        .await;
        let validator = serve(crate::validator::router(
            shielded_csv_core::testing::validator_key(3),
            crate::validator::ValidatorLedger::Full(ledger.clone()),
        ))
        .await;

        // Another service holds the ledger until told to let go.
        let (let_go, held_until) = std::sync::mpsc::channel::<()>();
        let (holding, held) = tokio::sync::oneshot::channel();
        let holder = std::thread::spawn(move || {
            let _ledger = ledger.lock().unwrap();
            holding.send(()).unwrap();
            let _ = held_until.recv();
        });
        held.await.unwrap();

        let client = reqwest::Client::new();
        let get = |url: String| {
            let client = client.clone();
            tokio::spawn(async move { client.get(url).send().await.unwrap().status().as_u16() })
        };
        let proofs: Vec<_> = [&vrpc, &archive]
            .into_iter()
            .flat_map(|base| {
                [
                    format!("{base}/status"),
                    format!("{base}/inclusion/{landed}"),
                    format!("{base}/non-inclusion-range/{fresh}/{genesis}"),
                    format!("{base}/non-inclusion-range/{fresh}/{genesis}/{tip}"),
                    format!("{base}/consistency-roots/{genesis}/{tip}"),
                    format!("{base}/window/{landed}/12/{tip}"),
                    format!("{base}/list/{landed}/1"),
                ]
            })
            .chain([
                format!("{vrpc}/non-inclusion/{fresh}"),
                format!("{archive}/tip"),
                format!("{validator}/root/{tip}"),
            ])
            .map(get)
            .collect();
        // Long enough for every request to have reached its handler. This
        // thread is not one of the runtime's, and neither it nor the plain
        // socket below needs the runtime to be free to give up waiting: a
        // stopped runtime stops its timers too.
        std::thread::sleep(Duration::from_millis(300));
        assert!(proofs.iter().all(|proof| !proof.is_finished()));
        for base in [&vrpc, &archive, &validator] {
            let answer = health(base).expect("answered while the ledger is held");
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        }

        let_go.send(()).unwrap();
        holder.join().unwrap();
        for proof in proofs {
            assert_eq!(proof.await.unwrap(), 200);
        }
    }
}
