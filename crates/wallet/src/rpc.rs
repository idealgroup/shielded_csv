//! Shared HTTP client core for the read-only proof RPCs (the vRPC and the
//! archive).
//!
//! Both services expose the same shape — bincode-encoded, self-verifying proof
//! responses over `GET`, with `404` meaning "not held" — so their clients
//! ([`VrpcClient`](crate::vrpc::VrpcClient),
//! [`ArchiveClient`](crate::archive::ArchiveClient)) are thin wrappers
//! over one [`HttpClient`]: it owns the reqwest client, timeouts, and the
//! decode/`404`→`None` logic, and each wrapper just names its endpoints.

use serde::{Deserialize, de::DeserializeOwned};

use crate::transport::{ReqwestTransport, SharedTransport, TransportError, UNBOUNDED};
use glass_core::claim::sigil::Nullifier;
use glass_core::ledger::{SignedRoot, StateRoot};

/// Errors talking to a proof RPC (vRPC or archive).
#[derive(Debug)]
pub enum ClientError {
    /// The HTTP request failed to send or the response could not be read.
    Http(TransportError),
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

impl From<TransportError> for ClientError {
    fn from(e: TransportError) -> Self {
        ClientError::Http(e)
    }
}

/// Where a sigil sits on the DA layer (`GET /publication/{nullifier}`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PublicationLocation {
    /// The transaction carrying the sigil's bundle, display hex.
    pub txid: String,
    pub height: u32,
    pub block_hash: String,
}

/// The publications of the block a ledger root came out of
/// (`GET /publications/{root}`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BlockPublications {
    pub height: u32,
    pub block_hash: String,
    /// The transactions carrying the block's bundles, display hex.
    pub txids: Vec<String>,
}

/// A thin HTTP client for a proof RPC endpoint: the transport, the base URL,
/// and the shared decode logic.
#[derive(Clone)]
pub struct HttpClient {
    base_url: String,
    transport: SharedTransport,
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

impl HttpClient {
    /// A client targeting `base_url`, e.g. `http://127.0.0.1:8090`, over the
    /// default [`ReqwestTransport`].
    pub fn new(base_url: impl Into<String>) -> Self {
        Self::with_transport(base_url, ReqwestTransport::shared())
    }

    /// A client targeting `base_url` over `transport`.
    pub fn with_transport(base_url: impl Into<String>, transport: SharedTransport) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            transport,
        }
    }

    pub fn transport(&self) -> &SharedTransport {
        &self.transport
    }

    /// The absolute URL for `path` under this client's base.
    pub fn url(&self, path: &str) -> String {
        format!("{}/{}", self.base_url, path)
    }

    async fn get_bytes(&self, path: &str) -> Result<Vec<u8>, ClientError> {
        let res = self.transport.get(&self.url(path), UNBOUNDED).await?;
        if !res.is_success() {
            return Err(ClientError::Status(res.status));
        }
        Ok(res.body)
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

    /// `GET path` and decode an optional JSON response; `404` → `Ok(None)`.
    pub async fn get_json_optional<T: DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<Option<T>, ClientError> {
        match self.get_bytes(path).await {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| ClientError::Malformed),
            Err(ClientError::Status(404)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Fetch the current validator-signed state root (`GET /root`). The caller
    /// should check [`SignedRoot::verify`] and that the validator is expected.
    pub async fn root(&self) -> Result<SignedRoot, ClientError> {
        self.get_one("root").await
    }

    /// Where the sigil with `nullifier` sits on the DA layer
    /// (`GET /publication/{hex}`); `Ok(None)` if the node has not indexed
    /// it (HTTP 404).
    pub async fn publication(
        &self,
        nullifier: &Nullifier,
    ) -> Result<Option<PublicationLocation>, ClientError> {
        self.get_json_optional(&format!("publication/{}", hex::encode(nullifier.0)))
            .await
    }

    /// The publications of the block whose commit produced `root`
    /// (`GET /publications/{root}`); `Ok(None)` if the node has not indexed
    /// it (HTTP 404).
    pub async fn publications_at(
        &self,
        root: &StateRoot,
    ) -> Result<Option<BlockPublications>, ClientError> {
        self.get_json_optional(&format!("publications/{}", hex::encode(root.digest())))
            .await
    }
}
