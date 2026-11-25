//! Withdrawals: a coin paid to an L1 output script or a BOLT11 Lightning
//! invoice instead of an account.
//!
//! A withdrawal is an ordinary payment whose recipient is not an account.
//! The coin's `recipient` field holds a [`WithdrawalOpening::commitment`]:
//! a hiding, binding commitment to the destination under a random
//! salt, in a hash domain of its own, so that no
//! 32-byte value opens both as an [`Address`] and as a withdrawal commitment.
//! `Receive` therefore credits a withdrawal coin to no account, and the
//! bridge pays no account coin. `Send` constrains nothing about the
//! recipient field, so sigil ingestion and the account relations are unchanged.
//!
//! The sender hands the bridge a [`WithdrawalClaim`]: the coin's ordinary
//! [`CoinHandoff`] — the pending coin as soon as the receipt is held, the
//! sender going offline after, or the completed proof — plus the opening.
//! The bridge checks it as a payee checks a handoff ([`WithdrawalClaim::verify`]),
//! completes the proof itself once the sigil lands, and pays the destination once
//! the sigil's block has its confirmation depth on L1.
//!
//! The bridge pays each coin at most once, recorded under its
//! [`withdrawal_key`]: a hash of the whole outgoing leaf, so the same leaf
//! proved again (under a later sigil of the same account, say) has the same
//! key, while another sender's coin, whatever its identifier, has a
//! different one. The salt plays no part in that: the commitment is binding,
//! so a leaf has one opening, and a second leaf to the same script is a
//! second coin, paid for by a second `Send`.
//!
//! The bridge's acknowledgement of a claim ([`BridgeKey::acknowledge`]) is
//! its BIP340 signature over the claim's withdrawal key: a record of what
//! was claimed that the sender can show, not a promise to pay before
//! finalisation.

pub use bitcoin::Network as L1Network;
use bitcoin::ScriptBuf;
use bitcoin::hashes::Hash;
use lightning_invoice::{Bolt11Invoice, Currency};
use secp256k1::{Keypair, Message, SECP256K1, SecretKey, XOnlyPublicKey};
use serde::{Deserialize, Serialize};

use crate::{
    claim::{
        coin::{Coin, CoinHandoff},
        sigil::Signature,
    },
    hash::{Digest, hash_bytes},
    relations::{AccountProver, Mock},
    resource::{
        id::{Address, PublicKey, tag},
        value::Value,
    },
};

/// Longest script a commitment is made to: Bitcoin's consensus limit on a
/// `scriptPubKey`. The policy restricts it much further.
pub const MAX_SCRIPT_BYTES: usize = 10_000;

/// Longest BOLT11 invoice accepted by the invoice parser.
pub const MAX_INVOICE_BYTES: usize = lightning_invoice::MAX_LENGTH;

/// Least lifetime an invoice must have left before a coin is spent to it.
/// The bridge pays only once the sigil's block has its confirmation depth,
/// and an invoice that expires in between leaves the coin spent and unpaid.
/// Ten minutes covers that wait on the test chains Lightning payouts run on.
/// A pre-spend rule only: a claim for a coin already spent is not held to it.
pub const MIN_INVOICE_LIFETIME_SECS: u64 = 600;

/// Validated BOLT11 invoice, with canonical lowercase encoding.
///
/// An invoice either names no amount, and the coin's value is what it pays,
/// or names exactly the coin's value ([`LightningInvoiceInfo::check_amount`]):
/// LNURL-pay services (Lightning addresses) answer with invoices for the
/// amount asked. One whose amount differs from the coin's is never paid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LightningInvoiceInfo {
    pub payment_hash: Digest,
    pub expires_at: u64,
    pub invoice: String,
    /// The amount the invoice itself names, in millisatoshis, if any.
    pub amount_msat: Option<u64>,
    /// The SHA-256 of the description the invoice commits to by hash (`h`),
    /// if it commits to one that way: LNURL-pay's metadata hash.
    pub description_hash: Option<Digest>,
}

/// The SHA-256 of LNURL-pay `metadata`, which an invoice made under it
/// commits to as its description hash (LUD-06).
pub fn lnurl_metadata_hash(metadata: &str) -> [u8; 32] {
    bitcoin::hashes::sha256::Hash::hash(metadata.as_bytes()).to_byte_array()
}

impl LightningInvoiceInfo {
    /// Check the Lightning node's success evidence against the signed invoice.
    pub fn verifies_preimage(&self, preimage: &Digest) -> bool {
        bitcoin::hashes::sha256::Hash::hash(preimage).to_byte_array() == self.payment_hash
    }

    /// Whether this invoice may be one made under LNURL-pay `metadata`: it
    /// commits to no description by hash, or to that metadata's SHA-256
    /// (LUD-06).
    pub fn commits_to_metadata(&self, metadata: &str) -> bool {
        self.description_hash
            .is_none_or(|hash| hash == lnurl_metadata_hash(metadata))
    }

    /// Whether the invoice has [`MIN_INVOICE_LIFETIME_SECS`] left at `now`:
    /// what a wallet and a bridge check before the coin is made.
    pub fn check_lifetime(&self, now: u64) -> Result<(), LightningInvoiceError> {
        if self.expires_at.saturating_sub(now) < MIN_INVOICE_LIFETIME_SECS {
            return Err(LightningInvoiceError::ExpiresSoon);
        }
        Ok(())
    }

    /// Whether `amount` is one this invoice can be paid with: positive, and
    /// the invoice's own amount if it names one. Returns it in millisatoshis.
    pub fn check_amount(&self, amount: Value) -> Result<u64, LightningInvoiceError> {
        check_invoice_amount(self.amount_msat, amount)
    }
}

/// Why an invoice or a caller-selected Lightning amount is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LightningInvoiceError {
    Invalid,
    AmountMismatch,
    WrongNetwork,
    Expired,
    ExpiresSoon,
    Overflow,
    InvalidAmount,
}

impl std::fmt::Display for LightningInvoiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid => "not a valid signed BOLT11 Lightning invoice",
            Self::AmountMismatch => {
                "the Lightning invoice asks for a different amount than the withdrawal"
            }
            Self::WrongNetwork => "a Lightning invoice of another network",
            Self::Expired => "the Lightning invoice has expired",
            Self::ExpiresSoon => {
                "the Lightning invoice expires too soon; use one valid for at least 10 more minutes"
            }
            Self::Overflow => "the Lightning amount or invoice expiry overflows",
            Self::InvalidAmount => "the Lightning amount must be positive",
        })
    }
}

