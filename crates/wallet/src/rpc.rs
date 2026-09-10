//! Shared HTTP client core for the read-only proof RPCs (the vRPC and the
//! archive).
//!
//! Both services expose the same shape — bincode-encoded, self-verifying proof
//! responses over `GET`, with `404` meaning "not held" — so their clients
//! ([`VrpcClient`](crate::vrpc::VrpcClient),
//! [`ArchiveClient`](glass_core::archive::ArchiveClient)) are thin wrappers
//! over one [`HttpClient`]: it owns the reqwest client, timeouts, and the
//! decode/`404`→`None` logic, and each wrapper just names its endpoints.

#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

use serde::de::DeserializeOwned;

use glass_core::ledger::SignedRoot;

/// Overall deadline for a request.
#[cfg(not(target_arch = "wasm32"))]
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Deadline for establishing the TCP/TLS connection.
#[cfg(not(target_arch = "wasm32"))]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Errors talking to a proof RPC (vRPC or archive).
#[derive(Debug)]
pub enum ClientError {
    /// The HTTP request failed to send or the response could not be read.
    Http(reqwest::Error),
    /// The RPC returned a non-success status.
    Status(u16),
    /// The response body was not a decodable RPC response.
    Malformed,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Http(e) => write!(f, "RPC request failed: {e}"),
            ClientError::Status(code) => write!(f, "RPC returned status {code}"),
            ClientError::Malformed => write!(f, "RPC returned a malformed response"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<reqwest::Error> for ClientError {
    fn from(e: reqwest::Error) -> Self {
        ClientError::Http(e)
    }
}

/// A thin HTTP client for a proof RPC endpoint: the reqwest client, its
/// timeouts, and the shared decode logic.
#[derive(Debug, Clone)]
pub struct HttpClient {
    base_url: String,
    http: reqwest::Client,
}

impl HttpClient {
    /// A client targeting `base_url`, e.g. `http://127.0.0.1:8090`.
    pub fn new(base_url: impl Into<String>) -> Self {
        let builder = reqwest::Client::builder();
        // Timeouts are a native reqwest feature; on wasm the browser's fetch
        // governs them.
        #[cfg(not(target_arch = "wasm32"))]
        let builder = builder
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT);
        let http = builder
            .build()
            .expect("reqwest client builds with valid timeouts");
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http,
        }
    }

    /// The underlying reqwest client, for callers whose request shape is beyond
    /// the GET helpers (e.g. the publisher's `POST /tx`).
    pub fn client(&self) -> &reqwest::Client {
        &self.http
    }

    /// The absolute URL for `path` under this client's base.
    pub fn url(&self, path: &str) -> String {
        format!("{}/{}", self.base_url, path)
    }

    async fn get_bytes(&self, path: &str) -> Result<Vec<u8>, ClientError> {
        let res = self.http.get(self.url(path)).send().await?;
        if !res.status().is_success() {
            return Err(ClientError::Status(res.status().as_u16()));
        }
        Ok(res.bytes().await?.to_vec())
    }

    /// `GET path` and decode a required, self-verifying response (one that never
    /// answers `404`).
    pub async fn get_one<T: DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        let bytes = self.get_bytes(path).await?;
        glass_core::wire::decode_exact(&bytes).ok_or(ClientError::Malformed)
    }

    /// `GET path` and decode an optional response; `404` → `Ok(None)` (the RPC
    /// does not hold it), any other non-success status is an error.
    pub async fn get_optional<T: DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<Option<T>, ClientError> {
        match self.get_bytes(path).await {
            Ok(bytes) => glass_core::wire::decode_exact(&bytes)
                .map(Some)
                .ok_or(ClientError::Malformed),
            Err(ClientError::Status(404)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Fetch the current validator-signed state root (`GET /root`). The caller
    /// should check [`SignedRoot::verify`] and that the validator is expected.
    pub async fn root(&self) -> Result<SignedRoot, ClientError> {
        self.get_one("root").await
    }
}
