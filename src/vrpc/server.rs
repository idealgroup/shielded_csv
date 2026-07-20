//! The vRPC's read-only REST API.
//!
//! Ingesting scanned DA blocks into the pruned ledger is driven separately (see
//! the `vrpc` binary), so the API layer only needs shared read access to the
//! [`Vrpc`].
//!
//! Routes:
//! - `GET /health`                 — liveness probe.
//! - `GET /status`                 — window, tip height, validator key (JSON).
//! - `GET /root`                   — the validator-signed [`SignedRoot`](crate::ledger::SignedRoot) (bincode).
//! - `GET /non-inclusion/{hex}`    — a [`NonInclusionResponse`](crate::vrpc::NonInclusionResponse) for a nullifier
//!   given as 64 hex chars (bincode).
//! - `GET /inclusion/{hex}`        — an [`InclusionResponse`](crate::vrpc::InclusionResponse) proving the
//!   nullifier IS in the window (bincode); 404 if it is not.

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

use crate::vrpc::Vrpc;

/// Shared handle to the vRPC backing the API.
pub type SharedVrpc = Arc<Mutex<Vrpc>>;

#[derive(Serialize)]
struct StatusResponse {
    /// The non-inclusion window `B'` served, in nullifier-bearing blocks.
    window_blocks: u32,
    /// Last ingested DA height, or `null` before the first block.
    tip_height: Option<u32>,
    /// The validator's x-only public key (hex) — clients pin roots to this.
    validator: String,
}

/// Build the vRPC API router over a shared [`Vrpc`].
pub fn router(vrpc: SharedVrpc) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status))
        .route("/root", get(root))
        .route("/non-inclusion/{nullifier}", get(non_inclusion))
        .route("/inclusion/{nullifier}", get(inclusion))
        .with_state(vrpc)
}

/// Bind `addr` and serve the vRPC API until the process exits.
pub async fn serve(vrpc: SharedVrpc, addr: &str) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(vrpc)).await
}

async fn health() -> &'static str {
    "OK"
}

async fn status(State(vrpc): State<SharedVrpc>) -> impl IntoResponse {
    let vrpc = vrpc.lock().await;
    Json(StatusResponse {
        window_blocks: vrpc.window_blocks(),
        tip_height: vrpc.tip_height(),
        validator: hex::encode(vrpc.validator_pubkey().serialize()),
    })
}

/// Bincode content-type for the binary proof/root endpoints.
const OCTET_STREAM: (header::HeaderName, &str) = (header::CONTENT_TYPE, "application/octet-stream");

async fn root(State(vrpc): State<SharedVrpc>) -> impl IntoResponse {
    let signed = vrpc.lock().await.signed_root();
    let bytes = bincode::serde::encode_to_vec(signed, bincode::config::standard())
        .expect("signed root serialises");
    ([OCTET_STREAM], bytes)
}

async fn non_inclusion(
    State(vrpc): State<SharedVrpc>,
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
    let response = vrpc.lock().await.non_inclusion(nullifier);
    ([OCTET_STREAM], response.to_bytes()).into_response()
}

async fn inclusion(
    State(vrpc): State<SharedVrpc>,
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
    match vrpc.lock().await.inclusion(nullifier) {
        Some(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "nullifier is not in the retained window",
        )
            .into_response(),
    }
}

/// Parse a 32-byte nullifier from its 64-char hex path segment.
fn parse_nullifier(s: &str) -> Option<[u8; 32]> {
    hex::decode(s).ok()?.try_into().ok()
}