impl std::error::Error for LightningInvoiceError {}

fn signed_invoice(invoice: &str) -> Result<Bolt11Invoice, LightningInvoiceError> {
    if invoice.len() > MAX_INVOICE_BYTES {
        return Err(LightningInvoiceError::Invalid);
    }
    // Bolt11Invoice's FromStr checks the signature and required fields.
    invoice.parse().map_err(|_| LightningInvoiceError::Invalid)
}

fn check_invoice_amount(
    invoice_msat: Option<u64>,
    amount: Value,
) -> Result<u64, LightningInvoiceError> {
    let msat = validate_lightning_amount(amount)?;
    if invoice_msat.is_some_and(|invoice| invoice != msat) {
        return Err(LightningInvoiceError::AmountMismatch);
    }
    Ok(msat)
}

/// Validate a signed invoice against a configured Bitcoin network
/// and a caller-supplied Unix timestamp. No clock or network access is used.
/// BOLT11's signet prefix cannot distinguish custom signets such as Mutinynet;
/// routing and the connected Lightning node must enforce that distinction.
pub fn parse_lightning_invoice(
    invoice: &str,
    expected_network: Option<L1Network>,
    now: u64,
) -> Result<LightningInvoiceInfo, LightningInvoiceError> {
    let parsed = signed_invoice(invoice.trim())?;
    let expected_currency = expected_network.map(|network| match network {
        L1Network::Bitcoin => Currency::Bitcoin,
        L1Network::Testnet | L1Network::Testnet4 => Currency::BitcoinTestnet,
        L1Network::Signet => Currency::Signet,
        L1Network::Regtest => Currency::Regtest,
    });
    if expected_currency.is_some_and(|currency| parsed.currency() != currency) {
        return Err(LightningInvoiceError::WrongNetwork);
    }
    let expires_at = parsed
        .expires_at()
        .ok_or(LightningInvoiceError::Overflow)?
        .as_secs();
    if now >= expires_at {
        return Err(LightningInvoiceError::Expired);
    }
    Ok(LightningInvoiceInfo {
        payment_hash: parsed.payment_hash().to_byte_array(),
        expires_at,
        invoice: parsed.to_string(),
        amount_msat: parsed.amount_milli_satoshis(),
        description_hash: match parsed.description() {
            lightning_invoice::Bolt11InvoiceDescriptionRef::Hash(hash) => {
                Some(hash.0.to_byte_array())
            }
            lightning_invoice::Bolt11InvoiceDescriptionRef::Direct(_) => None,
        },
    })
}

/// Return the selected amount in millisatoshis, rejecting zero and overflow
/// before a wallet spends its coin or a bridge calls a Lightning node.
pub fn validate_lightning_amount(amount: Value) -> Result<u64, LightningInvoiceError> {
    if amount.0 == 0 {
        return Err(LightningInvoiceError::InvalidAmount);
    }
    amount
        .0
        .checked_mul(1_000)
        .ok_or(LightningInvoiceError::Overflow)
}

/// The text was not an L1 address, or one of another network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddressError {
    Invalid,
    WrongNetwork,
}

impl std::fmt::Display for AddressError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid => f.write_str("not a Bitcoin address or a hex output script"),
            Self::WrongNetwork => f.write_str("a Bitcoin address of another network"),
        }
    }
}

impl std::error::Error for AddressError {}

/// The output script an L1 `address` pays: a Bitcoin address of `network`
/// (any network when `None`), or a raw `scriptPubKey` as hex.
pub fn script_of_address(
    address: &str,
    network: Option<L1Network>,
) -> Result<Vec<u8>, AddressError> {
    let address = address.trim();
    if let Ok(bytes) = hex::decode(address)
        && !bytes.is_empty()
        && ScriptType::of(&bytes).is_some()
    {
        return Ok(bytes);
    }
    let parsed: bitcoin::Address<bitcoin::address::NetworkUnchecked> =
        address.parse().map_err(|_| AddressError::Invalid)?;
    let checked = match network {
        Some(network) => parsed
            .require_network(network)
            .map_err(|_| AddressError::WrongNetwork)?,
        None => parsed.assume_checked(),
    };
    Ok(checked.script_pubkey().into_bytes())
}

/// The address `script` pays on `network`, for showing a withdrawal's
/// destination; `None` for a script no standard address spells.
pub fn address_of_script(script: &[u8], network: L1Network) -> Option<String> {
    bitcoin::Address::from_script(bitcoin::Script::from_bytes(script), network)
        .ok()
        .map(|address| address.to_string())
}

/// The destination of a withdrawal and the random salt that hides it.
/// Lightning invoices must use the canonical encoding returned by
/// [`parse_lightning_invoice`], and name no amount or exactly the coin's
/// ([`WithdrawalOpening::validate_amount`]). **Protocol format, version 12.**
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WithdrawalOpening {
    Onchain {
        /// The raw `scriptPubKey` bytes, at most [`MAX_SCRIPT_BYTES`].
        script: Vec<u8>,
        salt: Digest,
    },
    Lightning {
        /// Canonical signed BOLT11 invoice, amountless or for the coin's value.
        invoice: String,
        salt: Digest,
    },
}

impl WithdrawalOpening {
    /// The withdrawal commitment `w`: the tagged hash
    ///
    /// ```text
    /// Onchain:   H(0x0e ‖ len(script)_le16 ‖ script ‖ salt)
    /// Lightning: H(0x12 ‖ len(invoice)_le16 ‖ invoice_utf8 ‖ salt)
    /// ```
    ///
    /// which occupies the coin's `recipient` field. The length prefix keeps
    /// the preimage unambiguous for every destination length; the tag keeps it
    /// out of the address domain. **Protocol format.**
    pub fn commitment(&self) -> Address {
        let (tag, destination, salt) = match self {
            Self::Onchain { script, salt } => (tag::WITHDRAWAL, script.as_slice(), salt),
            Self::Lightning { invoice, salt } => {
                (tag::LIGHTNING_WITHDRAWAL, invoice.as_bytes(), salt)
            }
        };
        let len = u16::try_from(destination.len()).expect("withdrawal destination within limits");
        let mut preimage = Vec::with_capacity(1 + 2 + destination.len() + 32);
        preimage.push(tag);
        preimage.extend_from_slice(&len.to_le_bytes());
        preimage.extend_from_slice(destination);
        preimage.extend_from_slice(salt);
        Address(hash_bytes(&preimage))
    }

