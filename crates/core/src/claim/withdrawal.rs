//! Withdrawals: a coin paid to an L1 output script instead of an account.
//! (Lightning is paid through the Lightning payout service, as an ordinary payment to
//! its wallet: see [`crate::lightning`].)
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
//! sender going offline after, or the published coin — plus the opening.
//! The bridge checks it as a payee checks a handoff ([`WithdrawalClaim::verify`]),
//! completes the coin itself once the sigil lands, and pays the destination once
//! the sigil's block has its confirmation depth on L1.
//!
//! The bridge pays each coin at most once, recorded under its
//! [`withdrawal_key`]: a hash of the whole outgoing leaf, so the same leaf
//! proved again (under a later sigil of the same account, say) has the same
//! key, while another sender's coin, whatever its seed, has a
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
use secp256k1::{Keypair, Message, SECP256K1, SecretKey, XOnlyPublicKey};
use serde::{Deserialize, Serialize};

use crate::{
    claim::{
        coin::{Coin, CoinHandoff},
        sigil::Signature,
    },
    date,
    hash::{Digest, hash},
    relations::{AccountProver, Mock},
    resource::{
        id::{Address, PublicKey, tag},
        value::Value,
    },
};

/// Longest script a commitment is made to: Bitcoin's consensus limit on a
/// `scriptPubKey`. The policy restricts it much further.
pub const MAX_SCRIPT_BYTES: usize = 10_000;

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
/// An enum of one variant, so that its bincode encoding (variant index 0)
/// is the one claims have carried since version 12. **Protocol format.**
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WithdrawalOpening {
    Onchain {
        /// The raw `scriptPubKey` bytes, at most [`MAX_SCRIPT_BYTES`].
        script: Vec<u8>,
        salt: Digest,
    },
}

/// The withdrawal script is longer than [`MAX_SCRIPT_BYTES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptTooLong;

impl std::fmt::Display for ScriptTooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "withdrawal script exceeds {MAX_SCRIPT_BYTES} bytes")
    }
}

impl std::error::Error for ScriptTooLong {}

impl WithdrawalOpening {
    /// The withdrawal commitment `w`: the tagged hash
    ///
    /// ```text
    /// H(0x0e ‖ len(script)_le16 ‖ script ‖ salt)
    /// ```
    ///
    /// an unproven string under a label of its own, which occupies the
    /// coin's `recipient` field. The length prefix keeps the preimage
    /// unambiguous for every script length. An address is a proven record
    /// ([`Address::binding`]), so no withdrawal commitment is an address
    /// short of a hash collision. **Protocol format.**
    pub fn commitment(&self) -> Address {
        let Self::Onchain { script, salt } = self;
        let len = u16::try_from(script.len()).expect("withdrawal script within limits");
        Address(hash(tag::WITHDRAWAL, &[&len.to_le_bytes(), script, salt]))
    }

    /// The output script the withdrawal pays.
    pub fn onchain_script(&self) -> &[u8] {
        let Self::Onchain { script, .. } = self;
        script
    }

    /// Check the script is within [`MAX_SCRIPT_BYTES`]. Whether the bridge
    /// pays it is [`WithdrawalPolicy::check`]'s to say.
    pub fn validate(&self) -> Result<(), ScriptTooLong> {
        if self.onchain_script().len() > MAX_SCRIPT_BYTES {
            return Err(ScriptTooLong);
        }
        Ok(())
    }

    /// Whether this opens `recipient`.
    pub fn opens(&self, recipient: &Address) -> bool {
        self.validate().is_ok() && self.commitment() == *recipient
    }
}

/// The key the bridge records a paid withdrawal under: the tagged hash of
/// the coin's whole outgoing leaf,
///
/// ```text
/// H(0x0f ‖ seed ‖ recipient ‖ amount_le)
/// ```
///
/// A function of the leaf alone, so one coin has one key however many
/// sigils finalise it, and two coins never share one. It links the payout
/// that carries it to nothing on the ledger: the leaf is private to the
/// sender and the bridge. **Protocol format.**
pub fn withdrawal_key(coin: &Coin) -> Digest {
    hash(
        tag::WITHDRAWAL_KEY,
        &[
            &coin.seed,
            &coin.recipient.to_bytes(),
            &coin.amount.0.to_le_bytes(),
        ],
    )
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
    /// The value limits alone, without the script's dust limit.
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

/// The run of UTC days on which an operator takes new withdrawals: from
/// 00:00 UTC on `opens` to the end of `closes`, either bound absent for
/// none. Like the policy it is an admission rule: a bridge refuses a claim
/// of a coin it holds no claim for before it opens, and after it closes
/// one whose coin was not on the ledger by then; the Lightning payout
/// service returns a coin received outside it. What was admitted is still
/// paid and followed after the close.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WithdrawalWindow {
    /// The first day withdrawals are taken (days since the Unix epoch).
    opens: Option<u32>,
    /// The last day withdrawals are taken.
    closes: Option<u32>,
}

