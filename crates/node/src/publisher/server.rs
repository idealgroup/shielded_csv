//! The publisher's REST API.
//!
//! A wallet posts a wire-encoded [`Transaction`] to `POST /tx`; the handler
//! decodes it, checks the placeholder proof, and hands the sigil to
//! [`Publisher::submit`]. Publishing to the DA layer and ingesting scanned
//! blocks are driven separately (by the `node` binary), so the API layer
//! only needs shared access to the [`Publisher`]. Admitting a sigil reads
//! the ledger and writes the queue to disk, and `/status` reads the ledger,
//! so both hold the publisher off the async runtime
//! ([`crate::rpc::holding`]).
//!
//! Routes:
//! - `GET  /health` — liveness probe.
//! - `GET  /status` — pending count, the consensus and the DA marker.
//! - `POST /tx`     — submit a bincode-encoded [`Transaction`]; answers its
//!   receipt's bytes ([`shielded_csv_core::claim::sigil::Receipt::to_bytes`]): 64
//!   under L1 sequencing, 1,637 under validator sequencing.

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
use crate::rpc::holding;
use shielded_csv_core::ledger::{Pruned, SigilStore};
use shielded_csv_core::transaction::Transaction;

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
    D: NullifierDa + Send + 'static,
    D::Handle: Send,
    D::Error: Send,
    D::Scanner: Send,
    S: SigilStore + Send + 'static,
{
    let (config, root, pending) = holding(&state.publisher, |publisher| {
        let ledger = publisher.validator().lock().unwrap();
        (*ledger.config(), ledger.root(), publisher.pending())
    })
    .await;
    Json(StatusResponse {
        consensus_version: config.consensus.version,
        pending,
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
    D: NullifierDa + Send + 'static,
    D::Handle: Send,
    D::Error: Send,
    D::Scanner: Send,
    S: SigilStore + Send + 'static,
{
    let tx = match Transaction::from_bytes(&body) {
        Ok(tx) => tx,
        Err(_) => return (StatusCode::BAD_REQUEST, "malformed transaction").into_response(),
    };
    if !tx.proof.verify() {
        return (StatusCode::BAD_REQUEST, "invalid proof").into_response();
    }

    match holding(&state.publisher, move |publisher| {
        publisher.submit(tx.sigil)
    })
    .await
    {
        Ok(receipt) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/octet-stream")],
            receipt.to_bytes(),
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
        SubmitError::Landed => StatusCode::CONFLICT,
        SubmitError::Backlogged => StatusCode::TOO_MANY_REQUESTS,
        SubmitError::PersistenceRequired => StatusCode::INSUFFICIENT_STORAGE,
        SubmitError::NoReceipt => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// Human-readable reason for a rejected submission.
fn submit_error_message(e: SubmitError) -> &'static str {
    match e {
        SubmitError::InvalidSignature => "invalid sigil signature",
        SubmitError::UnknownAnchor => {
            "behind: sigil anchor is past this publisher's ledger; resend once it has caught up"
        }
        SubmitError::StaleAnchor => "stale: sigil anchor is older than the ledger's last A roots",
        SubmitError::Landed => "in-ledger: this sigil is already in the ledger",
        SubmitError::Backlogged => {
            "backlogged: the queue is too long for this anchor to stay admissible; resend later"
        }
        SubmitError::PersistenceRequired => {
            "persistence-required: ephemeral validator signed-history capacity is exhausted; configure durable publisher storage without discarding signed state"
        }
        SubmitError::NoReceipt => {
            "no-receipt: the validator signs no more receipts (its receipt leaves are used up or \
             their store failed); nothing was queued"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::da::memory::MemoryDa;
    use crate::publisher::PublisherConfig;
    use shielded_csv_core::ledger::{Ledger, LedgerConfig, share};
    use shielded_csv_core::parameters::{Consensus, MAX_ANCHOR_AGE, Sequencing};
    use shielded_csv_core::testing::{sigil, test_publisher, test_validator};
    use shielded_csv_core::transaction::TxProof;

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
        let body = axum::body::to_bytes(response.into_body(), 4096)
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
            validator: Some(test_validator().service_key()),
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
        assert_eq!(receipt.1.len(), shielded_csv_core::xmss::Signature::LEN);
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
        let landed = submit(&shared, &admitted).await;
        assert_eq!(landed.0, StatusCode::CONFLICT);
        assert!(landed.1.starts_with(b"in-ledger:"));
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

    /// Under validator sequencing `POST /tx` answers the validator's
    /// 1,637-byte receipt. Once its receipt leaves are used up, a new pair
    /// is refused with `no-receipt` and nothing is queued, while a repeated
    /// pair keeps its receipt and the queued sigils still sequence into a
    /// signed block.
    #[tokio::test]
    async fn receipt_exhaustion_refuses_new_pairs_while_blocks_still_sign() {
        let config = PublisherConfig {
            max_bundle_size: 1000,
            max_queue: 1000,
            uniqueness_window: 200,
            max_anchor_age: MAX_ANCHOR_AGE,
        };
        let ledger = Ledger::<Pruned>::new(LedgerConfig {
            consensus: Consensus::new(MAX_ANCHOR_AGE, 200).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(200)
        });
        let publisher = Publisher::with_ledger(MemoryDa::default(), config, None, share(ledger))
            .sequencing_with(test_validator());
        let shared = Arc::new(Mutex::new(publisher));
        let duties = test_validator().duties();
        let leaves = u128::from(duties.receipts.end - duties.receipts.start);
        let first = submit(&shared, &Transaction::new(sigil(1), TxProof)).await;
        assert_eq!(first.0, StatusCode::OK);
        for i in 2..=leaves {
            let (status, _) = submit(&shared, &Transaction::new(sigil(i), TxProof)).await;
            assert_eq!(status, StatusCode::OK);
        }
        let over = Transaction::new(sigil(leaves + 1), TxProof);
        let (status, reason) = submit(&shared, &over).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            reason,
            submit_error_message(SubmitError::NoReceipt).as_bytes()
        );
        assert_eq!(
            submit(&shared, &Transaction::new(sigil(1), TxProof)).await,
            first
        );
        let mut publisher = shared.lock().await;
        assert!(!publisher.queue.contains(&over.sigil));
        let block = publisher.sequence().unwrap();
        assert_eq!(block.sigils.len() as u128, leaves);
        assert!(!block.sigils.contains(&over.sigil));
    }

    /// Admitting a sigil and `/status` wait for the ledger, and write the
    /// queue, off the runtime's threads. With the ledger held, as it is
    /// while a block is committed, and a single runtime thread, the route
    /// is asked; `/health` is still answered, where a handler that took the
    /// ledger itself would have the only thread stopped. Once the ledger
    /// comes free, the request is served. Each route has a publisher and a
    /// held ledger of its own: the two wait for the same publisher, so asked
    /// together only the first would get as far as the ledger. `/health` is
    /// probed only once the handler holds the publisher, so it is waiting
    /// for the ledger and not merely yet to start.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn submissions_do_not_stop_the_runtime_while_the_ledger_is_held() {
        for route in ["/status", "/tx"] {
            let config = PublisherConfig {
                max_bundle_size: 1,
                max_queue: 10,
                uniqueness_window: 200,
                max_anchor_age: MAX_ANCHOR_AGE,
            };
            let publisher = Publisher::new(MemoryDa::default(), config, test_publisher());
            let ledger = publisher.validator().clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let publisher = Arc::new(Mutex::new(publisher));
            tokio::spawn(crate::rpc::serve(listener, router(publisher.clone())));

            let (let_go, held_until) = std::sync::mpsc::channel::<()>();
            let (holding, held) = tokio::sync::oneshot::channel();
            let holder = std::thread::spawn(move || {
                let _ledger = ledger.lock().unwrap();
                holding.send(()).unwrap();
                let _ = held_until.recv();
            });
            held.await.unwrap();

            let client = reqwest::Client::new();
            let request = match route {
                "/status" => client.get(format!("{base}/status")),
                _ => client
                    .post(format!("{base}/tx"))
                    .body(Transaction::new(sigil(1), TxProof).to_bytes()),
            };
            let asked =
                tokio::spawn(async move { request.send().await.unwrap().status().as_u16() });
            // Wait, off the runtime's threads, until the handler has the
            // publisher: from then on it can only be waiting for the ledger.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while publisher.try_lock().is_ok() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{route}: the handler never took the publisher"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(!asked.is_finished(), "{route}");
            let answer = crate::testing::health(&base)
                .unwrap_or_else(|| panic!("{route}: no answer while the ledger is held"));
            assert!(answer.starts_with("HTTP/1.1 200"), "{route}: {answer}");

            let_go.send(()).unwrap();
            holder.join().unwrap();
            assert_eq!(asked.await.unwrap(), 200, "{route}");
        }
    }
}