    pub fn onchain_script(&self) -> Option<&[u8]> {
        match self {
            Self::Onchain { script, .. } => Some(script),
            Self::Lightning { .. } => None,
        }
    }

    pub fn lightning_invoice(&self) -> Option<&str> {
        match self {
            Self::Onchain { .. } => None,
            Self::Lightning { invoice, .. } => Some(invoice),
        }
    }

    /// Check destination bounds and canonical invoice syntax,
    /// independently of a clock or a network. Runtime admission also checks
    /// the network, expiry, and the selected value before spending or paying.
    pub fn validate(&self) -> Result<(), LightningInvoiceError> {
        match self {
            Self::Onchain { script, .. } if script.len() <= MAX_SCRIPT_BYTES => Ok(()),
            Self::Onchain { .. } => Err(LightningInvoiceError::Invalid),
            Self::Lightning { invoice, .. } => {
                let parsed = signed_invoice(invoice)?;
                if parsed.to_string() != *invoice {
                    return Err(LightningInvoiceError::Invalid);
                }
                parsed.expires_at().ok_or(LightningInvoiceError::Overflow)?;
                Ok(())
            }
        }
    }

    /// Whether a coin of `amount` can pay this destination: for Lightning, a
    /// positive amount, and the invoice's own if it names one. On-chain
    /// amounts are the policy's to check.
    pub fn validate_amount(&self, amount: Value) -> Result<(), LightningInvoiceError> {
        match self {
            Self::Onchain { .. } => Ok(()),
            Self::Lightning { invoice, .. } => {
                let parsed = signed_invoice(invoice)?;
                check_invoice_amount(parsed.amount_milli_satoshis(), amount).map(drop)
            }
        }
    }

    /// Whether this opens `recipient`.
    pub fn opens(&self, recipient: &Address) -> bool {
        let bounded = match self {
            Self::Onchain { script, .. } => script.len() <= MAX_SCRIPT_BYTES,
            Self::Lightning { invoice, .. } => invoice.len() <= MAX_INVOICE_BYTES,
        };
        bounded && self.commitment() == *recipient
    }
}

/// The key the bridge records a paid withdrawal under: the tagged hash of
/// the coin's whole outgoing leaf,
///
/// ```text
/// H(0x0f ‖ identifier ‖ recipient ‖ amount_le)
/// ```
///
/// A function of the leaf alone, so one coin has one key however many
/// sigils finalise it, and two coins never share one. It links the payout
/// that carries it to nothing on the ledger: the leaf is private to the
/// sender and the bridge. **Protocol format.**
pub fn withdrawal_key(coin: &Coin) -> Digest {
    let mut preimage = [0u8; 73];
    preimage[0] = tag::WITHDRAWAL_KEY;
    preimage[1..33].copy_from_slice(&coin.identifier);
    preimage[33..65].copy_from_slice(&coin.recipient.to_bytes());
    preimage[65..].copy_from_slice(&coin.amount.0.to_le_bytes());
    hash_bytes(&preimage)
}

/// The output script types a bridge may pay: the standard ones Bitcoin
/// relays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScriptType {
    P2pkh,
    P2sh,
    P2wpkh,
    P2wsh,
    P2tr,
}

impl ScriptType {
    /// The type of `script`, if it is one of the standard ones.
    pub fn of(script: &[u8]) -> Option<Self> {
        let script = ScriptBuf::from_bytes(script.to_vec());
        if script.is_p2wpkh() {
            Some(Self::P2wpkh)
        } else if script.is_p2tr() {
            Some(Self::P2tr)
        } else if script.is_p2wsh() {
            Some(Self::P2wsh)
        } else if script.is_p2pkh() {
            Some(Self::P2pkh)
        } else if script.is_p2sh() {
            Some(Self::P2sh)
        } else {
            None
        }
    }

    /// The type's name as the config and the API spell it.
    pub fn name(self) -> &'static str {
        match self {
            Self::P2pkh => "p2pkh",
            Self::P2sh => "p2sh",
            Self::P2wpkh => "p2wpkh",
            Self::P2wsh => "p2wsh",
            Self::P2tr => "p2tr",
        }
    }
}

impl std::str::FromStr for ScriptType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "p2pkh" => Ok(Self::P2pkh),
            "p2sh" => Ok(Self::P2sh),
            "p2wpkh" => Ok(Self::P2wpkh),
            "p2wsh" => Ok(Self::P2wsh),
            "p2tr" => Ok(Self::P2tr),
            other => Err(format!(
                "unknown script type `{other}`: expected p2pkh, p2sh, p2wpkh, p2wsh or p2tr"
            )),
        }
    }
}

/// What a bridge pays: the spec's `WITHDRAWAL_SCRIPTS` and
/// `MIN_WITHDRAWAL`. A wallet checks a withdrawal against it before the
/// coin is made, since a coin to a script the bridge cannot pay is spent
/// and unpayable; the bridge refuses a claim that fails it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WithdrawalPolicy {
    /// The script types paid.
    pub scripts: Vec<ScriptType>,
    /// The least value of a withdrawal coin, in satoshis. A coin must also
    /// clear its script's dust limit, whatever this is.
    pub min_value: Value,
    /// The greatest value of a withdrawal coin, in satoshis; `None` for no
    /// ceiling. A bound on what one claim can take from the bridge, whatever
    /// the ledger says the coin is worth.
    pub max_value: Option<Value>,
}

impl Default for WithdrawalPolicy {
    /// The native segwit types, and 1000 satoshis: above every one of their
    /// dust limits with room for a fee.
    fn default() -> Self {
        Self {
            scripts: vec![ScriptType::P2wpkh, ScriptType::P2wsh, ScriptType::P2tr],
            min_value: Value(1_000),
            max_value: None,
        }
    }
}

