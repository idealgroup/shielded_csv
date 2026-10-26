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
//! - `GET /root/{root}` — a [`RootAttestation`]: the
//!   [`SignedRoot`](glass_core::validator::SignedRoot) over the root given as
//!   64 hex chars, with this ledger's consensus and DA marker (bincode); 404
//!   if this ledger has not had it.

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
use glass_core::ledger::{Archival, Ledger, Pruned, SharedLedger, SigilStore, StateRoot};
use glass_core::validator::{RootAttestation, ValidatorKey};

/// The ledger a validator attests from: whichever one the node runs.
#[derive(Clone)]
pub enum ValidatorLedger {
    Pruned(SharedLedger<Pruned>),
    Full(SharedLedger<Archival>),
    Archive(SharedArchive),
}

impl ValidatorLedger {
    async fn attest(&self, key: &ValidatorKey, root: &StateRoot) -> Option<RootAttestation> {
        match self {
            Self::Pruned(ledger) => attest(key, &ledger.lock().unwrap(), root),
            Self::Full(ledger) => attest(key, &ledger.lock().unwrap(), root),
            Self::Archive(archive) => attest(key, archive.lock().await.ledger(), root),
        }
    }
}

fn attest<S: SigilStore>(
    key: &ValidatorKey,
    ledger: &Ledger<S>,
    root: &StateRoot,
) -> Option<RootAttestation> {
    key.attest(ledger, root).map(|signed| RootAttestation {
        signed,
        consensus: ledger.config().consensus,
        marker: ledger.config().marker.into(),
    })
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
        Some(attestation) => {
            ([OCTET_STREAM], glass_core::wire::encode(&attestation)).into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            "the root is not in this validator's history; it may not have reached it yet",
        )
            .into_response(),
    }
}