/// Why a withdrawal window cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowError {
    /// `opens` or `closes` (named) is not a `YYYY-MM-DD` date.
    NotADate { bound: &'static str, value: String },
    /// `closes` is before `opens`.
    ClosesBeforeOpens,
}

impl std::fmt::Display for WindowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotADate { bound, value } => {
                write!(f, "{bound} {value:?} is not a YYYY-MM-DD date")
            }
            Self::ClosesBeforeOpens => f.write_str("closes is before opens"),
        }
    }
}

impl std::error::Error for WindowError {}

/// Why a withdrawal is not taken now: outside the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowShut {
    /// Before the first day; the day it opens.
    NotYetOpen { opens: u32 },
    /// After the last day; that day.
    Closed { closes: u32 },
}

impl std::fmt::Display for WindowShut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotYetOpen { opens } => {
                write!(f, "withdrawals open on {} (UTC)", date::date_of_day(*opens))
            }
            Self::Closed { closes } => write!(
                f,
                "withdrawals closed on {} (UTC)",
                date::date_of_day(*closes)
            ),
        }
    }
}

impl std::error::Error for WindowShut {}

impl WithdrawalWindow {
    /// The window from `opens` to `closes`, each a `YYYY-MM-DD` date in UTC
    /// or absent ([`date::parse_date`]).
    pub fn parse(opens: Option<&str>, closes: Option<&str>) -> Result<Self, WindowError> {
        let day = |bound, value: Option<&str>| {
            value
                .map(|value| {
                    date::parse_date(value).ok_or_else(|| WindowError::NotADate {
                        bound,
                        value: value.to_owned(),
                    })
                })
                .transpose()
        };
        let window = Self {
            opens: day("opens", opens)?,
            closes: day("closes", closes)?,
        };
        if let (Some(opens), Some(closes)) = (window.opens, window.closes)
            && closes < opens
        {
            return Err(WindowError::ClosesBeforeOpens);
        }
        Ok(window)
    }

    /// The first day, as `YYYY-MM-DD`, if there is one.
    pub fn opens(&self) -> Option<String> {
        self.opens.map(date::date_of_day)
    }

    /// The last day, as `YYYY-MM-DD`, if there is one.
    pub fn closes(&self) -> Option<String> {
        self.closes.map(date::date_of_day)
    }

    /// Whether withdrawals are taken at `now` (Unix seconds).
    pub fn check(&self, now: u64) -> Result<(), WindowShut> {
        let today = date::day_of(now);
        match (self.opens, self.closes) {
            (Some(opens), _) if today < opens => Err(WindowShut::NotYetOpen { opens }),
            (_, Some(closes)) if today > closes => Err(WindowShut::Closed { closes }),
            _ => Ok(()),
        }
    }

