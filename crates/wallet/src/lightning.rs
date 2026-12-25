//! HTTP client for the Lightning payout service (`glass lightning`), which pays
//! Lightning for coins paid to it; checking its answers belongs to the
//! wallet ([`crate::WalletService::pay_lightning`]).

use serde::{Deserialize, Serialize};

use crate::rpc::HttpClient;
use crate::transport::{Response, SharedTransport, TransportError};
use glass_core::claim::withdrawal::{L1Network, WindowError, WithdrawalWindow};

/// Most of a Lightning payout service's response the wallet reads.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// The Lightning payout service at one URL.
#[derive(Debug, Clone)]
pub struct PayoutClient {
    http: HttpClient,
}

/// What the service pays: `GET /status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayoutTerms {
    /// The Bitcoin network Lightning is paid on, as `bitcoin` names it
    /// ([`Self::network`]).
    pub network: String,
    pub min_sats: u64,
    pub max_sats: u64,
    /// Maximum routing fee the service allows a payer to reserve, in sats.
    pub fee_limit_sats: u64,
    /// How long a failing payment is retried before the coins come back.
    pub retry_secs: u64,
    /// The courier its standing request names and refunds are delivered
    /// through.
    pub courier: String,
    /// The service's standing payment request, naming no amount: every
    /// Lightning payment is a payment to it, with its [`Instructions`] as the
    /// coin's note.
    pub request: String,
    /// Why the service pays nothing out now, if it is paused (its files are
    /// behind what happened; its operator settles it): no new Lightning
    /// payment is made through it. The service's words, read as any
    /// service's are ([`crate::rpc::service_text`]).
    #[serde(default, deserialize_with = "reason")]
    pub paused: Option<String>,
    /// The first and last days (`YYYY-MM-DD`, UTC) a coin paid to the
    /// service is paid out on, when it names them: the bridge's withdrawal
    /// window ([`Self::window`]). A coin it receives outside them goes back.
    #[serde(default)]
    pub opens: Option<String>,
    #[serde(default)]
    pub closes: Option<String>,
    /// The service pays a coin only with a withdrawal token of the bridge's
    /// gate in its instructions ([`Instructions::token`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub token_required: bool,
}

impl PayoutTerms {
    /// The network Lightning is paid on, if this build knows it.
    pub fn network(&self) -> Option<L1Network> {
        self.network.parse().ok()
    }

    /// The days the service pays coins out on, from `opens` and `closes`.
    pub fn window(&self) -> Result<WithdrawalWindow, WindowError> {
        WithdrawalWindow::parse(self.opens.as_deref(), self.closes.as_deref())
    }
}

/// What a Lightning address's service takes: `GET /address/{address}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressTerms {
    pub address: String,
    pub min_msat: u64,
    pub max_msat: u64,
    /// The service's metadata, verbatim: an invoice's description hash
    /// commits to its SHA-256.
    pub metadata: String,
}

/// Where a payout pays, as the service tells it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Destination {
    Address {
        address: String,
        metadata_hash: String,
    },
    Invoice {
        invoice: String,
        payment_hash: String,
        expires_at: u64,
    },
}

/// A Lightning destination as typed or scanned, without the white space
/// around it or a `lightning:` prefix, in whatever letter case the prefix
/// is written (a URI scheme is case-insensitive): the one reading for a
/// payment, the record a retry is matched against and an address lookup,
/// so what is paid, kept and asked about is the same text.
pub fn destination(text: &str) -> &str {
    let text = text.trim();
    match text.get(..10) {
        Some(prefix) if prefix.eq_ignore_ascii_case("lightning:") => text[10..].trim_start(),
        _ => text,
    }
}

/// The longest BOLT11 invoice paid through the service: with the rest of
/// the instructions it fits in a note ([`crate::message::MAX_NOTE_BYTES`]).
pub const MAX_INVOICE_CHARS: usize = 1024;