/// Why a withdrawal fails the bridge's policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyError {
    /// Not a standard output script, or a type the bridge does not pay.
    ScriptNotPayable,
    /// Below the bridge's minimum.
    BelowMinimum { min: Value },
    /// Above the bridge's ceiling for one withdrawal.
    AboveMaximum { max: Value },
    /// Below the script's L1 dust limit: no transaction could pay it.
    Dust { limit: Value },
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ScriptNotPayable => f.write_str("the bridge does not pay this script type"),
            Self::BelowMinimum { min } => {
                write!(f, "below the bridge's minimum withdrawal of {} sats", min.0)
            }
            Self::AboveMaximum { max } => {
                write!(f, "above the bridge's maximum withdrawal of {} sats", max.0)
            }
            Self::Dust { limit } => write!(f, "below the script's dust limit of {} sats", limit.0),
        }
    }
}

impl std::error::Error for PolicyError {}

impl WithdrawalPolicy {
    /// Common value limits for either payout rail. Lightning additionally
    /// checks positivity and millisatoshi conversion, without an L1 dust rule.
    pub fn check_value(&self, value: Value) -> Result<(), PolicyError> {
        if value < self.min_value {
            return Err(PolicyError::BelowMinimum {
                min: self.min_value,
            });
        }
        if let Some(max) = self.max_value
            && value > max
        {
            return Err(PolicyError::AboveMaximum { max });
        }
        Ok(())
    }

    /// Whether the bridge would pay `value` to `script`.
    pub fn check(&self, script: &[u8], value: Value) -> Result<(), PolicyError> {
        let kind = ScriptType::of(script).ok_or(PolicyError::ScriptNotPayable)?;
        if !self.scripts.contains(&kind) {
            return Err(PolicyError::ScriptNotPayable);
        }
        self.check_value(value)?;
        let limit = Value(
            ScriptBuf::from_bytes(script.to_vec())
                .minimal_non_dust()
                .to_sat(),
        );
        if value < limit {
            return Err(PolicyError::Dust { limit });
        }
        Ok(())
    }
}

/// What a sender hands the bridge: the coin's handoff, as it would hand a
/// payee, and the opening of its recipient field to the destination to pay.
///
/// Serialises to a hex string, like a handoff, for the submission; see the
/// `Display`/`FromStr` impls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct WithdrawalClaim<P: AccountProver = Mock> {
    pub handoff: CoinHandoff<P>,
    pub opening: WithdrawalOpening,
}

/// Why a claim is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimError {
    /// The handoff does not verify: the prepared sigil or coin proof fails,
    /// or the coin does not open under the sent coins it exposes.
    HandoffRejected,
    /// The opening is not of the coin's recipient field.
    WrongOpening,
    /// The script or value fails the bridge's policy.
    Policy(PolicyError),
    /// The Lightning invoice is malformed, noncanonical, names another amount,
    /// or the selected amount cannot be represented safely.
    Lightning(LightningInvoiceError),
}

impl std::fmt::Display for ClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HandoffRejected => f.write_str("the coin's handoff does not verify"),
            Self::WrongOpening => f.write_str("the opening is not of the coin's recipient"),
            Self::Policy(e) => e.fmt(f),
            Self::Lightning(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ClaimError {}

impl<P: AccountProver> WithdrawalClaim<P> {
    /// The coin claimed, untimed as its sender holds it.
    pub fn coin(&self) -> &Coin {
        self.handoff.coin()
    }

    /// The key the bridge records the payout under.
    pub fn key(&self) -> Digest {
        withdrawal_key(self.coin())
    }
}

impl<P: AccountProver> WithdrawalClaim<P> {
    /// What the bridge checks on submission, besides the receipt (checked
    /// against the key its network pins, which no relation holds) and its
    /// paid set: the handoff verifies as a payee would verify it, the
    /// opening is of the coin's recipient, and the destination and value pass
    /// `policy`. The handoff is decided by `prover`, the one the bridge holds
    /// for its network's consensus window.
    /// Lightning syntax, canonical encoding and safe value conversion
    /// are checked here; runtime admission separately checks network and expiry.
    /// This is necessary proof/policy validation, not evidence that a payout
    /// has succeeded or that a Lightning route remains available.
    pub fn verify(&self, policy: &WithdrawalPolicy, prover: &P) -> Result<(), ClaimError> {
        let verifies = match &self.handoff {
            CoinHandoff::Proof(proof) => prover.verify_coin(proof),
            CoinHandoff::Pending(pending) => pending.verify(prover),
        };
        if !verifies {
            return Err(ClaimError::HandoffRejected);
        }
        if !self.opening.opens(&self.coin().recipient) {
            return Err(ClaimError::WrongOpening);
        }
        match &self.opening {
            WithdrawalOpening::Onchain { script, .. } => policy
                .check(script, self.coin().amount)
                .map_err(ClaimError::Policy),
            WithdrawalOpening::Lightning { .. } => {
                self.opening.validate().map_err(ClaimError::Lightning)?;
                self.opening
                    .validate_amount(self.coin().amount)
                    .map_err(ClaimError::Lightning)?;
                policy
                    .check_value(self.coin().amount)
                    .map_err(ClaimError::Policy)
            }
        }
    }
}

/// The claim was not a hex-encoded withdrawal claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseClaimError;

impl std::fmt::Display for ParseClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not a valid withdrawal claim")
    }
}

impl std::error::Error for ParseClaimError {}

impl<P: AccountProver> std::fmt::Display for WithdrawalClaim<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(crate::wire::encode(self)))
    }
}

impl<P: AccountProver> std::str::FromStr for WithdrawalClaim<P> {
    type Err = ParseClaimError;

    fn from_str(s: &str) -> Result<Self, ParseClaimError> {
        let bytes = hex::decode(s.trim()).map_err(|_| ParseClaimError)?;
        crate::wire::decode_exact(&bytes).ok_or(ParseClaimError)
    }
}

/// The BIP340 message a bridge's acknowledgement is over: the tagged hash
///
/// ```text
/// H(0x10 ‖ bridge ‖ withdrawal key)
/// ```
///
/// The withdrawal key binds the whole leaf — identifier, commitment and
/// amount — so the acknowledgement names exactly one coin. **Protocol
/// format.**
pub fn acknowledgement_message(bridge: &PublicKey, key: &Digest) -> Message {
    let mut preimage = [0u8; 65];
    preimage[0] = tag::ACKNOWLEDGEMENT_MESSAGE;
    preimage[1..33].copy_from_slice(&bridge.to_bytes());
    preimage[33..].copy_from_slice(key);
    Message::from_digest(hash_bytes(&preimage))
}

