//! The archive's read-only REST API.
//!
//! Ingesting scanned DA blocks into the archival ledger is driven separately
//! (by the `node` binary), so the API layer only needs shared read access to
//! an [`ArchiveApi`] provider.
//!
//! Each proof that names a root is served inside an
//! [`AttestedResponse`](glass_core::validator::AttestedResponse) carrying the validator's
//! signature over that root when the node has it ([`Attestations`]); a
//! consistency proof names no root and is served bare.
//!
//! Routes:
//! - `GET /health`          — liveness probe.
//! - `GET /status`          — consensus, DA marker and tip height (JSON).
//! - `GET /inclusion/{hex}` — an `AttestedResponse<`[`InclusionResponse`](glass_core::vrpc::InclusionResponse)`>`
//!   for a nullifier given as 64 hex chars (bincode); 404 if never accepted.
//! - `GET /non-inclusion-range/{hex}/{anchor}` — an
//!   `AttestedResponse<`[`RangeNonInclusionResponse`](glass_core::vrpc::RangeNonInclusionResponse)`>`
//!   tiling history from the account anchor root `anchor` (hex) to the tip
//!   (bincode).
//! - `GET /non-inclusion-range/{hex}/{anchor}/{end}` — the same, ending at
//!   the root `end` (hex) and verifying under it.
//! - `GET /consistency-roots/{from}/{to}` — a root-consistency proof between
//!   two roots (hex), over any gap.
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
use glass_core::archive::{Archive, ArchiveApi};
use glass_core::claim::sigil::Nullifier;
use glass_core::ledger::StateRoot;

/// Shared handle to the (standalone) archive backing the API.
pub type SharedArchive = Arc<Mutex<Archive>>;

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

/// The router's state: the archive, and where it gets roots signed.
struct ArchiveState<A> {
    archive: Arc<Mutex<A>>,
    attestations: Attestations,
}

impl<A> Clone for ArchiveState<A> {
    fn clone(&self) -> Self {
        Self {
            archive: self.archive.clone(),
            attestations: self.attestations.clone(),
        }
    }
}

impl<A: ArchiveApi> ArchiveState<A> {
    /// `response`, which verifies under `root`, as a proof route's body,
    /// carrying the consensus the ledger runs ([`Attestations::serve`]).
    async fn serve<T: Serialize>(&self, response: &T, root: &StateRoot) -> Response {
        let consensus = self.archive.lock().await.ledger_config().consensus;
        self.attestations.serve(response, root, consensus).await
    }
}

/// Build the archive API router over any shared [`ArchiveApi`] provider —
/// a standalone [`Archive`] or a [`FullVrpc`](glass_core::vrpc::FullVrpc) —
/// the node's publication index, and where it gets the roots its proofs
/// name signed.
pub fn router<A: ArchiveApi + Send + 'static>(
    archive: Arc<Mutex<A>>,
    index: PublicationIndex,
    attestations: Attestations,
) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status::<A>))
        .route("/inclusion/{nullifier}", get(inclusion::<A>))
        .route(
            "/non-inclusion-range/{nullifier}/{anchor}/{end}",
            get(range_non_inclusion_as_of::<A>),
        )
        .route(
            "/non-inclusion-range/{nullifier}/{anchor}",
            get(range_non_inclusion::<A>),
        )
        .route(
            "/consistency-roots/{from}/{to}",
            get(consistency_roots::<A>),
        )
        .with_state(ArchiveState {
            archive,
            attestations,
        })
        .merge(index.router())
        .layer(crate::rpc::timeout())
        .layer(crate::rpc::cors())
}

/// Bind `addr` and serve the archive API until the process exits.
pub async fn serve<A: ArchiveApi + Send + 'static>(
    archive: Arc<Mutex<A>>,
    index: PublicationIndex,
    attestations: Attestations,
    addr: &str,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    crate::rpc::serve(listener, router(archive, index, attestations)).await
}

async fn health() -> &'static str {
    "OK"
}

async fn status<A: ArchiveApi + Send + 'static>(
    State(state): State<ArchiveState<A>>,
) -> impl IntoResponse {
    let archive = state.archive.lock().await;
    let config = archive.ledger_config();
    Json(StatusResponse {
        consensus_version: config.consensus.version,
        uniqueness_window: config.consensus.uniqueness_window,
        max_anchor_age: config.consensus.max_anchor_age,
        sequencing: config.consensus.sequencing.name(),
        marker: config.marker,
        scan_start_height: config.scan_start_height,
        tip_height: archive.tip_height(),
    })
}

async fn inclusion<A: ArchiveApi + Send + 'static>(
    State(state): State<ArchiveState<A>>,
    Path(nullifier): Path<String>,
) -> impl IntoResponse {
    let nullifier = match parse_nullifier(&nullifier) {
        Ok(nullifier) => Nullifier(nullifier),
        Err(response) => return response,
    };
    let response = state.archive.lock().await.inclusion(nullifier);
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "nullifier is not in the archived history",
        )
            .into_response(),
    }
}

async fn range_non_inclusion<A: ArchiveApi + Send + 'static>(
    State(state): State<ArchiveState<A>>,
    Path((nullifier, anchor)): Path<(String, String)>,
) -> impl IntoResponse {
    let (nullifier, anchor) = match (parse_nullifier(&nullifier), parse_nullifier(&anchor)) {
        (Ok(nullifier), Ok(anchor)) => (Nullifier(nullifier), StateRoot(anchor)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    let response = state
        .archive
        .lock()
        .await
        .range_non_inclusion(nullifier, &anchor);
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "the anchor is not in this ledger's history, or there is no block to range over",
        )
            .into_response(),
    }
}

async fn range_non_inclusion_as_of<A: ArchiveApi + Send + 'static>(
    State(state): State<ArchiveState<A>>,
    Path((nullifier, anchor, end)): Path<(String, String, String)>,
) -> impl IntoResponse {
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
        .archive
        .lock()
        .await
        .range_non_inclusion_as_of(nullifier, &anchor, &end);
    match response {
        Some(response) => state.serve(&response, &response.root).await,
        None => (
            StatusCode::NOT_FOUND,
            "a root is not in this ledger's history, or the end precedes the anchor",
        )
            .into_response(),
    }
}

async fn consistency_roots<A: ArchiveApi + Send + 'static>(
    State(state): State<ArchiveState<A>>,
    Path((from, to)): Path<(String, String)>,
) -> impl IntoResponse {
    let (from, to) = match (parse_nullifier(&from), parse_nullifier(&to)) {
        (Ok(from), Ok(to)) => (StateRoot(from), StateRoot(to)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    match state
        .archive
        .lock()
        .await
        .root_consistency_between(&from, &to)
    {
        Some(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "one of the roots is not in this ledger's history, or the second precedes the first",
        )
            .into_response(),
    }
}
