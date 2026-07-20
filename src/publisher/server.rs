//! The publisher's REST API.
//!
//! A wallet posts a wire-encoded [`Transaction`] to `POST /tx`; the handler
//! decodes it, checks the placeholder proof, and hands the sigil to
//! [`Publisher::submit`]. Publishing to the DA layer and ingesting scanned
//! blocks are driven separately (see the `publisher` binary), so the API layer
//! only needs shared access to the [`Publisher`].
//!
//! Routes:
//! - `GET  /health` — liveness probe.
//! - `GET  /status` — pending count and the uniqueness window.
//! - `POST /tx`     — submit a bincode-encoded [`Transaction`].

use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use serde::Serialize;
use tokio::sync::Mutex;

use crate::da::NullifierDa;
use crate::publisher::{Publisher, SubmitError};
use crate::transaction::Transaction;

/// Shared handle to the publisher backing the API.
pub type SharedPublisher<D> = Arc<Mutex<Publisher<D>>>;

/// Axum state: the shared publisher.
struct AppState<D: NullifierDa> {
    publisher: SharedPublisher<D>,
}

// Manual `Clone` so the state clones via its `Arc` without requiring `D: Clone`.
impl<D: NullifierDa> Clone for AppState<D> {
    fn clone(&self) -> Self {
        Self {
            publisher: self.publisher.clone(),
        }
    }
}

#[derive(Serialize)]
struct StatusResponse {
    pending: usize,
    window_blocks: u32,
}

/// Build the publisher API router over a shared [`Publisher`].
pub fn router<D>(publisher: SharedPublisher<D>) -> Router
where
    D: NullifierDa + Send + 'static,
    D::Handle: Send,
    D::Error: Send,
    D::Scanner: Send,
{
    Router::new()
        .route("/health", get(health))
        .route("/status", get(status::<D>))
        .route("/tx", post(submit_tx::<D>))
        .with_state(AppState { publisher })
}

/// Bind `addr` and serve the publisher API until the process exits.
pub async fn serve<D>(publisher: SharedPublisher<D>, addr: &str) -> std::io::Result<()>
where
    D: NullifierDa + Send + 'static,
    D::Handle: Send,
    D::Error: Send,
    D::Scanner: Send,
{
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(publisher)).await
}

async fn health() -> &'static str {
    "OK"
}

async fn status<D>(State(state): State<AppState<D>>) -> impl IntoResponse
where
    D: NullifierDa,
{
    let publisher = state.publisher.lock().await;
    Json(StatusResponse {
        pending: publisher.pending(),
        window_blocks: publisher.config().window_blocks,
    })
}

async fn submit_tx<D>(State(state): State<AppState<D>>, body: Bytes) -> impl IntoResponse
where
    D: NullifierDa,
{
    let tx = match Transaction::from_bytes(&body) {
        Ok(tx) => tx,
        Err(_) => return (StatusCode::BAD_REQUEST, "malformed transaction").into_response(),
    };
    if !tx.proof.verify() {
        return (StatusCode::BAD_REQUEST, "invalid proof").into_response();
    }

    let mut publisher = state.publisher.lock().await;
    // Check the attached vRPC uniqueness proof (a no-op unless a trusted
    // validator is configured) before queuing.
    if let Err(e) = publisher.verify_uniqueness(&tx) {
        return (submit_error_status(e), submit_error_message(e)).into_response();
    }
    match publisher.submit(tx.sigil) {
        Ok(()) => (StatusCode::OK, "accepted").into_response(),
        Err(e) => (submit_error_status(e), submit_error_message(e)).into_response(),
    }
}

/// HTTP status for a rejected submission.
fn submit_error_status(e: SubmitError) -> StatusCode {
    match e {
        SubmitError::InvalidSignature
        | SubmitError::MissingUniquenessProof
        | SubmitError::InvalidUniquenessProof => StatusCode::BAD_REQUEST,
        SubmitError::Spent | SubmitError::AlreadyQueued => StatusCode::CONFLICT,
    }
}

/// Human-readable reason for a rejected submission.
fn submit_error_message(e: SubmitError) -> &'static str {
    match e {
        SubmitError::InvalidSignature => "invalid sigil signature",
        SubmitError::Spent => "nullifier already spent within the uniqueness window",
        SubmitError::AlreadyQueued => "nullifier already waiting in the publisher queue",
        SubmitError::MissingUniquenessProof => "missing required vRPC uniqueness proof",
        SubmitError::InvalidUniquenessProof => "invalid vRPC uniqueness proof",
    }
}
