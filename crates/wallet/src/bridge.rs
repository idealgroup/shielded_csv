//! HTTP client for the bridge, which takes withdrawal claims and pays them
//! (`glass_node::bridge`); building the claim and checking the
//! acknowledgement belong to the wallet.

use serde::Deserialize;

use crate::rpc::HttpClient;
use crate::transport::{Response, SharedTransport, TransportError};
use crate::withdrawal_tokens::Gate;
use glass_core::claim::sigil::Signature;
use glass_core::claim::withdrawal::{ScriptType, WithdrawalClaim, WithdrawalPolicy};
use glass_core::hash::Digest;
use glass_core::relations::AccountProver;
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
    /// The bridge's post gate, when a coin it holds no claim for needs a
    /// withdrawal token ([`crate::withdrawal_tokens`]).
    pub gate: Option<Gate>,
    /// Lightning support advertised by the pinned bridge.
    pub lightning: Option<LightningCapability>,
}

/// A bridge's Lightning payout policy. Routing fees are sponsored by the bridge.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
pub struct LightningCapability {
    pub network: String,
    pub fee_limit_sats: u64,
    pub fees_paid_by: String,
}

/// Evidence that the exact Lightning invoice was settled.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
pub struct LightningPayout {
    pub invoice: String,
    pub payment_hash: String,
    pub preimage: String,
    pub fee_msat: u64,
}

/// A payout record with the destination, value and record time. Lightning
/// settlement includes payment evidence. The bridge keeps the Glass ledger
/// location private because an on-chain payout's withdrawal key is public.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
pub struct Payout {
    /// The withdrawal key, hex.
    pub key: String,
    /// The `scriptPubKey` paid, hex.
    pub script: String,
    pub value: u64,
    /// Unix seconds.
    pub recorded_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightning: Option<LightningPayout>,
}

/// Where the bridge says a claim stands.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ClaimState {
    Acknowledged,
    LightningPending {
        payout: Payout,
        #[serde(default, deserialize_with = "optional_reason")]
        reason: Option<String>,
    },
    /// The bridge has recorded an on-chain payout.
    PayoutRecorded {
        payout: Payout,
    },
    /// The bridge reports a settled Lightning payment.
    Paid {
        payout: Payout,
    },
    Expired,
    Rejected {
        #[serde(deserialize_with = "reason")]
        reason: String,
    },
}

/// A claim state's reason as the bridge gave it is no part of anything the
/// bridge signs, and the wallet keeps it with the withdrawal, in its keyfile
/// and its backup, and shows it. So it is read as any other service's words
/// are ([`crate::rpc::service_text`]): bounded, without control characters.
fn reason<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    String::deserialize(deserializer).map(|reason| crate::rpc::service_text(&reason))
}

fn optional_reason<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)
        .map(|reason| reason.map(|reason| crate::rpc::service_text(&reason)))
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
    /// The bridge's post gate would not issue tokens for the post, with its
    /// reason: no such post, or one without the wallet's code or the text
    /// the bridge requires, or an account that has had its tokens.
    Post(String),
    /// The bridge's post gate would not admit a coin with the token it was
    /// given, or with none (`403`), with its reason: none sent, spent on
    /// another coin, or not a token of its epoch. The status says so, not
    /// the reason's words; the claim may be made again with another token.
    Token(String),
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
            Self::Post(reason) => f.write_str(reason),
            Self::Token(reason) => f.write_str(reason),
        }
    }
}
impl std::error::Error for ClientError {}
impl From<TransportError> for ClientError {
    fn from(e: TransportError) -> Self {
        Self::Http(e)
    }
}

fn body(response: Response) -> Result<Vec<u8>, ClientError> {
    if response.is_success() {
        Ok(response.body)
    } else {
        Err(ClientError::Rejected {
            status: response.status,
            message: crate::rpc::service_body(&response.body),
        })
    }
}

