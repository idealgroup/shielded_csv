//! The Lightning payout service's side of the wallet: the instructions a
//! payment to it carries ([`Instructions`]).

use serde::{Deserialize, Serialize};

/// The longest BOLT11 invoice paid through the service: with the rest of
/// the instructions it fits in a note ([`crate::message::MAX_NOTE_BYTES`]).
pub const MAX_INVOICE_CHARS: usize = 1024;

/// What a coin paid to the service's standing request asks of it, sealed
/// with the coin as its note ([`crate::service::Recipient::note`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instructions {
    /// The withdrawal this coin pays: 16 random bytes in hex, chosen by the
    /// wallet. The service pays one coin under it; any other is returned.
    /// Its status is `GET /payouts/{withdrawal}`.
    pub withdrawal: String,
    /// A Lightning address (lower-cased) or a canonical BOLT11 invoice.
    pub to: String,
    /// The sats the Lightning payee is paid: the coin's amount.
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
}

impl Instructions {
    /// What [`Self::metadata_hash`] names for LNURL-pay `metadata`.
    pub fn metadata_hash(metadata: &str) -> String {
        hex::encode(glass_core::claim::withdrawal::lnurl_metadata_hash(metadata))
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
