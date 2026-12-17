//! HTTP client the wallet uses to reach a publisher's REST API (see
//! `shielded_csv_node::publisher::server`).

use crate::rpc::HttpClient;
use crate::transport::{SharedTransport, TransportError};
use shielded_csv_core::claim::sigil::Receipt;
use shielded_csv_core::transaction::Transaction;

/// The most a publisher may answer with: a receipt signature or a short JSON
/// status.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// A thin HTTP client for a publisher endpoint. Wraps the shared
/// [`HttpClient`] for construction/base-URL, but keeps its own request shapes
/// (`POST /tx`, JSON `/status`) and reject-with-body error.
#[derive(Debug, Clone)]
pub struct PublisherClient {
    http: HttpClient,
}

/// Status reported by a publisher's `/status` endpoint.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PublisherStatus {
    /// The publisher's consensus version.
    pub consensus_version: u32,
    /// Transactions accepted but not yet published to the DA layer.
    pub pending: usize,
    /// The publisher's uniqueness window `B`, in nullifier-bearing blocks.
    pub uniqueness_window: u32,
    /// The publisher's maximum anchor age `A`, in nullifier-bearing blocks.
    pub max_anchor_age: u32,
    /// The publisher's sequencing mode; absent from a node that predates
    /// it, which runs L1 sequencing.
    #[serde(default)]
    pub sequencing: shielded_csv_core::parameters::Sequencing,
    /// The root of the ledger the publisher admits sigils against, in hex;
    /// absent from a node that predates it. It is the publisher's word, not
    /// evidence: a wallet uses it only to choose among roots it holds
    /// attested ([`Self::root`]).
    #[serde(default)]
    pub root: Option<String>,
}

impl PublisherStatus {
    /// The root the publisher reports, if it reports a well-formed one.
    pub fn root(&self) -> Option<shielded_csv_core::ledger::StateRoot> {
        let mut digest = [0u8; 32];
        hex::decode_to_slice(self.root.as_deref()?, &mut digest).ok()?;
        Some(shielded_csv_core::ledger::StateRoot(digest))
    }
}

/// Errors talking to a publisher.
#[derive(Debug)]
pub enum ClientError {
    /// The HTTP request failed to send or the response could not be read.
    Http(TransportError),
    /// The publisher rejected the transaction, with its status and a short
    /// printable prefix of its message ([`crate::rpc::service_text`]): the
    /// codes a refusal is told by open the message.
    Rejected { status: u16, message: String },
    /// The response body was not what the endpoint returns: the status JSON,
    /// or a 64-byte receipt.
    Malformed,
}

impl ClientError {
    /// Whether the publisher answered `409 in-ledger`: the nullifier is
    /// already spent for the next block: by this sigil, landed after an
    /// attempt whose answer was lost, or by another copy of the wallet's.
    /// A `409 conflict` is not this: see [`Self::is_conflict`].
    pub fn is_in_ledger(&self) -> bool {
        matches!(self, ClientError::Rejected { status: 409, message } if message.starts_with("in-ledger"))
    }

    /// Whether the publisher answered `409 conflict`: it holds a different
    /// sigil under this nullifier, queued or in flight — e.g. one signed by an
    /// older copy of the keyfile.
    pub fn is_conflict(&self) -> bool {
        matches!(self, ClientError::Rejected { status: 409, message } if message.starts_with("conflict"))
    }

    /// Whether the publisher answered `429 backlogged`: too many bundles are
    /// ahead for the sigil's anchor to stay admissible. Resend it later.
    pub fn is_backlogged(&self) -> bool {
        matches!(self, ClientError::Rejected { status: 429, .. })
    }

    /// Whether an ephemeral publisher requires operator action to retain more
    /// signed history. This is permanent capacity exhaustion, not retryable
    /// congestion; the wallet keeps its pending signed transaction.
    pub fn is_persistence_required(&self) -> bool {
        matches!(self, ClientError::Rejected { status: 507, message } if message.starts_with("persistence-required"))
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
            ClientError::Malformed => write!(f, "publisher returned a malformed response"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<TransportError> for ClientError {
    fn from(e: TransportError) -> Self {
        ClientError::Http(e)
    }
}

/// A publisher's refusal: its status and what is kept of its body.
fn rejected(response: &crate::transport::Response) -> ClientError {
    ClientError::Rejected {
        status: response.status,
        message: crate::rpc::service_body(&response.body),
    }
}

impl PublisherClient {
    /// A client targeting `base_url`, e.g. `http://127.0.0.1:8080`.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            http: HttpClient::new(base_url),
        }
    }

    /// A client targeting `base_url` over `transport`.
    pub fn with_transport(base_url: impl Into<String>, transport: SharedTransport) -> Self {
        Self {
            http: HttpClient::with_transport(base_url, transport),
        }
    }

    /// Submit a transaction to the publisher's `POST /tx` endpoint, returning
    /// its receipt ([`Receipt::from_bytes`]): a signature promising the
    /// sigil will be ingested, by the publisher under L1 sequencing and the
    /// validator's service key under validator sequencing. The caller verifies it against
    /// [`Network::pinned_publisher`](crate::service::Network::pinned_publisher).
    pub async fn submit(&self, tx: &Transaction) -> Result<Receipt, ClientError> {
        let res = self
            .http
            .transport()
            .post(
                &self.http.url("tx"),
                "application/octet-stream",
                tx.to_bytes(),
                MAX_RESPONSE_BYTES,
            )
            .await?;
        if res.is_success() {
            Receipt::from_bytes(&res.body).ok_or(ClientError::Malformed)
        } else {
            Err(rejected(&res))
        }
    }

    /// Fetch the publisher's current status (`GET /status`).
    pub async fn status(&self) -> Result<PublisherStatus, ClientError> {
        let res = self
            .http
            .transport()
            .get(&self.http.url("status"), MAX_RESPONSE_BYTES)
            .await?;
        if !res.is_success() {
            return Err(rejected(&res));
        }
        serde_json::from_slice(&res.body).map_err(|_| ClientError::Malformed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refusal keeps a short prefix of the body, without control
    /// characters (a terminal escape, say); the code it opens with still
    /// tells it.
    #[test]
    fn a_refusal_keeps_a_short_printable_prefix_of_the_body() {
        let refused = rejected(&crate::transport::Response {
            status: 409,
            body: [b"in-ledger\x1b[2J\n".as_slice(), &[b'x'; 60_000]].concat(),
            date: None,
        });
        assert!(refused.is_in_ledger());
        let ClientError::Rejected { message, .. } = &refused else {
            panic!("a 409 is a refusal");
        };
        assert!(message.starts_with("in-ledger[2Jxxx"));
        assert_eq!(message.chars().count(), crate::rpc::SERVICE_TEXT_CHARS);
    }

    #[test]
    fn persistence_required_is_distinct_from_retryable_publisher_rejections() {
        let error=ClientError::Rejected {status:507,message:"persistence-required: configure durable publisher storage without discarding signed state".into()};
        assert!(error.is_persistence_required());
        assert!(!error.is_backlogged());
        assert!(!error.is_unknown_anchor());
        assert!(!error.is_stale_anchor());
        assert!(!error.is_in_ledger());
        assert!(
            error
                .to_string()
                .contains("configure durable publisher storage")
        );
        assert!(
            !ClientError::Rejected {
                status: 429,
                message: "backlogged".into()
            }
            .is_persistence_required()
        );
    }
}