    /// When the window shuts for good, in Unix seconds: the first second
    /// after its last day, if it has one. A bridge judges late claims from
    /// there by where their coins are on the ledger, not by the clock.
    pub fn closed_from(&self) -> Option<u64> {
        self.closes
            .map(|closes| (u64::from(closes) + 1) * date::DAY_SECS)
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
    /// The handoff does not verify: the coin's prepare proof or its
    /// publication fails, or the coin does not open in the pending tree the
    /// proof states.
    HandoffRejected,
    /// The opening is not of the coin's recipient field.
    WrongOpening,
    /// The script or value fails the bridge's policy.
    Policy(PolicyError),
}

impl std::fmt::Display for ClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HandoffRejected => f.write_str("the coin's handoff does not verify"),
            Self::WrongOpening => f.write_str("the opening is not of the coin's recipient"),
            Self::Policy(e) => e.fmt(f),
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
    /// This is necessary proof/policy validation, not evidence that a payout
    /// has succeeded.
    pub fn verify(&self, policy: &WithdrawalPolicy, prover: &P) -> Result<(), ClaimError> {
        let verifies = match &self.handoff {
            CoinHandoff::Coin(coin) => coin.check(prover).is_ok(),
            CoinHandoff::Pending(pending) => pending.verify(prover),
        };
        if !verifies {
            return Err(ClaimError::HandoffRejected);
        }
        if !self.opening.opens(&self.coin().recipient) {
            return Err(ClaimError::WrongOpening);
        }
        policy
            .check(self.opening.onchain_script(), self.coin().amount)
            .map_err(ClaimError::Policy)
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
/// The withdrawal key binds the whole leaf — seed, commitment and
/// amount — so the acknowledgement names exactly one coin. **Protocol
/// format.**
pub fn acknowledgement_message(bridge: &PublicKey, key: &Digest) -> Message {
    Message::from_digest(hash(
        tag::ACKNOWLEDGEMENT_MESSAGE,
        &[&bridge.to_bytes(), key],
    ))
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
    use crate::{claim::coin::PendingCoin, ledger::StateRoot};

    const B: u32 = crate::parameters::UNIQUENESS_WINDOW;

    #[test]
    fn a_withdrawal_window_takes_its_first_and_last_days_whole() {
        let day = |date| date::parse_date(date).unwrap() as u64 * date::DAY_SECS;
        let window = WithdrawalWindow::parse(Some("2026-12-25"), Some("2026-12-31")).unwrap();
        assert_eq!(window.opens().as_deref(), Some("2026-12-25"));
        assert_eq!(window.closes().as_deref(), Some("2026-12-31"));
        let shut = window.check(day("2026-12-25") - 1).unwrap_err();
        assert_eq!(shut.to_string(), "withdrawals open on 2026-12-25 (UTC)");
        assert_eq!(window.check(day("2026-12-25")), Ok(()));
        assert_eq!(window.check(day("2027-01-01") - 1), Ok(()));
        let shut = window.check(day("2027-01-01")).unwrap_err();
        assert_eq!(shut.to_string(), "withdrawals closed on 2026-12-31 (UTC)");

        // No bounds: always open. One bound: open on its side.
        assert_eq!(
            WithdrawalWindow::parse(None, None).unwrap().check(0),
            Ok(())
        );
        let opens = WithdrawalWindow::parse(Some("2026-12-09"), None).unwrap();
        assert!(opens.check(day("2026-12-09") - 1).is_err());
        assert_eq!(opens.check(u64::from(u32::MAX) * date::DAY_SECS), Ok(()));
        let closes = WithdrawalWindow::parse(None, Some("2026-12-31")).unwrap();
        assert_eq!(closes.check(0), Ok(()));
        // It shuts for good from the first second after its last day.
        let end = day("2027-01-01");
        assert_eq!(window.closed_from(), Some(end));
        assert!(window.check(end - 1).is_ok() && window.check(end).is_err());
        assert_eq!(opens.closed_from(), None);
        // One day: opens and closes the same day.
        let one = WithdrawalWindow::parse(Some("2026-12-31"), Some("2026-12-31")).unwrap();
        assert_eq!(one.check(day("2026-12-31") + 3_600), Ok(()));
    }

    #[test]
    fn a_withdrawal_window_must_be_dates_in_order() {
        assert_eq!(
            WithdrawalWindow::parse(Some("2026-12-31"), Some("2026-12-25")),
            Err(WindowError::ClosesBeforeOpens)
        );
        for (opens, closes) in [
            (Some("2026-12-32"), None),
            (None, Some("31 Dec 2026")),
            (Some("2026-12-25T00:00:00Z"), None),
        ] {
            assert!(matches!(
                WithdrawalWindow::parse(opens, closes),
                Err(WindowError::NotADate { .. })
            ));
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
            seed: [i; 32],
            recipient,
            amount: Value(amount),
            anchor: StateRoot::empty(),
        }
    }

    /// The pending coin a sender whose sigil over `coins`' payments was
    /// admitted hands the bridge for `coins[index]`.
    fn pending(coins: &[Coin], index: usize) -> PendingCoin {
        let payments: Vec<_> = coins.iter().map(|c| (c.recipient, c.amount)).collect();
        crate::testing::payment(&payments).pending(index)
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
        let mut preimage = vec![tag::WITHDRAWAL.0, 22, 0];
        preimage.extend_from_slice(&p2wpkh(0xab));
        preimage.extend_from_slice(&[0x01; 32]);
        assert_eq!(w.0, hash(crate::hash::Untagged, &[&preimage]));
        // Pinned, with the claim's bincode variant index.
        let onchain = opening(p2wpkh(0xab), 1);
        assert_eq!(
            hex::encode(onchain.commitment().0),
            "b3e7aae20a214d52a8a0e6d0658194a18fc8a70e8bdacca61dd61c919f9eaef5"
        );
        let bytes = crate::wire::encode(&onchain);
        assert_eq!(
            bytes[0], 0,
            "bincode Onchain variant index is protocol format"
        );
        assert_eq!(
            crate::wire::decode_exact::<WithdrawalOpening>(&bytes),
            Some(onchain.clone())
        );
        let oversized = opening(vec![0; MAX_SCRIPT_BYTES + 1], 1);
        assert_eq!(oversized.validate(), Err(ScriptTooLong));
        assert!(!oversized.opens(&oversized.commitment()));
        assert_eq!(onchain.validate(), Ok(()));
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
        let mut preimage = vec![tag::WITHDRAWAL_KEY.0];
        preimage.extend_from_slice(&coin.seed);
        preimage.extend_from_slice(&w.to_bytes());
        preimage.extend_from_slice(&5_000u64.to_le_bytes());
        assert_eq!(
            withdrawal_key(&coin),
            hash(crate::hash::Untagged, &[&preimage])
        );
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
        assert_eq!(
            (claim.coin().recipient, claim.coin().amount),
            (coins[1].recipient, coins[1].amount)
        );
        assert_eq!(claim.key(), withdrawal_key(claim.coin()));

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
                script: opening.onchain_script().to_vec(),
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
            pending.coin.coin.amount = Value(3_000);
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
