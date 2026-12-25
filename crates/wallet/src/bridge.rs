//! HTTP client for the bridge, which takes withdrawal claims and pays them
//! (`glass_node::bridge`); building the claim and checking the
//! acknowledgement belong to the wallet.

use std::collections::HashMap;

use serde::Deserialize;

use crate::lightning::PayoutClient;
use crate::rpc::HttpClient;
use crate::transport::{Response, SharedTransport, TransportError};
use crate::withdrawal_tokens::{Gate, TokenClaim};
use glass_core::claim::sigil::Signature;
use glass_core::claim::withdrawal::{
    ScriptType, WithdrawalClaim, WithdrawalPolicy, WithdrawalWindow,
};
use glass_core::hash::Digest;
use glass_core::relations::AccountProver;
use glass_core::resource::id::PublicKey;
use glass_core::resource::value::Value;
use glass_core::service_url::is_service_url;
use glass_core::wire;

/// Most of a bridge's response the wallet reads. A bridge is configured, not
/// named by a peer, but a wrong URL must not make the wallet buffer an
/// endless body either. The browser reads a bridge's `/status` before it
/// offers Withdraw under the same bound (`MAX_BRIDGE_STATUS_BYTES` in
/// `web/client/src/withdraw.js`), so it offers Withdraw for no status too
/// long for a withdrawal to read; [`parse_status`] refuses a longer body
/// too.
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// The bridge at one URL.
#[derive(Debug, Clone)]
pub struct BridgeClient {
    http: HttpClient,
}

/// What `GET /status` says about the bridge: its key, the Lightning payout
/// service it names, and what it pays. This one answer is how a wallet
/// learns both ways to withdraw, so one without either is refused
/// ([`ClientError::Incomplete`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeStatus {
    /// The key acknowledgements are signed with.
    pub bridge: PublicKey,
    /// The Lightning payout service's REST endpoint, an `http` or `https`
    /// URL.
    pub lightning: String,
    pub depth: u32,
    pub policy: WithdrawalPolicy,
    /// The fee in sats a payout to each script type pays when one input
    /// covers it and it has no change; a payout needing more inputs pays
    /// more. Empty when the bridge does not say.
    pub fees: HashMap<ScriptType, u64>,
    /// The bridge's post gate, when a coin it holds no claim for needs a
    /// withdrawal token ([`crate::withdrawal_tokens`]).
    pub gate: Option<Gate>,
    /// The days the bridge takes new withdrawals on (`opens` and `closes`);
    /// outside them it refuses a new coin's claim, so a wallet makes none.
    pub window: WithdrawalWindow,
}

/// A payout record with the destination, value and record time. The bridge
/// keeps the Glass ledger location private because a payout's withdrawal
/// key is public.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
pub struct Payout {
    /// The withdrawal key, hex.
    pub key: String,
    /// The `scriptPubKey` paid, hex.
    pub script: String,
    pub value: u64,
    /// Unix seconds.
    pub recorded_at: u64,
}

