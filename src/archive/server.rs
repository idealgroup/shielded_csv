//! The archive's read-only REST API.
//!
//! Ingesting scanned DA blocks into the archival ledger is driven separately
//! (by the `node` binary), so the API layer only needs shared read access to
//! an [`ArchiveApi`] provider.
//!
//! Routes:
//! - `GET /health`          — liveness probe.
//! - `GET /status`          — tip height and validator key (JSON).
//! - `GET /root`            — the validator-signed [`SignedRoot`](crate::ledger::SignedRoot) (bincode).
//! - `GET /inclusion/{hex}` — an [`ArchiveInclusionResponse`](crate::archive::ArchiveInclusionResponse)
//!   for a nullifier given as 64 hex chars (bincode); 404 if never accepted.
//! - `GET /non-inclusion/{hex}/{height}` — a historical non-inclusion proof.
//! - `GET /non-inclusion-range/{hex}/{from}/{to}` — a range non-inclusion proof
//!   tiling the SMT-history leaf range `[from, to]` (bincode).
//! - `GET /consistency/{from}/{to}` — a root-consistency proof over any gap.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use serde::Serialize;
use tokio::sync::Mutex;

use crate::archive::{Archive, ArchiveApi};

/// Shared handle to the (standalone) archive backing the API.
pub type SharedArchive = Arc<Mutex<Archive>>;

#[derive(Serialize)]
struct StatusResponse {
    /// Last ingested DA height, or `null` before the first block.
    tip_height: Option<u32>,
    /// The validator's x-only public key (hex) — clients pin roots to this.
    validator: String,
}

/// Build the archive API router over any shared [`ArchiveApi`] provider —
/// a standalone [`Archive`] or a [`FullVrpc`](crate::vrpc::FullVrpc).
pub fn router<A: ArchiveApi + Send + 'static>(archive: Arc<Mutex<A>>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status::<A>))
        .route("/root", get(root::<A>))
        .route("/inclusion/{nullifier}", get(inclusion::<A>))
        .route(
            "/non-inclusion/{nullifier}/{height}",
            get(historical_non_inclusion::<A>),
        )
        .route(
            "/non-inclusion-range/{nullifier}/{from}/{to}",
            get(range_non_inclusion::<A>),
        )
        .route("/consistency/{from}/{to}", get(consistency::<A>))
        .with_state(archive)
}

/// Bind `addr` and serve the archive API until the process exits.
pub async fn serve<A: ArchiveApi + Send + 'static>(
    archive: Arc<Mutex<A>>,
    addr: &str,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(archive)).await
}

async fn health() -> &'static str {
    "OK"
}

async fn status<A: ArchiveApi + Send + 'static>(
    State(archive): State<Arc<Mutex<A>>>,
) -> impl IntoResponse {
    let archive = archive.lock().await;
    Json(StatusResponse {
        tip_height: archive.tip_height(),
        validator: hex::encode(archive.validator_pubkey().serialize()),
    })
}

/// Bincode content-type for the binary proof/root endpoints.
const OCTET_STREAM: (header::HeaderName, &str) = (header::CONTENT_TYPE, "application/octet-stream");

async fn root<A: ArchiveApi + Send + 'static>(
    State(archive): State<Arc<Mutex<A>>>,
) -> impl IntoResponse {
    let signed = archive.lock().await.signed_root();
    let bytes = bincode::serde::encode_to_vec(signed, bincode::config::standard())
        .expect("signed root serialises");
    ([OCTET_STREAM], bytes)
}

async fn inclusion<A: ArchiveApi + Send + 'static>(
    State(archive): State<Arc<Mutex<A>>>,
    Path(nullifier): Path<String>,
) -> impl IntoResponse {
    let nullifier = match parse_nullifier(&nullifier) {
        Some(nullifier) => nullifier,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                "nullifier must be 64 hex chars (32 bytes)",
            )
                .into_response();
        }
    };
    match archive.lock().await.inclusion(nullifier) {
        Some(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "nullifier is not in the archived history",
        )
            .into_response(),
    }
}

async fn historical_non_inclusion<A: ArchiveApi + Send + 'static>(
    State(archive): State<Arc<Mutex<A>>>,
    Path((nullifier, height)): Path<(String, u32)>,
) -> impl IntoResponse {
    let nullifier = match parse_nullifier(&nullifier) {
        Some(n) => n,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                "nullifier must be 64 hex chars (32 bytes)",
            )
                .into_response();
        }
    };
    match archive
        .lock()
        .await
        .historical_non_inclusion(nullifier, height)
    {
        Some(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "no nullifier-bearing block at that height",
        )
            .into_response(),
    }
}

async fn range_non_inclusion<A: ArchiveApi + Send + 'static>(
    State(archive): State<Arc<Mutex<A>>>,
    Path((nullifier, from, to)): Path<(String, u64, u64)>,
) -> impl IntoResponse {
    let nullifier = match parse_nullifier(&nullifier) {
        Some(n) => n,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                "nullifier must be 64 hex chars (32 bytes)",
            )
                .into_response();
        }
    };
    match archive
        .lock()
        .await
        .range_non_inclusion(nullifier, from, to)
    {
        Some(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        None => (StatusCode::NOT_FOUND, "range is empty or out of range").into_response(),
    }
}

async fn consistency<A: ArchiveApi + Send + 'static>(
    State(archive): State<Arc<Mutex<A>>>,
    Path((from, to)): Path<(u64, u64)>,
) -> impl IntoResponse {
    match archive.lock().await.root_consistency(from, to) {
        Some(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        None => (StatusCode::NOT_FOUND, "consistency range is empty").into_response(),
    }
}

/// Parse a 32-byte nullifier from its 64-char hex path segment.
fn parse_nullifier(s: &str) -> Option<[u8; 32]> {
    hex::decode(s).ok()?.try_into().ok()
}
