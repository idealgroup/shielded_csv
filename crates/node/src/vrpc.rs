//! The vRPC's read-only REST API.
//!
//! Ingesting scanned DA blocks into the ledger is driven separately (by the
//! `node` binary), so the API layer only needs shared read access to the
//! [`VrpcService`].
//!
//! Each proof that names a root is served inside an
//! [`AttestedResponse`](glass_core::validator::AttestedResponse) carrying the validator's
//! signature over that root when the node has it ([`Attestations`]); a
//! consistency proof names no root and is served bare.
//!
//! Routes:
//! - `GET /health`                 — liveness probe.
//! - `GET /status`                 — consensus, DA marker and tip height (JSON).
//! - `GET /non-inclusion/{hex}`    — an `AttestedResponse<`[`NonInclusionResponse`](glass_core::vrpc::NonInclusionResponse)`>`
//!   for a nullifier given as 64 hex chars (bincode).
//! - `GET /non-inclusion-range/{hex}/{anchor}` — an
//!   `AttestedResponse<`[`RangeNonInclusionResponse`](glass_core::vrpc::RangeNonInclusionResponse)`>`
//!   tiling history from the account anchor root `anchor` (hex) to the tip
//!   (bincode); 404 if the anchor is unknown or an older hop is pruned.
//! - `GET /non-inclusion-range/{hex}/{anchor}/{end}` — the same, ending at
//!   the root `end` (hex) and verifying under it.
//! - `GET /inclusion/{hex}`        — an `AttestedResponse<`[`InclusionResponse`](glass_core::vrpc::InclusionResponse)`>`
//!   proving the nullifier's sigil was accepted, within the retained blocks
//!   (bincode); 404 past them (fall back to an archive).
//! - `GET /consistency-roots/{from}/{to}` — a
//!   [`RootConsistencyResponse`](glass_core::vrpc::RootConsistencyResponse) proving
//!   root `to` an append-only extension of root `from` (both hex; bincode);
//!   404 if either is not in this vRPC's history.
//! - `GET /publication/{hex}`, `GET /publications/{root}` — where a sigil
//!   and a root's block sit on the DA layer (JSON); see
//!   [`PublicationIndex`].

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Serialize;
use tokio::sync::Mutex;

use crate::publications::PublicationIndex;
use crate::rpc::{OCTET_STREAM, parse_nullifier};
use crate::validator::Attestations;
use glass_core::claim::sigil::Nullifier;
use glass_core::ledger::{SigilStore, StateRoot};
use glass_core::vrpc::VrpcService;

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
}

impl<S: SigilStore> Clone for VrpcState<S> {
    fn clone(&self) -> Self {
        Self {
            vrpc: self.vrpc.clone(),
            attestations: self.attestations.clone(),
        }
    }
}

impl<S: SigilStore> VrpcState<S> {
    /// `response`, which verifies under `root`, as a proof route's body,
    /// carrying the consensus the ledger runs ([`Attestations::serve`]).
    async fn serve<T: Serialize>(&self, response: &T, root: &StateRoot) -> Response {
        let consensus = self
            .vrpc
            .lock()
            .await
            .ledger()
            .lock()
            .unwrap()
            .config()
            .consensus;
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
        .route(
            "/consistency-roots/{from}/{to}",
            get(consistency_roots::<S>),
        )
        .with_state(VrpcState { vrpc, attestations })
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
    let vrpc = state.vrpc.lock().await;
    let config = *vrpc.ledger().lock().unwrap().config();
    Json(StatusResponse {
        consensus_version: config.consensus.version,
        uniqueness_window: config.consensus.uniqueness_window,
        max_anchor_age: config.consensus.max_anchor_age,
        sequencing: config.consensus.sequencing.name(),
        marker: config.marker,
        scan_start_height: config.scan_start_height,
        tip_height: vrpc.tip_height(),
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
    let response = state.vrpc.lock().await.non_inclusion(nullifier);
    state.serve(&response, &response.root).await
}

async fn range_non_inclusion<S>(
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
    let response = state
        .vrpc
        .lock()
        .await
        .range_non_inclusion(nullifier, &anchor);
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
    let response = state
        .vrpc
        .lock()
        .await
        .range_non_inclusion_as_of(nullifier, &anchor, &end);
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
    let response = state.vrpc.lock().await.inclusion(nullifier);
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
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let (from, to) = match (parse_nullifier(&from), parse_nullifier(&to)) {
        (Ok(from), Ok(to)) => (StateRoot(from), StateRoot(to)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    match state.vrpc.lock().await.root_consistency_between(&from, &to) {
        Some(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "one of the roots is not in this ledger's history, or the second precedes the first \
             (try an archive)",
        )
            .into_response(),
    }
}