/// Where the bridge says a claim stands.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ClaimState {
    Acknowledged,
    /// The bridge has recorded an on-chain payout.
    PayoutRecorded {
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
    /// The bridge's status names no bridge key or no usable Lightning payout
    /// service (whichever this says): withdrawing needs both. A Lightning
    /// URL that is not a service base URL
    /// ([`glass_core::service_url::is_service_url`], the rule the bridge
    /// checks its own against at startup) is none.
    Incomplete(&'static str),
    /// The bridge's post gate would not issue tokens for the post, with its
    /// reason: no such post, or one without the wallet's code or the text
    /// the bridge requires, or an account that has had its tokens.
    Post(String),
    /// The bridge's gate would not issue tokens to the account, or for the
    /// sign-in pass, with its reason.
    Account {
        refusal: AccountRefusal,
        reason: String,
    },
    /// The bridge's post gate would not admit a coin with the token it was
    /// given, or with none, with its reason: none sent, spent on another
    /// coin, or not a token of its epoch. The word in the bridge's `403`
    /// says so ([`refused_for_token`]), not the reason's words, nor the
    /// status alone; the claim may be made again with another token.
    Token(String),
    /// The status of the bridge a withdrawal was made for names no key, or
    /// another key than the one kept with the withdrawal
    /// ([`parse_withdrawal_status`]): whatever answers there now would not
    /// acknowledge that withdrawal's claim under the kept key, so its gate's
    /// tokens are not the ones to finish it.
    KeyChanged,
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
            Self::Incomplete(missing) => write!(
                f,
                "the bridge's status names no usable {missing}; withdrawing needs both a bridge key and a Lightning payout service"
            ),
            Self::Post(reason) | Self::Account { reason, .. } => f.write_str(reason),
            Self::Token(reason) => f.write_str(reason),
            Self::KeyChanged => f.write_str(
                "the bridge this withdrawal was made for no longer reports the key its claim is checked under",
            ),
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

/// Why a gate with sign-in refuses an account or its pass: the fixed word
/// `POST /tokens` opens its answer with (`word: reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountRefusal {
    /// No pass came: sign in.
    PassRequired,
    PassMalformed,
    /// Sign in again.
    PassExpired,
    /// Not signed by the bridge's sign-in service, or for another bridge,
    /// epoch or wallet.
    PassInvalid,
    /// The post is by another account than the one that signed in.
    AuthorMismatch,
    /// Held for the operator's review: a later sign-in may pass.
    Held,
    /// The operator refused the account.
    Rejected,
}

impl AccountRefusal {
    const ALL: [Self; 7] = [
        Self::PassRequired,
        Self::PassMalformed,
        Self::PassExpired,
        Self::PassInvalid,
        Self::AuthorMismatch,
        Self::Held,
        Self::Rejected,
    ];

    pub fn word(self) -> &'static str {
        match self {
            Self::PassRequired => "pass_required",
            Self::PassMalformed => "pass_malformed",
            Self::PassExpired => "pass_expired",
            Self::PassInvalid => "pass_invalid",
            Self::AuthorMismatch => "author_mismatch",
            Self::Held => "account_held",
            Self::Rejected => "account_rejected",
        }
    }
}

/// A `400` or `422` of `POST /tokens`, told apart by its word if it has one.
fn tokens_refused(message: String) -> ClientError {
    let refusal = message.split_once(": ").and_then(|(word, reason)| {
        let refusal = AccountRefusal::ALL.into_iter().find(|r| r.word() == word)?;
        Some((refusal, reason.to_owned()))
    });
    match refusal {
        Some((refusal, reason)) => ClientError::Account { refusal, reason },
        None => ClientError::Post(message),
    }
}

/// The words a bridge names its refusals for the withdrawal token by.
const TOKEN_REFUSALS: [&str; 3] = ["token_required", "token_invalid", "token_spent"];

#[derive(Deserialize)]
struct WireRefusal {
    error: String,
    reason: String,
}

/// [`body`] of an answer to a claim or token check, with the bridge's own
/// refusal for the withdrawal token as [`ClientError::Token`]: a `403`
/// whose body is `{ error, reason }` with one of [`TOKEN_REFUSALS`]. A
/// proxy or firewall in front of the bridge answers `403` too, with a page
/// of its own that says nothing of the token, so the status alone is not
/// taken for one: a token passed over as spent would be lost to the wallet
/// though the bridge would still take it.
fn refused_for_token(response: Response) -> Result<Vec<u8>, ClientError> {
    if let Some(refusal) = token_refusal(&response) {
        return Err(ClientError::Token(crate::rpc::service_text(
            &refusal.reason,
        )));
    }
    body(response)
}

/// The bridge's own refusal for the withdrawal token in `response`, if it is
/// one ([`refused_for_token`]).
fn token_refusal(response: &Response) -> Option<WireRefusal> {
    (response.status == 403)
        .then(|| serde_json::from_slice::<WireRefusal>(&response.body).ok())
        .flatten()
        .filter(|refusal| TOKEN_REFUSALS.contains(&refusal.error.as_str()))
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
    #[serde(default)]
    bridge: Option<String>,
    #[serde(default)]
    lightning: Option<String>,
    depth: u32,
    scripts: Vec<String>,
    min_value: u64,
    #[serde(default)]
    max_value: Option<u64>,
    #[serde(default)]
    fees: HashMap<String, u64>,
    #[serde(default)]
    gate: Option<Gate>,
    #[serde(default)]
    opens: Option<String>,
    #[serde(default)]
    closes: Option<String>,
}

