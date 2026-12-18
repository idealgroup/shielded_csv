//! Shared HTTP client core for the read-only proof RPCs (the vRPC and the
//! archive).
//!
//! Both services expose the same shape — bincode-encoded, hash-only proof
//! responses over `GET`, with `404` meaning "not held" — so their clients
//! ([`VrpcClient`](crate::vrpc::VrpcClient),
//! [`ArchiveClient`](crate::archive::ArchiveClient)) are thin wrappers
//! over one [`HttpClient`]: it owns the reqwest client, timeouts, and the
//! decode/`404`→`None` logic, and each wrapper just names its endpoints.

use serde::{Deserialize, de::DeserializeOwned};

use crate::transport::{ReqwestTransport, SharedTransport, TransportError};
use shielded_csv_core::claim::sigil::Nullifier;
use shielded_csv_core::claim::sigil::list::Entry;
use shielded_csv_core::ledger::StateRoot;
use shielded_csv_core::ledger::accumulator::HistoryExtension;
use shielded_csv_core::parameters::{Consensus, ConsensusMismatch};
use shielded_csv_core::validator::AttestedResponse;
use shielded_csv_core::vrpc::{
    LandingResponse, ListResponse, RootConsistencyResponse, SightingResponse,
};

/// Errors talking to a proof RPC (vRPC or archive).
#[derive(Debug)]
pub enum ClientError {
    /// The HTTP request failed to send or the response could not be read.
    Http(TransportError),
    /// The RPC returned a non-success status.
    Status(u16),
    /// The response body was not a decodable RPC response.
    Malformed,
    /// The RPC serves proofs under another consensus than the wallet's:
    /// they are over another network's history.
    OtherConsensus(Box<ConsensusMismatch>),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Http(e) => write!(f, "RPC request failed: {e}"),
            ClientError::Status(code) => write!(f, "RPC returned status {code}"),
            ClientError::Malformed => write!(f, "RPC returned a malformed response"),
            ClientError::OtherConsensus(e) => write!(f, "this wallet runs {e}"),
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

/// A service's answer to a request for a consistency proof of bounded span
/// ([`HttpClient::root_consistency_within`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundedConsistency {
    Proof(HistoryExtension),
    /// A root is not in the service's history (another service may have it).
    Unknown,
    /// The roots are further apart than the bound asked for.
    TooFar,
}