/// Whether `acknowledgement` is `bridge`'s acknowledgement of the claim
/// with withdrawal key `key`.
pub fn verify_acknowledgement(
    bridge: &PublicKey,
    key: &Digest,
    acknowledgement: &Signature,
) -> bool {
    SECP256K1
        .verify_schnorr(
            &acknowledgement.0,
            &acknowledgement_message(bridge, key),
            &bridge.0,
        )
        .is_ok()
}

/// The bridge's identity: the BIP340 key it acknowledges claims with, and
/// which a wallet pins to check acknowledgements. Distinct from the
/// publisher's, the validator's and the DA funding key; the multisig that
/// holds the deposited BTC is outside this demo.
#[derive(Clone)]
pub struct BridgeKey(Keypair);

impl BridgeKey {
    pub fn new(secret: SecretKey) -> Self {
        Self(Keypair::from_secret_key(SECP256K1, &secret))
    }

    /// The x-only public key wallets pin.
    pub fn public(&self) -> PublicKey {
        PublicKey(XOnlyPublicKey::from_keypair(&self.0).0)
    }

    /// Acknowledge the claim with withdrawal key `key`: a record that it was
    /// received and verified, to be paid once its sigil lands with depth.
    pub fn acknowledge(&self, key: &Digest) -> Signature {
        Signature(
            SECP256K1
                .sign_schnorr_no_aux_rand(&acknowledgement_message(&self.public(), key), &self.0),
        )
    }
}

