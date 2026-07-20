//! HTTP client the wallet uses to reach a publisher's REST API (see
//! [`crate::publisher::server`]).

use std::time::Duration;

use crate::transaction::Transaction;

/// Overall deadline for a publisher request; a hung publisher fails here rather
/// than blocking the CLI forever.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Deadline for establishing the TCP/TLS connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A thin HTTP client for a publisher endpoint.
#[derive(Debug, Clone)]
pub struct PublisherClient {
    base_url: String,
    http: reqwest::Client,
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
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .expect("reqwest client builds with valid timeouts");
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http,
        }
    }

    /// Submit a transaction to the publisher's `POST /tx` endpoint.
    pub async fn submit(&self, tx: &Transaction) -> Result<(), ClientError> {
        let res = self
            .http
            .post(format!("{}/tx", self.base_url))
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
            .get(format!("{}/status", self.base_url))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(status)
    }
}
