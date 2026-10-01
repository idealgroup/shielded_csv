//! The vRPC's read-only REST API.
//!
//! Ingesting scanned DA blocks into the ledger is driven separately (by the
//! `node` binary), so the API layer only needs shared read access to the
//! [`VrpcService`].
//!
//! Routes:
//! - `GET /health`                 — liveness probe.
//! - `GET /status`                 — window, tip height, validator key (JSON).
//! - `GET /root`                   — the validator-signed [`SignedRoot`](glass_core::ledger::SignedRoot) (bincode).
//! - `GET /non-inclusion/{hex}`    — a [`NonInclusionResponse`](glass_core::vrpc::NonInclusionResponse) for a nullifier
//!   given as 64 hex chars (bincode).
//! - `GET /non-inclusion-range/{hex}/{anchor}` — a
//!   [`RangeNonInclusionResponse`](glass_core::vrpc::RangeNonInclusionResponse) tiling
//!   history from the account anchor root `anchor` (hex) to the tip
//!   (bincode); 404 if the anchor is unknown or an older hop is pruned.
//! - `GET /non-inclusion-range/{hex}/{anchor}/{end}` — the same, ending at
//!   the root `end` (hex) and verifying under it.
//! - `GET /inclusion/{hex}`        — an [`InclusionResponse`](glass_core::vrpc::InclusionResponse) proving the
//!   nullifier's sigil was accepted, within the retained blocks (bincode);
//!   404 past them (fall back to an archive).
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
    response::IntoResponse,
    routing::get,
};
use serde::Serialize;
use tokio::sync::Mutex;

use crate::publications::PublicationIndex;
use crate::rpc::{OCTET_STREAM, parse_nullifier};
use glass_core::claim::sigil::Nullifier;
use glass_core::ledger::{SigilStore, StateRoot};
use glass_core::vrpc::VrpcService;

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
/// shape (pruned `Vrpc` or `FullVrpc`), and the node's publication index.
pub fn router<S>(vrpc: Arc<Mutex<VrpcService<S>>>, index: PublicationIndex) -> Router
where
    S: SigilStore + Send + 'static,
{
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status::<S>))
        .route("/root", get(root::<S>))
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
        .with_state(vrpc)
        .merge(index.router())
        .layer(crate::rpc::cors())
}

/// Bind `addr` and serve the vRPC API until the process exits.
pub async fn serve<S>(
    vrpc: Arc<Mutex<VrpcService<S>>>,
    index: PublicationIndex,
    addr: &str,
) -> std::io::Result<()>
where
    S: SigilStore + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(vrpc, index)).await
}

async fn health() -> &'static str {
    "OK"
}

async fn status<S>(State(vrpc): State<Arc<Mutex<VrpcService<S>>>>) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let vrpc = vrpc.lock().await;
    Json(StatusResponse {
        window_blocks: vrpc.window_blocks(),
        tip_height: vrpc.tip_height(),
        validator: hex::encode(vrpc.validator_pubkey().serialize()),
    })
}

async fn root<S>(State(vrpc): State<Arc<Mutex<VrpcService<S>>>>) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let signed = vrpc.lock().await.signed_root();
    ([OCTET_STREAM], glass_core::wire::encode(&signed))
}

async fn non_inclusion<S>(
    State(vrpc): State<Arc<Mutex<VrpcService<S>>>>,
    Path(nullifier): Path<String>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let nullifier = match parse_nullifier(&nullifier) {
        Ok(nullifier) => Nullifier(nullifier),
        Err(response) => return response,
    };
    let response = vrpc.lock().await.non_inclusion(nullifier);
    ([OCTET_STREAM], response.to_bytes()).into_response()
}

async fn range_non_inclusion<S>(
    State(vrpc): State<Arc<Mutex<VrpcService<S>>>>,
    Path((nullifier, anchor)): Path<(String, String)>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let (nullifier, anchor) = match (parse_nullifier(&nullifier), parse_nullifier(&anchor)) {
        (Ok(nullifier), Ok(anchor)) => (Nullifier(nullifier), StateRoot(anchor)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    match vrpc.lock().await.range_non_inclusion(nullifier, &anchor) {
        Some(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "the anchor is not in this ledger's history, there is no block to range over, or an \
             older hop is pruned beyond retention (try an archive)",
        )
            .into_response(),
    }
}

async fn range_non_inclusion_as_of<S>(
    State(vrpc): State<Arc<Mutex<VrpcService<S>>>>,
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
    match vrpc
        .lock()
        .await
        .range_non_inclusion_as_of(nullifier, &anchor, &end)
    {
        Some(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "a root is not in this ledger's history, the end precedes the anchor, or an older \
             hop is pruned beyond retention (try an archive)",
        )
            .into_response(),
    }
}

async fn inclusion<S>(
    State(vrpc): State<Arc<Mutex<VrpcService<S>>>>,
    Path(nullifier): Path<String>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let nullifier = match parse_nullifier(&nullifier) {
        Ok(nullifier) => Nullifier(nullifier),
        Err(response) => return response,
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

async fn consistency_roots<S>(
    State(vrpc): State<Arc<Mutex<VrpcService<S>>>>,
    Path((from, to)): Path<(String, String)>,
) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let (from, to) = match (parse_nullifier(&from), parse_nullifier(&to)) {
        (Ok(from), Ok(to)) => (StateRoot(from), StateRoot(to)),
        (Err(response), _) | (_, Err(response)) => return response,
    };
    match vrpc.lock().await.root_consistency_between(&from, &to) {
        Some(response) => ([OCTET_STREAM], response.to_bytes()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "one of the roots is not in this ledger's history, or the second precedes the first \
             (try an archive)",
        )
            .into_response(),
    }
}
