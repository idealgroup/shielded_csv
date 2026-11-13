//! HTTP client for the bridge, which takes withdrawal claims and pays them
//! (`glass_node::bridge`); building the claim and checking the
//! acknowledgement belong to the wallet.

use serde::Deserialize;

use crate::rpc::HttpClient;
use crate::transport::{Response, SharedTransport, TransportError};
use glass_core::claim::sigil::Signature;
use glass_core::claim::withdrawal::{ScriptType, WithdrawalClaim, WithdrawalPolicy};
use glass_core::hash::Digest;
use glass_core::resource::id::PublicKey;
use glass_core::resource::value::Value;
use glass_core::wire;

/// Most of a bridge's response the wallet reads. A bridge is configured, not
/// named by a peer, but a wrong URL must not make the wallet buffer an
/// endless body either.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// The bridge at one URL.
#[derive(Debug, Clone)]
pub struct BridgeClient {
    http: HttpClient,
}

/// What `GET /status` says about the bridge: its key and what it pays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeStatus {
    /// The key acknowledgements are signed with.
    pub bridge: PublicKey,
    pub depth: u32,
    pub policy: WithdrawalPolicy,
}

/// A recorded payout: what the L1 transaction the demo bridge does not make
/// would carry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
pub struct Payout {
    /// The withdrawal key, hex.
    pub key: String,
    /// The `scriptPubKey` paid, hex.
    pub script: String,
    pub value: u64,
    /// The coin's time, hex.
    pub anchor: String,
    /// The DA block carrying the sigil's block, and its confirmations when
    /// the payout was recorded.
    pub height: u32,
    pub confirmations: u32,
    pub recorded_at: u64,
}

/// Where the bridge says a claim stands.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ClaimState {
    Acknowledged,
    Paid { payout: Payout },
    Expired,
    Rejected { reason: String },
}

/// A claim acknowledged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acknowledged {
    pub key: Digest,
    pub acknowledgement: Signature,
    /// False when the bridge already held the claim.
    pub new: bool,
    pub state: ClaimState,
}

/// A claim's record at the bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimRecord {
    pub key: Digest,
    pub acknowledgement: Signature,
    pub received_at: u64,
    pub state: ClaimState,
}

/// A bridge request that failed.
#[derive(Debug)]
pub enum ClientError {
    Http(TransportError),
    /// The bridge refused the claim (`422`), or answered another error.
    Rejected {
        status: u16,
        message: String,
    },
    Malformed,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(e) => write!(f, "bridge request failed: {e}"),
            Self::Rejected {
                status: 422,
                message,
            } => write!(f, "the bridge refused the claim: {message}"),
            Self::Rejected { status, message } => write!(f, "bridge returned {status}: {message}"),
            Self::Malformed => write!(f, "bridge returned a malformed response"),
        }
    }
}
impl std::error::Error for ClientError {}
impl From<TransportError> for ClientError {
    fn from(e: TransportError) -> Self {
        Self::Http(e)
    }
}

const REJECTION_CHARS: usize = 200;

fn body(response: Response) -> Result<Vec<u8>, ClientError> {
    if response.is_success() {
        Ok(response.body)
    } else {
        Err(ClientError::Rejected {
            status: response.status,
            message: String::from_utf8_lossy(&response.body)
                .chars()
                .filter(|c| !c.is_control())
                .take(REJECTION_CHARS)
                .collect(),
        })
    }
}

fn digest(s: &str) -> Result<Digest, ClientError> {
    hex::decode(s)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or(ClientError::Malformed)
}

fn signature(s: &str) -> Result<Signature, ClientError> {
    hex::decode(s)
        .ok()
        .and_then(|b| secp256k1::schnorr::Signature::from_slice(&b).ok())
        .map(Signature)
        .ok_or(ClientError::Malformed)
}

#[derive(Deserialize)]
struct WireAcknowledged {
    key: String,
    acknowledgement: String,
    new: bool,
    #[serde(flatten)]
    state: ClaimState,
}

#[derive(Deserialize)]
struct WireRecord {
    key: String,
    acknowledgement: String,
    received_at: u64,
    #[serde(flatten)]
    state: ClaimState,
}

#[derive(Deserialize)]
struct WireStatus {
    bridge: String,
    depth: u32,
    scripts: Vec<String>,
    min_value: u64,
}

impl BridgeClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            http: HttpClient::new(base_url),
        }
    }

    pub fn with_transport(base_url: impl Into<String>, transport: SharedTransport) -> Self {
        Self {
            http: HttpClient::with_transport(base_url, transport),
        }
    }

    /// The bridge's key and policy.
    pub async fn status(&self) -> Result<BridgeStatus, ClientError> {
        let response = self
            .http
            .transport()
            .get(&self.http.url("status"), MAX_RESPONSE_BYTES)
            .await?;
        let status: WireStatus =
            serde_json::from_slice(&body(response)?).map_err(|_| ClientError::Malformed)?;
        Ok(BridgeStatus {
            bridge: PublicKey::from_bytes(digest(&status.bridge)?)
                .map_err(|_| ClientError::Malformed)?,
            depth: status.depth,
            policy: WithdrawalPolicy {
                scripts: status
                    .scripts
                    .iter()
                    .map(|name| name.parse::<ScriptType>())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| ClientError::Malformed)?,
                min_value: Value(status.min_value),
            },
        })
    }

    /// Submit `claim`. The bridge verifies it and answers with its
    /// acknowledgement, the same one for a claim it already holds.
    pub async fn submit(&self, claim: &WithdrawalClaim) -> Result<Acknowledged, ClientError> {
        let response = self
            .http
            .transport()
            .post(
                &self.http.url("claims"),
                "application/octet-stream",
                wire::encode(claim),
                MAX_RESPONSE_BYTES,
            )
            .await?;
        let acknowledged: WireAcknowledged =
            serde_json::from_slice(&body(response)?).map_err(|_| ClientError::Malformed)?;
        Ok(Acknowledged {
            key: digest(&acknowledged.key)?,
            acknowledgement: signature(&acknowledged.acknowledgement)?,
            new: acknowledged.new,
            state: acknowledged.state,
        })
    }

    /// The claim with withdrawal key `key`; `None` if the bridge holds none.
    pub async fn claim(&self, key: &Digest) -> Result<Option<ClaimRecord>, ClientError> {
        let response = self
            .http
            .transport()
            .get(
                &self.http.url(&format!("claims/{}", hex::encode(key))),
                MAX_RESPONSE_BYTES,
            )
            .await?;
        if response.status == 404 {
            return Ok(None);
        }
        let record: WireRecord =
            serde_json::from_slice(&body(response)?).map_err(|_| ClientError::Malformed)?;
        Ok(Some(ClaimRecord {
            key: digest(&record.key)?,
            acknowledgement: signature(&record.acknowledgement)?,
            received_at: record.received_at,
            state: record.state,
        }))
    }
}