/// What a coin paid to the service's standing request asks of it, sealed
/// with the coin as its note ([`crate::service::Recipient::note`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instructions {
    /// The withdrawal this coin pays: 16 random bytes in hex, chosen by the
    /// wallet. The service pays one coin under it, and returns any other;
    /// once one was returned unpaid, a later coin may pay under it
    /// ([`crate::Wallet::lightning_withdrawal`]).
    /// Its status is `GET /payouts/{withdrawal}`.
    pub withdrawal: String,
    /// A Lightning address (lower-cased) or a canonical BOLT11 invoice.
    pub to: String,
    /// The coin funds this cap plus the recipient amount. Old notes approve zero.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fee_cap_sats: u64,
    /// The sats the Lightning payee receives.
    pub amount: u64,
    /// The Lightning network the payer took the service to pay on, as the
    /// service names it (`signet`, `regtest`): a service now paying on
    /// another returns the coin.
    pub network: String,
    /// The wallet's signed payment request, naming no amount, that the coin
    /// is returned to if it is not paid out; through the service's own
    /// courier.
    pub refund: String,
    /// For a Lightning address, the SHA-256 in hex of its LNURL-pay
    /// metadata as the payer took it ([`Self::metadata_hash`]): only
    /// invoices made under that metadata are paid. The hash, not the
    /// metadata, which may be large, keeps the instructions within a note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_hash: Option<String>,
    /// 32 random bytes in hex, chosen by the wallet with the withdrawal
    /// and kept with it, so these bytes, and the address of the service's
    /// they derive ([`crate::request::PaymentRequest::address_for`]), cannot
    /// be guessed from the rest, however few the destinations it could be.
    /// Required: instructions without one are not read.
    pub salt: String,
    /// The withdrawal token (hex) the service spends at the bridge for this
    /// withdrawal, where it requires one ([`PayoutTerms::token_required`]).
    /// A service that knows none passes over it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl Instructions {
    /// What [`Self::metadata_hash`] names for LNURL-pay `metadata`.
    pub fn metadata_hash(metadata: &str) -> String {
        hex::encode(glass_core::lightning::lnurl_metadata_hash(metadata))
    }

    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("instructions encode")
    }

    /// A fresh [`Self::salt`].
    pub fn new_salt() -> String {
        hex::encode(rand::random::<[u8; 32]>())
    }

    /// Read a coin's note as instructions; `None` if it is not one, or
    /// carries no [`Self::salt`] of 32 bytes in hex.
    pub fn decode(note: &[u8]) -> Option<Self> {
        serde_json::from_slice::<Self>(note)
            .ok()
            .filter(|instructions| {
                instructions.salt.len() == 64
                    && instructions.salt.bytes().all(|b| b.is_ascii_hexdigit())
            })
    }
}

/// Where a payout stands: `GET /payouts/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayoutStatus {
    pub id: String,
    /// `sending`, `paid`, `refunding`, `refunded`, `lost` (the payment to
    /// the service never landed) or `kept` (it cannot be returned).
    pub state: String,
    pub amount: u64,
    #[serde(default)]
    pub destination: Option<Destination>,
    #[serde(default)]
    pub invoice: Option<String>,
    #[serde(default)]
    pub preimage: Option<String>,
    #[serde(default)]
    pub fee_msat: Option<u64>,
    /// Why a payout is retrying, failed or was paid back: the service's
    /// words, kept with the payment and shown, so read as any service's are
    /// ([`crate::rpc::service_text`]).
    #[serde(default, deserialize_with = "reason")]
    pub reason: Option<String>,
    /// The refund address (hex) the status was asked for, if it was
    /// ([`PayoutClient::payout_to`]): it is of the coin that names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refund: Option<String>,
}

fn reason<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)
        .map(|reason| reason.map(|reason| crate::rpc::service_text(&reason)))
}

/// A payout service request that failed.
#[derive(Debug)]
pub enum ClientError {
    Http(TransportError),
    /// The service refused (`422`), with its reason for the user.
    Refused(String),
    /// The service answered another error.
    Rejected {
        status: u16,
        message: String,
    },
    Malformed,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(e) => write!(f, "Lightning payout request failed: {e}"),
            Self::Refused(reason) => f.write_str(reason),
            Self::Rejected { status, message } => {
                write!(
                    f,
                    "the Lightning payout service returned {status}: {message}"
                )
            }
            Self::Malformed => {
                f.write_str("the Lightning payout service returned a malformed response")
            }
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
        return Ok(response.body);
    }
    let message = crate::rpc::service_body(&response.body);
    Err(match response.status {
        422 => ClientError::Refused(message),
        status => ClientError::Rejected { status, message },
    })
}

fn json<T: for<'de> Deserialize<'de>>(response: Response) -> Result<T, ClientError> {
    serde_json::from_slice(&body(response)?).map_err(|_| ClientError::Malformed)
}

/// A fee quote's cap: a whole number of sats, at most `fee_limit_sats`.
fn fee_cap(body: &[u8], fee_limit_sats: u64) -> Result<u64, ClientError> {
    #[derive(Deserialize)]
    struct FeeQuote {
        fee_cap_sats: u64,
    }
    let quote: FeeQuote = serde_json::from_slice(body).map_err(|_| ClientError::Malformed)?;
    if quote.fee_cap_sats > fee_limit_sats {
        return Err(ClientError::Malformed);
    }
    Ok(quote.fee_cap_sats)
}