impl std::fmt::Debug for BridgeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BridgeKey({})", hex::encode(self.public().to_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        claim::{coin::PendingCoin, sigil::Nullifier},
        ledger::StateRoot,
        resource::id::IDSeed,
        state::account::account_state::sent_coin_opening,
        testing::{bundle, sigil},
    };

    const B: u32 = crate::parameters::UNIQUENESS_WINDOW;
    const MOCK: Mock = Mock {
        uniqueness_window: B,
    };

    fn invoice(currency: Currency, amount: Option<u64>, expiry: u64) -> String {
        let mut builder = lightning_invoice::InvoiceBuilder::new(currency)
            .description("Glass Coins withdrawal fixture".to_owned())
            .payment_hash(bitcoin::hashes::sha256::Hash::hash(&[7u8; 32]))
            .payment_secret(lightning_invoice::PaymentSecret([8u8; 32]))
            .duration_since_epoch(std::time::Duration::from_secs(1_700_000_000))
            .expiry_time(std::time::Duration::from_secs(expiry))
            .min_final_cltv_expiry_delta(18);
        if let Some(amount) = amount {
            builder = builder.amount_milli_satoshis(amount);
        }
        builder
            .build_signed(|message| {
                SECP256K1
                    .sign_ecdsa_recoverable(message, &SecretKey::from_slice(&[9u8; 32]).unwrap())
            })
            .unwrap()
            .to_string()
    }

    #[test]
    fn amountless_invoices_validate_signature_network_expiry_and_canonical_text() {
        let invoice = invoice(Currency::Signet, None, 3_600);
        let checked = parse_lightning_invoice(
            &invoice.to_uppercase(),
            Some(L1Network::Signet),
            1_700_000_001,
        )
        .unwrap();
        assert_eq!(checked.invoice, invoice);
        assert_eq!(checked.expires_at, 1_700_003_600);
        assert!(checked.verifies_preimage(&[7u8; 32]));
        assert_eq!(
            checked.check_lifetime(checked.expires_at - MIN_INVOICE_LIFETIME_SECS),
            Ok(())
        );
        assert_eq!(
            checked.check_lifetime(checked.expires_at - MIN_INVOICE_LIFETIME_SECS + 1),
            Err(LightningInvoiceError::ExpiresSoon)
        );
        assert_eq!(
            checked.check_lifetime(checked.expires_at + 1),
            Err(LightningInvoiceError::ExpiresSoon)
        );
        assert!(!checked.verifies_preimage(&[6u8; 32]));
        assert_eq!(
            parse_lightning_invoice(&invoice, Some(L1Network::Bitcoin), 1_700_000_001),
            Err(LightningInvoiceError::WrongNetwork)
        );
        assert_eq!(
            parse_lightning_invoice(&invoice, None, 1_700_003_600),
            Err(LightningInvoiceError::Expired)
        );
        assert_eq!(
            parse_lightning_invoice("lnbad", None, 0),
            Err(LightningInvoiceError::Invalid)
        );
        let mut invalid = invoice.into_bytes();
        let last = invalid.len() - 1;
        invalid[last] = if invalid[last] == b'q' { b'p' } else { b'q' };
        assert_eq!(
            parse_lightning_invoice(std::str::from_utf8(&invalid).unwrap(), None, 0),
            Err(LightningInvoiceError::Invalid)
        );
        assert_eq!(checked.amount_msat, None);
        assert_eq!(checked.check_amount(Value(5)), Ok(5_000));
        let amounted = parse_lightning_invoice(
            &self::invoice(Currency::Signet, Some(21_000), 3_600),
            None,
            0,
        )
        .unwrap();
        assert_eq!(amounted.amount_msat, Some(21_000));
        assert_eq!(amounted.check_amount(Value(21)), Ok(21_000));
        assert_eq!(
            amounted.check_amount(Value(22)),
            Err(LightningInvoiceError::AmountMismatch)
        );
        assert_eq!(
            amounted.check_amount(Value(0)),
            Err(LightningInvoiceError::InvalidAmount)
        );
        assert_eq!(checked.description_hash, None);
        let hashed = lightning_invoice::InvoiceBuilder::new(Currency::Signet)
            .description_hash(bitcoin::hashes::sha256::Hash::hash(b"[]"))
            .payment_hash(bitcoin::hashes::sha256::Hash::hash(&[7u8; 32]))
            .payment_secret(lightning_invoice::PaymentSecret([8u8; 32]))
            .duration_since_epoch(std::time::Duration::from_secs(1_700_000_000))
            .min_final_cltv_expiry_delta(18)
            .build_signed(|message| {
                SECP256K1
                    .sign_ecdsa_recoverable(message, &SecretKey::from_slice(&[9u8; 32]).unwrap())
            })
            .unwrap()
            .to_string();
        let parsed = parse_lightning_invoice(&hashed, None, 0).unwrap();
        assert!(parsed.commits_to_metadata("[]"));
        assert!(!parsed.commits_to_metadata("[[]]"));
        assert!(
            checked.commits_to_metadata("anything"),
            "no description hash"
        );
        assert_eq!(
            parse_lightning_invoice(&hashed, None, 0)
                .unwrap()
                .description_hash,
            Some(bitcoin::hashes::sha256::Hash::hash(b"[]").to_byte_array())
        );
        assert_eq!(
            parse_lightning_invoice(
                &self::invoice(Currency::Simnet, None, 3_600),
                Some(L1Network::Regtest),
                0
            ),
            Err(LightningInvoiceError::WrongNetwork)
        );
        assert!(
            parse_lightning_invoice(
                &self::invoice(Currency::BitcoinTestnet, None, 3_600),
                Some(L1Network::Testnet4),
                0
            )
            .is_ok()
        );
        assert_eq!(validate_lightning_amount(Value(1)), Ok(1_000));
        assert_eq!(
            validate_lightning_amount(Value(0)),
            Err(LightningInvoiceError::InvalidAmount)
        );
        assert_eq!(
            validate_lightning_amount(Value(u64::MAX)),
            Err(LightningInvoiceError::Overflow)
        );
    }

    #[test]
    fn lightning_commitment_is_typed_binds_the_signed_invoice_and_roundtrips() {
        let invoice = invoice(Currency::Signet, None, 3_600);
        let opening = WithdrawalOpening::Lightning {
            invoice: invoice.clone(),
            salt: [1u8; 32],
        };
        let mut preimage = vec![tag::LIGHTNING_WITHDRAWAL];
        preimage.extend_from_slice(&(invoice.len() as u16).to_le_bytes());
        preimage.extend_from_slice(invoice.as_bytes());
        preimage.extend_from_slice(&[1u8; 32]);
        assert_eq!(opening.commitment().0, hash_bytes(&preimage));
        assert_ne!(
            opening.commitment(),
            self::opening(invoice.into_bytes(), 1).commitment()
        );
        assert!(opening.opens(&opening.commitment()));
        assert_eq!(opening.validate(), Ok(()));
        assert!(opening.onchain_script().is_none());
        let bytes = crate::wire::encode(&opening);
        assert_eq!(
            crate::wire::decode_exact::<WithdrawalOpening>(&bytes),
            Some(opening.clone())
        );
        assert_eq!(
            bytes[0], 1,
            "bincode Lightning variant index is protocol format"
        );
        let onchain = self::opening(p2wpkh(0xab), 1);
        assert_eq!(crate::wire::encode(&onchain)[0], 0);
        assert_eq!(
            hex::encode(onchain.commitment().0),
            "f819067d642af8c1178c34dfb1ed248bddd382ad2e6c3b8b2c385bb09fae3ff1"
        );
        assert_eq!(
            hex::encode(opening.commitment().0),
            "0259cf32cd8cab465b074fdfda53e174247b82f0abc7a4c2b9283b41efc82ddf"
        );
        let uppercase = WithdrawalOpening::Lightning {
            invoice: opening.lightning_invoice().unwrap().to_uppercase(),
            salt: [1u8; 32],
        };
        assert_eq!(uppercase.validate(), Err(LightningInvoiceError::Invalid));
        let oversized = WithdrawalOpening::Lightning {
            invoice: "x".repeat(MAX_INVOICE_BYTES + 1),
            salt: [1u8; 32],
        };
        assert_eq!(oversized.validate(), Err(LightningInvoiceError::Invalid));
        assert!(!oversized.opens(&opening.commitment()));
    }

    /// A claim is decoded before anything about it is checked, so a declared
    /// invoice length far beyond the body must fail the decode rather than
    /// size an allocation (which aborts the process).
    #[test]
    fn claim_with_a_hostile_invoice_length_is_refused_without_allocating() {
        let opening = WithdrawalOpening::Lightning {
            invoice: invoice(Currency::Signet, None, 3_600),
            salt: [2u8; 32],
        };
        let coins = [coin_to(opening.commitment(), 1, 1)];
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending(&coins, 0))),
            opening: opening.clone(),
        };
        let bytes = crate::wire::encode(&claim);
        assert_eq!(
            crate::wire::decode_exact::<WithdrawalClaim>(&bytes),
            Some(claim)
        );

        // The opening is the claim's last field: keep the handoff and the
        // Lightning variant index, and declare a 2^50-byte invoice.
        let mut hostile = bytes[..bytes.len() - crate::wire::encode(&opening).len()].to_vec();
        hostile.push(1);
        hostile.push(0xFD);
        hostile.extend((1u64 << 50).to_le_bytes());
        assert_eq!(crate::wire::decode_exact::<WithdrawalClaim>(&hostile), None);
        assert_eq!(
            crate::wire::decode_exact::<WithdrawalOpening>(&hostile[hostile.len() - 10..]),
            None
        );
        assert!(hex::encode(&hostile).parse::<WithdrawalClaim>().is_err());
    }

    #[test]
    fn lightning_claim_checks_value_and_syntax_without_runtime_clock_or_dust() {
        let opening = WithdrawalOpening::Lightning {
            invoice: invoice(Currency::Signet, None, 3_600),
            salt: [2u8; 32],
        };
        let coins = [coin_to(opening.commitment(), 1, 1)];
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending(&coins, 0))),
            opening,
        };
        let policy = WithdrawalPolicy {
            min_value: Value(1),
            ..WithdrawalPolicy::default()
        };
        assert_eq!(
            claim.verify(
                &policy,
                &Mock {
                    uniqueness_window: B
                }
            ),
            Ok(()),
            "Lightning has no L1 dust floor"
        );
        assert_eq!(
            claim.verify(
                &WithdrawalPolicy::default(),
                &Mock {
                    uniqueness_window: B
                }
            ),
            Err(ClaimError::Policy(PolicyError::BelowMinimum {
                min: Value(1_000)
            }))
        );
        // An invoice for the coin's own value, as LNURL-pay hands out.
        let amounted = WithdrawalOpening::Lightning {
            invoice: invoice(Currency::Signet, Some(21_000), 3_600),
            salt: [2u8; 32],
        };
        assert_eq!(amounted.validate(), Ok(()));
        assert_eq!(amounted.validate_amount(Value(21)), Ok(()));
        let coins = [coin_to(amounted.commitment(), 21, 1)];
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending(&coins, 0))),
            opening: amounted,
        };
        assert_eq!(
            claim.verify(
                &policy,
                &Mock {
                    uniqueness_window: B
                }
            ),
            Ok(())
        );
        for (text, value, expected) in [
            (
                invoice(Currency::Signet, Some(1_000), 3_600),
                2,
                LightningInvoiceError::AmountMismatch,
            ),
            (
                invoice(Currency::Signet, Some(1_500), 3_600),
                1,
                LightningInvoiceError::AmountMismatch,
            ),
            (
                invoice(Currency::Signet, None, 3_600),
                0,
                LightningInvoiceError::InvalidAmount,
            ),
            (
                invoice(Currency::Signet, None, 3_600),
                u64::MAX,
                LightningInvoiceError::Overflow,
            ),
        ] {
            let opening = WithdrawalOpening::Lightning {
                invoice: text,
                salt: [2u8; 32],
            };
            let coins = [coin_to(opening.commitment(), value, 1)];
            let claim = WithdrawalClaim {
                handoff: CoinHandoff::Pending(Box::new(pending(&coins, 0))),
                opening,
            };
            assert_eq!(
                claim.verify(
                    &policy,
                    &Mock {
                        uniqueness_window: B
                    }
                ),
                Err(ClaimError::Lightning(expected))
            );
        }
    }

    /// A P2WPKH script: `OP_0 <20 bytes>`.
    fn p2wpkh(byte: u8) -> Vec<u8> {
        let mut s = vec![0x00, 0x14];
        s.extend_from_slice(&[byte; 20]);
        s
    }

    /// A P2TR script: `OP_1 <32 bytes>`.
    fn p2tr(byte: u8) -> Vec<u8> {
        let mut s = vec![0x51, 0x20];
        s.extend_from_slice(&[byte; 32]);
        s
    }

    /// A P2PKH script.
    fn p2pkh(byte: u8) -> Vec<u8> {
        let mut s = vec![0x76, 0xa9, 0x14];
        s.extend_from_slice(&[byte; 20]);
        s.extend_from_slice(&[0x88, 0xac]);
        s
    }

    fn opening(script: Vec<u8>, salt: u8) -> WithdrawalOpening {
        WithdrawalOpening::Onchain {
            script,
            salt: [salt; 32],
        }
    }

    fn coin_to(recipient: Address, amount: u64, i: u8) -> Coin {
        Coin {
            identifier: [i; 32],
            recipient,
            amount: Value(amount),
            anchor: StateRoot::empty(),
        }
    }

    /// A sender whose sigil over `coins` was admitted, and the pending coin
    /// it hands the bridge for `coins[index]`.
    fn pending(coins: &[Coin], index: usize) -> PendingCoin {
        let (id, mut account) =
            crate::testing::genesis_account_at(IDSeed([5u8; 32]), StateRoot::genesis());
        for coin in coins {
            account.state.sent = account.state.sent.append(&coin.outgoing_leaf());
        }
        crate::testing::refresh_account_stub(&mut account);
        let mut vrpc = crate::testing::range_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil(1_000_000)])]);
        let range = vrpc
            .range_non_inclusion(Nullifier::from(account.state.pubkey), &StateRoot::genesis())
            .expect("a real range within retention");
        let signed = id
            .genesis_privkey()
            .sign_account_state(&account.state.commit(7), range.root.digest());
        let ancestry = vrpc
            .root_consistency_between(&account.state.ledger_state, &range.root)
            .unwrap();
        let prepared = MOCK
            .prepare_sigil(
                &account,
                7,
                signed,
                range.root,
                &range.range,
                &ancestry.proof,
            )
            .unwrap();
        PendingCoin {
            prepared,
            coin: coins[index],
            index: index as u64,
            opening: sent_coin_opening(coins, index).expect("in range"),
            receipt: signed.sig,
        }
    }

    #[test]
    fn the_commitment_is_hiding_binding_and_not_an_address() {
        let a = opening(p2wpkh(1), 1);
        let b = opening(p2wpkh(1), 2);
        let c = opening(p2wpkh(2), 1);
        assert_eq!(a.commitment(), opening(p2wpkh(1), 1).commitment());
        assert_ne!(a.commitment(), b.commitment(), "the salt hides the script");
        assert_ne!(
            a.commitment(),
            c.commitment(),
            "the commitment binds the script"
        );
        assert!(a.opens(&a.commitment()));
        assert!(!b.opens(&a.commitment()));
        // The same bytes as an address-binding preimage: identity ‖ blind is
        // 64 bytes, and a 32-byte script with a 32-byte salt is 66 with its
        // length, under another tag besides.
        let script = [7u8; 32].to_vec();
        let w = opening(script, 9).commitment();
        assert_ne!(w.0, Address::binding(&[7u8; 32], &[9u8; 32]));
    }

    #[test]
    fn the_commitment_is_pinned() {
        let w = opening(p2wpkh(0xab), 0x01).commitment();
        let mut preimage = vec![tag::WITHDRAWAL, 22, 0];
        preimage.extend_from_slice(&p2wpkh(0xab));
        preimage.extend_from_slice(&[0x01; 32]);
        assert_eq!(w.0, hash_bytes(&preimage));
    }

    #[test]
    fn the_key_is_a_function_of_the_leaf_alone() {
        let w = opening(p2wpkh(1), 1).commitment();
        let coin = coin_to(w, 5_000, 1);
        assert_eq!(withdrawal_key(&coin), withdrawal_key(&coin));
        assert_eq!(
            withdrawal_key(&coin),
            withdrawal_key(&coin.anchored(StateRoot::genesis())),
            "the time a proof supplies is not part of the leaf"
        );
        assert_ne!(withdrawal_key(&coin), withdrawal_key(&coin_to(w, 5_000, 2)));
        assert_ne!(withdrawal_key(&coin), withdrawal_key(&coin_to(w, 5_001, 1)));
        let mut preimage = vec![tag::WITHDRAWAL_KEY];
        preimage.extend_from_slice(&coin.identifier);
        preimage.extend_from_slice(&w.to_bytes());
        preimage.extend_from_slice(&5_000u64.to_le_bytes());
        assert_eq!(withdrawal_key(&coin), hash_bytes(&preimage));
        assert_ne!(withdrawal_key(&coin), coin.outgoing_leaf());
    }

    #[test]
    fn the_policy_names_the_script_types_and_the_floor() {
        let policy = WithdrawalPolicy::default();
        assert_eq!(policy.check(&p2wpkh(1), Value(1_000)), Ok(()));
        assert_eq!(policy.check(&p2tr(1), Value(1_000)), Ok(()));
        assert_eq!(
            policy.check(&p2pkh(1), Value(1_000)),
            Err(PolicyError::ScriptNotPayable)
        );
        assert_eq!(
            policy.check(&[0x6a, 0x01, 0x00], Value(1_000)),
            Err(PolicyError::ScriptNotPayable),
            "OP_RETURN is no output anyone can spend"
        );
        assert_eq!(
            policy.check(&p2wpkh(1), Value(999)),
            Err(PolicyError::BelowMinimum { min: Value(1_000) })
        );
        let low = WithdrawalPolicy {
            scripts: vec![ScriptType::P2wpkh, ScriptType::P2pkh],
            min_value: Value(1),
            max_value: Some(Value(20_000)),
        };
        assert_eq!(low.check(&p2pkh(1), Value(600)), Ok(()));
        assert_eq!(low.check(&p2pkh(1), Value(20_000)), Ok(()));
        assert_eq!(
            low.check(&p2pkh(1), Value(20_001)),
            Err(PolicyError::AboveMaximum { max: Value(20_000) })
        );
        assert_eq!(
            low.check(&p2pkh(1), Value(500)),
            Err(PolicyError::Dust { limit: Value(546) })
        );
        assert_eq!(
            low.check(&p2wpkh(1), Value(293)),
            Err(PolicyError::Dust { limit: Value(294) })
        );
        assert_eq!(ScriptType::of(&p2wpkh(1)), Some(ScriptType::P2wpkh));
        assert_eq!(ScriptType::of(&p2tr(1)), Some(ScriptType::P2tr));
        assert_eq!("P2TR".parse::<ScriptType>(), Ok(ScriptType::P2tr));
        assert!("p2fun".parse::<ScriptType>().is_err());
    }

    #[test]
    fn a_claim_verifies_with_the_right_opening_and_a_payable_script() {
        let opening = opening(p2wpkh(3), 4);
        let coins = [
            coin_to(Address([1u8; 32]), 10, 1),
            coin_to(opening.commitment(), 2_000, 2),
        ];
        let policy = WithdrawalPolicy::default();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending(&coins, 1))),
            opening: opening.clone(),
        };
        assert_eq!(
            claim.verify(
                &policy,
                &Mock {
                    uniqueness_window: B
                }
            ),
            Ok(())
        );
        assert_eq!(
            claim.verify(
                &policy,
                &Mock {
                    uniqueness_window: B + 1
                }
            ),
            Err(ClaimError::HandoffRejected)
        );
        assert_eq!(claim.coin(), &coins[1]);
        assert_eq!(claim.key(), withdrawal_key(&coins[1]));

        // The claim round-trips through its hex form.
        let text = claim.to_string();
        assert_eq!(text.parse::<WithdrawalClaim>().unwrap(), claim);
        assert!("zz".parse::<WithdrawalClaim>().is_err());

        // An ordinary coin, to an address, is no withdrawal: its opening is
        // of nothing.
        let not_ours = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending(&coins, 0))),
            opening: opening.clone(),
        };
        assert_eq!(
            not_ours.verify(
                &policy,
                &Mock {
                    uniqueness_window: B
                }
            ),
            Err(ClaimError::WrongOpening)
        );

        // Another salt for the same script opens nothing either.
        let other_salt = WithdrawalClaim {
            opening: WithdrawalOpening::Onchain {
                script: opening.onchain_script().unwrap().to_vec(),
                salt: [5u8; 32],
            },
            ..claim.clone()
        };
        assert_eq!(
            other_salt.verify(
                &policy,
                &Mock {
                    uniqueness_window: B
                }
            ),
            Err(ClaimError::WrongOpening)
        );

        // A script the bridge does not pay fails the policy, with the right
        // opening.
        let legacy = super::WithdrawalOpening::Onchain {
            script: p2pkh(3),
            salt: [4u8; 32],
        };
        let coins = [coin_to(legacy.commitment(), 2_000, 2)];
        let unpayable = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending(&coins, 0))),
            opening: legacy,
        };
        assert_eq!(
            unpayable.verify(
                &policy,
                &Mock {
                    uniqueness_window: B
                }
            ),
            Err(ClaimError::Policy(PolicyError::ScriptNotPayable))
        );

        // A handoff that does not open under its prepared sigil is refused
        // before anything else.
        let mut forged = claim.clone();
        if let CoinHandoff::Pending(pending) = &mut forged.handoff {
            pending.coin.amount = Value(3_000);
        }
        assert_eq!(
            forged.verify(
                &policy,
                &Mock {
                    uniqueness_window: B
                }
            ),
            Err(ClaimError::HandoffRejected)
        );
    }

    #[test]
    fn an_address_or_a_hex_script_gives_its_output_script() {
        // A P2WPKH address on signet, and the script it pays.
        let signet = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";
        let script = script_of_address(signet, Some(L1Network::Signet)).unwrap();
        assert_eq!(ScriptType::of(&script), Some(ScriptType::P2wpkh));
        assert_eq!(script_of_address(signet, None).unwrap(), script);
        assert_eq!(
            script_of_address(signet, Some(L1Network::Bitcoin)),
            Err(AddressError::WrongNetwork)
        );
        assert_eq!(
            script_of_address(&hex::encode(&script), None).unwrap(),
            script
        );
        assert_eq!(
            script_of_address("nonsense", None),
            Err(AddressError::Invalid)
        );
        assert_eq!(
            script_of_address(&hex::encode([0x6a, 0x00]), None),
            Err(AddressError::Invalid),
            "hex that is no standard script is not taken for one"
        );
    }

    #[test]
    fn an_acknowledgement_names_one_key_under_one_bridge() {
        let bridge = BridgeKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap());
        let other = BridgeKey::new(SecretKey::from_slice(&[4u8; 32]).unwrap());
        let key = [8u8; 32];
        let ack = bridge.acknowledge(&key);
        assert!(verify_acknowledgement(&bridge.public(), &key, &ack));
        assert!(!verify_acknowledgement(&other.public(), &key, &ack));
        assert!(!verify_acknowledgement(&bridge.public(), &[9u8; 32], &ack));
        assert_eq!(ack, bridge.acknowledge(&key), "deterministic");
        assert_eq!(
            format!("{bridge:?}"),
            format!("BridgeKey({})", hex::encode(bridge.public().to_bytes()))
        );
    }
}
