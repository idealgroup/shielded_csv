//! The publisher's REST API.
//!
//! A wallet posts a wire-encoded [`Transaction`] to `POST /tx`; the handler
//! decodes it, checks the placeholder proof, and hands the sigil to
//! [`Publisher::submit`]. Publishing to the DA layer and ingesting scanned
//! blocks are driven separately (by the `node` binary), so the API layer
//! only needs shared access to the [`Publisher`].
//!
//! Routes:
//! - `GET  /health` — liveness probe.
//! - `GET  /status` — pending count, the consensus and the DA marker.
//! - `POST /tx`     — submit a bincode-encoded [`Transaction`]; answers its
//!   64-byte receipt.

use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use serde::Serialize;
use tokio::sync::Mutex;

use crate::da::NullifierDa;
use crate::publisher::{Publisher, SubmitError};
use glass_core::ledger::{Pruned, SigilStore};
use glass_core::transaction::Transaction;

/// Shared handle to the publisher backing the API. Generic over the ledger
/// shape so a node can serve a publisher over a shared full ledger.
pub type SharedPublisher<D, S = Pruned> = Arc<Mutex<Publisher<D, S>>>;

/// Axum state: the shared publisher.
struct AppState<D: NullifierDa, S: SigilStore> {
    publisher: SharedPublisher<D, S>,
}

// Manual `Clone` so the state clones via its `Arc` without requiring `D: Clone`.
impl<D: NullifierDa, S: SigilStore> Clone for AppState<D, S> {
    fn clone(&self) -> Self {
        Self {
            publisher: self.publisher.clone(),
        }
    }
}

#[derive(Serialize)]
struct StatusResponse {
    consensus_version: u32,
    pending: usize,
    uniqueness_window: u32,
    max_anchor_age: u32,
    /// The sequencing mode: `"l1"` or `"validator"`.
    sequencing: &'static str,
    marker: &'static str,
    scan_start_height: Option<u32>,
}

/// Build the publisher API router over a shared [`Publisher`].
pub fn router<D, S>(publisher: SharedPublisher<D, S>) -> Router
where
    D: NullifierDa + Send + 'static,
    D::Handle: Send,
    D::Error: Send,
    D::Scanner: Send,
    S: SigilStore + Send + 'static,
{
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status::<D, S>))
        .route("/tx", post(submit_tx::<D, S>))
        .with_state(AppState { publisher })
        .layer(crate::rpc::timeout())
        .layer(crate::rpc::cors())
}

/// Bind `addr` and serve the publisher API until the process exits.
pub async fn serve<D, S>(publisher: SharedPublisher<D, S>, addr: &str) -> std::io::Result<()>
where
    D: NullifierDa + Send + 'static,
    D::Handle: Send,
    D::Error: Send,
    D::Scanner: Send,
    S: SigilStore + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind(addr).await?;
    crate::rpc::serve(listener, router(publisher)).await
}

async fn health() -> &'static str {
    "OK"
}

async fn status<D, S>(State(state): State<AppState<D, S>>) -> impl IntoResponse
where
    D: NullifierDa,
    S: SigilStore,
{
    let publisher = state.publisher.lock().await;
    let config = *publisher.validator().lock().unwrap().config();
    Json(StatusResponse {
        consensus_version: config.consensus.version,
        pending: publisher.pending(),
        uniqueness_window: config.consensus.uniqueness_window,
        max_anchor_age: config.consensus.max_anchor_age,
        sequencing: config.consensus.sequencing.name(),
        marker: config.marker,
        scan_start_height: config.scan_start_height,
    })
}

async fn submit_tx<D, S>(State(state): State<AppState<D, S>>, body: Bytes) -> impl IntoResponse
where
    D: NullifierDa,
    S: SigilStore,
{
    let tx = match Transaction::from_bytes(&body) {
        Ok(tx) => tx,
        Err(_) => return (StatusCode::BAD_REQUEST, "malformed transaction").into_response(),
    };
    if !tx.proof.verify() {
        return (StatusCode::BAD_REQUEST, "invalid proof").into_response();
    }

    let mut publisher = state.publisher.lock().await;
    match publisher.submit(tx.sigil) {
        Ok(receipt) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/octet-stream")],
            receipt.0.serialize().to_vec(),
        )
            .into_response(),
        Err(e) => (submit_error_status(e), submit_error_message(e)).into_response(),
    }
}

/// HTTP status for a rejected submission.
fn submit_error_status(e: SubmitError) -> StatusCode {
    match e {
        SubmitError::InvalidSignature => StatusCode::BAD_REQUEST,
        SubmitError::UnknownAnchor => StatusCode::SERVICE_UNAVAILABLE,
        SubmitError::StaleAnchor => StatusCode::UNPROCESSABLE_ENTITY,
        SubmitError::Spent | SubmitError::Conflict => StatusCode::CONFLICT,
        SubmitError::Backlogged => StatusCode::TOO_MANY_REQUESTS,
    }
}

/// Human-readable reason for a rejected submission.
fn submit_error_message(e: SubmitError) -> &'static str {
    match e {
        SubmitError::InvalidSignature => "invalid sigil signature",
        SubmitError::UnknownAnchor => {
            "behind: sigil anchor is not a root this publisher has seen yet; resend once it has \
             caught up"
        }
        SubmitError::StaleAnchor => "stale: sigil anchor is older than the ledger's last A roots",
        SubmitError::Spent => "in-ledger: nullifier already spent within the uniqueness window",
        SubmitError::Conflict => {
            "conflict: a different sigil under this nullifier is queued or in flight"
        }
        SubmitError::Backlogged => {
            "backlogged: the queue is too long for this anchor to stay admissible; resend later"
        }
    }
}