/// The most a proof service may answer with. A range proof grows with the
/// gap it covers, about 3 KB a tile, one tile per `B` blocks, so this holds
/// about 5,500 tiles. A catch-up takes its lifetime range in pages well
/// inside that (`RANGE_PAGE_TILES` in the service). A range that has to end
/// at a service's tip in one response, as the proof that a stale pending
/// sigil is dead and the check that the wallet is not an older copy of its
/// account do, is refused past this (see "Client root-update" in
/// `docs/wallet.md`).
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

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
        let res = self
            .transport
            .get(&self.url(path), MAX_RESPONSE_BYTES)
            .await?;
        if !res.is_success() {
            return Err(ClientError::Status(res.status));
        }
        Ok(res.body)
    }

    /// `GET path` and decode a required response (one that never
    /// answers `404`).
    pub async fn get_one<T: DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        let bytes = self.get_bytes(path).await?;
        shielded_csv_core::wire::decode_exact(&bytes).ok_or(ClientError::Malformed)
    }

    /// `GET path` and decode an optional response; `404` → `Ok(None)` (the RPC
    /// does not hold it), any other non-success status is an error.
    pub async fn get_optional<T: DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<Option<T>, ClientError> {
        match self.get_bytes(path).await {
            Ok(bytes) => shielded_csv_core::wire::decode_exact(&bytes)
                .map(Some)
                .ok_or(ClientError::Malformed),
            Err(ClientError::Status(404)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `GET path` and decode a required proof response, refused if the RPC
    /// serves it under another consensus than `consensus`.
    pub async fn get_attested<T: DeserializeOwned>(
        &self,
        path: &str,
        consensus: &Consensus,
    ) -> Result<AttestedResponse<T>, ClientError> {
        same_consensus(consensus, self.get_one(path).await?)
    }

    /// `GET path` and decode an optional proof response, as
    /// [`Self::get_optional`], refused if the RPC serves it under another
    /// consensus than `consensus`.
    pub async fn get_attested_optional<T: DeserializeOwned>(
        &self,
        path: &str,
        consensus: &Consensus,
    ) -> Result<Option<AttestedResponse<T>>, ClientError> {
        self.get_optional(path)
            .await?
            .map(|response| same_consensus(consensus, response))
            .transpose()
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

    /// A root-consistency proof from `from` to `to` if they are at most
    /// `max_leaves` blocks apart (`GET
    /// /consistency-roots/{from}/{to}?max_leaves=`). The service refuses a
    /// longer one (`422`) instead of sending it, so a caller that only
    /// accepts a short extension never has to receive a long one: a proof
    /// carries a hash for every block between its roots.
    pub async fn root_consistency_within(
        &self,
        from: &StateRoot,
        to: &StateRoot,
        max_leaves: u64,
    ) -> Result<BoundedConsistency, ClientError> {
        let path = format!(
            "consistency-roots/{}/{}?max_leaves={max_leaves}",
            hex::encode(from.digest()),
            hex::encode(to.digest()),
        );
        match self.get_optional::<RootConsistencyResponse>(&path).await {
            Ok(Some(response)) => Ok(BoundedConsistency::Proof(response.proof)),
            Ok(None) => Ok(BoundedConsistency::Unknown),
            Err(ClientError::Status(422)) => Ok(BoundedConsistency::TooFar),
            Err(e) => Err(e),
        }
    }

    pub async fn publication_at(
        &self,
        nullifier: &Nullifier,
        root: Option<&StateRoot>,
    ) -> Result<Option<PublicationLocation>, ClientError> {
        match root {
            Some(root) => {
                self.get_json_optional(&format!(
                    "publication/{}?root={}",
                    hex::encode(nullifier.0),
                    hex::encode(root.digest()),
                ))
                .await
            }
            None => self.publication(nullifier).await,
        }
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

    /// The window leaf holding `nullifier` as of the block at history
    /// `ordinal`, the block opened under the root `end`
    /// (`GET /window/{hex}/{ordinal}/{end}`); `Ok(None)` where the service
    /// has no such block under `end` (HTTP 404), with the validator's
    /// signature of `end` if the service relays one. The response verifies
    /// via [`SightingResponse::verify`].
    pub async fn window_sighting(
        &self,
        nullifier: &Nullifier,
        ordinal: u64,
        end: &StateRoot,
        consensus: &Consensus,
    ) -> Result<Option<AttestedResponse<SightingResponse>>, ClientError> {
        let path = format!(
            "window/{}/{ordinal}/{}",
            hex::encode(nullifier.0),
            hex::encode(end.digest())
        );
        self.get_attested_optional(&path, consensus).await
    }

    /// Where the pair `entry` first landed under `nullifier` after the root
    /// `after` (`GET /landing/{hex}/{d}/{t}/{after}`); `Ok(None)` while it
    /// has not landed there (HTTP 404), and [`ClientError::Status`] `410`
    /// where the service no longer keeps a block after `after`. The
    /// response verifies via [`LandingResponse::verify`].
    pub async fn landing(
        &self,
        nullifier: &Nullifier,
        entry: &Entry,
        after: &StateRoot,
        consensus: &Consensus,
    ) -> Result<Option<AttestedResponse<LandingResponse>>, ClientError> {
        let path = format!(
            "landing/{}/{}/{}/{}",
            hex::encode(nullifier.0),
            hex::encode(entry.d),
            hex::encode(entry.t),
            hex::encode(after.digest())
        );
        self.get_attested_optional(&path, consensus).await
    }

    /// `nullifier`'s list entries in every block from history `first` to
    /// the tip (`GET /list/{hex}/{first}`); `Ok(None)` unless the service
    /// retains every block from `first` (HTTP 404). The response verifies
    /// via [`ListResponse::verify`] (`docs/shielded-csv-sigil-mac.md` §4).
    pub async fn list(
        &self,
        nullifier: &Nullifier,
        first: u64,
        consensus: &Consensus,
    ) -> Result<Option<ListResponse>, ClientError> {
        let path = format!("list/{}/{first}", hex::encode(nullifier.0));
        let attested = self.get_attested_optional(&path, consensus).await?;
        Ok(attested.map(|attested| attested.response))
    }
}

/// `response`, refused if its node serves it under another consensus than
/// `ours`.
fn same_consensus<T>(
    ours: &Consensus,
    response: AttestedResponse<T>,
) -> Result<AttestedResponse<T>, ClientError> {
    ours.same_as(&response.consensus)
        .map_err(ClientError::OtherConsensus)?;
    Ok(response)
}

/// How much of a service's own words the wallet keeps or shows: a refusal's
/// body, or the reason a signed-for answer carries beside what is signed. A
/// service's own refusals are a line, and the endpoint may be any URL a
/// configuration or a payment request names, so whatever else it answers is
/// not kept whole.
pub(crate) const SERVICE_TEXT_CHARS: usize = 200;

/// `text` as the wallet keeps or shows a service's words: without control
/// characters (a terminal escape, say), and no longer than
/// [`SERVICE_TEXT_CHARS`].
pub(crate) fn service_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(SERVICE_TEXT_CHARS)
        .collect()
}

/// [`service_text`] of a response body.
pub(crate) fn service_body(body: &[u8]) -> String {
    service_text(&String::from_utf8_lossy(body))
}
