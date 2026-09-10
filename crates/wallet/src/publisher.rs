//! HTTP client the wallet uses to reach a publisher's REST API (see
//! `glass_node::publisher::server`).

use crate::rpc::HttpClient;
use glass_core::transaction::Transaction;

/// A thin HTTP client for a publisher endpoint. Wraps the shared
/// [`HttpClient`] for construction/base-URL, but keeps its own request shapes
/// (`POST /tx`, JSON `/status`) and reject-with-body error.
#[derive(Debug, Clone)]
pub struct PublisherClient {
    http: HttpClient,
}

/// Status reported by a publisher's `/status` endpoint.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct PublisherStatus {
    /// Transactions accepted but not yet published to the DA layer.
    pub pending: usize,
    /// The publisher's uniqueness window `B`, in nullifier-bearing blocks.
    pub window_blocks: u32,
}

/// Errors talking to a publisher.
#[derive(Debug)]
pub enum ClientError {
    /// The HTTP request failed to send or the response could not be read.
    Http(reqwest::Error),
    /// The publisher rejected the transaction (with its status and message).
    Rejected { status: u16, message: String },
}

impl ClientError {
    /// Whether the publisher rejected the transaction with `409 Conflict` — the
    /// nullifier is already spent in the window or already queued, i.e. this
    /// exact sigil was already accepted (e.g. by a prior attempt whose response
    /// was lost). Idempotent callers can treat this as success.
    pub fn is_already_submitted(&self) -> bool {
        matches!(self, ClientError::Rejected { status: 409, .. })
    }

    /// Whether the publisher rejected the transaction with
    /// `422 Unprocessable Entity` — its anchor is older than the ledger's
    /// last `A` roots, so no block will ever accept it. The wallet must
    /// re-sign against a fresh root.
    pub fn is_stale_anchor(&self) -> bool {
        matches!(self, ClientError::Rejected { status: 422, .. })
    }

    /// Whether the publisher answered `503 Service Unavailable` — its ledger
    /// has never had the sigil's anchor, most likely because it has not
    /// scanned that block yet. The sigil is fine; resend it later.
    pub fn is_unknown_anchor(&self) -> bool {
        matches!(self, ClientError::Rejected { status: 503, .. })
    }
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Http(e) => write!(f, "publisher request failed: {e}"),
            ClientError::Rejected { message, .. } => {
                write!(f, "publisher rejected transaction: {message}")
            }
        }
    }
}

impl std::error::Error for ClientError {}

impl From<reqwest::Error> for ClientError {
    fn from(e: reqwest::Error) -> Self {
        ClientError::Http(e)
    }
}

impl PublisherClient {
    /// A client targeting `base_url`, e.g. `http://127.0.0.1:8080`.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            http: HttpClient::new(base_url),
        }
    }

    /// Submit a transaction to the publisher's `POST /tx` endpoint.
    pub async fn submit(&self, tx: &Transaction) -> Result<(), ClientError> {
        let res = self
            .http
            .client()
            .post(self.http.url("tx"))
            .header("content-type", "application/octet-stream")
            .body(tx.to_bytes())
            .send()
            .await?;
        if res.status().is_success() {
            Ok(())
        } else {
            let status = res.status().as_u16();
            Err(ClientError::Rejected {
                status,
                message: res.text().await.unwrap_or_default(),
            })
        }
    }

    /// Fetch the publisher's current status (`GET /status`).
    pub async fn status(&self) -> Result<PublisherStatus, ClientError> {
        let status = self
            .http
            .client()
            .get(self.http.url("status"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(status)
    }
}
