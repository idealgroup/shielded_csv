//! The archive's read-only REST API.
//!
//! Ingesting scanned DA blocks into the archival ledger is driven separately
//! (see the `archive` binary), so the API layer only needs shared read access
//! to the [`Archive`].
//!
//! Routes:
//! - `GET /health`          — liveness probe.
//! - `GET /status`          — tip height, history size, validator key (JSON).
//! - `GET /root`            — the validator-signed [`SignedRoot`](crate::ledger::SignedRoot) (bincode).
//! - `GET /inclusion/{hex}` — an [`ArchiveInclusionResponse`](crate::archive::ArchiveInclusionResponse)
//!   for a nullifier given as 64 hex chars (bincode); 404 if never accepted.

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

use crate::archive::Archive;

/// Shared handle to the archive backing the API.
pub type SharedArchive = Arc<Mutex<Archive>>;

#[derive(Serialize)]
struct StatusResponse {
    /// Last ingested DA height, or `null` before the first block.
    tip_height: Option<u32>,
    /// The validator's x-only public key (hex) — clients pin roots to this.
    validator: String,
}

/// Build the archive API router over a shared [`Archive`].
pub fn router(archive: SharedArchive) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status))
        .route("/root", get(root))
        .route("/inclusion/{nullifier}", get(inclusion))
        .with_state(archive)
}

/// Bind `addr` and serve the archive API until the process exits.
pub async fn serve(archive: SharedArchive, addr: &str) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(archive)).await
}

async fn health() -> &'static str {
    "OK"
}

async fn status(State(archive): State<SharedArchive>) -> impl IntoResponse {
    let archive = archive.lock().await;
    Json(StatusResponse {
        tip_height: archive.tip_height(),
        validator: hex::encode(archive.validator_pubkey().serialize()),
    })
}

/// Bincode content-type for the binary proof/root endpoints.
const OCTET_STREAM: (header::HeaderName, &str) = (header::CONTENT_TYPE, "application/octet-stream");

async fn root(State(archive): State<SharedArchive>) -> impl IntoResponse {
    let signed = archive.lock().await.signed_root();
    let bytes = bincode::serde::encode_to_vec(signed, bincode::config::standard())
        .expect("signed root serialises");
    ([OCTET_STREAM], bytes)
}

async fn inclusion(
    State(archive): State<SharedArchive>,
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

/// Parse a 32-byte nullifier from its 64-char hex path segment.
fn parse_nullifier(s: &str) -> Option<[u8; 32]> {
    hex::decode(s).ok()?.try_into().ok()
}