/// The part of a `/status` answer a withdrawal already made reads
/// ([`parse_withdrawal_status`]).
#[derive(Deserialize)]
struct WireWithdrawalStatus {
    #[serde(default)]
    bridge: Option<String>,
    #[serde(default)]
    gate: Option<Gate>,
}

#[derive(Deserialize)]
struct WireTokens {
    responses: String,
}

/// A bridge's `/status` answer as the wallet reads it
/// ([`BridgeClient::status`]): refused unless it names the bridge's key and a
/// Lightning payout service URL that is a service base URL
/// ([`glass_core::service_url::is_service_url`]), and its policy parses. The
/// browser asks this of a status before it offers Withdraw, so it offers
/// Withdraw only for a status every withdrawal would accept; a body longer
/// than [`MAX_RESPONSE_BYTES`], which no withdrawal reads, is refused too
/// ([`ClientError::Malformed`]). A script type name the wallet does not
/// know, in `scripts` or `fees`, makes the status malformed, and so does a
/// withdrawal window that is not dates in order.
pub fn parse_status(body: &[u8]) -> Result<BridgeStatus, ClientError> {
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(ClientError::Malformed);
    }
    let status: WireStatus = serde_json::from_slice(body).map_err(|_| ClientError::Malformed)?;
    // An empty name is none, and so is a Lightning URL the wallet
    // cannot send requests under: withdrawing offers both routes or
    // neither.
    let named = |value: Option<String>| value.filter(|value| !value.is_empty());
    let bridge = named(status.bridge).ok_or(ClientError::Incomplete("bridge key"))?;
    let lightning = named(status.lightning)
        .filter(|url| is_service_url(url))
        .ok_or(ClientError::Incomplete("Lightning payout service"))?;
    Ok(BridgeStatus {
        bridge: PublicKey::from_bytes(digest(&bridge)?).map_err(|_| ClientError::Malformed)?,
        lightning,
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
        fees: status
            .fees
            .iter()
            .map(|(name, fee)| name.parse::<ScriptType>().map(|kind| (kind, *fee)))
            .collect::<Result<_, _>>()
            .map_err(|_| ClientError::Malformed)?,
        gate: status.gate,
        window: WithdrawalWindow::parse(status.opens.as_deref(), status.closes.as_deref())
            .map_err(|_| ClientError::Malformed)?,
    })
}

