//! The validator's REST API: root attestation, and nothing else.
//!
//! The one service that holds the root-signing key. It signs a root a client
//! names only if this node's own ledger has had it
//! ([`ValidatorKey::attest`]), so a client can fetch proofs from any vRPC or
//! archive and have the root they verify under attested here.
//!
//! Routes:
//! - `GET /health`      — liveness probe.
//! - `GET /status`      — the validator key (JSON).
//! - `GET /root/{root}` — a [`SignedRoot`](glass_core::validator::SignedRoot)
//!   over the root given as 64 hex chars (bincode); 404 if this ledger has
//!   not had it.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use serde::Serialize;

use crate::archive::SharedArchive;
use crate::rpc::{OCTET_STREAM, parse_root};
use glass_core::ledger::{Archival, Pruned, SharedLedger, StateRoot};
use glass_core::validator::{SignedRoot, ValidatorKey};

/// The ledger a validator attests from: whichever one the node runs.
#[derive(Clone)]
pub enum ValidatorLedger {
    Pruned(SharedLedger<Pruned>),
    Full(SharedLedger<Archival>),
    Archive(SharedArchive),
}

impl ValidatorLedger {
    async fn attest(&self, key: &ValidatorKey, root: &StateRoot) -> Option<SignedRoot> {
        match self {
            Self::Pruned(ledger) => key.attest(&ledger.lock().unwrap(), root),
            Self::Full(ledger) => key.attest(&ledger.lock().unwrap(), root),
            Self::Archive(archive) => key.attest(archive.lock().await.ledger(), root),
        }
    }
}

#[derive(Serialize)]
struct StatusResponse {
    /// The validator's x-only public key (hex) — clients pin roots to this.
    validator: String,
}

type Shared = Arc<(ValidatorKey, ValidatorLedger)>;

/// Build the validator API router over the node's ledger.
pub fn router(key: ValidatorKey, ledger: ValidatorLedger) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status))
        .route("/root/{root}", get(root))
        .with_state(Arc::new((key, ledger)))
        .layer(crate::rpc::timeout())
        .layer(crate::rpc::cors())
}

/// Bind `addr` and serve the validator API until the process exits.
pub async fn serve(key: ValidatorKey, ledger: ValidatorLedger, addr: &str) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(key, ledger)).await
}

async fn health() -> &'static str {
    "OK"
}

async fn status(State(shared): State<Shared>) -> impl IntoResponse {
    Json(StatusResponse {
        validator: hex::encode(shared.0.public().serialize()),
    })
}

async fn root(State(shared): State<Shared>, Path(root): Path<String>) -> impl IntoResponse {
    let root = match parse_root(&root) {
        Ok(root) => StateRoot(root),
        Err(response) => return response,
    };
    match shared.1.attest(&shared.0, &root).await {
        Some(signed) => ([OCTET_STREAM], glass_core::wire::encode(&signed)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "the root is not in this validator's history; it may not have reached it yet",
        )
            .into_response(),
    }
}
