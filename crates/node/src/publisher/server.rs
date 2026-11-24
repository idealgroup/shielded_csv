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
    /// The root of the ledger sigils are admitted against, in hex: a sigil
    /// is accepted if its anchor is among this ledger's last `A` roots.
    root: String,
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
    let (config, root) = {
        let ledger = publisher.validator().lock().unwrap();
        (*ledger.config(), ledger.root())
    };
    Json(StatusResponse {
        consensus_version: config.consensus.version,
        pending: publisher.pending(),
        uniqueness_window: config.consensus.uniqueness_window,
        max_anchor_age: config.consensus.max_anchor_age,
        sequencing: config.consensus.sequencing.name(),
        marker: config.marker,
        scan_start_height: config.scan_start_height,
        root: hex::encode(root.digest()),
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
        SubmitError::PersistenceRequired => StatusCode::INSUFFICIENT_STORAGE,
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
        SubmitError::PersistenceRequired => {
            "persistence-required: ephemeral validator signed-history capacity is exhausted; configure durable publisher storage without discarding signed state"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::da::memory::MemoryDa;
    use crate::publisher::PublisherConfig;
    use glass_core::ledger::{Ledger, LedgerConfig, share};
    use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE, Sequencing};
    use glass_core::testing::{sigil, test_publisher, test_validator};
    use glass_core::transaction::TxProof;

    async fn submit(
        publisher: &SharedPublisher<MemoryDa>,
        transaction: &Transaction,
    ) -> (StatusCode, Vec<u8>) {
        let response = submit_tx(
            State(AppState {
                publisher: publisher.clone(),
            }),
            Bytes::from(transaction.to_bytes()),
        )
        .await
        .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        (status, body.to_vec())
    }

    #[tokio::test]
    async fn ephemeral_capacity_has_a_permanent_http_error_without_revoking_admissions() {
        let config = PublisherConfig {
            max_bundle_size: 1,
            max_queue: 10,
            uniqueness_window: 200,
            max_anchor_age: MAX_ANCHOR_AGE,
        };
        let ledger = Ledger::<Pruned>::new(LedgerConfig {
            consensus: Consensus::new(MAX_ANCHOR_AGE, 200).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().public()),
            ..LedgerConfig::new(200)
        });
        let mut publisher =
            Publisher::with_ledger(MemoryDa::default(), config, None, share(ledger))
                .sequencing_with(test_validator());
        publisher.history_limit = crate::publisher::history_cost(1, 1);
        let shared = Arc::new(Mutex::new(publisher));
        let admitted = Transaction::new(sigil(1), TxProof);
        let refused = Transaction::new(sigil(2), TxProof);
        let receipt = submit(&shared, &admitted).await;
        assert_eq!(receipt.0, StatusCode::OK);
        assert_eq!(receipt.1.len(), 64);
        assert_eq!(submit(&shared, &admitted).await, receipt);
        let (status, reason) = submit(&shared, &refused).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(
            reason,
            submit_error_message(SubmitError::PersistenceRequired).as_bytes()
        );
        {
            let mut publisher = shared.lock().await;
            assert_eq!(publisher.queue, vec![admitted.sigil]);
            assert_eq!(publisher.sequence().unwrap().sigils, vec![admitted.sigil]);
        }
        let spent = submit(&shared, &admitted).await;
        assert_eq!(spent.0, StatusCode::CONFLICT);
        assert!(spent.1.starts_with(b"in-ledger:"));
        assert_eq!(
            submit(&shared, &refused).await.0,
            StatusCode::INSUFFICIENT_STORAGE,
            "sequencing cannot free signed history, so resend later is not useful"
        );

        let mut transient = Publisher::new(MemoryDa::default(), config, test_publisher());
        transient.config.max_queue = 0;
        let (status, reason) = submit(&Arc::new(Mutex::new(transient)), &refused).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(reason.starts_with(b"backlogged:"));
    }
}