/// A bridge's `/status` answer as a withdrawal already made reads it
/// ([`BridgeClient::withdrawal_gate`]): the bridge's post gate, which a
/// replacement token for that withdrawal's claim must come from. The coin
/// is spent, and recovering it needs the bridge's claim and token endpoints
/// only, so neither the Lightning payout service nor the policy is read:
/// a bridge that drops or garbles either still finishes the withdrawals
/// made at it.
///
/// The status must name `bridge_key`, the key kept with the withdrawal
/// ([`crate::wallet::Withdrawal::bridge_key`]); one naming another key, or
/// none, is refused ([`ClientError::KeyChanged`]). Every acknowledgement of
/// the withdrawal's claim is checked under the kept key, so a bridge
/// answering at that address under another key is one whose
/// acknowledgements the wallet would refuse: a token claimed under its gate
/// and spent on the claim there would be spent for nothing.
pub fn parse_withdrawal_status(
    body: &[u8],
    bridge_key: &PublicKey,
) -> Result<Option<Gate>, ClientError> {
    let status: WireWithdrawalStatus =
        serde_json::from_slice(body).map_err(|_| ClientError::Malformed)?;
    let named = status
        .bridge
        .filter(|key| !key.is_empty())
        .ok_or(ClientError::KeyChanged)?;
    let named = PublicKey::from_bytes(digest(&named)?).map_err(|_| ClientError::Malformed)?;
    if &named != bridge_key {
        return Err(ClientError::KeyChanged);
    }
    Ok(status.gate)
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

    /// The bridge's key, the Lightning payout service it names, and its
    /// policy.
    pub async fn status(&self) -> Result<BridgeStatus, ClientError> {
        let response = self
            .http
            .transport()
            .get(&self.http.url("status"), MAX_RESPONSE_BYTES)
            .await?;
        parse_status(&body(response)?)
    }

    /// The post gate of this bridge, read for a withdrawal made at it under
    /// `bridge_key` ([`parse_withdrawal_status`]).
    pub async fn withdrawal_gate(
        &self,
        bridge_key: &PublicKey,
    ) -> Result<Option<Gate>, ClientError> {
        let response = self
            .http
            .transport()
            .get(&self.http.url("status"), MAX_RESPONSE_BYTES)
            .await?;
        parse_withdrawal_status(&body(response)?, bridge_key)
    }

    /// A client of the Lightning payout service this bridge names, on this
    /// client's transport.
    pub async fn payout_client(&self) -> Result<PayoutClient, ClientError> {
        let status = self.status().await?;
        Ok(PayoutClient::with_transport(
            &status.lightning,
            self.http.transport().clone(),
        ))
    }

    /// Claim tokens with a post, a sign-in pass or both, and the `secret` of
    /// the code they carry: the bridge's responses to `requests`
    /// ([`crate::withdrawal_tokens::requests`]), to be finished with
    /// [`crate::withdrawal_tokens::tokens`].
    pub async fn tokens(
        &self,
        claim: TokenClaim<'_>,
        secret: &Digest,
        requests: &[u8],
    ) -> Result<Vec<u8>, ClientError> {
        let mut request = serde_json::json!({
            "secret": hex::encode(secret),
            "requests": hex::encode(requests),
        });
        for (name, value) in [("post", claim.post), ("pass", claim.pass)] {
            if let Some(value) = value {
                request[name] = value.into();
            }
        }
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
            } => tokens_refused(message),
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
        refused_for_token(self.token_check(token).await?).map(|_| ())
    }

    /// [`Self::check_token`] for a token the Lightning payout service may
    /// have spent for the withdrawal it is to be used for again
    /// ([`crate::Wallet::returned_lightning_token`]): that the bridge calls
    /// it spent is no refusal. It does not say what for, so one spent for
    /// something else passes too; the service's own spend finds that out,
    /// and returns the coin.
    pub async fn check_returned_token(&self, token: &[u8]) -> Result<(), ClientError> {
        let response = self.token_check(token).await?;
        if token_refusal(&response).is_some_and(|refusal| refusal.error == "token_spent") {
            return Ok(());
        }
        refused_for_token(response).map(|_| ())
    }

    async fn token_check(&self, token: &[u8]) -> Result<Response, TransportError> {
        self.http
            .transport()
            .post(
                &self.http.url("tokens/check"),
                "application/octet-stream",
                token.to_vec(),
                MAX_RESPONSE_BYTES,
            )
            .await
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
        let acknowledged: WireAcknowledged = serde_json::from_slice(&refused_for_token(response)?)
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
    }

    /// Only the bridge's own refusal for the token is one: a `403` whose
    /// body names it by its word, its reason read as a service's words. Any
    /// other `403` (a proxy's or a firewall's page, an empty body, another
    /// word) is an ordinary refusal, as is the word under another status.
    #[test]
    fn only_the_bridges_own_403_is_a_refusal_for_the_token() {
        let answer = |status, body: &[u8]| {
            refused_for_token(Response {
                status,
                body: body.to_vec(),
                date: None,
            })
        };
        let marked = |word: &str| {
            serde_json::json!({ "error": word, "reason": "this withdrawal\u{1b}[2J token has been spent" })
                .to_string()
        };
        for word in TOKEN_REFUSALS {
            assert!(
                matches!(
                    answer(403, marked(word).as_bytes()),
                    Err(ClientError::Token(reason)) if reason == "this withdrawal[2J token has been spent"
                ),
                "{word}"
            );
        }
        for foreign in [
            b"<html><body><h1>403 Forbidden</h1>Request blocked.</body></html>".as_slice(),
            b"",
            b"this withdrawal token has been spent",
            marked("key").as_bytes(),
            br#"{ "error": "token_spent" }"#,
        ] {
            assert!(matches!(
                answer(403, foreign),
                Err(ClientError::Rejected { status: 403, .. })
            ));
        }
        assert!(matches!(
            answer(422, marked("token_spent").as_bytes()),
            Err(ClientError::Rejected { status: 422, .. })
        ));
        assert_eq!(answer(200, b"{}").unwrap(), b"{}");
    }

    /// A refusal of the account or its pass is told by its word; any other
    /// text, one with a colon included, is the post's, whole.
    #[test]
    fn a_refused_account_is_told_by_the_word() {
        for refusal in AccountRefusal::ALL {
            assert!(matches!(
                tokens_refused(format!("{}: say: why", refusal.word())),
                ClientError::Account { refusal: r, reason } if r == refusal && reason == "say: why"
            ));
        }
        for text in [
            "no public post at that address",
            "account: held",
            "account_held",
        ] {
            assert!(matches!(tokens_refused(text.into()), ClientError::Post(t) if t == text));
        }
    }

    /// What is sent names only what the wallet has: a gate without sign-in
    /// gets the body it always did.
    #[tokio::test]
    async fn a_token_request_sends_the_post_and_the_pass_it_has() {
        use std::sync::{Arc, Mutex};
        #[derive(Default)]
        struct Sent(Mutex<Vec<serde_json::Value>>);
        impl crate::transport::Transport for Sent {
            fn request<'a>(
                &'a self,
                _: &'static str,
                _: &'a str,
                _: Option<String>,
                _: Vec<u8>,
                _: usize,
            ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
                unreachable!("tokens are posted")
            }
            fn get<'a>(
                &'a self,
                _: &'a str,
                _: usize,
            ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
                unreachable!("tokens are posted")
            }
            fn put<'a>(
                &'a self,
                _: &'a str,
                _: &'static str,
                _: Vec<u8>,
                _: usize,
            ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
                unreachable!("tokens are posted")
            }
            fn post<'a>(
                &'a self,
                _: &'a str,
                _: &'static str,
                body: Vec<u8>,
                _: usize,
            ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
                let body = serde_json::from_slice(&body).unwrap();
                self.0.lock().unwrap().push(body);
                Box::pin(async {
                    Ok(Response {
                        status: 422,
                        body: b"account_held: this account is held for review; try again later"
                            .to_vec(),
                        date: None,
                    })
                })
            }
        }
        let sent = Arc::new(Sent::default());
        let bridge = BridgeClient::with_transport("https://bridge.example", sent.clone());
        for claim in [
            TokenClaim::from("https://x.com/a/status/1"),
            TokenClaim {
                post: None,
                pass: Some("ab"),
            },
        ] {
            assert!(matches!(
                bridge.tokens(claim, &[1; 32], &[2]).await,
                Err(ClientError::Account {
                    refusal: AccountRefusal::Held,
                    ..
                })
            ));
        }
        let secret = hex::encode([1; 32]);
        assert_eq!(
            *sent.0.lock().unwrap(),
            [
                serde_json::json!({ "post": "https://x.com/a/status/1", "secret": secret, "requests": "02" }),
                serde_json::json!({ "pass": "ab", "secret": secret, "requests": "02" }),
            ]
        );
    }

    /// The per-type fees are optional; a type name the wallet does not know
    /// is as malformed there as in `scripts`.
    #[test]
    fn a_status_reads_fees_when_the_bridge_sends_them() {
        // The secp256k1 generator's x coordinate: a valid x-only key.
        let key = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
        let status = |extra: serde_json::Value| {
            let mut body = serde_json::json!({
                "bridge": key,
                "lightning": "https://example.com/lightning",
                "depth": 1,
                "scripts": ["p2wpkh", "p2tr"],
                "min_value": 1000,
            });
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            parse_status(&serde_json::to_vec(&body).unwrap())
        };

        let without = status(serde_json::json!({})).unwrap();
        assert!(without.fees.is_empty());
        assert_eq!(
            without.policy.scripts,
            [ScriptType::P2wpkh, ScriptType::P2tr]
        );

        let with = status(serde_json::json!({"fees": {"p2wpkh": 110, "p2tr": 122}})).unwrap();
        assert_eq!(
            with.fees,
            HashMap::from([(ScriptType::P2wpkh, 110), (ScriptType::P2tr, 122)])
        );

        assert!(matches!(
            status(serde_json::json!({"fees": {"p2wpkh": 110, "p2xyz": 1}})),
            Err(ClientError::Malformed)
        ));
    }

    /// The withdrawal window is optional, each bound on its own; one that is
    /// not dates in order is malformed, so Withdraw is not offered for it.
    #[test]
    fn a_status_reads_the_withdrawal_window_when_the_bridge_names_one() {
        let status = |extra: serde_json::Value| {
            let mut body = serde_json::json!({
                "bridge": KEY,
                "lightning": "https://example.com/lightning",
                "depth": 1,
                "scripts": ["p2tr"],
                "min_value": 1000,
            });
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            parse_status(&serde_json::to_vec(&body).unwrap())
        };
        assert_eq!(
            status(serde_json::json!({})).unwrap().window,
            WithdrawalWindow::default()
        );
        let window = status(serde_json::json!({"opens": "2026-12-25", "closes": "2026-12-31"}))
            .unwrap()
            .window;
        assert_eq!(window.opens().as_deref(), Some("2026-12-25"));
        assert_eq!(window.closes().as_deref(), Some("2026-12-31"));
        let opens = status(serde_json::json!({"opens": "2026-12-09"}))
            .unwrap()
            .window;
        assert_eq!(opens.closes(), None);
        for malformed in [
            serde_json::json!({"opens": "2026-12-31", "closes": "2026-12-25"}),
            serde_json::json!({"opens": "soon"}),
            serde_json::json!({"closes": 20_818}),
        ] {
            assert!(matches!(status(malformed), Err(ClientError::Malformed)));
        }
    }

    /// Answers every request with one bridge status naming `lightning`.
    struct Status {
        lightning: String,
    }
    impl crate::transport::Transport for Status {
        fn request<'a>(
            &'a self,
            _: &'static str,
            url: &'a str,
            _: Option<String>,
            _: Vec<u8>,
            max_body: usize,
        ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
            self.get(url, max_body)
        }
        fn get<'a>(
            &'a self,
            _: &'a str,
            _: usize,
        ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
            let body = serde_json::to_vec(&serde_json::json!({
                // The secp256k1 generator's x coordinate: a valid key.
                "bridge": "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
                "lightning": self.lightning,
                "depth": 1,
                "scripts": ["p2tr"],
                "min_value": 1000,
            }))
            .unwrap();
            Box::pin(async move {
                Ok(Response {
                    status: 200,
                    body,
                    date: None,
                })
            })
        }
        fn post<'a>(
            &'a self,
            url: &'a str,
            _: &'static str,
            _: Vec<u8>,
            max_body: usize,
        ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
            self.get(url, max_body)
        }
        fn put<'a>(
            &'a self,
            url: &'a str,
            _: &'static str,
            _: Vec<u8>,
            max_body: usize,
        ) -> crate::transport::BoxFuture<'a, Result<Response, TransportError>> {
            self.get(url, max_body)
        }
    }

    /// A status whose Lightning URL is not a service base URL names no
    /// payout service, so the wallet offers neither way to withdraw; the
    /// bridge refuses to start with such a URL by the same rule.
    #[tokio::test]
    async fn a_status_naming_an_unusable_lightning_url_is_incomplete() {
        let status = |lightning: &str| {
            BridgeClient::with_transport(
                "http://bridge.invalid",
                std::sync::Arc::new(Status {
                    lightning: lightning.to_owned(),
                }),
            )
        };
        let too_long = format!(
            "https://example.com/{}",
            "x".repeat(glass_core::service_url::MAX_SERVICE_URL_BYTES)
        );
        for url in [
            "",
            "127.0.0.1:8160",
            "https://#payout",
            "https:///payout",
            "https://example.com/?q=1",
            "https://example.com/lightning#payout",
            // Hosts a browser's URL parser refuses.
            "http://[1:2]/payout",
            "http://256.0.0.1/payout",
            too_long.as_str(),
        ] {
            assert!(
                matches!(
                    status(url).status().await,
                    Err(ClientError::Incomplete("Lightning payout service"))
                ),
                "{url:?}"
            );
        }
        let named = status("https://example.com/lightning")
            .status()
            .await
            .unwrap();
        assert_eq!(named.lightning, "https://example.com/lightning");
    }

    /// The secp256k1 generator's x coordinate, and twice the generator's:
    /// two valid keys.
    const KEY: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
    const OTHER_KEY: &str = "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5";

    fn key(hex: &str) -> PublicKey {
        PublicKey::from_bytes(digest(hex).unwrap()).unwrap()
    }

    /// A bridge that drops its Lightning payout service, or names one the
    /// wallet cannot use, offers no new withdrawal; a withdrawal already
    /// made there still reads its gate, without the policy too, so a spare
    /// token or a post can finish it.
    #[test]
    fn a_status_without_lightning_gives_an_existing_withdrawal_its_gate() {
        let gate = serde_json::json!({
            "issuer": "bridge.test",
            "epoch": "1",
            "key": "02aa",
            "tokens": 3,
            "require": ["#glass"],
        });
        let expected: Gate = serde_json::from_value(gate.clone()).unwrap();
        let full = serde_json::json!({
            "bridge": KEY,
            "lightning": "https://example.com/lightning",
            "depth": 1,
            "scripts": ["p2tr"],
            "min_value": 1000,
            "gate": gate,
        });
        let with = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut status = full.clone();
            change(&mut status);
            serde_json::to_vec(&status).unwrap()
        };
        assert_eq!(
            parse_status(&with(&|_| ())).unwrap().gate,
            Some(expected.clone())
        );
        let without_lightning = [
            with(&|s| {
                s.as_object_mut().unwrap().remove("lightning");
            }),
            with(&|s| s["lightning"] = "".into()),
            with(&|s| s["lightning"] = "https://#payout".into()),
            with(&|s| s["lightning"] = 7.into()),
        ];
        for body in &without_lightning[..3] {
            assert!(matches!(
                parse_status(body),
                Err(ClientError::Incomplete("Lightning payout service"))
            ));
        }
        // A Lightning URL that is not even a string leaves the status
        // malformed for a new withdrawal, and unread for an existing one.
        assert!(matches!(
            parse_status(&without_lightning[3]),
            Err(ClientError::Malformed)
        ));
        for body in &without_lightning {
            assert_eq!(
                parse_withdrawal_status(body, &key(KEY)).unwrap(),
                Some(expected.clone())
            );
        }
        // Nor does an existing withdrawal read the policy.
        let no_policy = with(&|s| {
            let s = s.as_object_mut().unwrap();
            for field in ["lightning", "depth", "scripts", "min_value"] {
                s.remove(field);
            }
        });
        assert!(parse_status(&no_policy).is_err());
        assert_eq!(
            parse_withdrawal_status(&no_policy, &key(KEY)).unwrap(),
            Some(expected)
        );
        let ungated = with(&|s| {
            s.as_object_mut().unwrap().remove("gate");
        });
        assert_eq!(parse_withdrawal_status(&ungated, &key(KEY)).unwrap(), None);
    }

    /// An existing withdrawal's acknowledgements are checked under the key
    /// kept with it, so a status at its bridge's address that names another
    /// key, or none, gives it no gate to spend a token under.
    #[test]
    fn an_existing_withdrawal_refuses_a_status_under_another_key() {
        let status = |bridge: Option<&str>| {
            let mut status = serde_json::json!({ "gate": null });
            if let Some(bridge) = bridge {
                status["bridge"] = bridge.into();
            }
            serde_json::to_vec(&status).unwrap()
        };
        for body in [status(Some(OTHER_KEY)), status(Some("")), status(None)] {
            assert!(matches!(
                parse_withdrawal_status(&body, &key(KEY)),
                Err(ClientError::KeyChanged)
            ));
        }
        assert!(matches!(
            parse_withdrawal_status(&status(Some("zz")), &key(KEY)),
            Err(ClientError::Malformed)
        ));
        assert_eq!(
            parse_withdrawal_status(&status(Some(KEY)), &key(KEY)).unwrap(),
            None
        );
    }

    /// A status body is read up to the bound the transport reads it to, and
    /// no further, so the browser's check of it agrees with a withdrawal's.
    #[test]
    fn a_status_longer_than_the_wallet_reads_is_refused() {
        let status = serde_json::to_vec(&serde_json::json!({
            "bridge": KEY,
            "lightning": "https://example.com/lightning",
            "depth": 1,
            "scripts": ["p2tr"],
            "min_value": 1000,
        }))
        .unwrap();
        let padded = |len: usize| {
            let mut body = status.clone();
            body.resize(len, b' ');
            body
        };
        assert!(parse_status(&padded(MAX_RESPONSE_BYTES)).is_ok());
        assert!(matches!(
            parse_status(&padded(MAX_RESPONSE_BYTES + 1)),
            Err(ClientError::Malformed)
        ));
    }
}