/// `text` as one path segment.
fn segment(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'@' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl PayoutClient {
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

    pub async fn status(&self) -> Result<PayoutTerms, ClientError> {
        json(
            self.http
                .transport()
                .get(&self.http.url("status"), MAX_RESPONSE_BYTES)
                .await?,
        )
    }

    /// The terms of the Lightning address `address`, as the service reads
    /// them from the address's own service. They are those of the address
    /// asked for, in whatever letter case: an answer naming another is
    /// refused ([`ClientError::Malformed`]), as a payer shown it would
    /// approve, and pay, a payee it never entered. The address is read as
    /// a payment reads it ([`destination`]).
    pub async fn address(&self, address: &str) -> Result<AddressTerms, ClientError> {
        let address = destination(address);
        let terms: AddressTerms = json(
            self.http
                .transport()
                .get(
                    &self.http.url(&format!("address/{}", segment(address))),
                    MAX_RESPONSE_BYTES,
                )
                .await?,
        )?;
        if !terms.address.eq_ignore_ascii_case(address.trim()) {
            return Err(ClientError::Malformed);
        }
        Ok(terms)
    }

    /// The routing fee cap, in whole sats, the service quotes for paying
    /// `sats` to `to` (`POST /fee-quote`): `sats` is the amount a fixed
    /// invoice names, else the payer's whole budget, which the cap then
    /// comes out of. The destination is read as a payment reads it
    /// ([`destination`]). A cap above `fee_limit_sats`, the most the
    /// service's terms let a payer reserve ([`PayoutTerms::fee_limit_sats`]),
    /// is refused ([`ClientError::Malformed`]): the service would refuse a
    /// coin funding it.
    pub async fn fee_quote(
        &self,
        to: &str,
        sats: u64,
        fee_limit_sats: u64,
    ) -> Result<u64, ClientError> {
        let request = serde_json::json!({ "to": destination(to), "sats": sats });
        let response = self
            .http
            .transport()
            .post(
                &self.http.url("fee-quote"),
                "application/json",
                request.to_string().into_bytes(),
                MAX_RESPONSE_BYTES,
            )
            .await?;
        fee_cap(&body(response)?, fee_limit_sats)
    }

    /// Payout `id`; `None` if the service holds none.
    pub async fn payout(&self, id: &str) -> Result<Option<PayoutStatus>, ClientError> {
        self.payout_to(id, None).await
    }

    /// Payout `id` as it stands for the coin that goes back to the address
    /// `refund` (hex): several coins can have been paid under one id, each
    /// after the last was returned, and each names a refund address of its
    /// own. An answer that does not say it is of that coin is refused
    /// ([`ClientError::Malformed`]): the last one's `refunded` would settle
    /// a payment still under way.
    pub async fn payout_to(
        &self,
        id: &str,
        refund: Option<&str>,
    ) -> Result<Option<PayoutStatus>, ClientError> {
        let query = refund.map_or(String::new(), |r| format!("?refund={}", segment(r)));
        let response = self
            .http
            .transport()
            .get(
                &self.http.url(&format!("payouts/{}{query}", segment(id))),
                MAX_RESPONSE_BYTES,
            )
            .await?;
        if response.status == 404 {
            return Ok(None);
        }
        let status: PayoutStatus = json(response)?;
        if refund.is_some() && status.refund.as_deref() != refund {
            return Err(ClientError::Malformed);
        }
        Ok(Some(status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A payout's reason is kept with the payment and shown, so it is read
    /// short and without control characters.
    #[test]
    fn a_payouts_reason_is_read_short_and_printable() {
        let status = |reason: serde_json::Value| -> PayoutStatus {
            serde_json::from_value(serde_json::json!({
                "id": "a", "state": "sending", "amount": 1,
                "destination": {"address": {"address": "a@b.c", "metadata_hash": "00"}},
                "reason": reason,
            }))
            .unwrap()
        };
        let reason = status(format!("no\u{1b}[2J\n{}", "x".repeat(60_000)).into())
            .reason
            .unwrap();
        assert!(reason.starts_with("no[2Jxxx"));
        assert_eq!(reason.chars().count(), crate::rpc::SERVICE_TEXT_CHARS);
        assert_eq!(status(serde_json::Value::Null).reason, None);
    }

    /// A fee quote is a whole, non-negative number of sats within the
    /// service's own limit; anything else is a malformed answer.
    #[test]
    fn a_fee_quote_is_a_whole_number_of_sats_within_the_limit() {
        let cap = |body: &str| fee_cap(body.as_bytes(), 10);
        assert_eq!(cap(r#"{"fee_cap_sats":0}"#).unwrap(), 0);
        assert_eq!(cap(r#"{"fee_cap_sats":7}"#).unwrap(), 7);
        assert_eq!(cap(r#"{"fee_cap_sats":10}"#).unwrap(), 10);
        for body in [
            r#"{"fee_cap_sats":11}"#,
            r#"{"fee_cap_sats":-1}"#,
            r#"{"fee_cap_sats":1.5}"#,
            r#"{"fee_cap_sats":"3"}"#,
            r#"{"fee_cap_sats":null}"#,
            r#"{}"#,
            "3",
            "",
        ] {
            assert!(matches!(cap(body), Err(ClientError::Malformed)), "{body}");
        }
    }
}