/// A `403` is the bridge refusing for the withdrawal token.
fn token_refusal(error: ClientError) -> ClientError {
    match error {
        ClientError::Rejected {
            status: 403,
            message,
        } => ClientError::Token(message),
        other => other,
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
    #[serde(default)]
    max_value: Option<u64>,
    #[serde(default)]
    gate: Option<Gate>,
    #[serde(default)]
    lightning: Option<LightningCapability>,
}

#[derive(Deserialize)]
struct WireTokens {
    responses: String,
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
                max_value: status.max_value.map(Value),
            },
            gate: status.gate,
            lightning: status.lightning,
        })
    }

    /// Claim the post at `post` with its `secret`: the bridge's responses to
    /// `requests` ([`crate::withdrawal_tokens::requests`]), to be finished
    /// with [`crate::withdrawal_tokens::tokens`].
    pub async fn tokens(
        &self,
        post: &str,
        secret: &Digest,
        requests: &[u8],
    ) -> Result<Vec<u8>, ClientError> {
        let request = serde_json::json!({
            "post": post,
            "secret": hex::encode(secret),
            "requests": hex::encode(requests),
        });
        let response = self
            .http
            .transport()
            .post(
                &self.http.url("tokens"),
                "application/json",
                request.to_string().into_bytes(),
                MAX_RESPONSE_BYTES,
            )
            .await?;
        let answer = body(response).map_err(|e| match e {
            ClientError::Rejected {
                status: 400 | 422,
                message,
            } => ClientError::Post(message),
            other => other,
        })?;
        let tokens: WireTokens =
            serde_json::from_slice(&answer).map_err(|_| ClientError::Malformed)?;
        hex::decode(tokens.responses).map_err(|_| ClientError::Malformed)
    }

    /// Ask whether `token` would admit a coin the bridge holds no claim for
    /// (`POST /tokens/check`): `Ok` if so, [`ClientError::Token`] with the
    /// bridge's reason if not. The answer reserves nothing.
    pub async fn check_token(&self, token: &[u8]) -> Result<(), ClientError> {
        let response = self
            .http
            .transport()
            .post(
                &self.http.url("tokens/check"),
                "application/octet-stream",
                token.to_vec(),
                MAX_RESPONSE_BYTES,
            )
            .await?;
        body(response).map(|_| ()).map_err(token_refusal)
    }

    /// Ask whether the invoice and amount can be admitted now. This checks
    /// prior payment and bridge claim state, without reserving the invoice.
    pub async fn check_lightning(&self, invoice: &str, amount: Value) -> Result<(), ClientError> {
        let request = serde_json::json!({"invoice": invoice, "amount": amount.0});
        let response = self
            .http
            .transport()
            .post(
                &self.http.url("lightning/check"),
                "application/json",
                request.to_string().into_bytes(),
                MAX_RESPONSE_BYTES,
            )
            .await?;
        body(response).map(|_| ())
    }

    /// Submit `claim`. The bridge verifies it and answers with its
    /// acknowledgement, the same one for a claim it already holds.
    pub async fn submit<P: AccountProver>(
        &self,
        claim: &WithdrawalClaim<P>,
    ) -> Result<Acknowledged, ClientError> {
        self.submit_with(claim, None).await
    }

    /// [`Self::submit`], with the withdrawal token a gated bridge needs to
    /// admit a coin it holds no claim for: the token and then the claim, to
    /// `POST /gated-claims`.
    pub async fn submit_with<P: AccountProver>(
        &self,
        claim: &WithdrawalClaim<P>,
        token: Option<&[u8]>,
    ) -> Result<Acknowledged, ClientError> {
        let (route, payload) = match token {
            Some(token) => ("gated-claims", [token, &wire::encode(claim)].concat()),
            None => ("claims", wire::encode(claim)),
        };
        let response = self
            .http
            .transport()
            .post(
                &self.http.url(route),
                "application/octet-stream",
                payload,
                MAX_RESPONSE_BYTES,
            )
            .await?;
        let acknowledged: WireAcknowledged =
            serde_json::from_slice(&body(response).map_err(token_refusal)?)
                .map_err(|_| ClientError::Malformed)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The reasons a bridge gives are kept with the withdrawal, so they are
    /// read short and without control characters.
    #[test]
    fn a_claim_states_reason_is_read_short_and_printable() {
        let long = "x".repeat(60_000);
        let rejected: ClaimState = serde_json::from_value(serde_json::json!({
            "state": "rejected",
            "reason": format!("no\u{1b}[2J\n{long}"),
        }))
        .unwrap();
        let ClaimState::Rejected { reason } = rejected else {
            panic!("a rejected claim");
        };
        assert!(reason.starts_with("no[2Jxxx"));
        assert_eq!(reason.chars().count(), crate::rpc::SERVICE_TEXT_CHARS);

        let payout = serde_json::json!({
            "key": "", "script": "", "value": 1, "recorded_at": 0,
        });
        let pending: ClaimState = serde_json::from_value(serde_json::json!({
            "state": "lightning_pending",
            "payout": payout,
            "reason": format!("in\u{7}flight{long}"),
        }))
        .unwrap();
        let ClaimState::LightningPending { reason, .. } = pending else {
            panic!("a pending claim");
        };
        let reason = reason.unwrap();
        assert!(reason.starts_with("inflightxxx"));
        assert_eq!(reason.chars().count(), crate::rpc::SERVICE_TEXT_CHARS);
        // A state with no reason still reads.
        let bare: ClaimState = serde_json::from_value(serde_json::json!({
            "state": "lightning_pending", "payout": payout,
        }))
        .unwrap();
        assert!(matches!(
            bare,
            ClaimState::LightningPending { reason: None, .. }
        ));
    }
}
