//! The vRPC's read-only REST API.
//!
//! Ingesting scanned DA blocks into the ledger is driven separately (by the
//! `node` binary), so the API layer only needs shared read access to the
//! [`VrpcService`].
//!
//! Routes:
//! - `GET /health`                 — liveness probe.
//! - `GET /status`                 — window, tip height, validator key (JSON).
//! - `GET /root`                   — the validator-signed [`SignedRoot`](crate::ledger::SignedRoot) (bincode).
//! - `GET /non-inclusion/{hex}`    — a [`NonInclusionResponse`](crate::vrpc::NonInclusionResponse) for a nullifier
//!   given as 64 hex chars (bincode).
//! - `GET /non-inclusion/{hex}/{height}` — a
//!   [`HistoricalNonInclusionResponse`](crate::vrpc::HistoricalNonInclusionResponse) as of a past
//!   nullifier-bearing block (bincode); 404 if unavailable.
//! - `GET /non-inclusion-range/{hex}/{from}/{to}` — a
//!   [`RangeNonInclusionResponse`](crate::vrpc::RangeNonInclusionResponse) tiling
//!   the SMT-history leaf range `[from, to]` (bincode); 404 if pruned.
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

use crate::ledger::{Ledger, LedgerState, WindowQueries};
use crate::vrpc::VrpcService;

#[derive(Serialize)]
struct StatusResponse {
    /// The consensus uniqueness window `B`, in nullifier-bearing blocks.
    window_blocks: u32,
    /// Last ingested DA height, or `null` before the first block.
    tip_height: Option<u32>,
    /// The validator's x-only public key (hex) — clients pin roots to this.
    validator: String,
}

/// Build the vRPC API router over a shared [`VrpcService`] of either ledger
/// shape (pruned `Vrpc` or `FullVrpc`).
pub fn router<S>(vrpc: Arc<Mutex<VrpcService<S>>>) -> Router
where
    S: LedgerState + Send + 'static,
    Ledger<S>: WindowQueries,
{
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status::<S>))
        .route("/root", get(root::<S>))
        .route("/non-inclusion/{nullifier}", get(non_inclusion::<S>))
        .route(
            "/non-inclusion/{nullifier}/{height}",
            get(historical_non_inclusion::<S>),
        )
        .route(
            "/non-inclusion-range/{nullifier}/{from}/{to}",
            get(range_non_inclusion::<S>),
        )
        .route("/inclusion/{nullifier}", get(inclusion::<S>))
        .route("/consistency/{from}/{to}", get(consistency::<S>))
        .with_state(vrpc)
}

/// Bind `addr` and serve the vRPC API until the process exits.
pub async fn serve<S>(vrpc: Arc<Mutex<VrpcService<S>>>, addr: &str) -> std::io::Result<()>
where
    S: LedgerState + Send + 'static,
    Ledger<S>: WindowQueries,
{
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(vrpc)).await
}

async fn health() -> &'static str {
    "OK"
}

async fn status<S>(State(vrpc): State<Arc<Mutex<VrpcService<S>>>>) -> impl IntoResponse
where
    S: LedgerState + Send + 'static,
    Ledger<S>: WindowQueries,
{
    let vrpc = vrpc.lock().await;
    Json(StatusResponse {
        window_blocks: vrpc.window_blocks(),
        tip_height: vrpc.tip_height(),
        validator: hex::encode(vrpc.validator_pubkey().serialize()),
    })
}

/// Bincode content-type for the binary proof/root endpoints.
const OCTET_STREAM: (header::HeaderName, &str) = (header::CONTENT_TYPE, "application/octet-stream");

async fn root<S>(State(vrpc): State<Arc<Mutex<VrpcService<S>>>>) -> impl IntoResponse
where
    S: LedgerState + Send + 'static,
    Ledger<S>: WindowQueries,
{
    let signed = vrpc.lock().await.signed_root();
    let bytes = bincode::serde::encode_to_vec(signed, bincode::config::standard())
        .expect("signed root serialises");
    ([OCTET_STREAM], bytes)
}

async fn non_inclusion<S>(
    State(vrpc): State<Arc<Mutex<VrpcService<S>>>>,
    Path(nullifier): Path<String>,
) -> impl IntoResponse
where
    S: LedgerState + Send + 'static,
    Ledger<S>: WindowQueries,
{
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

async fn historical_non_inclusion<S>(
    State(vrpc): State<Arc<Mutex<VrpcService<S>>>>,
    Path((nullifier, height)): Path<(String, u32)>,
) -> impl IntoResponse
where
    S: LedgerState + Send + 'static,
    Ledger<S>: WindowQueries,
{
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
    match vrpc
        .lock()
        .await
        .historical_non_inclusion(nullifier, height)
    {
        Some(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "no nullifier-bearing block at that height within retention",
        )
            .into_response(),
    }
}

async fn range_non_inclusion<S>(
    State(vrpc): State<Arc<Mutex<VrpcService<S>>>>,
    Path((nullifier, from, to)): Path<(String, u64, u64)>,
) -> impl IntoResponse
where
    S: LedgerState + Send + 'static,
    Ledger<S>: WindowQueries,
{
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
    match vrpc.lock().await.range_non_inclusion(nullifier, from, to) {
        Some(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "range is empty or an older hop is pruned beyond retention (try an archive)",
        )
            .into_response(),
    }
}

async fn inclusion<S>(
    State(vrpc): State<Arc<Mutex<VrpcService<S>>>>,
    Path(nullifier): Path<String>,
) -> impl IntoResponse
where
    S: LedgerState + Send + 'static,
    Ledger<S>: WindowQueries,
{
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

async fn consistency<S>(
    State(vrpc): State<Arc<Mutex<VrpcService<S>>>>,
    Path((from, to)): Path<(u64, u64)>,
) -> impl IntoResponse
where
    S: LedgerState + Send + 'static,
    Ledger<S>: WindowQueries,
{
    match vrpc.lock().await.root_consistency(from, to) {
        Some(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "consistency range is empty or pruned beyond retention (try an archive)",
        )
            .into_response(),
    }
}

/// Parse a 32-byte nullifier from its 64-char hex path segment.
fn parse_nullifier(s: &str) -> Option<[u8; 32]> {
    hex::decode(s).ok()?.try_into().ok()
}
