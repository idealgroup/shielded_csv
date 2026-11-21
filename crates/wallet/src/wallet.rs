//! A minimal client wallet over a real [`AccountState`].
//!
//! The wallet is the user-facing side of the protocol — the counterpart to the
//! [`Publisher`](crate::publisher::Publisher). It owns a BIP32 master seed and
//! a real account state (balance + coins): `send` debits that balance and
//! produces a [`Coin`] for the recipient; `finalise` signs the account-state
//! transition as a [`Transaction`] for the publisher; `ratchet` takes it up
//! once published.
//!
//! # Account ID, addresses, and keys
//!
//! Everything hangs off an [`ID`](glass_core::resource::id::ID) — a seed
//! bound to a ledger accumulator — fixed once at [`Wallet::generate`] and
//! never moved:
//!
//! - the **identity** ([`IDSeed::identity`]), the account id
//!   `H(accumulator ‖ genesis pubkey ‖ salt)`, which the committed
//!   [`AccountState::identity`] pins and every address opens to;
//! - the account's **diversified addresses**, `H(identity ‖ blind_i)` with
//!   per-index blinds derived from the seed — see [`Wallet::new_address`]. Many
//!   are valid at once and are mutually unlinkable, so a payer holding one
//!   cannot link it to payments made to another;
//! - the **key schedule** ([`IDSeed::ephemeral_privkey`]), BIP32 children of
//!   a master hashed from the seed and the accumulator, which supplies the
//!   three consecutive keys an account state carries. Its first is the
//!   **genesis key** ([`IDSeed::genesis_privkey`]), which nullifies the first
//!   transition and which the identity binds.
//!
//! The ID's accumulator is the **ledger's [`StateRoot`] digest** at creation —
//! the history MMR root, the one append-only, consistency-provable commitment
//! every node shape signs (see [`Wallet::generate_at`]). Because it is a
//! creation *lower bound* rather than a freshness requirement, `generate`
//! never needs connectivity: it takes the best root the device knows
//! ([`Wallet::generate_at`]) or falls back to the ledger's genesis root
//! ([`Wallet::generate`]), a protocol constant. A stale root is sound — it
//! only lengthens the genesis lifetime-uniqueness range, and the genesis root
//! gives the full-history range. Addresses are therefore issuable fully
//! offline in every case, and [`Wallet::next_nullifier`] is stable from
//! birth: later anchoring never moves it.
//!
//! The key at rotation index `i` is BIP32 child `i`; a ratchet bumps the
//! index. Addresses never change with it. The whole
//! [`AccountState`] is persisted as a bincode keyfile, but nothing secret in it
//! is *only* there: keys, the salt and address blinds all re-derive from the
//! seed plus the two counters, so a seed-plus-counter recovery restores them.
//!
//! # One sigil per key
//!
//! Two publications under one key would leave the account unable to prove
//! exclusion at its next spend, and consensus cannot stop them once they land
//! more than `B` blocks apart. The wallet therefore keeps at most one sigil
//! under a key alive: [`Wallet::finalise`] stores the sigil it signed, every
//! transition is refused until that sigil is ratcheted on, and a retry after
//! a failed submission resends the stored sigil
//! ([`Wallet::pending_transaction`]) rather than signing again. The one way
//! out of a pending sigil is proving it dead — its anchor older than the
//! protocol's `A` roots, so no block will ever accept it, and its nullifier
//! unpublished since — after which [`Wallet::abandon_dead_finalisation`]
//! drops it.
//!
//! # Lifetime-uniqueness anchor
//!
//! The account's anchor ([`AccountState::anchor`]) is the root the ledger had
//! right after the block the current ephemeral key became spendable in, and
//! the start of the range a lifetime non-inclusion proof must cover
//! ([`Wallet::verify_lifetime_uniqueness`]). The range locates it by proof —
//! its newest block, opened under the root — so the wallet keeps no history
//! point for it, only the root itself.
//!
//! # Sending, finalising, and ratcheting
//!
//! The wallet follows the spec's transitions one at a time. [`Wallet::send`]
//! is *update outgoing coin accumulator*: it debits the balance and adds a
//! coin to `sentCoins`, signing nothing. Any number of sends accumulate on
//! the current state. [`Wallet::finalise`] then signs the one sigil that
//! publishes that state — every pending coin included — and records the
//! state it signed. [`Wallet::ratchet`] (the CLI's
//! `ratchet`) takes up its publication: the account moves to the root the
//! publication proof verifies under, every sent coin is finalised (the
//! finalised index moves to the sent count), and the key schedule
//! rotates. Until then, every transition on the
//! state — `send`, `finalise`, receiving a coin, advancing the ledger state —
//! is refused ([`WalletError::PublicationPending`]): the pending sigil
//! commits to a fixed state, and the next state's anchor is the root it
//! lands in, so nothing can be built on top of it before it is ratcheted on. Ratcheting records the key the sigil exposed ([`Wallet::ratcheted`]),
//! so no publication is ratcheted on twice
//! ([`WalletError::AlreadyRatcheted`]).
//!
//! # Prepared sigils and handoffs
//!
//! [`Wallet::finalise`] does not just sign the sigil: it proves the spec's
//! `PrepareSigil` over it ([`PreparedSigil`]) — the state it commits to is
//! valid, the key it exposes was unpublished since the account's anchor —
//! and keeps that proof with the sigil. Once the publisher's receipt is held,
//! every coin the sigil finalises can be handed over at once as a
//! [`PendingCoin`] ([`Wallet::pending_coin`]): the prepared sigil, the coin's
//! opening in the sent coins it exposes, and the receipt. The payee verifies
//! it, and completes the coin proof itself once the sigil lands, from the
//! publication proof alone; the sender need not be online, nor ratchet
//! first. The sender's own [`Wallet::ratchet`] keeps the publication
//! ([`Finalisation`]), from which [`Wallet::coin_proof`] proves any finalised
//! coin for a payee that wants the whole proof.
//!
//! On the receiving side, [`Wallet::receive_pending`] keeps a verified
//! pending coin ([`Wallet::incoming`]) until its sigil lands, and
//! [`Wallet::receive_proof`] credits a coin proof — completed from a pending
//! coin or handed over whole — placing its time in this wallet's own
//! history. A coin is one payment by its identifier, which the account's
//! received-coins accumulator records, so it is credited once whatever time
//! it is handed over with.

use std::collections::BTreeMap;

use bip39::Mnemonic;
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305,
    aead::{Aead, Payload},
};
use rand::{RngExt, rngs::StdRng};
use serde::{Deserialize, Serialize};

use glass_core::account::{AccountState, BalanceError};
use glass_core::claim::coin::{Coin, CoinId};
use glass_core::claim::sigil::{AccountStateCommitment, Nullifier, Sigil, Signature};
use glass_core::claim::withdrawal::{WithdrawalClaim, WithdrawalOpening, withdrawal_key};
use glass_core::hash::Digest;
use glass_core::ledger::StateRoot;
use glass_core::ledger::mmr::MmrInclusionProof;
use glass_core::ledger::mmr::{MmrAccumulator, MmrConsistencyProof};
use glass_core::relations::RelationError;
use glass_core::relations::coin::{CoinHandoff, CoinWitness, PendingCoin};
use glass_core::relations::prepare_sigil::{PreparedSigil, prepare_sigil};
use glass_core::relations::state_transition::{
    Account, AccountValidityProof, genesis::genesis,
    incoming_coin::update_incoming_coin_accumulator,
    outgoing_coin::update_outgoing_coin_accumulator, ratchet, update_ledger_state,
};
use glass_core::resource::id::{Address, IDSeed, PrivateKey, PublicKey};
use glass_core::resource::value::Value;
use glass_core::state::account::account_state::{
    received_coin_absence, received_coins_smt, sent_coin_opening, sent_coins_mmr,
};
use glass_core::transaction::{Transaction, TxProof};
use glass_core::validator::AttestedRoot;
use glass_core::vrpc::{InclusionResponse, RangeNonInclusionResponse};

pub use crate::history::{Confirmation, Direction, Status, Transfer};
pub use crate::publisher::PublisherClient;

/// A client wallet: a BIP32 seed plus a real [`AccountState`].
#[derive(Clone, PartialEq, Eq)]
pub struct Wallet {
    seed: [u8; 32],
    /// Ephemeral rotation counter (see [`Wallet::ephemeral_privkey`]).
    index: u32,
    /// Blinding factor hiding the *state commitment* — distinct from the
    /// per-index address blinds, which derive from the seed.
    state_blind: u128,
    /// The ledger accumulator the account's ID is bound to — the `accumulator`
    /// in `H(0x01 ‖ accumulator ‖ P ‖ salt)`: the [`StateRoot`] digest at
    /// creation (the genesis root when no root is supplied). Fixed at
    /// generation, never changed: both the identity and the genesis key
    /// derive from it.
    id_accumulator: Digest,
    /// The keys this account has ratcheted on, oldest first: the nullifier
    /// each published sigil exposed. Each sigil ratchets the account once
    /// ([`Self::ratchet`] refuses a key already here), and the count is the
    /// number of ratchets — which the rotation index equals.
    ratcheted: Vec<Nullifier>,
    /// How many diversified addresses have been issued; blind indices
    /// `0..addresses_issued` are this account's.
    addresses_issued: u32,
    /// The sigil [`Self::finalise`] signed over `state`, prepared, until
    /// [`Self::ratchet`] takes its publication up. Every transition on the
    /// account is refused meanwhile ([`WalletError::PublicationPending`]),
    /// so `state` stays the Σ it commits to. It is kept so a failed
    /// submission is retried with exactly the sigil already signed, never a
    /// second one under the same key, so the ratchet can match the
    /// publication against it, and so its coins can be handed over pending.
    pending: Option<Pending>,
    /// The last finalisation ratcheted on: the prepared sigil and its
    /// publication, from which [`Self::coin_proof`] proves any finalised
    /// coin. `None` until the first ratchet.
    finalisation: Option<Finalisation>,
    /// Coins handed to this wallet pending their sigil's publication
    /// ([`Self::receive_pending`]), oldest first, until each is credited or
    /// its sigil can no longer land.
    incoming: Vec<IncomingCoin>,
    /// The validity proof of `state`: what the relation that last advanced
    /// the account returned, and what the next transition verifies.
    proof: AccountValidityProof,
    /// The BIP39 entropy the seed was derived from, for backup; `None` for a
    /// wallet built from a raw seed.
    entropy: Option<[u8; 16]>,
    history: Vec<Transfer>,
    state: AccountState,
    /// The coins received, in order: the witnesses `state.received` is
    /// updated from, and what a fork rollback would read.
    received_coins: Vec<Coin>,
    /// Every coin sent, in order: the leaves of `state.sent`, from which a
    /// coin proof's opening is made. Those below `state.finalised_index`
    /// are finalised.
    sent_coins: Vec<Coin>,
    /// The sent coins that are withdrawals ([`Self::withdraw`]), with the
    /// openings the bridge pays against, oldest first.
    withdrawals: Vec<Withdrawal>,
    /// The escrow accounts this wallet tipped unregistered handles through
    /// ([`Escrow`]), oldest first.
    escrows: Vec<Escrow>,
    /// How many escrow accounts this wallet has opened, across all handles:
    /// the next one's epoch ([`Self::next_escrow_epoch`]). Kept apart from
    /// the records, which go once closed, so no epoch is used twice.
    escrows_opened: u32,
    /// The coins of this wallet's take-back sweeps that lost
    /// ([`Self::lost_sweeps`]), kept apart from the records for the same
    /// reason.
    lost_sweeps: Vec<CoinId>,
    /// The bundle a names service handed this wallet for each registered
    /// handle it tipped ([`TipPayee`]): its standing address for the handle.
    payees: Vec<TipPayee>,
    /// The addresses a top-up issued for bundles that no upload the names
    /// service accepted has named yet ([`PendingUpload`]): the next top-up
    /// uploads them again rather than issue more.
    upload_pending: Option<PendingUpload>,
    /// How many times the wallet has been saved, which orders its backups
    /// ([`Self::count_revision`]).
    revision: u64,
    /// Next publication-key position to refresh, across wallet reopen.
    publication_cursor: u64,
    /// Display-lookup backoff, shared by reopened wallets and tabs.
    publication_retries: BTreeMap<PublicationKey, PublicationRetry>,
}

/// Redacted: the seed, its entropy and the state blind are never printed.
impl std::fmt::Debug for Wallet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wallet")
            .field("id_accumulator", &self.id_accumulator)
            .field("index", &self.index)
            .field("revision", &self.revision)
            .field("pending", &self.pending)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// The format [`Persisted`] and [`Backup`] are written in.
/// [`Wallet::from_keyfile`] and [`Wallet::from_backup`] refuse any other.
// Format 24 adds the escrow accounts the wallet tipped unregistered X
// handles through, one per tip, each with its tip's coin proof and, while a
// take-back runs, the escrow account without its seed ([`Escrow`]); a count
// of the escrow accounts opened across all handles (the next escrow's
// epoch) and the coins of its take-back sweeps that lost
// ([`Wallet::lost_sweeps`]), both kept apart from the records; the bundles
// it keeps for registered handles ([`TipPayee`]); the handle a sent
// payment tipped ([`Transfer::tip`]) and the tip list it belongs to
// ([`crate::history::TipBatch`]); the bundles a top-up issued that no
// accepted upload named yet ([`PendingUpload`]); and each escrow's refund
// address ([`Escrow::refund`]).
// Format 23 adds typed Lightning withdrawal openings and pending payout state.
// Format 22 drops the DA height and confirmations from a paid withdrawal's
// outcome: the bridge no longer tells them. Format 21 adds the withdrawal
// token an unacknowledged claim goes to a
// gated bridge with, and the hashes of the tokens each withdrawal used. Format 20 adds withdrawal openings and outcomes to format 19's
// prepared handoffs, publication retries and independent delivery tracking.
// Formats 18 and 19 track completed-proof and successful-handoff delivery;
// neither includes withdrawal state. Older formats are refused without migration.
const KEYFILE_FORMAT: u32 = 25;

/// Retried display lookups never affect payment or proof validity.
const PUBLICATION_BACKOFF_STEPS: u8 = 12;
const PUBLICATION_SLOW_RETRY_SECONDS: u64 = 6 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) enum PublicationKey {
    Sent(Nullifier),
    Received(Digest),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PublicationRetry {
    attempts: u8,
    retry_after: u64,
}

/// Bounds on persisted incoming candidates, including replacements.
pub const INCOMING_KEPT: usize = 50;
pub const INCOMING_PER_COIN: usize = 4;
pub const INCOMING_BYTES: usize = 256 * 1024;

/// The nonce an encrypted backup starts with (XChaCha20-Poly1305).
const BACKUP_NONCE_BYTES: usize = 24;

/// A finalisation awaiting its ratchet: the sigil [`Wallet::finalise`]
/// signed, prepared — the spec's `PrepareSigil` proved over it and the
/// exclusion range it was signed on, so that the ratchet and every pending
/// coin's proof need only its publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub prepared: PreparedSigil,
    /// The receipt for the sigil, once it was admitted (the publisher's under
    /// L1 sequencing, the validator's under validator sequencing): its
    /// promise that the sigil will be ingested. Handed to each payee with
    /// its pending coin.
    pub receipt: Option<Signature>,
}

/// A finalisation ratcheted on: the prepared sigil, its publication proof,
/// and the consistency proof from the exclusion root to the publication root
/// — the witness [`Wallet::coin_proof`] proves every finalised coin from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finalisation {
    pub prepared: PreparedSigil,
    pub publication: InclusionResponse,
    pub chain: MmrConsistencyProof,
}

/// A coin handed to this wallet before its sigil landed, verified and kept
/// until it can be credited ([`Wallet::receive_pending`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncomingCoin {
    pub pending: PendingCoin,
    /// When the courier took it, in Unix seconds, if it came through one.
    pub posted_at: Option<u64>,
}

/// A withdrawal this wallet made: a sent payment whose recipient field is a
/// withdrawal commitment, with the opening the bridge needs to pay it. The
/// opening is not derivable from the seed, since the script is the user's
/// choice, so it is kept here beside the payment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Withdrawal {
    /// The history id of the payment: the coin paid to the commitment.
    pub payment: u64,
    pub opening: WithdrawalOpening,
    /// The bridge's acknowledgement of the claim, once it was handed over
    /// and the bridge answered.
    pub acknowledgement: Option<Signature>,
    /// How the bridge settled it, once it has.
    pub outcome: Option<WithdrawalOutcome>,
    /// The withdrawal token the claim goes to a gated bridge with
    /// ([`crate::withdrawal_tokens`]): kept from before the coin is made
    /// until the bridge acknowledges the claim, so every retry of an
    /// unacknowledged claim carries the same token and spends no other.
    pub token: Option<Vec<u8>>,
    /// The hash of every token this withdrawal was ever given
    /// ([`Wallet::set_withdrawal_token`]), kept for good: how the wallet,
    /// a restored one included, knows which of its tokens are used
    /// ([`Wallet::used_withdrawal_token`]) after `token` is cleared.
    pub token_ids: Vec<Digest>,
}

impl Withdrawal {
    /// Whether the claim is with the bridge.
    pub fn claimed(&self) -> bool {
        self.acknowledgement.is_some()
    }
}

/// How the bridge settled a withdrawal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WithdrawalOutcome {
    /// Paid: the bridge recorded the payout to the destination at `recorded_at`
    /// (Unix seconds). Ledger location is kept private by the bridge.
    Paid { recorded_at: u64 },
    /// The Glass coin is final, but its Lightning payment is still unpaid.
    /// A reason may require operator recovery; the original claim is retained.
    LightningPending { reason: Option<String> },
    /// No retained inclusion was found before the anchor became stale.
    /// On a pruned node this does not establish that it never landed.
    Expired,
    /// The bridge could not complete the coin's proof from the landed sigil.
    Rejected(String),
}

/// The most escrow records a wallet keeps ([`Wallet::escrows`]), one per
/// tip into escrow; the oldest closed ones are dropped first, and a new one
/// is refused when none can be.
pub const ESCROWS_KEPT: usize = 200;
/// The most coins of lost take-back sweeps a wallet keeps
/// ([`Wallet::lost_sweeps`]); the oldest goes first.
pub const LOST_SWEEPS_KEPT: usize = 200;
/// The most bytes of an escrow account's saved keyfile kept while a take-back
/// of it is under way.
pub const ESCROW_SWEEP_BYTES: usize = 512 * 1024;

/// The most kept bundles a wallet holds ([`Wallet::payees`]); the one kept
/// longest ago is dropped first.
pub const PAYEES_KEPT: usize = 500;
/// The longest kept bundle, encoded.
pub const PAYEE_REQUEST_BYTES: usize = 1_024;
/// The longest X user id kept with one.
pub const PAYEE_USER_ID_BYTES: usize = 32;

/// Whether `id` reads as an X account's numeric id, as a names service
/// names one: 1 to [`PAYEE_USER_ID_BYTES`] ASCII digits, so it shows as
/// itself wherever it is printed.
pub fn is_x_id(id: &str) -> bool {
    (1..=PAYEE_USER_ID_BYTES).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}
/// The bundle a names service handed this wallet for a registered X handle:
/// this sender's standing address for the handle. The design is pairwise:
/// the first lookup's bundle is kept with the handle, the account's X id and
/// the name key it was signed by, and every later tip to the handle pays it
/// again without asking the service for another. A service that later names
/// another key or account for the handle does not replace it silently
/// ([`crate::service::Error::NameKeyChanged`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TipPayee {
    /// The handle, normalised ([`crate::names::normalise_handle`]).
    pub handle: String,
    /// The account's numeric X id the service named.
    pub user_id: String,
    /// The name key, x-only hex, the bundle is signed by.
    pub key: String,
    /// The bundle: a payment request, signed by `key`, encoded.
    pub request: String,
    /// The service handed out its reusable last-resort bundle, which other
    /// senders may pay too.
    pub last_resort: bool,
}

/// The escrow account one tip of this wallet's went to, for an X handle no
/// wallet had registered at a names service. The account is the gift account
/// of [`Wallet::escrow_secret`]`(handle, epoch)`, which the wallet hands the
/// service with the tip's coin proof and re-derives to take the tip back.
/// Every tip into escrow opens an account of its own, at the wallet's next
/// epoch ([`Wallet::next_escrow_epoch`], counted across all handles): no
/// account is ever paid twice, so its one coin is all a sweep of it moves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Escrow {
    /// A signup tip is claimable by this X account, even after a rename.
    pub user_id: Option<String>,
    /// The handle, normalised ([`crate::names::normalise_handle`]).
    pub handle: String,
    pub epoch: u32,
    /// The escrow account's address: the tip's counterparty in the history.
    pub address: Address,
    /// The courier the tip's request named (the service's), to which its
    /// payment delivered the coin as any payment does.
    pub courier: String,
    /// When the tip was paid (Unix seconds).
    pub tipped_at: Option<u64>,
    /// When the wallet takes it back by itself: `escrow_days` after the
    /// tip, or the service's own expiry for it where that is earlier.
    pub expires_at: Option<u64>,
    /// Whether the service acknowledged holding the account credited with
    /// the tip's coin ([`crate::WalletService::refresh_tips`] hands it over
    /// once `proof` is kept).
    pub uploaded: bool,
    pub state: EscrowState,
    /// The tip's coin proof, kept from the ratchet that finalised it: what
    /// the service credits the account from, and what a take-back credits
    /// its own copy from, neither depending on the courier. Dropped once the
    /// account is closed.
    pub proof: Option<CoinProof>,
    /// The escrow account while a take-back of it is under way, so that a
    /// take-back cut short finishes the payment it signed: its record
    /// without its seed ([`Wallet::escrow_record`]), which the wallet derives
    /// again from its own ([`Wallet::escrow_account`]). Neither the keyfile
    /// nor the backup holds the escrow account's seed.
    pub sweep: Option<Vec<u8>>,
    /// The index of the address of this wallet's that a take-back sweeps
    /// the tip back to: issued by the first attempt that finds the tip
    /// credited to the account, and kept, so an attempt that stops before
    /// signing leaves it for the next rather than issue another.
    pub refund: Option<u32>,
}

/// The bundles [`crate::WalletService::top_up_bundles`] issued addresses
/// for, signed and uploaded, that no upload the names service accepted has
/// named: an upload refused, or whose answer never came. The next top-up
/// uploads these addresses again, as far as the key's upload hint shows
/// none of them was taken since, before it issues any more, so refusals,
/// however many, cost one batch of addresses at most. An upload refused
/// `409 used`, which no upload of them can pass, retires them instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingUpload {
    /// The address indexes, ascending, at most
    /// [`crate::names::MAX_TOP_UP`] + 1 of them.
    pub(crate) indexes: Vec<u32>,
    /// The upload hint's address the batch was built against
    /// ([`crate::names::Bundles::previous`]), as the service wrote it.
    pub(crate) previous: Option<String>,
}

/// The longest upload hint address a [`PendingUpload`] keeps (hex of an
/// address is 64).
pub(crate) const PENDING_PREVIOUS_CHARS: usize = 128;

/// Where an [`Escrow`] stands, as the tipping wallet knows it: each closed
/// state records only what this copy of the wallet has evidence for. The
/// ledger shows that the escrow account's key is spent, not by whose sweep:
/// the names service's for the handle's claim and a take-back by another
/// copy of this wallet look alike, and the service tells a sender nothing
/// that tells them apart for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EscrowState {
    /// Waiting for the handle's wallet to claim it.
    Open,
    /// Its account's key spent by a sweep this wallet did not sign, seen at
    /// `at` (Unix seconds): the handle's claim, or a take-back by another
    /// copy of this wallet. Which, this copy cannot tell.
    Spent { at: Option<u64> },
    /// The take-back this wallet signed, paying the coin `sweep`, found the
    /// account's key spent by another sigil (seen at `at`): this sweep can
    /// never land. Whose sweep won, this copy cannot tell either. The coin
    /// is also kept in [`Wallet::lost_sweeps`], which outlives the record.
    TakeBackLost { at: Option<u64>, sweep: CoinId },
    /// This wallet swept it back to itself, by request or, `expired`, because
    /// it was past its expiry.
    TakenBack { at: Option<u64>, expired: bool },
}

/// The persisted form of a wallet: the seed and the account it resumes.
/// Also the constructor argument for [`Wallet::build`], so there is one list
/// of fields rather than two.
#[derive(Serialize, Deserialize)]
struct Persisted {
    /// Always [`KEYFILE_FORMAT`].
    format: u32,
    seed: [u8; 32],
    /// The BIP39 entropy the seed derives from.
    entropy: Option<[u8; 16]>,
    account: AccountRecord,
}

/// What a wallet's backup holds, encrypted ([`Wallet::seal_backup`]): the
/// account without the seed.
#[derive(Serialize, Deserialize)]
struct Backup {
    /// Always [`KEYFILE_FORMAT`].
    format: u32,
    account: AccountRecord,
}

/// The account as the keyfile and the backup both hold it: the committed
/// [`AccountState`] plus the wallet-only material around it, everything a
/// wallet resumes from but the seed and its entropy. It holds no private
/// key.
///
/// The state is stored whole rather than as the handful of fields a reload
/// cannot re-derive. Every secret in it — the nullifying keys — still
/// derives from `(seed, id_accumulator, index)`
/// ([`Wallet::rotate_keys`]), so what is *recoverable* from a seed is
/// unchanged; carrying the struct just keeps one field list instead of two as
/// the state grows its finalisation half.
#[derive(Serialize, Deserialize)]
struct AccountRecord {
    /// How many times the wallet has been saved.
    revision: u64,
    /// Next publication-key position to refresh, across wallet reopen.
    publication_cursor: u64,
    /// Display-lookup backoff, shared by reopened wallets and tabs.
    publication_retries: BTreeMap<PublicationKey, PublicationRetry>,
    index: u32,
    /// The state-commitment blind (address blinds derive from the seed).
    state_blind: u128,
    /// The committed account state: balance, coin accumulator roots, and
    /// ledger anchors.
    state: AccountState,
    /// The nullifiers the account has ratcheted on, oldest first.
    ratcheted: Vec<Nullifier>,
    /// The ledger accumulator the account's ID is bound to. *Is* the account's
    /// identity, with the seed: losing it would derive a different account.
    id_accumulator: Digest,
    /// How many diversified addresses have been issued. The only address state
    /// worth persisting — the blinds themselves re-derive from the seed, so a
    /// seed-plus-counter recovery restores every address.
    addresses_issued: u32,
    /// The finalisation awaiting its ratchet (see [`Wallet`]).
    pending: Option<Pending>,
    /// The last finalisation ratcheted on.
    finalisation: Option<Finalisation>,
    /// Coins pending their sigil's publication.
    incoming: Vec<IncomingCoin>,
    /// The state's validity proof.
    proof: AccountValidityProof,
    history: Vec<Transfer>,
    /// The plaintext coins behind the state's accumulator roots.
    received_coins: Vec<Coin>,
    sent_coins: Vec<Coin>,
    /// The withdrawals among the sent coins, with their openings.
    withdrawals: Vec<Withdrawal>,
    /// The escrow accounts tips to unregistered handles went to.
    escrows: Vec<Escrow>,
    /// How many escrow accounts the wallet has opened.
    escrows_opened: u32,
    /// The coins of this wallet's take-back sweeps that lost.
    lost_sweeps: Vec<CoinId>,
    /// The bundles kept for registered handles this wallet tipped.
    payees: Vec<TipPayee>,
    /// The bundles a top-up issued that no accepted upload named yet.
    upload_pending: Option<PendingUpload>,
}

impl Wallet {
    /// A **cold** wallet: fresh seed, zero balance, ID bound to the ledger's
    /// genesis root ([`StateRoot::genesis`]), a protocol constant. Fully
    /// offline and always available.
    ///
    /// Binding the genesis root costs only a longer lifetime-uniqueness range
    /// for the genesis key — one spanning all history — and never blocks
    /// address issuance. Prefer [`Self::generate_at`] when a later root is
    /// already known.
    pub fn generate(rng: &mut StdRng) -> Self {
        Self::generate_at(rng, StateRoot::genesis())
    }

    /// The BIP39 mnemonic (12 words) the seed derives from — the backup
    /// half beside the account proof. `None` for a wallet built from a raw
    /// seed.
    pub fn mnemonic(&self) -> Option<Mnemonic> {
        self.entropy
            .map(|entropy| Mnemonic::from_entropy(&entropy).expect("16 bytes of entropy"))
    }

    /// The account `mnemonic` derives at `root`: the seed is the first 32
    /// bytes of the BIP39 seed (empty passphrase). Only the keys are
    /// deterministic; the state is a fresh genesis, so this restores an
    /// account that never spent or received.
    pub fn from_mnemonic(rng: &mut StdRng, mnemonic: &Mnemonic, root: StateRoot) -> Self {
        let mut entropy = [0u8; 16];
        let (bytes, len) = mnemonic.to_entropy_array();
        assert_eq!(len, 16, "a 12-word mnemonic");
        entropy.copy_from_slice(&bytes[..16]);
        Self::generate_with(rng, entropy, root)
    }

    /// A **warm** wallet: as [`Self::generate`], but with its ID bound to
    /// `root`'s digest — the best accumulator the device knows, cached from a
    /// prior sync or fetched now.
    ///
    /// The ID binds the ledger accumulator (the history MMR root): it is
    /// append-only, so the bound root stays provable as an ancestor of any
    /// later signed root by a consistency proof — the spec's *Update Global
    /// Accumulator* check — and every node shape signs it.
    ///
    /// The account's `ledger_state` is anchored at `root` too — the spec's
    /// Genesis constraint (set `ledgerState` to the bound accumulator). The
    /// caller must therefore have verified `root` (e.g. checked the
    /// validator's signature): from here every newer root has to prove itself
    /// an append-only successor via [`Self::update_ledger_state`].
    ///
    /// Any real root is sound; a stale one only lengthens the genesis range.
    /// Nothing here needs connectivity — the caller resolves where `root`
    /// came from.
    pub fn generate_at(rng: &mut StdRng, root: StateRoot) -> Self {
        let entropy: [u8; 16] = rng.random();
        Self::generate_with(rng, entropy, root)
    }

    /// [`Self::generate_at`] with the seed derived from `entropy` — the 12
    /// words' worth [`Self::mnemonic`] shows for backup — as the first 32
    /// bytes of the BIP39 seed (empty passphrase).
    fn generate_with(rng: &mut StdRng, entropy: [u8; 16], root: StateRoot) -> Self {
        let (id_accumulator, ledger_state) = (root.digest(), root);
        let seed = seed_of(entropy);
        let state = AccountState::genesis(
            IDSeed(seed).identity(&id_accumulator),
            IDSeed(seed)
                .ephemeral_privkey(&id_accumulator, 0)
                .derive_pubkey(),
            IDSeed(seed)
                .ephemeral_privkey(&id_accumulator, 1)
                .derive_pubkey(),
            ledger_state,
        );
        let Account { state, proof } =
            genesis(IDSeed(seed).salt(), state).expect("a fresh genesis state satisfies Genesis");
        Self::build(Persisted {
            format: KEYFILE_FORMAT,
            seed,
            entropy: Some(entropy),
            account: AccountRecord {
                revision: 0,
                publication_cursor: 0,
                publication_retries: BTreeMap::new(),
                index: 0,
                state_blind: rng.random(),
                state,
                ratcheted: Vec::new(),
                id_accumulator,
                addresses_issued: 1,
                pending: None,
                finalisation: None,
                incoming: Vec::new(),
                proof,
                history: Vec::new(),
                received_coins: Vec::new(),
                sent_coins: Vec::new(),
                withdrawals: Vec::new(),
                escrows: Vec::new(),
                escrows_opened: 0,
                lost_sweeps: Vec::new(),
                payees: Vec::new(),
                upload_pending: None,
            },
        })
        .expect("a freshly generated wallet is consistent")
    }

    /// Rebuild a wallet from its persisted form, refusing one whose fields
    /// disagree: the last finalisation must be the state's own anchor, since
    /// the coin proofs this wallet issues name the former and the relations
    /// check the latter.
    fn build(
        Persisted {
            seed,
            entropy,
            account: p,
            ..
        }: Persisted,
    ) -> Result<Self, WalletError> {
        // The words the wallet shows for backup must be the ones its seed
        // came from.
        if entropy.is_some_and(|entropy| seed_of(entropy) != seed) {
            return Err(WalletError::BadKeyfile);
        }
        // The key rotates exactly once per ratchet, and every ratchet is
        // recorded, so the rotation index is the count of them.
        if p.index as usize != p.ratcheted.len() {
            return Err(WalletError::BadKeyfile);
        }
        // Until the first ratchet moves it, the anchor is the root the
        // identity binds — what the genesis relation holds the account to.
        if p.ratcheted.is_empty() && p.state.anchor.digest() != p.id_accumulator {
            return Err(WalletError::BadKeyfile);
        }
        // The plaintext coins are the witnesses behind the state's roots, so
        // the roots have to be theirs, and the watermark within the list.
        if p.state.received.digest()
            != glass_core::ledger::accumulator::Accumulator::get_root(&received_coins_smt(
                &p.received_coins,
            ))
            || p.state.sent != sent_coins_mmr(&p.sent_coins).peaks()
            || p.state.finalised_index as usize > p.sent_coins.len()
        {
            return Err(WalletError::BadKeyfile);
        }
        let mut wallet = Self {
            seed,
            index: p.index,
            state_blind: p.state_blind,
            id_accumulator: p.id_accumulator,
            ratcheted: p.ratcheted,
            addresses_issued: p.addresses_issued.max(1),
            pending: p.pending,
            finalisation: p.finalisation,
            incoming: p.incoming,
            proof: p.proof,
            entropy,
            history: p.history,
            state: p.state,
            received_coins: p.received_coins,
            sent_coins: p.sent_coins,
            withdrawals: p.withdrawals,
            escrows: p.escrows,
            escrows_opened: p.escrows_opened,
            lost_sweeps: p.lost_sweeps,
            payees: p.payees,
            upload_pending: p.upload_pending,
            revision: p.revision,
            publication_cursor: p.publication_cursor,
            publication_retries: p.publication_retries,
        };
        // The identity and every key in the state are functions of the seed,
        // the ID accumulator and the rotation counter, so re-derive them: a
        // keyfile can then never carry a key that disagrees with its seed.
        wallet.state.identity = IDSeed(seed).identity(&p.id_accumulator);
        wallet.rotate_keys();
        // A pending sigil is the one `finalise` signed over this very state:
        // by its key, over its commitment, at its ledger state, with its
        // exclusion evidence ending there, and prepared over this state's
        // sent coins. The ratchet matches the publication against the sigil,
        // so the sigil has to be the state's own.
        if let Some(Pending { prepared, .. }) = &wallet.pending
            && (prepared.sigil.pubkey != wallet.state.pubkey
                || prepared.sigil.msg != wallet.commitment()
                || prepared.sigil.anchor != wallet.state.ledger_state.digest()
                || prepared.end != wallet.state.ledger_state
                || prepared.sent_root != wallet.state.sent_root()
                || prepared.sent_count != wallet.state.sent_count()
                || !prepared.verify())
        {
            return Err(WalletError::BadKeyfile);
        }
        // The last finalisation is the one the state anchors at, and
        // finalised exactly the coins below the watermark.
        if let Some(finalisation) = &wallet.finalisation
            && (finalisation.publication.root != wallet.state.anchor
                || finalisation.prepared.sent_count != wallet.state.finalised_index
                || !finalisation.prepared.verify())
        {
            return Err(WalletError::BadKeyfile);
        }
        // Bound persisted candidates too: keyfiles and backups are untrusted inputs.
        if wallet.incoming.len() > INCOMING_KEPT
            || wallet
                .incoming
                .iter()
                .map(|i| glass_core::wire::encode(i).len())
                .sum::<usize>()
                > INCOMING_BYTES
            || wallet.incoming.iter().any(|i| {
                wallet
                    .incoming
                    .iter()
                    .filter(|j| j.pending.coin.identifier == i.pending.coin.identifier)
                    .count()
                    > INCOMING_PER_COIN
            })
        {
            return Err(WalletError::BadKeyfile);
        }
        // Every pending incoming coin verifies and is addressed here.
        if wallet.incoming.iter().any(|incoming| {
            !incoming.pending.verify()
                || wallet.blind_for(incoming.pending.coin.recipient).is_none()
        }) {
            return Err(WalletError::BadKeyfile);
        }
        // Every withdrawal names a sent payment of this wallet whose
        // recipient its opening opens: the opening is what the bridge pays
        // against, so it has to be the coin's own.
        if wallet.withdrawals.iter().any(|w| {
            w.opening.validate().is_err()
                || !wallet.history.get(w.payment as usize).is_some_and(|t| {
                    t.id == w.payment
                        && t.direction == Direction::Sent
                        && w.opening.opens(&t.counterparty)
                })
        }) {
            return Err(WalletError::BadKeyfile);
        }
        // Escrow records are bounded like the incoming queue, name handles
        // the names service would take, keep their own tip's proof, and
        // name an epoch among those opened, each once.
        if wallet.escrows.len() > ESCROWS_KEPT
            || wallet.lost_sweeps.len() > LOST_SWEEPS_KEPT
            || wallet.escrows.iter().enumerate().any(|(i, e)| {
                e.epoch >= wallet.escrows_opened
                    || wallet.escrows[..i].iter().any(|f| f.epoch == e.epoch)
                    || e.proof
                        .as_ref()
                        .is_some_and(|p| p.coin.recipient != e.address)
                    || e.sweep
                        .as_ref()
                        .is_some_and(|s| s.len() > ESCROW_SWEEP_BYTES)
                    || e.refund.is_some_and(|i| i >= wallet.addresses_issued)
                    || e.user_id.as_deref().is_some_and(|id| !is_x_id(id))
                    || crate::names::normalise_handle(&e.handle).as_deref()
                        != Some(e.handle.as_str())
            })
        {
            return Err(WalletError::BadKeyfile);
        }
        // A kept sweep is the escrow account it names, as this wallet's seed
        // derives it: a record that does not open is refused here, never
        // read later as no sweep at all, which a take-back would replace.
        if wallet
            .escrows
            .iter()
            .any(|e| e.sweep.is_some() && wallet.escrow_account(e).is_err())
        {
            return Err(WalletError::BadKeyfile);
        }
        // A pending upload names addresses this wallet issued, each once,
        // ascending, no more than one top-up uploads.
        if let Some(pending) = &wallet.upload_pending
            && (pending.indexes.is_empty()
                || pending.indexes.len() > crate::names::MAX_TOP_UP + 1
                || pending.indexes.windows(2).any(|w| w[0] >= w[1])
                || pending
                    .indexes
                    .last()
                    .is_some_and(|&i| i >= wallet.addresses_issued)
                || pending
                    .previous
                    .as_ref()
                    .is_some_and(|p| p.len() > PENDING_PREVIOUS_CHARS))
        {
            return Err(WalletError::BadKeyfile);
        }
        // A tip's handle labels a sent payment, and is one the names
        // service would take.
        if wallet.history.iter().any(|t| {
            t.tip.as_ref().is_some_and(|handle| {
                t.direction != Direction::Sent
                    || crate::names::normalise_handle(handle).as_deref() != Some(handle.as_str())
            })
        }) {
            return Err(WalletError::BadKeyfile);
        }
        // Kept bundles too, one per handle, each a key and a request.
        if wallet.payees.len() > PAYEES_KEPT
            || wallet.payees.iter().enumerate().any(|(i, p)| {
                crate::names::normalise_handle(&p.handle).as_deref() != Some(p.handle.as_str())
                    || wallet.payees[..i].iter().any(|q| q.handle == p.handle)
                    || crate::names::parse_key(&p.key).is_none()
                    || p.request.len() > PAYEE_REQUEST_BYTES
                    || crate::request::PaymentRequest::decode(&p.request).is_err()
                    || !is_x_id(&p.user_id)
            })
        {
            return Err(WalletError::BadKeyfile);
        }
        // The proof's public inputs are the state's own.
        if !wallet.account().verify() {
            return Err(WalletError::BadKeyfile);
        }
        Ok(wallet)
    }

    /// Point the state's key material at the current rotation index: the two
    /// consecutive keys the account keeps in flight.
    ///
    /// ```text
    /// pubkey           = key(index)       exposed by the next spend
    /// nullifier_pubkey = key(index + 1)   promoted at the ratchet after
    /// ```
    ///
    /// so a ratchet is a bump of `index` and nothing else: both slots shift
    /// down one, matching the spec's `σ.pubkey = Σ.nullifier`. The key just
    /// spent (`key(index - 1)`) is not carried in the committed state — see
    /// [`Self::last_nullifier`] for how it is recovered. All of it is
    /// derived, never drawn — the account reconstructs whole from
    /// `(seed, id_accumulator, index)`, where the spec draws a fresh key per
    /// finalisation.
    ///
    /// Called from exactly two places: [`Self::build`], which re-derives what
    /// the index already implies, and [`Self::ratchet`], which bumps it first.
    fn rotate_keys(&mut self) {
        let seed = IDSeed(self.seed);
        self.state.pubkey = self.ephemeral_privkey().derive_pubkey();
        self.state.nullifier_pubkey = seed
            .ephemeral_privkey(&self.id_accumulator, self.index + 1)
            .derive_pubkey();
    }

    /// The account's identity digest — what all of its addresses open to, and
    /// what its committed state pins.
    pub fn identity(&self) -> Digest {
        self.state.identity
    }

    /// The account's first receiving address (blind index 0), always issued.
    pub fn address(&self) -> Address {
        self.address_at(0)
    }

    /// The account's diversified address at blind index `index`. Addresses are
    /// mutually unlinkable and all simultaneously valid; see [`Address`].
    pub fn address_at(&self, index: u32) -> Address {
        Address::derive(
            &self.state.identity,
            &IDSeed(self.seed).address_blind(index),
        )
    }

    /// Issue a **fresh** diversified address, bumping the issued counter.
    /// Hand a different one to every payer to keep them from linking payments.
    pub fn new_address(&mut self) -> Address {
        let index = self.addresses_issued;
        self.addresses_issued += 1;
        self.address_at(index)
    }

    /// How many addresses this wallet has issued — the only address state the
    /// keyfile needs, since the blinds re-derive from the seed.
    pub fn addresses_issued(&self) -> u32 {
        self.addresses_issued
    }

    /// The blind opening `address` as one of this account's own, if it is one:
    /// a scan over the issued indices (fine at demo scale; a real wallet would
    /// index it). `None` means the address is not this account's.
    fn blind_for(&self, address: Address) -> Option<Digest> {
        (0..self.addresses_issued)
            .map(|index| IDSeed(self.seed).address_blind(index))
            .find(|blind| Address::derive(&self.state.identity, blind) == address)
    }

    /// The key that signs the payment requests this wallet sends its
    /// contacts ([`IDSeed::contact_key`]).
    pub fn contact_key(&self) -> PrivateKey {
        IDSeed(self.seed).contact_key()
    }

    /// The current balance.
    pub fn balance(&self) -> Value {
        self.state.balance
    }

    /// The current ephemeral private key (nullifies the next transition) — the
    /// account's key schedule at this rotation index, see
    /// [`IDSeed::ephemeral_privkey`].
    fn ephemeral_privkey(&self) -> PrivateKey {
        IDSeed(self.seed).ephemeral_privkey(&self.id_accumulator, self.index)
    }

    /// The ledger accumulator this account's ID is bound to — `accumulator` in
    /// `H(0x01 ‖ accumulator ‖ P ‖ salt)`, fixed at [`Self::generate`].
    pub fn id_accumulator(&self) -> Digest {
        self.id_accumulator
    }

    /// The nullifier the *next* [`Self::send`] will spend: the current
    /// ephemeral public key. Lets a caller fetch proofs for the upcoming
    /// transition before building it.
    ///
    /// Stable from birth: the genesis key's accumulator is fixed at
    /// [`Self::generate`], so later anchoring never moves this.
    pub fn next_nullifier(&self) -> Nullifier {
        Nullifier::from(self.ephemeral_privkey().derive_pubkey())
    }

    /// The account's anchor ([`AccountState::anchor`]): the root the ledger
    /// had right after the block the current ephemeral key became spendable
    /// in, and the start of its lifetime-uniqueness range. For a genesis key
    /// that is the root the identity binds, and for every later key the root
    /// the publication proof verified under at [`Self::ratchet`].
    pub fn anchor(&self) -> StateRoot {
        self.state.anchor
    }

    /// The ledger root the account currently trusts — its `ledgerState`.
    pub fn ledger_state(&self) -> StateRoot {
        self.state.ledger_state
    }

    /// Set the ledger state directly, with no consistency check: a test
    /// fixture for placing a wallet at a known root. Real callers go through
    /// [`Self::update_ledger_state`].
    #[cfg(test)]
    pub(crate) fn set_ledger_state(&mut self, root: StateRoot) {
        self.state.ledger_state = root;
    }

    /// The account as the relations see it: the state and its validity proof.
    pub fn account(&self) -> Account {
        Account {
            state: self.state.clone(),
            proof: self.proof,
        }
    }

    /// Move to `state`, the transition from the current one that `relation`
    /// checks and proves; the account is left unchanged if it refuses.
    fn advance(
        &mut self,
        state: AccountState,
        relation: impl FnOnce(Account, AccountState) -> Result<Account, RelationError>,
    ) -> Result<(), WalletError> {
        let Account { state, proof } =
            relation(self.account(), state).map_err(WalletError::Relation)?;
        self.state = state;
        self.proof = proof;
        Ok(())
    }

    /// Advance the account's trusted ledger state to `new_root`, but only
    /// if it is a genuine append-only successor of the one held — so an
    /// untrusted server cannot feed the wallet a stale or forged root. Every
    /// wallet holds a real root from birth, the genesis root at the least,
    /// so there is no first root taken on trust: `consistency` must prove
    /// `new_root` extends the held root ([`MmrAccumulator::verify_consistency`])
    /// — the identity proof when the root is unchanged.
    ///
    /// The caller must have already verified `new_root` is validator-signed;
    /// this only establishes it succeeds the root the wallet already trusts.
    /// The spec's *Update ledger state*, checked by its relation.
    pub fn update_ledger_state(
        &mut self,
        new_root: StateRoot,
        consistency: &MmrConsistencyProof,
    ) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        if !MmrAccumulator::verify_consistency(
            &new_root.digest(),
            &self.state.ledger_state.digest(),
            consistency,
        ) {
            return Err(WalletError::UnchainableRoot);
        }
        let mut advanced = self.state.clone();
        advanced.ledger_state = new_root;
        self.advance(advanced, |account, claimed| {
            update_ledger_state::update_ledger_state(account, claimed, consistency.clone())
        })
    }

    /// Credit `amount` to the balance (bootstrap mint — no bridge yet). No
    /// relation creates value, so none runs; the balance is not among the
    /// validity proof's public inputs, so the proof still stands.
    pub fn mint(&mut self, amount: Value) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        self.state.mint(amount).map_err(WalletError::Balance)
    }

    /// Receive a coin addressed to any of this wallet's issued addresses.
    ///
    /// Finds the blind that opens `coin.recipient` as one of *our* addresses and
    /// hands it to [`AccountState::receive`], which re-derives and compares
    /// against the account's own pinned identity. A coin addressed to another
    /// account has no such opening here, whatever the caller knows about that
    /// account — see [`AccountState::receive`].
    ///
    /// Only a finalised coin — one carrying its time — is credited: a sender
    /// must be finalised before its coins can be received, and a coin with
    /// no time is not the form any sender's account holds. A coin is one
    /// payment however it is timed: the state refuses a repeated identifier.
    pub(crate) fn receive(&mut self, coin: &Coin) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        if !coin.is_finalised() {
            return Err(WalletError::Unfinalised);
        }
        let blind = self
            .blind_for(coin.recipient)
            .ok_or(WalletError::Balance(BalanceError::WrongRecipient))?;
        let absence = received_coin_absence(&self.received_coins, &coin.identifier)
            .ok_or(WalletError::Balance(BalanceError::AlreadyReceived))?;
        self.state
            .receive(coin, &blind, &absence)
            .map_err(WalletError::Balance)?;
        self.received_coins.push(*coin);
        self.record(Transfer {
            id: self.history.len() as u64,
            direction: Direction::Received,
            amount: coin.amount,
            counterparty: coin.recipient,
            coin: coin.identifier,
            nullifier: None,
            anchor: Some(coin.anchor),
            status: Status::Confirmed,
            confirmation: Confirmation::Confirmed,
            proof_delivered: false,
            handoff_delivered: false,
            timestamp: None,
            txid: None,
            courier: None,
            request_courier: None,
            tip: None,
            tip_batch: None,
        });
        Ok(())
    }

    /// The transfer history, oldest first.
    pub fn history(&self) -> &[Transfer] {
        &self.history
    }

    /// Sent payments the account has not ratcheted on yet.
    pub fn unconfirmed_payments(&self) -> impl Iterator<Item = &Transfer> {
        self.history.iter().filter(|t| {
            t.direction == Direction::Sent
                && matches!(
                    t.confirmation,
                    Confirmation::Pending | Confirmation::Published | Confirmation::L2Confirmed
                )
        })
    }

    /// Ratcheted sent payments whose completed proof has not been handed over,
    /// including payments delivered pending and failed proof deliveries.
    pub fn undelivered_payments(&self) -> impl Iterator<Item = &Transfer> {
        self.history.iter().filter(|t| {
            t.direction == Direction::Sent
                && t.confirmation == Confirmation::Confirmed
                && !t.proof_delivered
        })
    }

    /// Sent payments under the pending sigil whose coins have not been
    /// handed over yet: what [`Self::pending_coin`] can hand over once the
    /// receipt is held.
    pub fn unhanded_pending_payments(&self) -> impl Iterator<Item = &Transfer> {
        let pending = self.pending_sigil().map(Sigil::nullifier);
        self.history.iter().filter(move |t| {
            t.direction == Direction::Sent
                && t.nullifier == pending
                && matches!(
                    t.status,
                    Status::Published | Status::L2Confirmed | Status::DeliveryFailed
                )
        })
    }

    /// Mark sent payment `id` delivered, its coin handed over — pending with
    /// the receipt, or proven; false unless it is published or ratcheted on.
    pub fn mark_delivered(&mut self, id: u64) -> bool {
        let marked = self.set_delivery(id, Status::Delivered);
        if marked {
            let t = self.history.iter_mut().find(|t| t.id == id).unwrap();
            t.handoff_delivered = true;
            if t.confirmation == Confirmation::Confirmed {
                t.proof_delivered = true;
            }
        }
        marked
    }

    /// Mark sent payment `id`'s delivery failed; false unless it is
    /// published or ratcheted on.
    pub fn mark_delivery_failed(&mut self, id: u64) -> bool {
        self.set_delivery(id, Status::DeliveryFailed)
    }

    pub(crate) fn restore_delivery(&mut self, transfer: &Transfer) {
        if let Some(t) = self.history.iter_mut().find(|t| t.id == transfer.id) {
            t.status = transfer.status;
            t.proof_delivered = transfer.proof_delivered;
            t.handoff_delivered = transfer.handoff_delivered;
        }
    }

    pub(crate) fn set_delivery(&mut self, id: u64, status: Status) -> bool {
        if let Some(t) = self.history.iter_mut().find(|t| {
            t.id == id
                && t.direction == Direction::Sent
                && matches!(
                    t.status,
                    Status::Published
                        | Status::L2Confirmed
                        | Status::Confirmed
                        | Status::Delivered
                        | Status::DeliveryFailed
                )
        }) {
            t.status = status;
            true
        } else {
            false
        }
    }

    /// Whether a coin with this identifier has been credited.
    pub fn has_received(&self, identifier: &CoinId) -> bool {
        self.received_coins
            .iter()
            .any(|coin| &coin.identifier == identifier)
    }

    /// The most recent transfer.
    pub fn last_transfer(&self) -> Option<&Transfer> {
        self.history.last()
    }

    /// Stamp the most recent transfer with the platform's clock.
    pub fn stamp_last_transfer(&mut self, timestamp: Option<u64>) {
        if let Some(last) = self.history.last_mut() {
            last.timestamp = timestamp;
        }
    }

    /// Name the courier the most recent transfer's coin proof is delivered
    /// to, and the one its payment request named (the same unless the payer
    /// chose another destination).
    pub fn route_last_transfer(&mut self, courier: Option<String>, requested: Option<String>) {
        if let Some(last) = self.history.last_mut() {
            last.courier = courier;
            last.request_courier = requested;
        }
    }

    /// Record that the most recent transfer, a sent payment, tipped the X
    /// handle `handle` (normalised).
    pub(crate) fn tip_last_transfer(
        &mut self,
        handle: &str,
        batch: Option<crate::history::TipBatch>,
    ) {
        if let Some(last) = self.history.last_mut() {
            debug_assert_eq!(last.direction, Direction::Sent);
            last.tip = Some(handle.to_owned());
            last.tip_batch = batch;
        }
    }

    /// Link the most recent transfer to the DA transaction carrying its
    /// sigil.
    pub fn link_last_transfer(&mut self, txid: String) {
        if let Some(last) = self.history.last_mut() {
            last.txid = Some(txid);
            let key = match last.direction {
                Direction::Sent => last.nullifier.map(PublicationKey::Sent),
                Direction::Received => last.anchor.map(|a| PublicationKey::Received(a.0)),
            };
            if let Some(key) = key {
                self.publication_retries.remove(&key);
            }
        }
    }

    /// Link every payment the sigil `nullifier` exposes finalises to the DA
    /// transaction that carried it.
    pub fn link_publication(&mut self, nullifier: &Nullifier, txid: &str) {
        self.link_transfers(
            |t| t.direction == Direction::Sent && t.nullifier == Some(*nullifier),
            txid,
        );
        self.publication_retries
            .remove(&PublicationKey::Sent(*nullifier));
    }

    /// Link every coin received at the time `anchor` to the DA transaction
    /// that carried its sender's finalising sigil.
    pub fn link_received(&mut self, anchor: &StateRoot, txid: &str) {
        self.link_transfers(
            |t| t.direction == Direction::Received && t.anchor == Some(*anchor),
            txid,
        );
        self.publication_retries
            .remove(&PublicationKey::Received(anchor.0));
    }

    pub(crate) fn publication_cursor(&self) -> u64 {
        self.publication_cursor
    }

    pub(crate) fn set_publication_cursor(&mut self, cursor: u64) {
        self.publication_cursor = cursor;
    }

    pub(crate) fn publication_lookup_due(&self, key: PublicationKey, now: Option<u64>) -> bool {
        self.publication_retries
            .get(&key)
            .is_none_or(|retry| now.is_some_and(|now| now >= retry.retry_after))
    }

    pub(crate) fn record_publication_lookup(&mut self, key: PublicationKey, now: Option<u64>) {
        let retry = self.publication_retries.entry(key).or_default();
        retry.attempts = retry
            .attempts
            .saturating_add(1)
            .min(PUBLICATION_BACKOFF_STEPS);
        // Keep a slow retry for delayed DA posting, even after the fast phase.
        // Without a clock, a recorded key waits until the caller supplies one.
        let delay = if retry.attempts == PUBLICATION_BACKOFF_STEPS {
            PUBLICATION_SLOW_RETRY_SECONDS
        } else {
            5 << (retry.attempts - 1)
        };
        retry.retry_after = now.unwrap_or(0).saturating_add(delay);
    }

    // A lookup can supply only a link, never an instruction to erase one.
    fn link_transfers(&mut self, matches: impl Fn(&Transfer) -> bool, txid: &str) {
        for transfer in self.history.iter_mut().filter(|t| matches(t)) {
            if transfer.txid.as_deref() != Some(txid) {
                transfer.txid = Some(txid.to_owned());
            }
        }
    }

    /// Record that the publisher holds the sigil `nullifier` exposes: every
    /// payment it finalises is at least published. Retrying a submission
    /// cannot undo a verified publication or a completed ratchet or handoff.
    pub fn mark_published(&mut self, nullifier: &Nullifier) {
        for t in &mut self.history {
            if t.direction == Direction::Sent && t.nullifier == Some(*nullifier) {
                if t.confirmation == Confirmation::Pending {
                    t.confirmation = Confirmation::Published;
                }
                if t.status == Status::Pending {
                    t.status = Status::Published;
                }
            }
        }
    }

    /// Record that a publication proof for the pending sigil `nullifier`
    /// exposes verified under a validator-attested root: every payment it
    /// finalises is L2-confirmed, though not yet ratcheted on. True when
    /// that changed a status.
    pub fn mark_l2_confirmed(&mut self, nullifier: &Nullifier) -> bool {
        if self.pending_sigil().map(Sigil::nullifier) != Some(*nullifier) {
            return false;
        }
        let mut changed = false;
        for t in &mut self.history {
            if t.direction == Direction::Sent
                && t.nullifier == Some(*nullifier)
                && matches!(
                    t.confirmation,
                    Confirmation::Pending | Confirmation::Published
                )
            {
                t.confirmation = Confirmation::L2Confirmed;
                if matches!(t.status, Status::Pending | Status::Published) {
                    t.status = Status::L2Confirmed;
                }
                changed = true;
            }
        }
        changed
    }

    fn record(&mut self, transfer: Transfer) {
        self.history.push(transfer);
    }

    /// Credit the coin a [`CoinProof`] proves, as the incoming-coin relation
    /// would: the proof verifies, and the coin's time is placed in this
    /// wallet's history by `consistency` in whichever direction the two
    /// roots stand ([`MmrAccumulator::verify_consistency`], hash-only) —
    /// the identity proof when they are the same root. A wallet ahead of the
    /// coin's time keeps its ledger state; one behind it moves onto the
    /// coin's time, the same ledger-state advance any other move makes.
    ///
    /// Whether the proof's anchor is a root the validator signed is the
    /// caller's check, made before this ([`CoinProof::anchor_is_attested`]).
    /// A pending coin kept for the same identifier is dropped: the proof
    /// settles it.
    pub fn receive_proof(
        &mut self,
        proof: &CoinProof,
        consistency: &MmrConsistencyProof,
    ) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        if !proof.verify() {
            return Err(WalletError::CoinProofRejected);
        }
        let placed = self
            .placed_ledger_state(proof.time(), consistency)
            .ok_or(WalletError::UnchainableRoot)?;
        let coin = proof.credited();
        let blind = self
            .blind_for(coin.recipient)
            .ok_or(WalletError::Balance(BalanceError::WrongRecipient))?;
        let absence = received_coin_absence(&self.received_coins, &coin.identifier)
            .ok_or(WalletError::Balance(BalanceError::AlreadyReceived))?;
        let before = (
            self.state.clone(),
            self.received_coins.len(),
            self.history.len(),
        );
        self.receive(&coin)?;
        let mut credited = std::mem::replace(&mut self.state, before.0.clone());
        credited.ledger_state = placed;
        let checked = self.advance(credited, |account, claimed| {
            update_incoming_coin_accumulator(
                account,
                claimed,
                proof.clone(),
                blind,
                absence,
                consistency.clone(),
            )
        });
        if checked.is_err() {
            self.received_coins.truncate(before.1);
            self.history.truncate(before.2);
        } else {
            self.incoming
                .retain(|incoming| incoming.pending.coin.identifier != coin.identifier);
        }
        checked
    }

    /// Keep a coin handed over before its sigil landed, to be credited once
    /// it has ([`Self::incoming`]): the pending coin verifies
    /// ([`PendingCoin::verify`]), is addressed to one of this wallet's
    /// addresses, and is not already received or kept. That its receipt is
    /// the network's admitting party's is the caller's check, since the key
    /// is the network's. True when newly kept; false when it was kept
    /// already. Needs no transition, so a pending ratchet does not refuse
    /// it.
    pub fn receive_pending(
        &mut self,
        pending: PendingCoin,
        posted_at: Option<u64>,
    ) -> Result<bool, WalletError> {
        if !pending.verify() {
            return Err(WalletError::CoinProofRejected);
        }
        if self.blind_for(pending.coin.recipient).is_none() {
            return Err(WalletError::Balance(BalanceError::WrongRecipient));
        }
        if self.has_received(&pending.coin.identifier) {
            return Err(WalletError::Balance(BalanceError::AlreadyReceived));
        }
        if self.incoming.iter().any(|i| {
            i.pending.coin.identifier == pending.coin.identifier
                && i.pending.prepared == pending.prepared
        }) {
            return Ok(false);
        }
        let incoming = IncomingCoin { pending, posted_at };
        if self.incoming.len() >= INCOMING_KEPT
            || self
                .incoming
                .iter()
                .filter(|i| i.pending.coin.identifier == incoming.pending.coin.identifier)
                .count()
                >= INCOMING_PER_COIN
            || self
                .incoming
                .iter()
                .map(|i| glass_core::wire::encode(i).len())
                .sum::<usize>()
                + glass_core::wire::encode(&incoming).len()
                > INCOMING_BYTES
        {
            return Err(WalletError::IncomingFull);
        }
        self.incoming.push(incoming);
        Ok(true)
    }

    /// The coins handed to this wallet pending their sigil's publication,
    /// oldest first.
    pub fn incoming(&self) -> &[IncomingCoin] {
        &self.incoming
    }

    /// Drop only this sigil's candidates. A replacement shares its nullifier.
    pub fn drop_incoming(&mut self, sigil: &Sigil) -> Vec<IncomingCoin> {
        let (dropped, kept) = std::mem::take(&mut self.incoming)
            .into_iter()
            .partition(|i| &i.pending.prepared.sigil == sigil);
        self.incoming = kept;
        dropped
    }

    /// Refusal of one candidate does not invalidate another for the same coin.
    pub fn drop_incoming_coin(&mut self, pending: &PendingCoin) {
        self.incoming.retain(|i| {
            i.pending.coin.identifier != pending.coin.identifier
                || i.pending.prepared != pending.prepared
        });
    }

    /// Where the ledger state ends once a coin timed at `time` is placed in
    /// this wallet's history by `consistency` — the incoming-coin relation's
    /// tie, in the same three cases: the held root stands when it is `time`
    /// (the identity proof) or extends it; `time` is adopted when it extends
    /// the held root; and `None` when neither direction chains.
    fn placed_ledger_state(
        &self,
        time: StateRoot,
        consistency: &MmrConsistencyProof,
    ) -> Option<StateRoot> {
        let held = self.state.ledger_state;
        if MmrAccumulator::verify_consistency(&held.digest(), &time.digest(), consistency) {
            return Some(held);
        }
        if MmrAccumulator::verify_consistency(&time.digest(), &held.digest(), consistency) {
            return Some(time);
        }
        None
    }

    /// The sigil awaiting its ratchet — the one that publishes the state as
    /// it stands — or `None` when nothing is pending.
    pub fn pending_sigil(&self) -> Option<&Sigil> {
        self.pending.as_ref().map(|pending| &pending.prepared.sigil)
    }

    /// The pending sigil as prepared: the spec's `π_prep`, whose statement
    /// a payee completes the coin proof from.
    pub fn pending_prepared(&self) -> Option<&PreparedSigil> {
        self.pending.as_ref().map(|pending| &pending.prepared)
    }

    /// The receipt for the pending sigil, if it was admitted.
    pub fn pending_receipt(&self) -> Option<&Signature> {
        self.pending.as_ref()?.receipt.as_ref()
    }

    /// Keep the receipt for the pending sigil; the caller has
    /// verified it.
    pub fn set_receipt(&mut self, receipt: Signature) {
        if let Some(pending) = &mut self.pending {
            pending.receipt = Some(receipt);
        }
    }

    /// The pending sigil as a [`Transaction`] to submit again: what a retry
    /// after a failed submission sends, so the state is never signed twice.
    pub fn pending_transaction(&self) -> Option<Transaction> {
        self.pending
            .as_ref()
            .map(|pending| Transaction::new(pending.prepared.sigil, TxProof))
    }

    /// Drop a pending sigil that can never land, so the state can be signed
    /// afresh. `exclusion` must prove, under the root `attested`, that the
    /// sigil's nullifier has not been published since the sigil's own
    /// anchor — the sigil did not land — and that at least the
    /// network's `max_anchor_age` blocks have since, so no block will ever
    /// accept it: the same rule ingest applies, read off the range's two ends.
    pub fn abandon_dead_finalisation(
        &mut self,
        attested: &AttestedRoot,
        exclusion: &RangeNonInclusionResponse,
        uniqueness_window: u32,
        max_anchor_age: u32,
    ) -> Result<(), WalletError> {
        let Some(sigil) = self.pending_sigil().copied() else {
            return Err(WalletError::NothingToRatchet);
        };
        let anchor = StateRoot(sigil.anchor);
        if exclusion.root != attested.root()
            || !exclusion.verify(&sigil.nullifier(), &anchor, uniqueness_window)
        {
            return Err(WalletError::ExclusionRejected);
        }
        // Leaves appended since the sigil's anchor: the tip's ordinal past
        // the anchor block's. Ingest takes an anchor within the last `A`
        // roots.
        let tip = exclusion
            .range
            .tip_ordinal()
            .expect("a verified range has tiles");
        let since_anchor = tip - exclusion.range.anchor_block.ordinal;
        if since_anchor < u64::from(max_anchor_age) {
            return Err(WalletError::FinalisationLive);
        }
        self.pending = None;
        // The dead sigil finalised nothing: its payments await the next one,
        // which the same key signs.
        for t in &mut self.history {
            if t.direction == Direction::Sent && t.nullifier == Some(sigil.nullifier()) {
                t.status = Status::Pending;
                t.confirmation = Confirmation::Pending;
            }
        }
        Ok(())
    }

    /// Whether a finalisation is still awaiting its ratchet
    /// ([`Self::ratchet`]).
    pub fn ratchet_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Spend `amount` to `recipient`: the spec's *update outgoing coin
    /// accumulator*. Debits the balance, adds the coin to `sentCoins`, and
    /// returns it for the recipient. Nothing is signed and no key moves —
    /// any number of these accumulate on the current state until
    /// [`Self::finalise`] publishes them together.
    ///
    /// Refused while a ratchet is pending: the state a published sigil
    /// commits to is fixed until that sigil is ratcheted on, and a coin
    /// added now would belong to no state the relations could reach.
    pub fn send(&mut self, recipient: Address, amount: Value) -> Result<Coin, WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        let mut debited = self.state.clone();
        let coin = debited
            .send(recipient, amount)
            .map_err(WalletError::Balance)?;
        self.advance(debited, |account, claimed| {
            update_outgoing_coin_accumulator(account, claimed, coin)
        })?;
        self.sent_coins.push(coin);
        self.record(Transfer {
            id: self.history.len() as u64,
            direction: Direction::Sent,
            amount,
            counterparty: recipient,
            coin: coin.identifier,
            // The key that will finalise it: stable until the ratchet.
            nullifier: Some(self.next_nullifier()),
            anchor: None,
            status: Status::Pending,
            confirmation: Confirmation::Pending,
            proof_delivered: false,
            handoff_delivered: false,
            timestamp: None,
            txid: None,
            courier: None,
            request_courier: None,
            tip: None,
            tip_batch: None,
        });
        Ok(coin)
    }

    /// Withdraw `amount` to the destination `opening` commits to: a
    /// [`Self::send`] to the withdrawal commitment, the opening kept so the
    /// claim can be made ([`Self::withdrawal_claim`]). The caller checks the
    /// destination, runtime invoice expiry and amount against the bridge's
    /// policy first: a coin to a destination it cannot pay is spent and unpayable.
    pub fn withdraw(
        &mut self,
        opening: WithdrawalOpening,
        amount: Value,
    ) -> Result<Coin, WalletError> {
        if opening
            .onchain_script()
            .is_some_and(|script| script.len() > glass_core::claim::withdrawal::MAX_SCRIPT_BYTES)
        {
            return Err(WalletError::WithdrawalScriptTooLong);
        }
        opening.validate().map_err(WalletError::InvalidWithdrawal)?;
        opening
            .validate_amount(amount)
            .map_err(WalletError::InvalidWithdrawal)?;
        let coin = self.send(opening.commitment(), amount)?;
        let payment = self.last_transfer().expect("just recorded").id;
        self.withdrawals.push(Withdrawal {
            payment,
            opening,
            acknowledgement: None,
            outcome: None,
            token: None,
            token_ids: Vec::new(),
        });
        Ok(coin)
    }

    /// Keep `token` with withdrawal `payment` for its claim; false if it is
    /// no withdrawal.
    pub fn set_withdrawal_token(&mut self, payment: u64, token: Vec<u8>) -> bool {
        match self.withdrawals.iter_mut().find(|w| w.payment == payment) {
            Some(withdrawal) => {
                let id = glass_core::hash::hash_bytes(&token);
                if !withdrawal.token_ids.contains(&id) {
                    withdrawal.token_ids.push(id);
                }
                withdrawal.token = Some(token);
                true
            }
            None => false,
        }
    }

    /// Whether `token` was ever given to one of this wallet's withdrawals:
    /// a coin was made with it, or a claim retried with it. Such a token is
    /// not to go with another withdrawal, whatever the bridge made of it.
    /// The record is in the keyfile and the backup, so it survives a
    /// restore and is the same for every holder of the keyfile.
    pub fn used_withdrawal_token(&self, token: &[u8]) -> bool {
        let id = glass_core::hash::hash_bytes(token);
        self.withdrawals.iter().any(|w| w.token_ids.contains(&id))
    }

    /// The withdrawals made, oldest first.
    pub fn withdrawals(&self) -> &[Withdrawal] {
        &self.withdrawals
    }

    /// The withdrawal that payment `payment` is, if it is one.
    pub fn withdrawal(&self, payment: u64) -> Option<&Withdrawal> {
        self.withdrawals.iter().find(|w| w.payment == payment)
    }

    /// The withdrawal key of payment `payment`: what the bridge records its
    /// payout under.
    pub fn withdrawal_key(&self, payment: u64) -> Option<Digest> {
        let withdrawal = self.withdrawal(payment)?;
        let transfer = self.history.get(withdrawal.payment as usize)?;
        self.sent_coins
            .iter()
            .find(|c| c.identifier == transfer.coin)
            .map(withdrawal_key)
    }

    /// What to hand the bridge for the withdrawal `payment`: the coin's
    /// handoff ([`Self::handoff`]) and the opening.
    pub fn withdrawal_claim(
        &self,
        payment: u64,
        uniqueness_window: u32,
    ) -> Result<WithdrawalClaim, WalletError> {
        let withdrawal = self
            .withdrawal(payment)
            .ok_or(WalletError::NotAWithdrawal)?;
        let transfer = self
            .history
            .get(payment as usize)
            .ok_or(WalletError::NotAWithdrawal)?;
        Ok(WithdrawalClaim {
            handoff: self.handoff(&transfer.coin_code(), uniqueness_window)?,
            opening: withdrawal.opening.clone(),
        })
    }

    /// Record the bridge's acknowledgement of withdrawal `payment`'s claim;
    /// false if it is no withdrawal.
    pub fn mark_claimed(&mut self, payment: u64, acknowledgement: Signature) -> bool {
        match self.withdrawals.iter_mut().find(|w| w.payment == payment) {
            Some(withdrawal) => {
                withdrawal.acknowledgement = Some(acknowledgement);
                // The bridge holds the claim: its retries need no token.
                withdrawal.token = None;
                // A replacement claim was accepted. Do not keep the old
                // attempt terminal locally or refresh will never poll it.
                if matches!(
                    withdrawal.outcome,
                    Some(WithdrawalOutcome::Expired | WithdrawalOutcome::Rejected(_))
                ) {
                    withdrawal.outcome = None;
                }
                true
            }
            None => false,
        }
    }

    /// Record how the bridge settled withdrawal `payment`; false if it is no
    /// withdrawal.
    pub fn mark_settled(&mut self, payment: u64, outcome: WithdrawalOutcome) -> bool {
        match self.withdrawals.iter_mut().find(|w| w.payment == payment) {
            Some(withdrawal) => {
                withdrawal.outcome = Some(outcome);
                true
            }
            None => false,
        }
    }

    /// Finalise the current state: sign the sigil that publishes it — every
    /// coin sent since the last ratchet included — and return the
    /// [`Transaction`] to submit. The key does not move here; the ratchet
    /// on the sigil's publication rotates it ([`Self::ratchet`]). With no
    /// coins pending this finalises the state as it stands, which is legal:
    /// an account may re-finalise itself at any time.
    ///
    /// `exclusion` is the range the caller proved the next nullifier
    /// unspent over ([`Self::verify_lifetime_uniqueness`]); it must end at
    /// the ledger state the sigil anchors at. The sigil is prepared over it
    /// — the spec's `PrepareSigil`, checked against the consensus window
    /// `uniqueness_window` — and the prepared sigil kept
    /// ([`Self::pending_prepared`]): the ratchet and every pending coin's
    /// proof build on it, and need only the publication.
    ///
    /// Refused while an earlier finalisation awaits its ratchet: the next
    /// state's anchor is the root that publication lands in, unknown until
    /// then, so a second sigil could not be signed over any valid state.
    pub fn finalise(
        &mut self,
        exclusion: RangeNonInclusionResponse,
        uniqueness_window: u32,
    ) -> Result<Transaction, WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        if exclusion.root != self.state.ledger_state || exclusion.nullifier != self.next_nullifier()
        {
            return Err(WalletError::NotLifetimeUnique);
        }
        // The sigil signs Σ — the state being finalised, coins already in
        // `sentCoins` — with Σ's own key (`ξ = (Σ.pubkey, cm(Σ), sig,
        // anchor)`); that commitment is what `prepare_sigil` opens, and the
        // ratchet opens again.
        let sigil = self
            .ephemeral_privkey()
            .sign_account_state(&self.commitment(), self.state.ledger_state.digest());
        let prepared = prepare_sigil(
            &self.account(),
            self.state_blind,
            sigil,
            &exclusion,
            // finalise requires the exclusion endpoint to equal ledgerState.
            &MmrConsistencyProof::identity(),
            uniqueness_window,
        )
        .map_err(WalletError::Relation)?;
        self.pending = Some(Pending {
            prepared,
            receipt: None,
        });
        Ok(Transaction::new(sigil, TxProof))
    }

    /// Ratchet on the publication of the pending finalisation: the spec's
    /// *Ratchet*. The account is
    /// finalised in `publication`'s own ledger state, so
    /// [`AccountState::anchor`] and [`AccountState::ledger_state`] both move
    /// there, every pending sent coin takes that root as its time, and the
    /// key schedule shifts down one slot — the key the sigil exposed is
    /// spent, and the one it committed as upcoming becomes the account's.
    ///
    /// `publication` is verified here ([`InclusionResponse::verify`]): its
    /// root must be the one `attested`, and the sigil's block that root's
    /// newest leaf; and that it is the pending sigil — its nullifier and its
    /// commitment — is checked too.
    /// `consistency` must prove the publication's root an append-only
    /// extension of the ledger state this wallet holds, which is also the
    /// root the pending sigil's exclusion evidence ended at, so the one
    /// proof chains both. The ratchet relation then checks the transition
    /// from the prepared sigil: the publication, within `B`
    /// (`uniqueness_window`) blocks of the exclusion root, and the state.
    ///
    /// Returns the coins as they now sit in `finalisedOutgoingCoins` — times
    /// set — and keeps the finalisation ([`Finalisation`]) for
    /// [`Self::coin_proof`]. A payee handed the coins pending needs none of
    /// this: it completes its proofs from the same publication.
    pub fn ratchet(
        &mut self,
        publication: &InclusionResponse,
        attested: &AttestedRoot,
        consistency: &MmrConsistencyProof,
        uniqueness_window: u32,
    ) -> Result<Vec<Coin>, WalletError> {
        // A sigil ratchets the account exactly once. Ratcheting again on the
        // same publication would rotate the keys a second time and re-time
        // nothing, so it is refused outright.
        if self.ratcheted.contains(&publication.nullifier) {
            return Err(WalletError::AlreadyRatcheted);
        }
        let Some(pending) = self.pending.as_ref() else {
            return Err(WalletError::NothingToRatchet);
        };
        // The publication must be of the pending sigil itself — its key,
        // its commitment and its signature, as the relations'
        // `check_publication` matches them — not merely a transition under
        // the same key, which a node could serve once the nullifier has aged
        // out of the window.
        let nullifier = self.next_nullifier();
        if publication.root != attested.root() || !publication.verify(&nullifier) {
            return Err(WalletError::PublicationRejected);
        }
        if publication.commitment != pending.prepared.sigil.msg
            || publication.signature != pending.prepared.sigil.sig
        {
            return Err(WalletError::NotOurPublication);
        }
        let prepared = pending.prepared.clone();
        let published_at = publication.root;
        // The ratchet relation moves `ledgerState` onto the publication root
        // by an append-only advance from what the account held; so does the
        // wallet.
        if !MmrAccumulator::verify_consistency(
            &published_at.digest(),
            &self.state.ledger_state.digest(),
            consistency,
        ) {
            return Err(WalletError::UnchainableRoot);
        }
        // The account anchors at the root right after the sigil's block — the
        // publication proof verifies the block as that root's newest leaf
        // (`InclusionResponse::verify`) — which is where the key rotated in
        // became spendable.
        let finalised_state = self.state.clone();
        let index = self.index;
        self.index += 1;
        self.rotate_keys();
        self.state.anchor = published_at;
        self.state.ledger_state = published_at;
        // Every coin sent so far is finalised by this publication: `send` is
        // refused while a ratchet is pending, so the list is exactly what
        // the sigil committed to, and the watermark moves to its end.
        let first = self.state.finalised_index as usize;
        self.state.finalised_index = self.sent_coins.len() as u64;
        let ratcheted = std::mem::replace(&mut self.state, finalised_state);
        let blind = self.state_blind;
        let checked = self.advance(ratcheted, |account, claimed| {
            ratchet::ratchet(
                account,
                claimed,
                blind,
                &prepared,
                publication.clone(),
                consistency.clone(),
                consistency.clone(),
                uniqueness_window,
            )
        });
        if let Err(e) = checked {
            self.index = index;
            self.rotate_keys();
            return Err(e);
        }
        self.pending = None;
        self.finalisation = Some(Finalisation {
            prepared,
            publication: publication.clone(),
            chain: consistency.clone(),
        });
        self.ratcheted.push(nullifier);
        let finalised: Vec<Coin> = self.sent_coins[first..]
            .iter()
            .map(|coin| coin.anchored(published_at))
            .collect();
        // Preserve pending-handoff status; proof_delivered independently keeps
        // completed proofs eligible for delivery after this ratchet.
        for t in &mut self.history {
            if t.direction == Direction::Sent && t.nullifier == Some(nullifier) {
                t.confirmation = Confirmation::Confirmed;
            }
        }
        for t in &mut self.history {
            if t.direction == Direction::Sent
                && t.nullifier == Some(nullifier)
                && matches!(
                    t.status,
                    Status::Pending | Status::Published | Status::L2Confirmed
                )
            {
                t.status = Status::Confirmed;
            }
        }
        self.keep_escrow_proofs(first, uniqueness_window);
        Ok(finalised)
    }

    /// Keep the proof of every coin from sent position `first` on that went
    /// to an open escrow account (each account's one tip): only the last
    /// finalisation proves its coins ([`Self::coin_proof`]), and both the
    /// hand-over to the names service and a take-back credit the account
    /// from it, whatever the courier still holds.
    fn keep_escrow_proofs(&mut self, first: usize, uniqueness_window: u32) {
        let mut kept = Vec::new();
        for coin in &self.sent_coins[first..self.state.finalised_index as usize] {
            let Some(at) = self.escrows.iter().position(|e| {
                e.state == EscrowState::Open && e.address == coin.recipient && e.proof.is_none()
            }) else {
                continue;
            };
            if let Ok(proof) = self.coin_proof(&CoinCode::new(coin), uniqueness_window) {
                kept.push((at, proof));
            }
        }
        for (at, proof) in kept {
            self.escrows[at].proof = Some(proof);
        }
    }

    /// The key a names service binds this wallet's X account to
    /// ([`IDSeed::name_key`]), apart from [`Self::contact_key`]. Not to be
    /// logged or shown.
    pub fn name_key(&self) -> PrivateKey {
        IDSeed(self.seed).name_key()
    }

    /// The hint a claim at a names service carries for this wallet's address
    /// at `index`, 8 hex digits: the index masked
    /// ([`IDSeed::payout_hint_mask`]), so that the service, which lists it
    /// back with the claim's payout, learns nothing of it.
    pub fn payout_hint(&self, index: u32) -> String {
        let mask = IDSeed(self.seed).payout_hint_mask(&self.address_at(index));
        let mut hint = index.to_le_bytes();
        hint.iter_mut().zip(mask).for_each(|(b, m)| *b ^= m);
        hex::encode(hint)
    }

    /// The index of `address` as one of this wallet's, from the `hint` a
    /// claim naming it carried ([`Self::payout_hint`]): `None` unless the
    /// address is this wallet's at the index the hint gives, issued or not.
    pub fn hinted_index(&self, address: Address, hint: &str) -> Option<u32> {
        let hint: [u8; 4] = hex::decode(hint).ok()?.try_into().ok()?;
        let mask = IDSeed(self.seed).payout_hint_mask(&address);
        let mut index = hint;
        index.iter_mut().zip(mask).for_each(|(b, m)| *b ^= m);
        let index = u32::from_le_bytes(index);
        (self.address_at(index) == address).then_some(index)
    }

    /// Count every address up to `index` as issued: a wallet restored from
    /// a keyfile saved before it issued them takes up a payout to one.
    pub(crate) fn issue_through(&mut self, index: u32) {
        self.addresses_issued = self.addresses_issued.max(index.saturating_add(1));
    }

    /// The bundles a top-up issued that no accepted upload named yet.
    pub(crate) fn upload_pending(&self) -> Option<&PendingUpload> {
        self.upload_pending.as_ref()
    }

    /// Keep `pending` as the bundles no accepted upload named (none: all
    /// were, or none is left to reuse).
    pub(crate) fn set_upload_pending(&mut self, pending: Option<PendingUpload>) {
        self.upload_pending = pending.filter(|p| !p.indexes.is_empty());
    }

    /// The escrow accounts this wallet tipped unregistered handles through,
    /// oldest first ([`Escrow`]).
    pub fn escrows(&self) -> &[Escrow] {
        &self.escrows
    }

    pub(crate) fn escrows_mut(&mut self) -> &mut Vec<Escrow> {
        &mut self.escrows
    }

    /// The record [`Self::add_escrow`] drops to make room for a new one:
    /// the oldest closed one, never one being swept. An open record is never
    /// dropped: its tip waits to be claimed, taken back or refunded. The
    /// epochs used are counted apart ([`Self::next_escrow_epoch`]), so a
    /// record of any handle can go.
    fn droppable_escrow(&self) -> Option<usize> {
        self.escrows
            .iter()
            .position(|e| e.state != EscrowState::Open && e.sweep.is_none())
    }

    /// Whether [`Self::add_escrow`] would take a new record.
    pub(crate) fn can_add_escrow(&self) -> bool {
        self.escrow_capacity() != 0
    }

    /// How many new escrows fit, including slots reclaimable from closed records.
    pub(crate) fn escrow_capacity(&self) -> usize {
        let occupied = self
            .escrows
            .iter()
            .filter(|e| e.state == EscrowState::Open || e.sweep.is_some())
            .count();
        ESCROWS_KEPT
            .saturating_sub(occupied)
            .min((u32::MAX - self.next_escrow_epoch()) as usize)
    }

    /// The epoch of the next escrow account this wallet opens: one past
    /// every epoch it has used, for any handle.
    pub fn next_escrow_epoch(&self) -> u32 {
        self.escrows_opened
    }

    /// Add `escrow`, a new record at [`Self::next_escrow_epoch`] or later,
    /// counting its epoch used, within [`ESCROWS_KEPT`], dropping what
    /// [`Self::droppable_escrow`] picks to make room. False, and nothing
    /// added, when no record can be dropped or the epoch was used.
    pub(crate) fn add_escrow(&mut self, escrow: Escrow) -> bool {
        if escrow.epoch < self.escrows_opened || escrow.epoch == u32::MAX {
            return false;
        }
        while self.escrows.len() >= ESCROWS_KEPT {
            let Some(drop) = self.droppable_escrow() else {
                return false;
            };
            self.escrows.remove(drop);
        }
        self.escrows_opened = escrow.epoch + 1;
        self.escrows.push(escrow);
        true
    }

    /// What escrow record keeps of `account`, the escrow account a
    /// take-back runs ([`Escrow::sweep`]): everything its keyfile holds but
    /// its seed and words, as a backup holds a wallet before it is sealed.
    pub(crate) fn escrow_record(&self, account: &Wallet) -> Vec<u8> {
        account.backup_plaintext()
    }

    /// The escrow account `escrow`'s record keeps ([`Escrow::sweep`]), its
    /// seed derived again from this wallet's ([`Self::escrow_secret`]) and
    /// checked as a keyfile is. Not to be logged: it spends the account.
    /// The account must be the escrow account at the record's address, and
    /// one that never tipped: an escrow account holds no records of its own.
    pub fn escrow_account(&self, escrow: &Escrow) -> Result<Wallet, WalletError> {
        let record = escrow.sweep.as_deref().ok_or(WalletError::BadKeyfile)?;
        let entropy = IDSeed(self.seed).escrow_secret(&escrow.handle, escrow.epoch);
        let backup = glass_core::wire::decode_exact::<Backup>(record)
            .filter(|b| {
                b.format == KEYFILE_FORMAT
                    && b.account.escrows.is_empty()
                    && b.account.lost_sweeps.is_empty()
                    && b.account.payees.is_empty()
            })
            .ok_or(WalletError::BadKeyfile)?;
        let account = Self::build(Persisted {
            format: KEYFILE_FORMAT,
            seed: seed_of(entropy),
            entropy: Some(entropy),
            account: backup.account,
        })?;
        if account.address_at(0) != escrow.address {
            return Err(WalletError::BadKeyfile);
        }
        Ok(account)
    }

    /// Whether every take-back sweep this wallet's escrow records hold
    /// signed is accounted for in `later`, on evidence `later` itself
    /// holds: its record there holds the same escrow account, saved as late
    /// or later; or `later` has credited every coin the sweep paid (the
    /// refund is in); or `later` recorded this very sweep lost
    /// ([`Self::lost_sweeps`], or [`EscrowState::TakeBackLost`]: the ledger
    /// showed another sigil under the account's key), whether or not it
    /// still keeps the escrow's record. A record closed or gone with none
    /// of that is not enough: a copy that only saw the key spent cannot
    /// tell this sweep from another's, and replacing this wallet by it
    /// would lose the only record of a signed sigil, or of a refund not yet
    /// credited. A kept sweep that does not open is accounted for only by
    /// the same bytes.
    fn sweeps_kept_by(&self, later: &Wallet) -> bool {
        self.escrows.iter().all(|e| {
            let Some(record) = &e.sweep else {
                return true;
            };
            let found = later.escrows.iter().find(|l| l.address == e.address);
            let Ok(account) = self.escrow_account(e) else {
                return found.is_some_and(|l| l.sweep.as_ref() == Some(record));
            };
            if !account.signed_a_sweep() {
                return true;
            }
            if let Some(kept) = found.and_then(|l| later.escrow_account(l).ok())
                && (kept == account || account.precedes(&kept))
            {
                return true;
            }
            let coins: Vec<CoinId> = account
                .history
                .iter()
                .filter(|t| t.direction == Direction::Sent)
                .map(|t| t.coin)
                .collect();
            let credited = !coins.is_empty() && coins.iter().all(|c| later.has_received(c));
            let lost = coins.last().is_some_and(|coin| {
                later.lost_sweeps.contains(coin)
                    || found.is_some_and(|l| {
                        matches!(l.state, EscrowState::TakeBackLost { sweep, .. } if sweep == *coin)
                    })
            });
            credited || lost
        })
    }

    /// The coins of this wallet's take-back sweeps that lost to another
    /// sigil under their escrow account's key ([`EscrowState::TakeBackLost`]),
    /// oldest first: kept apart from the escrow records, which go to make
    /// room for new tips, as the evidence that lets this wallet replace a
    /// backup still holding such a sweep signed ([`Self::precedes`]). At
    /// most [`LOST_SWEEPS_KEPT`], the oldest dropped first.
    pub fn lost_sweeps(&self) -> &[CoinId] {
        &self.lost_sweeps
    }

    /// Record the take-back sweep paying `coin` lost
    /// ([`Self::lost_sweeps`]).
    pub(crate) fn record_lost_sweep(&mut self, coin: CoinId) {
        if self.lost_sweeps.contains(&coin) {
            return;
        }
        if self.lost_sweeps.len() >= LOST_SWEEPS_KEPT {
            self.lost_sweeps.remove(0);
        }
        self.lost_sweeps.push(coin);
    }

    /// Whether this account, an escrow or gift account, has signed a sweep
    /// (or saved one's coin): a take-back of it resumes rather than starts.
    pub(crate) fn signed_a_sweep(&self) -> bool {
        self.ratchet_pending() || self.history.iter().any(|t| t.direction == Direction::Sent)
    }

    /// The bundles kept for registered handles this wallet tipped
    /// ([`TipPayee`]), kept longest ago first.
    pub fn payees(&self) -> &[TipPayee] {
        &self.payees
    }

    /// The bundle kept for `handle` (normalised), if any.
    pub fn payee(&self, handle: &str) -> Option<&TipPayee> {
        self.payees.iter().find(|p| p.handle == handle)
    }

    /// Keep `payee` as the handle's standing bundle, within
    /// [`PAYEES_KEPT`]: it replaces any kept for the handle, and the one
    /// kept longest ago goes when there are too many.
    pub(crate) fn keep_payee(&mut self, payee: TipPayee) {
        self.payees.retain(|p| p.handle != payee.handle);
        self.payees.push(payee);
        let excess = self.payees.len().saturating_sub(PAYEES_KEPT);
        self.payees.drain(..excess);
    }

    /// Drop the bundle kept for `handle`; whether there was one.
    pub(crate) fn forget_payee(&mut self, handle: &str) -> bool {
        let before = self.payees.len();
        self.payees.retain(|p| p.handle != handle);
        self.payees.len() != before
    }

    /// The secret of this wallet's `epoch`-th escrow account for `handle`
    /// (normalised), as 32 hex digits: a gift secret
    /// ([`IDSeed::escrow_secret`]). It spends the account; not to be logged
    /// or shown.
    pub fn escrow_secret(&self, handle: &str, epoch: u32) -> String {
        hex::encode(IDSeed(self.seed).escrow_secret(handle, epoch))
    }

    /// The index in the sent coins of the coin `code` names, if this account
    /// has finalised it: sent, published in a sigil, and ratcheted on
    /// ([`Self::ratchet`]). `None` for a coin never sent by this account or
    /// still pending.
    fn finalised_coin_index(&self, code: &CoinCode) -> Option<usize> {
        self.sent_coins[..self.state.finalised_index as usize]
            .iter()
            .position(|c| c.identifier == code.identifier)
    }

    /// The coins this account has received, in order.
    pub fn received_coins(&self) -> &[Coin] {
        &self.received_coins
    }

    /// Every coin this account has sent, in order; those below the state's
    /// finalised index are finalised.
    pub fn sent_coins(&self) -> &[Coin] {
        &self.sent_coins
    }

    /// The sent coins this account has finalised, timed at its anchor: the
    /// form a coin proof hands over and a receiver credits.
    pub fn finalised_coins(&self) -> impl Iterator<Item = Coin> + '_ {
        self.sent_coins[..self.state.finalised_index as usize]
            .iter()
            .map(|coin| coin.anchored(self.state.anchor))
    }

    /// The coin `code` names as this account hands it over — timed at the
    /// account's current anchor — or `None` for a coin not among its
    /// finalised sent coins: never sent by it, or its publication not yet
    /// ratcheted on ([`Self::ratchet`]).
    pub fn finalised_coin(&self, code: &CoinCode) -> Option<Coin> {
        self.finalised_coin_index(code)
            .map(|index| self.sent_coins[index].anchored(self.state.anchor))
    }

    /// The keys this account has ratcheted on, oldest first — the
    /// nullifiers its published sigils exposed.
    pub fn ratcheted(&self) -> &[Nullifier] {
        &self.ratcheted
    }

    /// The spec's coin proof for a coin this account has sent and finalised,
    /// proved from the last finalisation ratcheted on ([`Finalisation`]):
    /// the prepared sigil, its publication, and the coin's opening in the
    /// sent coins the sigil committed to. The publication root is the coin's
    /// time, so nothing is fetched. `uniqueness_window` is the consensus
    /// window `B` the publication is checked against.
    ///
    /// The opening is made against the sent root the prepared sigil exposes
    /// — the coins up to its count — so a coin sent since the ratchet does
    /// not change it.
    pub fn coin_proof(
        &self,
        code: &CoinCode,
        uniqueness_window: u32,
    ) -> Result<CoinProof, WalletError> {
        let index = self
            .finalised_coin_index(code)
            .ok_or(WalletError::NotFinalised)?;
        let finalisation = self
            .finalisation
            .as_ref()
            .ok_or(WalletError::NotFinalised)?;
        let (coin, opening) = self.sent_coin_under(&finalisation.prepared, index);
        CoinProof::prove(
            CoinWitness {
                prepared: finalisation.prepared.clone(),
                publication: finalisation.publication.clone(),
                published_at: finalisation.publication.root,
                chain: finalisation.chain.clone(),
                coin,
                index: index as u64,
                opening,
            },
            uniqueness_window,
        )
        .map_err(WalletError::Relation)
    }

    /// The coin at `index` as this account recorded it — not as a code
    /// restates it: a handoff carries the sender's own terms — and its
    /// opening under the sent root `prepared` exposes.
    fn sent_coin_under(&self, prepared: &PreparedSigil, index: usize) -> (Coin, MmrInclusionProof) {
        let committed = &self.sent_coins[..prepared.sent_count as usize];
        let opening = sent_coin_opening(committed, index).expect("the coin is in the list");
        (self.sent_coins[index], opening)
    }

    /// The pending coin for the coin `code` names: the pending sigil as
    /// prepared, the coin's opening in the sent coins it commits to, and the
    /// receipt — what a payee is handed before the sigil lands, and
    /// completes the coin proof from once it has. `None` for a coin not under
    /// the pending sigil; refused while no receipt is held
    /// ([`WalletError::NoReceipt`]), since without the admitting party's
    /// promise the payee would hold a coin that may never land.
    pub fn pending_coin(&self, code: &CoinCode) -> Result<Option<PendingCoin>, WalletError> {
        let Some(pending) = &self.pending else {
            return Ok(None);
        };
        let Some(index) = self.sent_coins[..pending.prepared.sent_count as usize]
            .iter()
            .position(|c| c.identifier == code.identifier)
        else {
            return Ok(None);
        };
        let receipt = pending.receipt.ok_or(WalletError::NoReceipt)?;
        let (coin, opening) = self.sent_coin_under(&pending.prepared, index);
        Ok(Some(PendingCoin {
            prepared: pending.prepared.clone(),
            coin,
            index: index as u64,
            opening,
            receipt,
        }))
    }

    /// What to hand the payee of the coin `code` names: its proof if this
    /// account has ratcheted on the sigil that finalised it, else the
    /// pending coin if that sigil is pending with its receipt held.
    pub fn handoff(
        &self,
        code: &CoinCode,
        uniqueness_window: u32,
    ) -> Result<CoinHandoff, WalletError> {
        if self.finalised_coin_index(code).is_some() {
            return self
                .coin_proof(code, uniqueness_window)
                .map(|proof| CoinHandoff::Proof(Box::new(proof)));
        }
        self.pending_coin(code)?
            .map(|pending| CoinHandoff::Pending(Box::new(pending)))
            .ok_or(WalletError::NotFinalised)
    }

    /// Check a [`RangeNonInclusionResponse`] proves the wallet's *next*
    /// nullifier unspent from the account's own anchor
    /// ([`AccountState::anchor`]) up to the response's root, which must be
    /// the one `attested`.
    ///
    /// The anchor is the wallet's own, located by the proof's opening of its
    /// newest block, so a response covering a shorter range than the key's
    /// history fails the check.
    pub fn verify_lifetime_uniqueness(
        &self,
        response: &RangeNonInclusionResponse,
        attested: &AttestedRoot,
        uniqueness_window: u32,
    ) -> Result<(), WalletError> {
        (response.root == attested.root()
            && response.verify(
                &self.next_nullifier(),
                &self.state.anchor,
                uniqueness_window,
            ))
        .then_some(())
        .ok_or(WalletError::NotLifetimeUnique)
    }

    /// The nullifier of the last published sigil, if any — what a `ratchet`
    /// looks for on the ledger. While a finalisation is pending that is the
    /// current key, which the sigil exposed; after the ratchet it is the key
    /// just rotated out. `None` for an account that has published nothing.
    pub fn last_nullifier(&self) -> Option<Nullifier> {
        if self.ratchet_pending() {
            return Some(self.next_nullifier());
        }
        self.index.checked_sub(1).map(|prev| {
            Nullifier::from(
                IDSeed(self.seed)
                    .ephemeral_privkey(&self.id_accumulator, prev)
                    .derive_pubkey(),
            )
        })
    }

    /// Commitment to the current account state, signed by the sigil.
    fn commitment(&self) -> AccountStateCommitment {
        self.state.commit(self.state_blind)
    }

    fn account_record(&self) -> AccountRecord {
        AccountRecord {
            revision: self.revision,
            publication_cursor: self.publication_cursor,
            publication_retries: self.publication_retries.clone(),
            index: self.index,
            state_blind: self.state_blind,
            state: self.state.clone(),
            ratcheted: self.ratcheted.clone(),
            id_accumulator: self.id_accumulator,
            addresses_issued: self.addresses_issued,
            pending: self.pending.clone(),
            finalisation: self.finalisation.clone(),
            incoming: self.incoming.clone(),
            proof: self.proof,
            history: self.history.clone(),
            received_coins: self.received_coins.clone(),
            sent_coins: self.sent_coins.clone(),
            withdrawals: self.withdrawals.clone(),
            escrows: self.escrows.clone(),
            escrows_opened: self.escrows_opened,
            lost_sweeps: self.lost_sweeps.clone(),
            payees: self.payees.clone(),
            upload_pending: self.upload_pending.clone(),
        }
    }

    /// Serialise for keyfile storage.
    pub fn to_keyfile(&self) -> Vec<u8> {
        let persisted = Persisted {
            format: KEYFILE_FORMAT,
            seed: self.seed,
            entropy: self.entropy,
            account: self.account_record(),
        };
        bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
            .expect("wallet serialises")
    }

    /// Parse a wallet from its keyfile bytes.
    pub fn from_keyfile(bytes: &[u8]) -> Result<Self, WalletError> {
        glass_core::wire::decode_exact::<Persisted>(bytes)
            .filter(|p| p.format == KEYFILE_FORMAT)
            .ok_or(WalletError::BadKeyfile)
            .and_then(Self::build)
    }

    /// Whether `bytes` are a keyfile an older version of the wallet saved:
    /// they start with a format below [`KEYFILE_FORMAT`]. Such a keyfile
    /// holds nothing this version can spend, so a service may set it aside
    /// and start afresh; the current format, and anything that is no keyfile
    /// at all, are not older.
    pub fn keyfile_is_older(bytes: &[u8]) -> bool {
        bincode::serde::decode_from_slice::<u32, _>(bytes, bincode::config::standard())
            .is_ok_and(|(format, _)| format < KEYFILE_FORMAT)
    }

    /// Count a save: each keyfile saved is a later revision of the wallet,
    /// so of two backups of one account the later is the one with the
    /// higher revision.
    pub(crate) fn count_revision(&mut self) {
        self.revision += 1;
    }

    /// How many times the wallet has been saved.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Equality of backup-relevant state, ignoring local lookup bookkeeping.
    /// Normalizing a clone keeps every other field in the comparison, including
    /// future fields, signed pending state, receipts, proofs and wallet identity.
    pub(crate) fn same_backup_state(&self, other: &Self) -> bool {
        let mut state = self.clone();
        state.revision = other.revision;
        state.publication_cursor = other.publication_cursor;
        state
            .publication_retries
            .clone_from(&other.publication_retries);
        state == *other
    }

    /// Whether this wallet is an earlier state of `later`: the same account,
    /// saved fewer times, with every ratchet, coin, address and transfer it
    /// records recorded in `later` too, and its pending sigil, if any,
    /// ratcheted on there or still pending there under the same key, as
    /// itself or re-signed at a newer anchor once it went stale. Two copies of
    /// one wallet that have each moved on are not, nor is a copy that signed a
    /// sigil under a key a later-saved copy has not signed under: replacing it
    /// would lose the only record of that sigil, without which the account
    /// can neither ratchet nor sign again. The same holds for the escrow
    /// accounts its take-backs run: a copy holding a signed sweep is not
    /// earlier than one that does not account for that sweep on its own
    /// evidence ([`Self::sweeps_kept_by`]).
    pub fn precedes(&self, later: &Wallet) -> bool {
        self.id_accumulator == later.id_accumulator
            && self.revision < later.revision
            && later.ratcheted.starts_with(&self.ratcheted)
            && later.received_coins.starts_with(&self.received_coins)
            && later.sent_coins.starts_with(&self.sent_coins)
            && self.addresses_issued <= later.addresses_issued
            && self.escrows_opened <= later.escrows_opened
            && self.history.len() <= later.history.len()
            && self.sweeps_kept_by(later)
            && self.pending_sigil().is_none_or(|sigil| {
                later.ratcheted.contains(&sigil.nullifier())
                    || later
                        .pending_sigil()
                        .is_some_and(|pending| pending.nullifier() == sigil.nullifier())
            })
    }

    /// The key that names this wallet's backup at a courier and signs its
    /// uploads; the seed alone derives it.
    pub fn backup_key(&self) -> PublicKey {
        IDSeed(self.seed).backup_key().derive_pubkey()
    }

    /// The secret this wallet's faucet claim tokens derive from
    /// ([`crate::faucet_tokens`]); the seed alone derives it. Not to be
    /// logged or shown.
    pub fn faucet_token_key(&self) -> glass_core::hash::Digest {
        IDSeed(self.seed).faucet_token_key()
    }

    /// The key that names the backup of the wallet `mnemonic` derives.
    pub fn backup_key_for(mnemonic: &Mnemonic) -> Result<PublicKey, WalletError> {
        Ok(IDSeed(seed_of(entropy_of(mnemonic)?))
            .backup_key()
            .derive_pubkey())
    }

    fn backup_plaintext(&self) -> Vec<u8> {
        let backup = Backup {
            format: KEYFILE_FORMAT,
            account: self.account_record(),
        };
        bincode::serde::encode_to_vec(&backup, bincode::config::standard())
            .expect("wallet serialises")
    }

    /// This wallet's backup: everything the keyfile holds but the seed and
    /// its entropy, encrypted with XChaCha20-Poly1305 under the seed's backup
    /// cipher key, behind a fresh random nonce, with the backup key as
    /// associated data.
    pub fn seal_backup(&self, rng: &mut StdRng) -> Vec<u8> {
        let nonce: [u8; BACKUP_NONCE_BYTES] = rng.random();
        let sealed = XChaCha20Poly1305::new(&IDSeed(self.seed).backup_cipher_key().into())
            .encrypt(
                &nonce.into(),
                Payload {
                    msg: &self.backup_plaintext(),
                    aad: &self.backup_key().to_bytes(),
                },
            )
            .expect("a backup fits the cipher");
        [&nonce[..], &sealed].concat()
    }

    /// Sign `backup` as the replacement of the backup hashing to `previous`
    /// ([`glass_core::backup`]).
    pub fn sign_backup(&self, previous: &Digest, backup: &[u8]) -> Signature {
        glass_core::backup::sign_backup(&IDSeed(self.seed).backup_key(), previous, backup)
    }

    /// Restore the wallet `mnemonic` backed up in `backup`: the account the
    /// backup holds, with identity, keys and addresses derived from the seed
    /// and the backup's ID accumulator, checked as a keyfile is.
    pub fn from_backup(mnemonic: &Mnemonic, backup: &[u8]) -> Result<Self, WalletError> {
        let entropy = entropy_of(mnemonic)?;
        Self::restore(seed_of(entropy), Some(entropy), backup)
    }

    /// The wallet a backup by this wallet's seed holds: an earlier or later
    /// state of this one, or another account of the same seed.
    pub fn open_backup(&self, backup: &[u8]) -> Result<Self, WalletError> {
        Self::restore(self.seed, self.entropy, backup)
    }

    fn restore(
        seed: [u8; 32],
        entropy: Option<[u8; 16]>,
        backup: &[u8],
    ) -> Result<Self, WalletError> {
        let id = IDSeed(seed);
        let (nonce, sealed) = backup
            .split_at_checked(BACKUP_NONCE_BYTES)
            .ok_or(WalletError::BadBackup)?;
        let plaintext = XChaCha20Poly1305::new(&id.backup_cipher_key().into())
            .decrypt(
                nonce.try_into().expect("split at the nonce"),
                Payload {
                    msg: sealed,
                    aad: &id.backup_key().derive_pubkey().to_bytes(),
                },
            )
            .map_err(|_| WalletError::BadBackup)?;
        let Some(backup) = glass_core::wire::decode_exact::<Backup>(&plaintext)
            .filter(|b| b.format == KEYFILE_FORMAT)
        else {
            // It opened under this seed, so a wallet of this seed sealed it.
            // It is an older one only if its leading format number says so;
            // anything else this wallet does not read is not a backup it can
            // tell apart from another.
            let format = bincode::serde::decode_from_slice::<u32, _>(
                &plaintext,
                bincode::config::standard(),
            );
            return Err(match format {
                Ok((format, _)) if format < KEYFILE_FORMAT => WalletError::OlderBackup,
                _ => WalletError::BadBackup,
            });
        };
        Self::build(Persisted {
            format: KEYFILE_FORMAT,
            seed,
            entropy,
            account: backup.account,
        })
        .map_err(|_| WalletError::BadBackup)
    }
}

/// The wallet seed of BIP39 `entropy`: the first 32 bytes of the BIP39
/// seed (empty passphrase).
fn seed_of(entropy: [u8; 16]) -> [u8; 32] {
    let mnemonic = Mnemonic::from_entropy(&entropy).expect("16 bytes of entropy");
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&mnemonic.to_seed("")[..32]);
    seed
}

/// The entropy of a 12-word mnemonic.
fn entropy_of(mnemonic: &Mnemonic) -> Result<[u8; 16], WalletError> {
    mnemonic
        .to_entropy()
        .try_into()
        .map_err(|_| WalletError::BadMnemonic)
}

/// A coin code: a sent coin as a single copy-pasteable string (hex of the
/// bincode encoding) — identifier, payee and amount. It is the *sender's*
/// handle on the coin, the input to [`Wallet::coin_proof`] once the payment
/// is ratcheted on; a receiver credits nothing from it, since it carries no
/// time and no proof. The proof carries the coin as the sender recorded it,
/// so a code with restated terms yields a proof of the real ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoinCode {
    pub identifier: [u8; 32],
    /// The address the coin is payable to — the sender's real payee.
    pub recipient: [u8; 32],
    pub amount: u64,
}

impl CoinCode {
    /// The code for `coin`.
    pub fn new(coin: &Coin) -> Self {
        Self {
            identifier: coin.identifier,
            recipient: coin.recipient.to_bytes(),
            amount: coin.amount.0,
        }
    }

    /// The [`Coin`] this code names, as the sender addressed it, untimed.
    pub fn coin(&self) -> Coin {
        Coin {
            identifier: self.identifier,
            recipient: Address(self.recipient),
            amount: Value(self.amount),
            // A coin code carries no time: the receiver learns it from the
            // coin proof (`CoinProof::coin`).
            anchor: glass_core::ledger::StateRoot::empty(),
        }
    }
}

impl std::fmt::Display for CoinCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = bincode::serde::encode_to_vec(self, bincode::config::standard())
            .expect("coin code serialises");
        f.write_str(&hex::encode(bytes))
    }
}

pub use glass_core::relations::coin::CoinProof;

impl std::str::FromStr for CoinCode {
    type Err = WalletError;

    fn from_str(s: &str) -> Result<Self, WalletError> {
        let bytes = hex::decode(s.trim()).map_err(|_| WalletError::BadCoinCode)?;
        let (code, read): (Self, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard())
                .map_err(|_| WalletError::BadCoinCode)?;
        if read != bytes.len() {
            return Err(WalletError::BadCoinCode);
        }
        Ok(code)
    }
}

/// Errors from wallet key handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletError {
    /// The keyfile was not a valid serialised wallet.
    BadKeyfile,
    /// The backup does not decrypt under the seed, or does not hold a
    /// valid wallet.
    BadBackup,
    /// The backup decrypts under the seed but holds the account in a
    /// format older than this wallet's: this wallet's, as an older version
    /// saved it.
    OlderBackup,
    /// Not 12 valid BIP39 words.
    BadMnemonic,
    /// The string was not a valid coin handoff code.
    BadCoinCode,
    /// The string was not a valid coin proof.
    BadCoinProof,
    /// A coin proof that decoded but does not verify
    /// ([`CoinProof::verify`]).
    CoinProofRejected,
    /// A publication proof that does not verify under the pinned validator,
    /// or is not for this wallet's nullifier ([`InclusionResponse::verify`]).
    PublicationRejected,
    /// An exclusion proof for the pending sigil's nullifier that does not
    /// verify from the sigil's anchor to the signed root — the sigil may
    /// have landed ([`Wallet::abandon_dead_finalisation`]).
    ExclusionRejected,
    /// The pending sigil's anchor is still among the last `A` roots, so it
    /// can still land: resend it rather than abandon it.
    FinalisationLive,
    /// A new ledger root could not be proven to extend the wallet's trusted
    /// anchor (stale, forged, or missing consistency proof).
    UnchainableRoot,
    /// A range proof did not show the next nullifier unspent over the whole
    /// lifetime of the current key.
    NotLifetimeUnique,
    /// [`Wallet::ratchet`] with no finalisation pending.
    NothingToRatchet,
    /// A publication proof for some other account's nullifier.
    NotOurPublication,
    /// [`Wallet::ratchet`] with a publication already ratcheted on.
    AlreadyRatcheted,
    /// [`Wallet::send`] or [`Wallet::finalise`] while a finalisation is
    /// still awaiting its ratchet ([`Wallet::ratchet`]).
    PublicationPending,
    /// [`Wallet::coin_proof`] for a coin not among this account's finalised
    /// sent coins — never sent by it, or its publication not yet ratcheted on
    /// — or [`Wallet::handoff`] for one neither finalised nor pending.
    NotFinalised,
    /// [`Wallet::pending_coin`] before the pending sigil's receipt is held:
    /// the coin is not handed over on the sender's word alone.
    NoReceipt,
    /// Incoming candidate count, per-coin count, or byte budget is exhausted.
    IncomingFull,
    /// A coin carrying no time was offered for receipt: its sender has not
    /// finalised it.
    Unfinalised,
    /// [`Wallet::receive_proof`]: the coin itself was refused.
    Balance(BalanceError),
    /// The spec relation for the transition refused it.
    Relation(RelationError),
    /// An invalid withdrawal destination, refused before spending.
    InvalidWithdrawal(glass_core::claim::withdrawal::LightningInvoiceError),
    /// [`Wallet::withdrawal_claim`] for a payment that is no withdrawal.
    NotAWithdrawal,
    WithdrawalScriptTooLong,
}

impl std::fmt::Display for WalletError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalletError::IncomingFull => write!(
                f,
                "pending incoming queue is full; retry after candidates complete or expire"
            ),
            WalletError::BadKeyfile => write!(f, "keyfile is not a valid wallet"),
            WalletError::BadBackup => write!(
                f,
                "the backup does not open under these words, or is not a valid wallet"
            ),
            WalletError::OlderBackup => write!(
                f,
                "the backup was made by an older version of the wallet and cannot be restored"
            ),
            WalletError::BadMnemonic => write!(f, "these are not 12 valid backup words"),
            WalletError::BadCoinCode => write!(f, "not a valid coin code"),
            WalletError::BadCoinProof => write!(f, "not a valid coin proof"),
            WalletError::CoinProofRejected => write!(f, "coin proof does not verify"),
            WalletError::PublicationRejected => {
                write!(
                    f,
                    "publication proof does not verify under the attested root"
                )
            }
            WalletError::ExclusionRejected => write!(
                f,
                "the pending sigil's nullifier is not shown unpublished since its anchor — it may \
                 have landed; run `ratchet`"
            ),
            WalletError::FinalisationLive => {
                write!(
                    f,
                    "the pending sigil can still land; resend it rather than re-sign"
                )
            }
            WalletError::NothingToRatchet => {
                write!(f, "this wallet has no finalisation awaiting its ratchet")
            }
            WalletError::NotOurPublication => {
                write!(
                    f,
                    "publication proof is not for this wallet's pending sigil"
                )
            }
            WalletError::AlreadyRatcheted => {
                write!(f, "this publication has already been ratcheted on")
            }
            WalletError::PublicationPending => write!(
                f,
                "the previous payment is not in the ledger yet (preconfirmed once the publisher \
                 has accepted it); you can spend again once it lands — run `ratchet` first, and \
                 `publish` to send it again if the publisher never confirmed taking it"
            ),
            WalletError::Unfinalised => write!(f, "coin has not been finalised by its sender"),
            WalletError::Balance(e) => write!(f, "{e}"),
            WalletError::Relation(e) => write!(f, "the transition violates its relation: {e}"),
            WalletError::WithdrawalScriptTooLong => {
                write!(
                    f,
                    "withdrawal script exceeds {} bytes",
                    glass_core::claim::withdrawal::MAX_SCRIPT_BYTES
                )
            }
            WalletError::InvalidWithdrawal(reason) => {
                write!(f, "invalid withdrawal destination: {reason}")
            }
            WalletError::NotAWithdrawal => write!(f, "this payment is not a withdrawal"),
            WalletError::NotFinalised => write!(
                f,
                "coin is not among this wallet's finalised payments — not sent by it, or its \
                 publication not yet ratcheted on"
            ),
            WalletError::NoReceipt => write!(
                f,
                "the pending sigil has no receipt yet, so its coins cannot be handed over pending"
            ),
            WalletError::UnchainableRoot => write!(
                f,
                "the ledger root does not provably extend the wallet's trusted anchor"
            ),
            WalletError::NotLifetimeUnique => write!(
                f,
                "the range proof does not show this nullifier unspent since the current key was \
                 created"
            ),
        }
    }
}

impl std::error::Error for WalletError {}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_core::hash::ZERO_DIGEST;

    fn wallet(secret: u8) -> Wallet {
        build_at([secret; 32], secret as u128, StateRoot::genesis().digest())
    }

    #[test]
    fn oversized_withdrawal_script_is_refused_before_spending() {
        let mut wallet = wallet(23);
        let before = wallet.to_keyfile();
        assert!(matches!(
            wallet.withdraw(
                WithdrawalOpening::Onchain {
                    script: vec![0; glass_core::claim::withdrawal::MAX_SCRIPT_BYTES + 1],
                    salt: [0; 32],
                },
                Value(1)
            ),
            Err(WalletError::WithdrawalScriptTooLong)
        ));
        assert!(
            wallet.to_keyfile() == before,
            "oversized withdrawal mutated wallet"
        );
    }

    #[test]
    fn an_acknowledged_replacement_resumes_polling_after_rejection() {
        let mut wallet = wallet(24);
        wallet.mint(Value(10)).unwrap();
        wallet
            .withdraw(
                WithdrawalOpening::Onchain {
                    script: vec![0; 22],
                    salt: [24; 32],
                },
                Value(5),
            )
            .unwrap();
        let key = wallet.withdrawal_key(0).unwrap();
        let acknowledgement = glass_core::claim::withdrawal::BridgeKey::new(
            secp256k1::SecretKey::from_slice(&[24; 32]).unwrap(),
        )
        .acknowledge(&key);
        wallet.mark_settled(0, WithdrawalOutcome::Rejected("superseded".into()));
        wallet.mark_claimed(0, acknowledgement);
        assert_eq!(wallet.withdrawal(0).unwrap().outcome, None);
        assert!(wallet.withdrawal(0).unwrap().claimed());
        assert_eq!(wallet.balance(), Value(5));
    }

    impl Wallet {
        /// [`Wallet::finalise`] on the exclusion range an empty ledger
        /// serves from the genesis root: the right key and end root for a
        /// wallet that has never left the genesis root, which `prepare_sigil`
        /// checks for real. Tests that have moved the wallet on draw their
        /// range from their own ledger ([`Ranges::range_as_of`]).
        fn sign(&mut self) -> Result<Transaction, WalletError> {
            let range = stand_in_range(self);
            self.finalise(range, B)
        }

        /// [`Wallet::finalise`] with the range `ranges` serves for the
        /// pending key from the account's anchor to the ledger state held.
        fn sign_on(&mut self, ranges: &impl Ranges) -> Result<Transaction, WalletError> {
            let range = ranges.range_as_of(self);
            self.finalise(range, ranges.window())
        }
    }

    /// A ledger the exclusion evidence for a ratchet is drawn from.
    trait Ranges {
        fn range_as_of(&self, w: &Wallet) -> RangeNonInclusionResponse;
        fn window(&self) -> u32;
    }

    impl Ranges for glass_core::archive::Archive {
        fn range_as_of(&self, w: &Wallet) -> RangeNonInclusionResponse {
            self.range_non_inclusion_as_of(w.next_nullifier(), &w.anchor(), &w.ledger_state())
                .expect("the sigil's anchor is in the archive's history")
        }
        fn window(&self) -> u32 {
            8
        }
    }

    impl Ranges for glass_core::ledger::Ledger<glass_core::ledger::Archival> {
        fn range_as_of(&self, w: &Wallet) -> RangeNonInclusionResponse {
            let nullifier = w.next_nullifier();
            RangeNonInclusionResponse {
                nullifier,
                range: self
                    .range_non_inclusion(&nullifier, &w.anchor(), &w.ledger_state())
                    .expect("the sigil's anchor is in the ledger's history"),
                root: w.ledger_state(),
                tip_height: self.last_height(),
            }
        }
        fn window(&self) -> u32 {
            self.config().consensus.uniqueness_window
        }
    }

    impl Ranges for glass_core::vrpc::FullVrpc {
        fn range_as_of(&self, w: &Wallet) -> RangeNonInclusionResponse {
            self.range_non_inclusion_as_of(w.next_nullifier(), &w.anchor(), &w.ledger_state())
                .expect("the sigil's anchor is in the vRPC's history")
        }
        fn window(&self) -> u32 {
            self.uniqueness_window()
        }
    }

    /// The consensus window the stand-in ranges are tiled to.
    const B: u32 = glass_core::parameters::UNIQUENESS_WINDOW;

    /// The range an empty ledger serves for `w`'s next key from the genesis
    /// root: real evidence for a wallet still at the genesis root, which is
    /// where every test wallet starts.
    fn stand_in_range(w: &Wallet) -> RangeNonInclusionResponse {
        glass_core::testing::range_vrpc()
            .range_non_inclusion(w.next_nullifier(), &StateRoot::genesis())
            .expect("an empty ledger tiles its genesis leaf")
    }

    /// `root` as the pinned validator attested it.
    fn attest(root: StateRoot) -> AttestedRoot {
        glass_core::testing::attested(&glass_core::testing::validator_key(5), root)
    }

    /// `coin` as its sender would hand it over once finalised: timed at some
    /// root. Tests of the receiving checks other than the ledger tie need only
    /// *a* time, since `receive` does not place it.
    fn timed(coin: Coin) -> Coin {
        coin.anchored(StateRoot([0xcc; 32]))
    }

    /// One payment on its own sigil: `send` then `finalise`, for a wallet
    /// still at the genesis root.
    fn pay(w: &mut Wallet, to: Address, amount: Value) -> (Coin, Transaction) {
        let coin = w.send(to, amount).unwrap();
        (coin, w.sign().unwrap())
    }

    /// [`pay`] for a wallet that has moved onto a root of `ranges`'s ledger,
    /// whose range the sigil is prepared over.
    fn pay_on(
        w: &mut Wallet,
        ranges: &impl Ranges,
        to: Address,
        amount: Value,
    ) -> (Coin, Transaction) {
        let coin = w.send(to, amount).unwrap();
        (coin, w.sign_on(ranges).unwrap())
    }

    /// Land `tx` on `archive` in block `height` and ratchet on it — the
    /// CLI's `ratchet` — so the wallet can publish again.
    fn land(
        w: &mut Wallet,
        archive: &mut glass_core::archive::Archive,
        height: u32,
        tx: &Transaction,
    ) -> InclusionResponse {
        archive.ingest_block(height, [glass_core::testing::bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        let chain = chain(archive, w, &publication);
        w.ratchet(
            &publication,
            &attest(publication.root),
            &chain,
            archive.window(),
        )
        .unwrap();
        publication
    }

    /// The consistency proof [`Wallet::ratchet`] needs to move `w` onto
    /// `publication`'s root: the archive's proof over the gap — a real one,
    /// since the sigil's anchor is a root before its block.
    fn chain(
        archive: &glass_core::archive::Archive,
        w: &Wallet,
        publication: &InclusionResponse,
    ) -> MmrConsistencyProof {
        archive
            .root_consistency_between(&w.ledger_state(), &publication.root)
            .unwrap()
            .proof
    }

    fn test_archive() -> glass_core::archive::Archive {
        glass_core::archive::Archive::new_for_testing(8)
    }

    /// A genesis wallet on `seed`, bound to `accumulator`. `build` re-derives
    /// the state's identity and key material, so this passes the genesis state
    /// through the same construction [`Wallet::generate_at`] uses.
    fn build_at(seed: [u8; 32], state_blind: u128, accumulator: Digest) -> Wallet {
        let Account { state, proof } = genesis(
            IDSeed(seed).salt(),
            AccountState::genesis(
                IDSeed(seed).identity(&accumulator),
                IDSeed(seed)
                    .ephemeral_privkey(&accumulator, 0)
                    .derive_pubkey(),
                IDSeed(seed)
                    .ephemeral_privkey(&accumulator, 1)
                    .derive_pubkey(),
                StateRoot(accumulator),
            ),
        )
        .unwrap();
        Wallet::build(Persisted {
            format: KEYFILE_FORMAT,
            seed,
            entropy: None,
            account: AccountRecord {
                revision: 0,
                publication_cursor: 0,
                publication_retries: BTreeMap::new(),
                index: 0,
                state_blind,
                state,
                id_accumulator: accumulator,
                ratcheted: Vec::new(),
                addresses_issued: 1,
                pending: None,
                finalisation: None,
                incoming: Vec::new(),
                proof,
                history: Vec::new(),
                received_coins: Vec::new(),
                sent_coins: Vec::new(),
                withdrawals: Vec::new(),
                escrows: Vec::new(),
                escrows_opened: 0,
                lost_sweeps: Vec::new(),
                payees: Vec::new(),
                upload_pending: None,
            },
        })
        .unwrap()
    }

    #[test]
    fn keyfile_round_trips_with_history_and_mnemonic() {
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate(&mut rng);
        let words = w.mnemonic().expect("generated from a mnemonic");
        assert_eq!(words.word_count(), 12);
        w.mint(Value(5)).unwrap();
        let to = Wallet::generate(&mut rng).address();
        let coin = w.send(to, Value(2)).unwrap();
        w.stamp_last_transfer(Some(1_700_000_000));
        let sent = w.history()[0].clone();
        assert_eq!(sent.direction, Direction::Sent);
        assert_eq!(sent.status, Status::Pending);
        assert_eq!(sent.nullifier, Some(w.next_nullifier()));
        assert_eq!(sent.coin_code(), CoinCode::new(&coin));
        assert_eq!(sent.timestamp, Some(1_700_000_000));
        // A second payment before the finalisation shares its sigil.
        w.send(to, Value(1)).unwrap();
        assert_eq!(w.history()[1].nullifier, sent.nullifier);
        let tx = w.sign().unwrap();
        assert_eq!(Some(tx.sigil.nullifier()), sent.nullifier);
        w.mark_published(&tx.sigil.nullifier());
        assert!(w.history().iter().all(|t| t.status == Status::Published));
        assert_eq!(w.unconfirmed_payments().count(), 2);

        let back = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(back, w);
        assert_eq!(back.mnemonic(), Some(words.clone()));

        // The same words at the same root re-derive the same keys.
        let again = Wallet::from_mnemonic(&mut rng, &words, StateRoot::genesis());
        assert_eq!(again.identity(), w.identity());
        assert_eq!(again.address(), w.address());
    }

    #[test]
    fn the_ratchet_confirms_every_payment_the_sigil_finalised() {
        let mut archive = test_archive();
        let mut w = wallet(1);
        w.mint(Value(5)).unwrap();
        let to = wallet(2).address();
        w.send(to, Value(2)).unwrap();
        w.send(to, Value(1)).unwrap();
        let tx = w.sign().unwrap();
        w.mark_published(&tx.sigil.nullifier());
        // A verified publication L2-confirms the pending sigil's payments,
        // and only that sigil's; they stay unconfirmed until the ratchet.
        assert!(!w.mark_l2_confirmed(&wallet(3).next_nullifier()));
        assert!(w.history().iter().all(|t| t.status == Status::Published));
        assert!(w.mark_l2_confirmed(&tx.sigil.nullifier()));
        assert!(!w.mark_l2_confirmed(&tx.sigil.nullifier()));
        assert!(w.history().iter().all(|t| t.status == Status::L2Confirmed));
        w.mark_published(&tx.sigil.nullifier());
        assert!(w.history().iter().all(|t| t.status == Status::L2Confirmed));
        assert_eq!(w.unconfirmed_payments().count(), 2);
        assert_eq!(Wallet::from_keyfile(&w.to_keyfile()).unwrap(), w);
        land(&mut w, &mut archive, 0, &tx);
        w.mark_published(&tx.sigil.nullifier());
        assert!(w.history().iter().all(|t| t.status == Status::Confirmed));
        assert_eq!(w.unconfirmed_payments().count(), 0);
        assert!(w.mark_delivered(0));
        assert!(w.mark_delivery_failed(1));
        w.mark_published(&tx.sigil.nullifier());
        assert_eq!(w.history()[0].status, Status::Delivered);
        assert_eq!(w.history()[1].status, Status::DeliveryFailed);
        // A received coin is recorded confirmed, with no nullifier.
        let mut r = wallet(2);
        let coin = w.send(r.address(), Value(1)).unwrap();
        r.receive(&timed(coin)).unwrap();
        let got = r.last_transfer().unwrap();
        assert_eq!(got.direction, Direction::Received);
        assert_eq!(got.status, Status::Confirmed);
        assert_eq!(got.nullifier, None);
        assert_eq!(got.amount, Value(1));
    }

    /// The words alone restore a wallet from its backup, though they cannot
    /// re-derive the root its ID binds: the backup holds it, with the coins,
    /// the pending sigil and the counters.
    #[test]
    fn a_backup_restores_the_whole_wallet_from_its_words() {
        let mut rng: StdRng = rand::make_rng();
        let mut archive = test_archive();
        archive.ingest_block(
            1,
            [glass_core::testing::bundle(&[glass_core::testing::sigil(
                1,
            )])],
        );
        let mut w = Wallet::generate_at(&mut rng, archive.ledger().root());
        let words = w.mnemonic().unwrap();
        w.mint(Value(5)).unwrap();
        w.new_address();
        w.send(wallet(2).address(), Value(2)).unwrap();
        // A tip's handle is the payment's own, so the backup restores it.
        w.tip_last_transfer("dave", None);
        w.sign_on(&archive).unwrap();
        w.count_revision();
        assert_ne!(
            Wallet::from_mnemonic(&mut rng, &words, StateRoot::genesis()).identity(),
            w.identity()
        );

        let backup = w.seal_backup(&mut rng);
        assert_ne!(backup, w.seal_backup(&mut rng), "a fresh nonce each time");
        assert_eq!(Wallet::from_backup(&words, &backup).unwrap(), w);
        assert_eq!(
            Wallet::from_backup(&words, &backup)
                .unwrap()
                .last_transfer()
                .unwrap()
                .tip
                .as_deref(),
            Some("dave")
        );
        assert_eq!(w.open_backup(&backup).unwrap(), w);
        // Other words cannot open it, nor can a changed backup be opened.
        let other = Wallet::generate(&mut rng).mnemonic().unwrap();
        assert_eq!(
            Wallet::from_backup(&other, &backup),
            Err(WalletError::BadBackup)
        );
        let mut tampered = backup.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert_eq!(
            Wallet::from_backup(&words, &tampered),
            Err(WalletError::BadBackup)
        );
        assert_eq!(
            Wallet::from_backup(&words, &backup[..10]),
            Err(WalletError::BadBackup)
        );
    }

    /// An earlier copy precedes one saved more often that records all it
    /// records; copies that each moved on do not, nor does a copy holding a
    /// pending sigil the later one neither holds nor ratcheted on.
    #[test]
    fn an_earlier_copy_precedes_only_a_later_one_that_keeps_its_sigil() {
        let mut archive = test_archive();
        let to = wallet(2).address();
        let mut base = wallet(1);
        base.mint(Value(5)).unwrap();
        assert!(!base.precedes(&base), "an equal copy is not earlier");

        let mut addressed = base.clone();
        addressed.new_address();
        addressed.count_revision();
        assert!(base.precedes(&addressed));
        assert!(!addressed.precedes(&base));
        // A copy that paid instead, though saved more, is not later.
        let mut paid = base.clone();
        paid.send(to, Value(2)).unwrap();
        paid.count_revision();
        paid.count_revision();
        assert!(!addressed.precedes(&paid));

        // A copy that signed the payment's sigil: the copy before it,
        // saved more often, holds the same coins but not the sigil.
        let mut signed = paid.clone();
        let tx = signed.sign().unwrap();
        signed.count_revision();
        let mut unsigned = paid.clone();
        unsigned.count_revision();
        unsigned.count_revision();
        assert!(paid.precedes(&signed));
        assert!(!signed.precedes(&unsigned));
        // It precedes a copy still holding the sigil, and one ratcheted on it.
        let mut resent = signed.clone();
        resent.count_revision();
        assert!(signed.precedes(&resent));
        // And a copy that re-signed it under the same key once its anchor
        // went stale: another sigil, the same nullifier.
        let mut resigned = signed.clone();
        resigned.pending.as_mut().unwrap().prepared.sigil.anchor = [7; 32];
        resigned.count_revision();
        assert_ne!(resigned.pending_sigil(), signed.pending_sigil());
        assert!(signed.precedes(&resigned));
        let mut landed = signed.clone();
        land(&mut landed, &mut archive, 0, &tx);
        landed.count_revision();
        assert!(signed.precedes(&landed));
        assert!(!landed.precedes(&signed));
    }

    /// A backup this seed sealed in a format this wallet does not read is an
    /// older version's when its format number is lower, and no backup this
    /// wallet knows when it is higher.
    #[test]
    fn a_backup_in_another_format_is_older_only_when_its_format_is() {
        let mut rng: StdRng = rand::make_rng();
        let w = Wallet::generate(&mut rng);
        let mut seal = |format: u32| {
            let plaintext =
                bincode::serde::encode_to_vec((format, [7u8; 32]), bincode::config::standard())
                    .unwrap();
            let nonce: [u8; BACKUP_NONCE_BYTES] = rng.random();
            let sealed = XChaCha20Poly1305::new(&IDSeed(w.seed).backup_cipher_key().into())
                .encrypt(
                    &nonce.into(),
                    Payload {
                        msg: &plaintext,
                        aad: &w.backup_key().to_bytes(),
                    },
                )
                .unwrap();
            [&nonce[..], &sealed].concat()
        };
        for format in 14..KEYFILE_FORMAT {
            assert_eq!(w.open_backup(&seal(format)), Err(WalletError::OlderBackup));
        }
        assert_eq!(
            w.open_backup(&seal(KEYFILE_FORMAT + 1)),
            Err(WalletError::BadBackup)
        );
        assert_eq!(
            w.open_backup(&seal(KEYFILE_FORMAT)),
            Err(WalletError::BadBackup),
            "this format, but not a wallet in it"
        );
    }

    /// A backup leaves the seed behind: neither it, its entropy, nor any key
    /// or secret derived from it is in the plaintext; nor is the seed in a
    /// wallet's debug output.
    #[test]
    fn a_backup_holds_no_seed_and_no_private_key() {
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate(&mut rng);
        w.mint(Value(5)).unwrap();
        let to = wallet(2).address();
        w.send(to, Value(2)).unwrap();
        let tx = w.sign().unwrap();
        let mut archive = test_archive();
        land(&mut w, &mut archive, 0, &tx);
        w.send(to, Value(1)).unwrap();
        w.sign_on(&archive).unwrap();

        let plaintext = w.backup_plaintext();
        let seed = IDSeed(w.seed);
        let mut secrets = vec![
            w.seed.to_vec(),
            w.entropy.unwrap().to_vec(),
            seed.salt().to_vec(),
            seed.backup_cipher_key().to_vec(),
            seed.backup_key().0.secret_bytes().to_vec(),
            seed.master_xpriv(&w.id_accumulator)
                .private_key
                .secret_bytes()
                .to_vec(),
        ];
        for index in 0..=w.index + 1 {
            secrets.push(
                seed.ephemeral_privkey(&w.id_accumulator, index)
                    .0
                    .secret_bytes()
                    .to_vec(),
            );
        }
        for secret in secrets {
            assert!(
                !plaintext
                    .windows(secret.len())
                    .any(|window| window == secret),
                "the backup holds a secret"
            );
        }
        // Nor does a wallet's debug output.
        let debug = format!("{w:?}");
        for secret in [
            format!("{:?}", w.seed),
            format!("{:?}", w.entropy.unwrap()),
            w.state_blind.to_string(),
        ] {
            assert!(!debug.contains(&secret), "the debug output holds a secret");
        }
        assert_eq!(format!("{seed:?}"), "IDSeed(..)");
        // The keyfile, by contrast, holds the seed.
        assert!(w.to_keyfile().windows(32).any(|window| window == w.seed));
    }

    #[test]
    fn main_format_eleven_with_transfer_history_is_recognised_as_older() {
        // Generated by origin/main (format 11), using a seeded test RNG,
        // a demo mint and one outgoing payment. This is not a real wallet.
        let bytes = include_bytes!("../tests/fixtures/main-format11-history.bin");
        assert!(Wallet::keyfile_is_older(bytes));
        assert_eq!(Wallet::from_keyfile(bytes), Err(WalletError::BadKeyfile));
    }

    #[test]
    fn an_old_format_keyfile_is_refused() {
        let w = wallet(1);
        let mut bytes = w.to_keyfile();
        // The format is the leading field.
        bytes[0] += 1;
        assert_eq!(Wallet::from_keyfile(&bytes), Err(WalletError::BadKeyfile));
        // That made the format newer, not older; one below is older, and
        // the current one or no keyfile at all is not.
        assert!(!Wallet::keyfile_is_older(&bytes));
        assert!(!Wallet::keyfile_is_older(&w.to_keyfile()));
        assert!(!Wallet::keyfile_is_older(&[]));
        // Refuse both earlier branches' schemas, even if their trailing
        // fields cannot decode as the current wallet.
        for format in 14..KEYFILE_FORMAT {
            let prefix = glass_core::wire::encode(&format);
            assert!(Wallet::keyfile_is_older(&prefix));
            assert_eq!(Wallet::from_keyfile(&prefix), Err(WalletError::BadKeyfile));
            bytes[0] = format as u8;
            assert!(Wallet::keyfile_is_older(&bytes));
            assert_eq!(Wallet::from_keyfile(&bytes), Err(WalletError::BadKeyfile));
        }
    }

    #[test]
    fn address_is_stable_across_sends() {
        let mut w = wallet(1);
        let addr = w.address();
        w.mint(Value(10)).unwrap();
        let recipient = wallet(2).address();
        w.send(recipient, Value(3)).unwrap();
        w.send(recipient, Value(3)).unwrap();
        // The receiving address never changes, even as the ephemeral key rotates.
        assert_eq!(w.address(), addr);
        assert_eq!(w.balance(), Value(4));
    }

    #[test]
    fn send_produces_distinct_nullifiers_and_a_coin() {
        let mut alice = wallet(1);
        let mut bob = wallet(2);
        alice.mint(Value(10)).unwrap();

        let mut archive = test_archive();
        let (coin_a, tx_a) = pay(&mut alice, bob.address(), Value(3));
        // A second publication waits for the first to be confirmed.
        assert_eq!(
            alice.send(bob.address(), Value(2)),
            Err(WalletError::PublicationPending)
        );
        assert_eq!(alice.sign(), Err(WalletError::PublicationPending));
        land(&mut alice, &mut archive, 1, &tx_a);
        let (_, tx_b) = pay_on(&mut alice, &archive, bob.address(), Value(2));
        // Each publication nullifies a fresh key.
        assert_ne!(tx_a.sigil.nullifier(), tx_b.sigil.nullifier());

        // The recipient can receive the coin once it carries a time — an
        // unfinalised coin is refused.
        assert_eq!(bob.receive(&coin_a), Err(WalletError::Unfinalised));
        bob.receive(&timed(coin_a)).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(alice.balance(), Value(5));
    }

    /// A finalisation keeps the sigil it signed: a retry resends exactly that
    /// message, nothing else can be signed meanwhile, and the stored sigil
    /// survives the keyfile — so no two sigils are ever alive under one key.
    #[test]
    fn a_pending_finalisation_is_resent_unchanged() {
        let mut w = wallet(21);
        w.mint(Value(5)).unwrap();
        let (_, tx) = pay(&mut w, wallet(22).address(), Value(1));

        assert_eq!(w.pending_sigil().copied(), Some(tx.sigil));
        assert_eq!(w.pending_transaction(), Some(tx.clone()));
        assert_eq!(w.sign(), Err(WalletError::PublicationPending));
        assert_eq!(
            Wallet::from_keyfile(&w.to_keyfile())
                .unwrap()
                .pending_transaction(),
            Some(tx)
        );
    }

    /// A pending sigil is abandoned only once it is provably dead: its
    /// nullifier unpublished since its anchor, and the anchor `A` or more
    /// blocks behind the signed tip, so no block will take it. Until then it
    /// is live and must be resent; once abandoned, a fresh sigil commits a
    /// different state.
    #[test]
    fn a_dead_finalisation_is_abandoned() {
        use glass_core::parameters::MAX_ANCHOR_AGE;
        use glass_core::testing::{bundle, sigil};

        let mut vrpc = glass_core::testing::range_vrpc();
        let window = glass_core::parameters::UNIQUENESS_WINDOW;
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);
        let root1 = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, root1);
        w.mint(Value(5)).unwrap();
        let (_, tx) = pay_on(&mut w, &vrpc, wallet(2).address(), Value(1));
        let nullifier = tx.sigil.nullifier();
        assert_eq!(tx.sigil.anchor, root1.digest());

        // One block on: unpublished, but still fresh — live.
        let mut anchor = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let filler = |i: u128, anchor: StateRoot| {
            let mut bytes = [0u8; 32];
            bytes[..16].copy_from_slice(&(1_000_000 + i).to_le_bytes());
            IDSeed(bytes)
                .genesis_privkey(&ZERO_DIGEST)
                .sign_account_state(&AccountStateCommitment::dummy(i), anchor.digest())
        };
        vrpc.ingest_block(2, [bundle(&[filler(2, anchor)])]);
        let range = vrpc.range_non_inclusion(nullifier, &root1).unwrap();
        assert_eq!(
            w.abandon_dead_finalisation(&attest(range.root), &range, window, MAX_ANCHOR_AGE),
            Err(WalletError::FinalisationLive)
        );
        assert!(w.ratchet_pending());

        // `A` blocks past the anchor: dead.
        for i in 3..=u128::from(MAX_ANCHOR_AGE) + 1 {
            anchor = vrpc.non_inclusion(Nullifier::RESERVED).root;
            vrpc.ingest_block(i as u32, [bundle(&[filler(i, anchor)])]);
        }
        let range = vrpc.range_non_inclusion(nullifier, &root1).unwrap();
        // A range for someone else's nullifier, or one that stops short,
        // proves nothing about this sigil.
        let other = vrpc
            .range_non_inclusion(sigil(9).nullifier(), &root1)
            .unwrap();
        assert_eq!(
            w.abandon_dead_finalisation(&attest(other.root), &other, window, MAX_ANCHOR_AGE),
            Err(WalletError::ExclusionRejected)
        );
        // Nor does the right range when the validator attested another root.
        assert_eq!(
            w.abandon_dead_finalisation(&attest(root1), &range, window, MAX_ANCHOR_AGE),
            Err(WalletError::ExclusionRejected)
        );
        w.abandon_dead_finalisation(&attest(range.root), &range, window, MAX_ANCHOR_AGE)
            .unwrap();
        assert!(!w.ratchet_pending());
        // The coins are still pending, and the fresh sigil, anchored at the
        // new tip, commits a different message.
        assert_eq!(w.sent_coins().len(), 1);
        let tip = vrpc.non_inclusion(Nullifier::RESERVED).root;
        w.update_ledger_state(
            tip,
            &vrpc.root_consistency_between(&root1, &tip).unwrap().proof,
        )
        .unwrap();
        let fresh = w.sign_on(&vrpc).unwrap();
        assert_ne!(fresh.sigil.msg, tx.sigil.msg);
        assert_eq!(fresh.sigil.nullifier(), nullifier);
        assert_eq!(fresh.sigil.anchor, tip.digest());

        // A sigil that did land is never abandoned: its nullifier is in the
        // range, so the exclusion does not verify.
        vrpc.ingest_block(MAX_ANCHOR_AGE + 2, [bundle(&[fresh.sigil])]);
        for i in u128::from(MAX_ANCHOR_AGE) + 3..=2 * u128::from(MAX_ANCHOR_AGE) + 2 {
            anchor = vrpc.non_inclusion(Nullifier::RESERVED).root;
            vrpc.ingest_block(i as u32, [bundle(&[filler(i, anchor)])]);
        }
        let landed = vrpc.range_non_inclusion(nullifier, &tip).unwrap();
        assert_eq!(
            w.abandon_dead_finalisation(&attest(landed.root), &landed, window, MAX_ANCHOR_AGE),
            Err(WalletError::ExclusionRejected)
        );
    }

    /// A wallet driven through every relation in the chain, in the order a
    /// real account meets them: genesis, an incoming coin, an outgoing coin,
    /// the ratchet on the first publication, a ledger-state advance, a second
    /// outgoing coin, and the ratchet that finalises it.
    ///
    /// Each step feeds the relation the wallet's *own* state, sigil and coins,
    /// and each relation's output account is what the next one consumes — so
    /// the chain only closes if the wallet computes, at every step, exactly
    /// the state the relations would accept. The final assertion is that the
    /// account the chain produces equals the wallet's own.
    ///
    /// The states are the wallet's own throughout — snapshots taken as it
    /// moves — with one reconstruction: the state a sigil commits to is
    /// rebuilt by replaying `AccountState::send` on the snapshot before it,
    /// checked to yield the same coins, and checked against the Σ the wallet
    /// itself kept for the ratchet. The first publication carries two coins, the spec's
    /// shape: several outgoing-coin transitions on one state, then one
    /// ratchet that finalises them all.
    #[test]
    fn a_wallet_satisfies_the_whole_relation_chain() {
        use glass_core::relations::state_transition::{
            genesis::genesis, incoming_coin::update_incoming_coin_accumulator,
            outgoing_coin::update_outgoing_coin_accumulator, ratchet::ratchet,
            update_ledger_state::update_ledger_state,
        };
        use glass_core::resource::id::IDSeed;

        let mut vrpc = glass_core::testing::range_vrpc();
        let filler = |n: u128| glass_core::testing::bundle(&[glass_core::testing::sigil(n)]);
        let root_now = |v: &glass_core::vrpc::FullVrpc| v.non_inclusion(Nullifier::RESERVED).root;

        vrpc.ingest_block(1, [filler(9_000_001)]);
        let root1 = root_now(&vrpc);

        let mut w = wallet(11);
        let salt = IDSeed(w.seed).salt();
        let blind = w.state_blind;
        let genesis_state = w.state.clone();

        // --- an incoming coin ------------------------------------------
        let address_blind = IDSeed(w.seed).address_blind(0);
        // The sender's only sent coin, finalised; its validity proof is
        // anchored at root 1, the root the wallet will adopt as the coin's
        // time.
        let sent = Coin {
            identifier: [7u8; 32],
            recipient: w.address(),
            amount: Value(10),
            anchor: StateRoot::empty(),
        };
        use glass_core::ledger::accumulator::Accumulator;
        let mut senders_coins = glass_core::ledger::mmr::MmrAccumulator::new();
        senders_coins.append(sent.outgoing_leaf());
        let coin_proof = glass_core::relations::coin::CoinProof {
            coin: sent,
            index: 0,
            opening: senders_coins.inclusion_proof_as_of(0, 1).unwrap(),
            sent_root: glass_core::claim::coin::CoinAccumulatorRoot(senders_coins.get_root()),
            sent_count: 1,
            anchor: root1,
            proof: glass_core::relations::coin::CoinRelationProof,
        };
        let incoming = coin_proof.credited();
        w.receive(&incoming).unwrap();
        // The coin's root is where the relation moves the ledger state, by
        // consistency from the genesis root; the wallet makes the same move.
        let genesis_to_root1 = vrpc
            .root_consistency_between(&StateRoot::genesis(), &root1)
            .expect("a real gap from genesis");
        w.update_ledger_state(root1, &genesis_to_root1.proof)
            .unwrap();
        let received_state = w.state.clone();

        // --- two spends, one publication --------------------------------
        let payee = wallet(12).address();
        let sent = w.send(payee, Value(4)).unwrap();
        let sent_state = {
            let mut s = received_state.clone();
            assert_eq!(s.send(payee, Value(4)).unwrap(), sent);
            s
        };
        let sent_more = w.send(payee, Value(1)).unwrap();
        let sent_more_state = {
            let mut s = sent_state.clone();
            assert_eq!(s.send(payee, Value(1)).unwrap(), sent_more);
            s
        };
        assert!(!w.ratchet_pending());
        let first_tx = w.sign_on(&vrpc).unwrap();
        let first_sigil = first_tx.sigil;
        assert_eq!(first_sigil.msg, sent_more_state.commit(blind));
        // The wallet keeps Σ itself for the relation that will finalise it.
        assert!(w.ratchet_pending());
        assert_eq!(w.state, sent_more_state);

        // --- publish it ------------------------------------------------
        let first_exclusion = vrpc
            .range_non_inclusion(
                Nullifier::from(sent_more_state.pubkey),
                &sent_more_state.anchor,
            )
            .expect("a real range within retention");
        vrpc.ingest_block(2, [glass_core::testing::bundle(&[first_sigil])]);
        let first_publication = vrpc
            .inclusion(first_sigil.nullifier())
            .expect("the wallet's sigil was ingested");
        let first_consistency = vrpc
            .root_consistency_between(&root1, &first_publication.root)
            .expect("a real gap");
        let first_publication_root = first_publication.root;
        // `finalise` hands back the coins with their times set — what a payee
        // is given. The relation is finalising them, so it takes them as they
        // still sit in `sentCoins`, unanchored.
        let handed_over = w
            .ratchet(
                &first_publication,
                &attest(first_publication.root),
                &first_consistency.proof,
                vrpc.window(),
            )
            .unwrap();
        assert_eq!(
            handed_over,
            vec![
                sent.anchored(first_publication_root),
                sent_more.anchored(first_publication_root)
            ]
        );
        let first_ratcheted_state = w.state.clone();

        // --- relations 0, 4, 5, 3 --------------------------------------
        let absence = received_coin_absence(&[], &incoming.identifier).expect("not yet received");
        let account = genesis(salt, genesis_state).unwrap();
        let account = update_incoming_coin_accumulator(
            account,
            received_state,
            coin_proof,
            address_blind,
            absence,
            genesis_to_root1,
        )
        .unwrap();
        let account = update_outgoing_coin_accumulator(account, sent_state, sent).unwrap();
        let account =
            update_outgoing_coin_accumulator(account, sent_more_state, sent_more).unwrap();
        // --- relation PrepareSigil, then 2: the ratchet ------------------
        let first_prepared = prepare_sigil(
            &account,
            blind,
            first_sigil,
            &first_exclusion,
            &MmrConsistencyProof::identity(),
            glass_core::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
        let account = ratchet(
            account,
            first_ratcheted_state.clone(),
            blind,
            &first_prepared,
            first_publication,
            first_consistency.proof.clone(),
            first_consistency,
            glass_core::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
        assert_eq!(account.state, w.state);

        // --- relation 2: a ledger-state advance -------------------------
        vrpc.ingest_block(3, [filler(9_000_003)]);
        let root3 = root_now(&vrpc);
        let advance = vrpc
            .root_consistency_between(&w.ledger_state(), &root3)
            .expect("a real gap");
        w.update_ledger_state(root3, &advance.proof).unwrap();
        let advanced_state = w.state.clone();
        let account = update_ledger_state(account, advanced_state, advance).unwrap();
        assert_eq!(account.state, w.state);

        // --- relations 5 and 3: a second spend, ratcheted ---------------
        let (sent_again, second_tx) = pay_on(&mut w, &vrpc, payee, Value(3));
        let second_sigil = second_tx.sigil;
        let sent_again_state = {
            let mut s = account.state.clone();
            assert_eq!(s.send(payee, Value(3)).unwrap(), sent_again);
            s
        };
        assert_eq!(second_sigil.msg, sent_again_state.commit(blind));
        assert!(w.ratchet_pending());
        assert_eq!(w.state, sent_again_state);

        let second_exclusion = vrpc
            .range_non_inclusion(
                Nullifier::from(sent_again_state.pubkey),
                &account.state.anchor,
            )
            .expect("a real range within retention");
        vrpc.ingest_block(4, [glass_core::testing::bundle(&[second_sigil])]);
        let second_publication = vrpc
            .inclusion(second_sigil.nullifier())
            .expect("the wallet's second sigil was ingested");
        let second_consistency = vrpc
            .root_consistency_between(&root3, &second_publication.root)
            .expect("a real gap");
        w.ratchet(
            &second_publication,
            &attest(second_publication.root),
            &second_consistency.proof,
            vrpc.window(),
        )
        .unwrap();

        let account =
            update_outgoing_coin_accumulator(account, sent_again_state, sent_again).unwrap();
        let second_prepared = prepare_sigil(
            &account,
            blind,
            second_sigil,
            &second_exclusion,
            &MmrConsistencyProof::identity(),
            glass_core::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
        let account = ratchet(
            account,
            w.state.clone(),
            blind,
            &second_prepared,
            second_publication,
            second_consistency.proof.clone(),
            second_consistency,
            glass_core::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();

        assert_eq!(account.state, w.state);
        // 10 received, 4 + 1 + 3 sent.
        assert_eq!(account.state.balance, Value(2));
    }

    /// A real wallet's state, driven through the relation that checks it.
    ///
    /// `send` then [`Wallet::finalise`] must land on exactly the state
    /// [`check_advance`](glass_core::relations::state_transition) computes for the
    /// same transition — the keys shifted, both ledger fields at the
    /// publication's root, and the sent coin moved with its time set. Before
    /// `finalise` existed the wallet left `anchor` at its creation value, which
    /// no relation would have accepted.
    ///
    /// Everything checked here is the wallet's own output — including the
    /// sigil `send` returns, which is the point: the wallet and the relation
    /// have to agree on what that sigil commits to.
    #[test]
    fn a_finalised_wallet_state_satisfies_the_ratchet_relation() {
        use glass_core::relations::state_transition::{
            Account, AccountValidityProof, RelationProof, genesis::GenesisProof, ratchet::ratchet,
        };

        let mut w = wallet(3);
        w.mint(Value(10)).unwrap();

        let mut vrpc = glass_core::testing::range_vrpc();
        vrpc.ingest_block(
            1,
            [glass_core::testing::bundle(&[glass_core::testing::sigil(
                2_000_001,
            )])],
        );
        // The wallet signs against the root it holds, so anchor it there.
        let held = vrpc.non_inclusion(Nullifier::RESERVED).root;
        w.set_ledger_state(held);
        let before = w.state.clone();
        let exclusion = vrpc
            .range_non_inclusion(Nullifier::from(before.pubkey), &before.anchor)
            .expect("a real range within retention");

        // `prior` for the ratchet relation is the state *after* the coin was
        // added — what `AccountState::send` produces on its own, and what
        // the wallet's `finalise` signs.
        let recipient = wallet(4).address();
        let mut with_coin = before.clone();
        let expected_coin = with_coin.send(recipient, Value(3)).unwrap();

        let (coin, tx) = pay_on(&mut w, &vrpc, recipient, Value(3));
        assert_eq!(coin, expected_coin);
        // Signed over the state being finalised, at the root the exclusion
        // range ends on.
        let sigil = tx.sigil;
        assert_eq!(sigil.msg, with_coin.commit(w.state_blind));
        assert_eq!(sigil.anchor, exclusion.root.digest());
        vrpc.ingest_block(2, [glass_core::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");

        let consistency = vrpc
            .root_consistency_between(&held, &publication.root)
            .unwrap()
            .proof;
        let handed_over = w
            .ratchet(
                &publication,
                &attest(publication.root),
                &consistency,
                vrpc.window(),
            )
            .unwrap();
        // What `finalise` hands back is the coin as it now sits in
        // `finalisedOutgoingCoins` — the transferable form, time set.
        assert_eq!(handed_over, vec![coin.anchored(publication.root)]);
        assert_eq!(w.state.finalised_index, 1);
        assert_eq!(
            w.finalised_coins().collect::<Vec<_>>(),
            vec![handed_over[0]]
        );
        assert!(handed_over[0].is_finalised());
        assert!(!coin.is_finalised());

        let prior = Account {
            proof: AccountValidityProof {
                relation: RelationProof::Genesis(GenesisProof),
                anchor: with_coin.anchor,
                sent_root: with_coin.sent_root(),
                finalised_index: with_coin.finalised_index,
            },
            state: with_coin,
        };
        // The prior held root 1; the publication root is a real advance from
        // it, so the relation takes the same consistency proof the wallet did.
        let advance = vrpc
            .root_consistency_between(&held, &publication.root)
            .unwrap();
        let prepared = prepare_sigil(
            &prior,
            w.state_blind,
            sigil,
            &exclusion,
            &MmrConsistencyProof::identity(),
            glass_core::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
        let accepted = ratchet(
            prior,
            w.state.clone(),
            w.state_blind,
            &prepared,
            publication,
            advance.proof.clone(),
            advance,
            glass_core::parameters::UNIQUENESS_WINDOW,
        )
        .unwrap();
        assert_eq!(accepted.state, w.state);
        assert_eq!(w.state.anchor, w.state.ledger_state);
        assert_eq!(w.sent_coins(), &[coin]);
        assert_eq!(w.state.finalised_index, 1);
    }

    /// The sigil commits to Σ — the state it *finalises*, coin already in
    /// `sentCoins` and keys not yet rotated — not to the successor the send
    /// leaves behind. That is what `check_advance` opens against the finalised
    /// state.
    #[test]
    fn sigil_commits_to_the_state_being_finalised() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let recipient = wallet(2).address();

        // Σ, rebuilt independently: the same debit and the same coin.
        let mut finalised = w.state.clone();
        finalised.send(recipient, Value(3)).unwrap();

        let (_, tx) = pay(&mut w, recipient, Value(3));
        assert_eq!(tx.sigil.msg, finalised.commit(w.state_blind));
        // The sigil nullifies Σ's own key, the one it commits to — and the
        // wallet still holds Σ until the ratchet.
        assert_eq!(tx.sigil.pubkey, finalised.pubkey);
        assert!(w.ratchet_pending());
        assert_eq!(w.state, finalised);
        // Not the successor state, which the *next* sigil will commit to.
        land(&mut w, &mut test_archive(), 1, &tx);
        assert_ne!(tx.sigil.msg, w.state.commit(w.state_blind));
        // It is hidden by the wallet's blind — a different opening fails.
        assert_ne!(tx.sigil.msg, finalised.commit(w.state_blind ^ 1));
    }

    /// The account keeps two consecutive committed keys, and a send shifts
    /// each one slot down — the spec's `σ.pubkey = Σ.nullifier` — with a
    /// further key entering behind them. The just-spent key is recovered via
    /// [`Wallet::last_nullifier`] rather than carried in the committed state.
    #[test]
    fn a_send_shifts_the_key_pipeline_down_one_slot() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();

        // A genesis account has spent nothing, so there is no last nullifier yet.
        assert_eq!(w.last_nullifier(), None);
        let (spending, upcoming) = (w.state.pubkey, w.state.nullifier_pubkey);
        assert_ne!(spending, upcoming);

        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        // The key the sigil exposed is the one the state named `pubkey`; it
        // stays the state's key until the ratchet.
        assert_eq!(tx.sigil.nullifier(), Nullifier::from(spending));
        assert_eq!(w.last_nullifier(), Some(Nullifier::from(spending)));
        assert_eq!(w.state.pubkey, spending);
        // The ratchet shifts the schedule: the upcoming key moves to the
        // front, and a further key enters behind it.
        let mut archive = test_archive();
        land(&mut w, &mut archive, 1, &tx);
        assert_eq!(w.last_nullifier(), Some(Nullifier::from(spending)));
        assert_eq!(w.state.pubkey, upcoming);
        assert_ne!(w.state.nullifier_pubkey, upcoming);

        // The next finalisation exposes what is now `pubkey`, so each key is
        // named a full transition before the sigil that reveals it.
        let next = w.state.nullifier_pubkey;
        let (_, tx) = pay_on(&mut w, &archive, wallet(2).address(), Value(3));
        assert_eq!(tx.sigil.nullifier(), Nullifier::from(upcoming));
        land(&mut w, &mut archive, 2, &tx);
        assert_eq!(w.state.pubkey, next);
    }

    /// The spent key is recoverable as [`Wallet::last_nullifier`], which is
    /// what a `ratchet` looks for on the ledger.
    #[test]
    fn the_spent_key_is_recoverable_as_the_last_nullifier() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        assert_eq!(w.last_nullifier(), None);

        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        assert_eq!(w.last_nullifier(), Some(tx.sigil.nullifier()));
        // ...and it survives the keyfile round-trip, since the rotation index
        // does.
        let reloaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reloaded.last_nullifier(), w.last_nullifier());
    }

    #[test]
    fn ledger_anchor_binds_the_commitment_and_persists() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let mut archive = test_archive();
        archive.ingest_block(
            1,
            [glass_core::testing::bundle(&[glass_core::testing::sigil(
                1,
            )])],
        );
        let root = archive.ledger().root();
        w.set_ledger_state(root);

        // The anchored send's nullifier is known in advance, and its sigil
        // commits to the anchored state.
        let expected_nullifier = w.next_nullifier();
        let mut finalised = w.state.clone();
        finalised.send(wallet(2).address(), Value(3)).unwrap();
        let (_, tx) = pay_on(&mut w, &archive, wallet(2).address(), Value(3));
        assert_eq!(tx.sigil.nullifier(), expected_nullifier);
        // ...and is remembered for a later `ratchet`.
        assert_eq!(w.last_nullifier(), Some(expected_nullifier));
        assert_eq!(tx.sigil.msg, finalised.commit(w.state_blind));

        // A different anchor opens to a different commitment.
        let mut other = finalised.clone();
        other.ledger_state = StateRoot::empty();
        assert_ne!(tx.sigil.msg, other.commit(w.state_blind));

        // The anchor survives the keyfile round-trip.
        let reloaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reloaded, w);
        assert_eq!(reloaded.state.ledger_state, root);
    }

    fn root(byte: u8) -> StateRoot {
        StateRoot([byte; 32])
    }

    /// The ID's accumulator is fixed at `generate` and feeds both halves of the
    /// account: the identity its addresses commit to, and the genesis key.
    #[test]
    fn the_id_accumulator_binds_the_identity_and_the_genesis_key() {
        let mut rng: StdRng = rand::make_rng();
        let seed = [7u8; 32];
        let build_at = |accumulator: Digest| build_at(seed, 1, accumulator);

        // Same seed, different accumulator → a different account entirely:
        // different identity, different addresses, different genesis nullifier.
        // That is the ambiguity the spec's ID section exists to remove.
        let (a, b) = (build_at(root(1).digest()), build_at(root(2).digest()));
        assert_ne!(a.identity(), b.identity());
        assert_ne!(a.address(), b.address());
        assert_ne!(a.next_nullifier(), b.next_nullifier());

        // The committed state pins the identity, and every address opens to it.
        assert_eq!(a.state.identity, a.identity());
        assert_eq!(
            a.address(),
            Address::derive(&a.identity(), &IDSeed(seed).address_blind(0))
        );

        // Genesis-key stability: the accumulator is fixed at generate, so later
        // anchoring cannot move the nullifier under a wallet that has already
        // handed out its address.
        let mut w = Wallet::generate(&mut rng);
        let (nullifier, address, identity) = (w.next_nullifier(), w.address(), w.identity());
        w.set_ledger_state(root(9));
        w.update_ledger_state(
            root(9),
            &glass_core::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
        assert_eq!(w.next_nullifier(), nullifier);
        assert_eq!(w.address(), address);
        assert_eq!(w.identity(), identity);
    }

    /// Diversified addresses: many valid at once, all receivable, none of them
    /// usable by another account.
    #[test]
    fn diversified_addresses_are_distinct_receivable_and_account_bound() {
        let mut alice = wallet(1);
        let mut bob = wallet(2);
        let mut mallory = wallet(3);
        alice.mint(Value(30)).unwrap();

        // Bob issues three addresses; all are distinct and all are his.
        let first = bob.address();
        let second = bob.new_address();
        let third = bob.new_address();
        assert_eq!(bob.addresses_issued(), 3);
        assert_ne!(first, second);
        assert_ne!(second, third);
        assert_ne!(first, third);

        // Alice pays each one; Bob credits all three.
        for (i, address) in [first, second, third].into_iter().enumerate() {
            let coin = alice.send(address, Value(1)).unwrap();
            bob.receive(&timed(coin)).unwrap();
            assert_eq!(bob.balance(), Value(i as u64 + 1));
        }

        // Cross-account rejection. Mallory knows Bob's identity digest and can
        // derive Bob's blinds (they are a public function of a seed she could
        // guess at) — but the receive check reads the identity from the account
        // being credited, so hers never matches.
        let coin = alice.send(second, Value(5)).unwrap();
        assert_eq!(
            mallory.receive(&timed(coin)),
            Err(WalletError::Balance(BalanceError::WrongRecipient))
        );
        assert_eq!(
            mallory.state.receive(
                &coin,
                &IDSeed(bob.seed).address_blind(1),
                &received_coin_absence(&[], &coin.identifier).unwrap()
            ),
            Err(BalanceError::WrongRecipient)
        );
        assert_eq!(mallory.balance(), Value(0));
        // Even handed Bob's own identity *as data*, she cannot credit it — the
        // pinned half is her account's, not the one she names.
        assert_ne!(mallory.identity(), bob.identity());

        // An address Bob has not issued is not receivable, even though it is
        // derivable from his own seed.
        let unissued = bob.address_at(bob.addresses_issued() + 5);
        let coin = alice.send(unissued, Value(1)).unwrap();
        assert_eq!(
            bob.receive(&timed(coin)),
            Err(WalletError::Balance(BalanceError::WrongRecipient))
        );

        // Duplicate-coin rejection is unchanged, whichever address was used.
        let coin = alice.send(third, Value(2)).unwrap();
        bob.receive(&timed(coin)).unwrap();
        assert_eq!(
            bob.receive(&timed(coin)),
            Err(WalletError::Balance(BalanceError::AlreadyReceived))
        );
    }

    /// Both generate paths yield a sound range anchor: cold (the genesis
    /// root) ranges over all history, warm (a known root) from that root's
    /// point.
    #[test]
    fn cold_and_warm_generate_both_yield_a_sound_range_anchor() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil};

        const B: u32 = 2;
        let mut archive = Archive::new_for_testing(B);
        let mut roots = Vec::new();
        for i in 1..=4u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
            roots.push(archive.ledger().root());
        }
        let mut rng: StdRng = rand::make_rng();

        // Cold: generated with no root at all — the bound accumulator is the
        // genesis root, and the range starts at the first block.
        let cold = Wallet::generate(&mut rng);
        assert_eq!(cold.id_accumulator(), StateRoot::genesis().digest());
        assert_eq!(cold.anchor(), StateRoot::genesis());
        assert_ne!(cold.address(), cold.address_at(1));
        let range = archive
            .range_non_inclusion(cold.next_nullifier(), &StateRoot::genesis())
            .unwrap();
        assert_eq!(
            cold.verify_lifetime_uniqueness(&range, &attest(range.root), B),
            Ok(())
        );
        // A range skipping the early history the cold anchor demands is refused.
        let short = archive
            .range_non_inclusion(cold.next_nullifier(), &roots[1])
            .unwrap();
        assert_eq!(
            cold.verify_lifetime_uniqueness(&short, &attest(short.root), B),
            Err(WalletError::NotLifetimeUnique)
        );

        // Warm: generated against the tip, whose root digest the ID
        // binds, so the range is short.
        let tip_root = archive.ledger().root();
        let warm = Wallet::generate_at(&mut rng, tip_root);
        assert_eq!(warm.id_accumulator(), tip_root.digest());
        assert_eq!(warm.anchor(), tip_root);
        let range = archive
            .range_non_inclusion(warm.next_nullifier(), &tip_root)
            .unwrap();
        assert_eq!(range.range.tiles.len(), 1);
        assert_eq!(
            warm.verify_lifetime_uniqueness(&range, &attest(range.root), B),
            Ok(())
        );

        // Different accumulators mean different accounts.
        assert_ne!(cold.identity(), warm.identity());
    }

    /// A warm generate anchors the account's ledger state at the bound root
    /// (the spec's Genesis constraint): a newer root must prove itself an
    /// append-only successor of it.
    #[test]
    fn warm_generate_anchors_the_ledger_state_at_the_bound_root() {
        use glass_core::ledger::{Archival, Ledger, LedgerConfig};
        use glass_core::testing::{bundle, sigil};

        let mut ledger = Ledger::<Archival>::new_for_testing(LedgerConfig::new(4));
        ledger.ingest_block(1, [bundle(&[sigil(1)])]);
        let (root1, leaves1) = (ledger.root(), ledger.history_leaf_count());

        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, root1);
        assert_eq!(w.state.ledger_state, root1);

        // A root that does not prove itself a successor is refused outright.
        assert_eq!(
            w.clone().update_ledger_state(
                StateRoot([9u8; 32]),
                &glass_core::ledger::mmr::MmrConsistencyProof::identity()
            ),
            Err(WalletError::UnchainableRoot)
        );

        // The genuine successor with its consistency proof advances.
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        let (root2, leaves2) = (ledger.root(), ledger.history_leaf_count());
        let proof = ledger.history_consistency_proof(leaves1, leaves2).unwrap();
        w.update_ledger_state(root2, &proof).unwrap();
        assert_eq!(w.ledger_state(), root2);

        // A first spend's sigil is anchored to the bound root's lineage: the
        // wallet had a real anchor from birth.
        w.mint(Value(2)).unwrap();
        let (_, tx) = pay_on(&mut w, &ledger, wallet(2).address(), Value(1));
        assert_eq!(tx.sigil.anchor, root2.digest());

        // Cold generation binds the genesis root, which is real history too:
        // its first advance also needs a consistency proof.
        let mut cold = Wallet::generate(&mut rng);
        assert_eq!(cold.ledger_state(), StateRoot::genesis());
        assert_eq!(
            cold.update_ledger_state(
                root2,
                &glass_core::ledger::mmr::MmrConsistencyProof::identity()
            ),
            Err(WalletError::UnchainableRoot)
        );
        cold.update_ledger_state(
            root2,
            &ledger.history_consistency_proof(1, leaves2).unwrap(),
        )
        .unwrap();
    }

    /// Seed-only recovery: the blinds are derived, so the keyfile needs to
    /// remember only how many addresses were issued.
    #[test]
    fn seed_and_counter_recover_every_issued_address() {
        let mut w = wallet(1);
        let issued: Vec<Address> = std::iter::once(w.address())
            .chain((0..4).map(|_| w.new_address()))
            .collect();
        assert_eq!(w.addresses_issued(), 5);

        let reloaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reloaded, w);
        assert_eq!(reloaded.addresses_issued(), 5);
        for (index, address) in issued.iter().enumerate() {
            assert_eq!(reloaded.address_at(index as u32), *address);
        }
    }

    /// The lifetime-uniqueness range is anchored at the point the wallet's
    /// current key came into existence, taken from the wallet's own verified
    /// anchor history.
    #[test]
    fn lifetime_range_is_anchored_at_the_key_and_cannot_be_trivialised() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil};

        // A tiny window, so the range has to cover uniqueness beyond it.
        const B: u32 = 2;
        let mut archive = Archive::new_for_testing(B);
        for i in 1..=3u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }

        // Generated warm against the archive's current root: the identity binds
        // that root, the account's anchor, where the range starts.
        let anchor = archive.ledger().root();
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, anchor);
        w.mint(Value(10)).unwrap();
        assert_eq!(w.anchor(), anchor);

        // History moves on well past the window B.
        for i in 4..=8u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let tip = archive.ledger().root();
        let nullifier = w.next_nullifier();

        // Unspent since the key existed: the range from the anchor's block
        // (ordinal 2) to the tip (ordinal 7) verifies.
        let range = archive.range_non_inclusion(nullifier, &anchor).unwrap();
        assert_eq!(
            w.verify_lifetime_uniqueness(&range, &attest(range.root), B),
            Ok(())
        );

        // A server shrinking the range to nothing is rejected: the wallet checks
        // against its own anchor, whose block the response no longer opens.
        let trivial = archive.range_non_inclusion(nullifier, &tip).unwrap();
        assert_eq!(
            w.verify_lifetime_uniqueness(&trivial, &attest(trivial.root), B),
            Err(WalletError::NotLifetimeUnique)
        );
        // Likewise a genuine range that stops short of the tip.
        let mut short = range.clone();
        short.range.tiles.pop();
        assert_eq!(
            w.verify_lifetime_uniqueness(&short, &attest(short.root), B),
            Err(WalletError::NotLifetimeUnique)
        );
        // ...and a range for the right span when the validator attested
        // some other root.
        assert_eq!(
            w.verify_lifetime_uniqueness(&range, &attest(anchor), B),
            Err(WalletError::NotLifetimeUnique)
        );
    }

    #[test]
    fn the_anchor_advances_with_each_ratchet() {
        use glass_core::testing::{bundle, sigil};

        let mut archive = test_archive();
        archive.ingest_block(1, [bundle(&[sigil(1)])]);

        // Generated warm: the genesis key's origin is the root the ID bound,
        // fixed at generate and unmoved by a later ledger-state advance.
        let root1 = archive.ledger().root();
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, root1);
        w.mint(Value(10)).unwrap();
        assert_eq!(w.anchor(), root1);
        w.update_ledger_state(
            root1,
            &glass_core::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
        assert_eq!(w.anchor(), root1);

        // Publishing rotates in the next key; finalising moves nothing, and
        // the ratchet anchors the key at the root of the block the sigil
        // landed in.
        let (_, tx) = pay_on(&mut w, &archive, wallet(2).address(), Value(1));
        assert_eq!(w.anchor(), root1);
        let landed = land(&mut w, &mut archive, 2, &tx);
        assert_eq!(w.anchor(), landed.root);
        assert_eq!(w.ledger_state(), landed.root);

        // Advance the ledger state over two more blocks, then publish again:
        // the key that publication rotates in only becomes spendable from
        // the block it lands in.
        archive.ingest_block(3, [bundle(&[sigil(3)])]);
        archive.ingest_block(4, [bundle(&[sigil(4)])]);
        let root4 = archive.ledger().root();
        let advance = archive
            .root_consistency_between(&w.ledger_state(), &root4)
            .unwrap();
        w.update_ledger_state(root4, &advance.proof).unwrap();
        // Advancing the ledger state alone does not move a key that already
        // exists, and neither does finalising: the key the sigil commits to
        // becomes the account's at the ratchet, anchored at the block the
        // sigil landed in.
        assert_eq!(w.anchor(), landed.root);
        let (_, tx) = pay_on(&mut w, &archive, wallet(2).address(), Value(1));
        assert_eq!(w.anchor(), landed.root);
        let landed_again = land(&mut w, &mut archive, 5, &tx);
        assert_eq!(w.anchor(), landed_again.root);
        assert_ne!(landed_again.root, root4);

        // The anchor is committed state, so it persists.
        assert_eq!(
            Wallet::from_keyfile(&w.to_keyfile()).unwrap().anchor(),
            landed_again.root
        );
    }

    /// The range catches exactly what the window `B` cannot: a spend of this
    /// key that happened longer than `B` blocks ago.
    #[test]
    fn lifetime_range_rejects_a_key_already_spent_outside_the_window() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil};

        const B: u32 = 2;
        let mut archive = Archive::new_for_testing(B);
        archive.ingest_block(1, [bundle(&[sigil(1)])]);

        let anchor = archive.ledger().root();
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, anchor);
        w.mint(Value(10)).unwrap();
        w.update_ledger_state(
            anchor,
            &glass_core::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();

        // The genesis key gets spent; `stale` is a copy that has not noticed.
        let stale = w.clone();
        let (_coin, tx) = pay_on(&mut w, &archive, wallet(2).address(), Value(3));
        assert_eq!(tx.sigil.nullifier(), stale.next_nullifier());
        archive.ingest_block(2, [bundle(&[tx.sigil])]);

        // Push the spend past the consensus window, so window-B uniqueness no
        // longer sees it at all...
        for i in 3..=6u128 {
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let tip = archive.ledger().root();
        let nullifier = stale.next_nullifier();
        assert!(
            archive
                .range_non_inclusion(nullifier, &tip)
                .unwrap()
                .verify(&nullifier, &tip, B),
            "the window has forgotten the spend — this is the gap the range closes"
        );

        // ...but the lifetime range, anchored where the key was created, still
        // sees it and refuses.
        let range = archive
            .range_non_inclusion(nullifier, &stale.anchor())
            .unwrap();
        assert_eq!(
            stale.verify_lifetime_uniqueness(&range, &attest(range.root), B),
            Err(WalletError::NotLifetimeUnique)
        );
    }

    /// A coin code names its payee, so only that payee can credit it. Before
    /// the recipient was carried on the wire the receiving side stamped in its
    /// *own* address, which made a leaked code claimable by whoever held it.
    #[test]
    fn a_coin_code_is_only_claimable_by_its_named_recipient() {
        let (mut alice, mut bob, mut mallory) = (wallet(1), wallet(2), wallet(3));
        alice.mint(Value(10)).unwrap();

        let (coin, _tx) = pay(&mut alice, bob.address(), Value(3));
        let code = CoinCode::new(&coin);
        // The handoff string is what actually travels between them.
        let code: CoinCode = code.to_string().parse().unwrap();
        assert_eq!(code.recipient, bob.address().to_bytes());

        // Mallory holds the code but is not the payee.
        assert_eq!(
            mallory.receive(&timed(code.coin())),
            Err(WalletError::Balance(BalanceError::WrongRecipient))
        );
        assert_eq!(mallory.balance(), Value(0));

        // Bob is, so he credits it — once.
        bob.receive(&timed(code.coin())).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(
            bob.receive(&timed(code.coin())),
            Err(WalletError::Balance(BalanceError::AlreadyReceived))
        );

        // Rewriting the payee does not help Mallory either: the identifier
        // commits to the real recipient, so a doctored code no longer opens
        // the coin the sender actually published (what the coin proof will
        // check once the PCD exists — see `coin_identifier`).
        let doctored = CoinCode {
            recipient: mallory.address().to_bytes(),
            ..code
        };
        assert_ne!(
            doctored.identifier,
            glass_core::claim::coin::coin_identifier(
                alice.state.hash(),
                0,
                mallory.address(),
                Value(3)
            )
        );
    }

    #[test]
    fn coin_identifiers_bind_the_recipient_and_amount() {
        // Two sends that differ *only* in payee, from the same account state.
        let mut to_bob = wallet(1);
        let mut to_mallory = wallet(1);
        to_bob.mint(Value(10)).unwrap();
        to_mallory.mint(Value(10)).unwrap();
        let bob = to_bob.send(wallet(2).address(), Value(3)).unwrap();
        let mallory = to_mallory.send(wallet(3).address(), Value(3)).unwrap();
        assert_ne!(bob.identifier, mallory.identifier);

        // ...and two that differ only in amount.
        let mut three = wallet(1);
        let mut four = wallet(1);
        three.mint(Value(10)).unwrap();
        four.mint(Value(10)).unwrap();
        let a = three.send(wallet(2).address(), Value(3)).unwrap();
        let b = four.send(wallet(2).address(), Value(4)).unwrap();
        assert_ne!(a.identifier, b.identifier);
    }

    /// The coin proof is the sender's own account validity proof around the
    /// coin code. It round-trips through the handoff string, names the
    /// sender's anchor as the coin's time, and is attested by any root the
    /// validator signs that contains that anchor.
    #[test]
    fn a_coin_proof_carries_the_senders_anchor_and_round_trips() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil};

        const B: u32 = 2;
        let mut archive = Archive::new_for_testing(B);

        // Two filler blocks, then the spend lands in block 3 (ordinal 2).
        archive.ingest_block(1, [bundle(&[sigil(1)])]);
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(3, [bundle(&[tx.sigil])]);
        let code = CoinCode::new(&coin);

        // Unconfirmed, the coin has no time and cannot be proven.
        assert_eq!(alice.finalised_coin(&code), None);
        assert_eq!(
            alice.coin_proof(&code, archive.window()),
            Err(WalletError::NotFinalised)
        );

        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        assert!(publication.verify(&tx.sigil.nullifier()));
        let finalised = alice
            .ratchet(
                &publication,
                &attest(publication.root),
                &chain(&archive, &alice, &publication),
                archive.window(),
            )
            .unwrap();
        let proof = alice.coin_proof(&code, archive.window()).unwrap();

        // The coin's time is the account's anchor, at the publication's
        // point; the coin it hands over, timed, is the finalised one.
        assert_eq!(proof.time(), alice.state.anchor);
        assert!(!proof.coin.is_finalised());
        assert_eq!(proof.anchor, alice.state.anchor);
        assert_eq!(proof.anchor, publication.root);
        // The statement is the sent coins the sigil committed to: the one
        // coin, finalised.
        assert_eq!(proof.sent_root, alice.state.sent_root());
        assert_eq!(proof.sent_count, 1);
        assert_eq!(proof.credited(), finalised[0]);
        assert_eq!(proof.ledger_state(), publication.root);

        // The receiver verifies the handoff string, checks the anchor against
        // the validator's signed root, then credits the coin.
        let wire: CoinProof = proof.to_string().parse().unwrap();
        assert_eq!(wire, proof);
        assert!(wire.verify());
        assert!(wire.anchor_is_attested(
            &attest(publication.root),
            &glass_core::ledger::mmr::MmrConsistencyProof::identity()
        ));
        assert!(!wire.anchor_is_attested(
            &attest(StateRoot::genesis()),
            &glass_core::ledger::mmr::MmrConsistencyProof::identity()
        ));
        bob.receive(&wire.credited()).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.received_coins(), &[finalised[0]]);

        // The proof carries the coin as this account recorded it: a code
        // restating the amount is answered with the real terms...
        let inflated = CoinCode {
            amount: 1000,
            ..code
        };
        let proof = alice.coin_proof(&inflated, archive.window()).unwrap();
        assert_eq!(proof.coin.amount, Value(3));
        // ...and a coin this account never finalised has no proof.
        let stranger = CoinCode {
            identifier: [0xab; 32],
            ..code
        };
        assert_eq!(
            alice.coin_proof(&stranger, archive.window()),
            Err(WalletError::NotFinalised)
        );

        // Garbage does not parse.
        assert_eq!(
            "not hex".parse::<CoinProof>().err(),
            Some(glass_core::relations::coin::ParseCoinProofError)
        );
    }

    /// Ratcheting anchors at the sigil's own block, however many blocks
    /// landed before the publication was fetched: the publication is served
    /// under the root right after that block, so a later consistency proof
    /// starts from that root.
    #[test]
    fn ratcheting_late_anchors_at_the_landing_blocks_own_point() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil};

        let mut archive = Archive::new_for_testing(2);
        let (mut alice, bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (_coin, tx) = pay_on(&mut alice, &archive, bob.address(), Value(3));
        archive.ingest_block(1, [bundle(&[tx.sigil])]);
        // Two more blocks before the publication is fetched.
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        archive.ingest_block(3, [bundle(&[sigil(3)])]);

        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        assert_eq!(publication.block.ordinal, 1);
        alice
            .ratchet(
                &publication,
                &attest(publication.root),
                &chain(&archive, &alice, &publication),
                archive.window(),
            )
            .unwrap();
        assert_eq!(alice.ledger_state(), publication.root);
        assert_eq!(alice.state.anchor, publication.root);

        // The next advance chains from that root.
        archive.ingest_block(4, [bundle(&[sigil(4)])]);
        let tip = archive.ledger().root();
        let consistency = archive
            .root_consistency_between(&alice.ledger_state(), &tip)
            .unwrap();
        alice.update_ledger_state(tip, &consistency.proof).unwrap();
        assert_eq!(alice.state.ledger_state, tip);
        // The coin is still provable from the root it was finalised at.
        alice
            .coin_proof(&CoinCode::new(&_coin), archive.window())
            .unwrap();
    }

    /// A coin finalised by an earlier ratchet keeps that ratchet's root as
    /// its time; the account, finalised again since, proves it from its
    /// current anchor by chaining the two.
    #[test]
    fn an_older_coin_is_proven_from_a_later_anchor_by_consistency() {
        use glass_core::archive::Archive;
        use glass_core::testing::bundle;

        let mut archive = Archive::new_for_testing(2);
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();

        // First payment, confirmed at root 1.
        let (old_coin, tx1) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(1, [bundle(&[tx1.sigil])]);
        let publication1 = archive.inclusion(tx1.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication1,
                &attest(publication1.root),
                &chain(&archive, &alice, &publication1),
                archive.window(),
            )
            .unwrap();
        let old_code = CoinCode::new(&old_coin);
        let root1 = publication1.root;

        // Second payment, confirmed at root 2: the account's anchor moves on.
        let (_new_coin, tx2) = pay_on(&mut alice, &archive, bob.address(), Value(2));
        archive.ingest_block(2, [bundle(&[tx2.sigil])]);
        let publication2 = archive.inclusion(tx2.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication2,
                &attest(publication2.root),
                &chain(&archive, &alice, &publication2),
                archive.window(),
            )
            .unwrap();
        let root2 = publication2.root;
        assert_ne!(root1, root2);
        assert_eq!(alice.state.anchor, root2);

        // The old coin is timed at the account's current anchor, root 2 — a
        // root containing its finalisation at root 1 — so its proof needs
        // nothing chained.
        assert_eq!(alice.finalised_coin(&old_code).unwrap().anchor, root2);
        let proof = alice.coin_proof(&old_code, archive.window()).unwrap();
        assert_eq!(proof.time(), root2);
        assert_eq!(proof.anchor, root2);
        // The old coin opens at its own index against the current two-coin
        // sent root, below the finalised index, and the proof carries both.
        assert_eq!(proof.sent_root, alice.state.sent_root());
        assert_eq!(proof.sent_count, 2);
        assert_eq!(proof.index, 0);
        assert!(proof.verify());
        // The coin credited is the old coin, timed at root 2.
        assert_eq!(proof.credited(), old_coin.anchored(root2));
        bob.receive(&proof.credited()).unwrap();
        assert_eq!(bob.balance(), Value(3));
    }

    /// A ratchet takes up the pending sigil itself: a publication of another
    /// transition under the same key — a different commitment — is refused,
    /// as the relations' publication check refuses it.
    #[test]
    fn a_publication_of_another_sigil_under_the_same_key_is_refused() {
        use glass_core::testing::{bundle, sigil_committing_to_key};

        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));

        // Another transition signed by the same key over a different state:
        // the same nullifier, a different commitment.
        let other = sigil_committing_to_key(
            &IDSeed(w.seed).ephemeral_privkey(&w.id_accumulator, 0),
            AccountStateCommitment([0xee; 32]),
        );
        assert_eq!(other.nullifier(), tx.sigil.nullifier());
        assert_ne!(other.msg, tx.sigil.msg);
        let mut archive = test_archive();
        archive.ingest_block(1, [bundle(&[other])]);
        let publication = archive.inclusion(other.nullifier()).unwrap();
        assert_eq!(
            w.ratchet(
                &publication,
                &attest(publication.root),
                &MmrConsistencyProof::identity(),
                8,
            ),
            Err(WalletError::NotOurPublication)
        );
        assert!(w.ratchet_pending());
    }

    /// The wallet verifies the publication itself, under the validator it is
    /// given: a proof signed by a stranger, or one for another nullifier, is
    /// refused before anything is read off it.
    #[test]
    fn a_publication_is_verified_under_the_attested_root() {
        use glass_core::testing::{bundle, sigil};

        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        let mut archive = test_archive();
        archive.ingest_block(1, [bundle(&[tx.sigil, sigil(1)])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();

        assert_eq!(
            w.ratchet(
                &publication,
                &attest(StateRoot::genesis()),
                &MmrConsistencyProof::identity(),
                8,
            ),
            Err(WalletError::PublicationRejected)
        );
        let someone_elses = archive.inclusion(sigil(1).nullifier()).unwrap();
        assert_eq!(
            w.ratchet(
                &someone_elses,
                &attest(someone_elses.root),
                &MmrConsistencyProof::identity(),
                8,
            ),
            Err(WalletError::PublicationRejected)
        );
        assert!(w.ratchet_pending());
        w.ratchet(
            &publication,
            &attest(publication.root),
            &chain(&archive, &w, &publication),
            archive.window(),
        )
        .unwrap();
    }

    /// A sigil ratchets the account once: ratcheting on the same publication
    /// again is refused, and the finalisation list — and with it the relation
    /// a coin proof names — is unchanged.
    #[test]
    fn a_sigil_cannot_finalise_the_account_twice() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil};

        let mut archive = Archive::new_for_testing(2);
        let (mut alice, bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(1, [bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication,
                &attest(publication.root),
                &chain(&archive, &alice, &publication),
                archive.window(),
            )
            .unwrap();
        assert_eq!(alice.ratcheted().len(), 1);
        assert_eq!(alice.ratcheted()[0], tx.sigil.nullifier());

        // The ledger moves on; the same sigil, fetched again, is the same
        // proof under the same root — and is refused.
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        let again = archive.inclusion(tx.sigil.nullifier()).unwrap();
        assert_eq!(again.root, publication.root);
        // Refused before any consistency proof is read.
        assert_eq!(
            alice.ratchet(
                &again,
                &attest(again.root),
                &MmrConsistencyProof::identity(),
                8,
            ),
            Err(WalletError::AlreadyRatcheted)
        );
        assert_eq!(alice.ratcheted().len(), 1);
        assert_eq!(alice.state.anchor, publication.root);
        let code = CoinCode::new(&coin);
        assert_eq!(
            alice.coin_proof(&code, archive.window()).unwrap().anchor,
            publication.root
        );
    }

    /// The key rotates once per ratchet and every ratchet is recorded, so a
    /// keyfile whose rotation index disagrees with its finalisations is
    /// refused.
    #[test]
    fn a_keyfile_whose_rotation_index_disagrees_with_its_ratchets_is_refused() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(1));
        land(&mut w, &mut test_archive(), 1, &tx);
        assert_eq!(w.index, 1);

        let mut persisted: Persisted =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        assert!(Wallet::from_keyfile(&w.to_keyfile()).is_ok());
        persisted.account.index = 2;
        let tampered = bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
            .expect("serialises");
        assert_eq!(
            Wallet::from_keyfile(&tampered).err(),
            Some(WalletError::BadKeyfile)
        );
    }

    /// The 12 words a wallet shows are its entropy, so a keyfile whose
    /// entropy does not derive its seed is refused.
    #[test]
    fn a_keyfile_whose_entropy_does_not_derive_its_seed_is_refused() {
        let mut rng: StdRng = rand::make_rng();
        let w = Wallet::generate(&mut rng);
        let mut persisted: Persisted =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        assert!(Wallet::from_keyfile(&w.to_keyfile()).is_ok());
        persisted.entropy = Some([9u8; 16]);
        let tampered = bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
            .expect("serialises");
        assert_eq!(
            Wallet::from_keyfile(&tampered).err(),
            Some(WalletError::BadKeyfile)
        );
    }

    /// A keyfile's fields have to agree with each other beyond the seed
    /// derivations: an unratcheted account's anchor is the root its ID binds,
    /// and a pending sigil is signed over the stored state.
    #[test]
    fn a_keyfile_whose_anchor_or_pending_sigil_disagrees_with_its_state_is_refused() {
        fn tampered(persisted: &Persisted) -> Option<WalletError> {
            let bytes = bincode::serde::encode_to_vec(persisted, bincode::config::standard())
                .expect("serialises");
            Wallet::from_keyfile(&bytes).err()
        }

        // An ID bound to a root other than the account's anchor.
        let w = wallet(1);
        let mut persisted: Persisted =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        assert_eq!(tampered(&persisted), None);
        persisted.account.id_accumulator = [7u8; 32];
        assert_eq!(tampered(&persisted), Some(WalletError::BadKeyfile));

        // A pending sigil that does not commit to the stored state.
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        w.send(wallet(2).address(), Value(1)).unwrap();
        w.sign().unwrap();
        let mut persisted: Persisted =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        assert_eq!(tampered(&persisted), None);
        persisted.account.state.balance = Value(8);
        assert_eq!(tampered(&persisted), Some(WalletError::BadKeyfile));

        // A pending sigil prepared over other sent coins than the state's.
        let mut persisted: Persisted =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        persisted
            .account
            .pending
            .as_mut()
            .unwrap()
            .prepared
            .sent_count = 0;
        assert_eq!(tampered(&persisted), Some(WalletError::BadKeyfile));

        // A finalisation whose publication root is not the state's anchor.
        let mut w = wallet(1);
        let mut archive = test_archive();
        let tx = w.sign().unwrap();
        land(&mut w, &mut archive, 1, &tx);
        let mut persisted: Persisted =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        assert_eq!(tampered(&persisted), None);
        persisted
            .account
            .finalisation
            .as_mut()
            .unwrap()
            .publication
            .root = StateRoot([7u8; 32]);
        assert_eq!(tampered(&persisted), Some(WalletError::BadKeyfile));
    }

    /// A publication with nothing pending is a bare ratchet: legal, finalises
    /// no coins, and moves the anchor like any other.
    #[test]
    fn a_bare_ratchet_finalises_nothing_and_moves_the_anchor() {
        let mut w = wallet(1);
        let before = w.state.clone();
        let tx = w.sign().unwrap();
        assert!(w.ratchet_pending());
        assert_eq!(w.state, before);
        assert!(w.ratchet_pending());

        let mut archive = test_archive();
        let publication = land(&mut w, &mut archive, 1, &tx);
        assert!(!w.ratchet_pending());
        assert_eq!(w.state.anchor, publication.root);
        assert!(w.sent_coins().is_empty());
        assert_eq!(w.state.finalised_index, 0);
        assert_eq!(w.ratcheted().len(), 1);
        // And the account can go on to pay.
        w.mint(Value(5)).unwrap();
        pay_on(&mut w, &archive, wallet(2).address(), Value(1));
    }

    /// A ratchet must chain: a publication root that does not extend the
    /// wallet's ledger state is refused, so a node serving a genuine
    /// publication under an unrelated history cannot re-anchor the account.
    #[test]
    fn ratcheting_requires_the_publication_root_to_extend_the_ledger_state() {
        let mut archive = test_archive();
        archive.ingest_block(
            1,
            [glass_core::testing::bundle(&[glass_core::testing::sigil(
                1,
            )])],
        );
        let at_one = archive
            .inclusion(glass_core::testing::sigil(1).nullifier())
            .unwrap();
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, at_one.root);
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay_on(&mut w, &archive, wallet(2).address(), Value(3));
        archive.ingest_block(2, [glass_core::testing::bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();

        let root1 = at_one.root;
        // Without the chain from 1 to 2, or with an unrelated one, refused.
        assert_eq!(
            w.ratchet(
                &publication,
                &attest(publication.root),
                &MmrConsistencyProof::identity(),
                8,
            ),
            Err(WalletError::UnchainableRoot)
        );
        let unrelated = archive
            .root_consistency_between(&StateRoot::genesis(), &root1)
            .unwrap();
        assert_eq!(
            w.ratchet(&publication, &attest(publication.root), &unrelated.proof, 8),
            Err(WalletError::UnchainableRoot)
        );
        assert!(w.ratchet_pending());
        // With it, finalised.
        let chain = archive
            .root_consistency_between(&root1, &publication.root)
            .unwrap();
        w.ratchet(
            &publication,
            &attest(publication.root),
            &chain.proof,
            archive.window(),
        )
        .unwrap();
        assert_eq!(w.state.anchor, publication.root);
    }

    /// Between `finalise` and the ratchet the account is frozen: the sigil
    /// commits to the state as it stands, so receiving a coin, advancing the
    /// ledger state, and minting are all refused, and the state is unchanged
    /// until the ratchet lets them through again.
    #[test]
    fn every_transition_is_refused_while_a_publication_is_pending() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil};

        let mut archive = Archive::new_for_testing(2);
        archive.ingest_block(1, [bundle(&[sigil(1)])]);
        let root1 = archive.ledger().root();
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        alice.set_ledger_state(root1);
        bob.mint(Value(5)).unwrap();
        bob.set_ledger_state(root1);

        // Alice pays Bob and Bob finalises a payment of his own, so Bob has
        // a publication pending when Alice's coin proof reaches him.
        let (coin, tx_a) = pay_on(&mut alice, &archive, bob.address(), Value(3));
        let (_, tx_b) = pay_on(&mut bob, &archive, alice.address(), Value(1));
        let frozen = bob.state.clone();
        assert!(bob.ratchet_pending());
        assert_eq!(bob.state, frozen);

        archive.ingest_block(2, [bundle(&[tx_a.sigil, tx_b.sigil])]);
        let publication_a = archive.inclusion(tx_a.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication_a,
                &attest(publication_a.root),
                &chain(&archive, &alice, &publication_a),
                archive.window(),
            )
            .unwrap();
        let proof = alice
            .coin_proof(&CoinCode::new(&coin), archive.window())
            .unwrap();
        let advance = archive
            .root_consistency_between(&root1, &archive.ledger().root())
            .unwrap();

        assert_eq!(
            bob.receive_proof(&proof, &advance.proof),
            Err(WalletError::PublicationPending)
        );
        assert_eq!(
            bob.receive(&proof.coin),
            Err(WalletError::PublicationPending)
        );
        assert_eq!(
            bob.update_ledger_state(archive.ledger().root(), &advance.proof),
            Err(WalletError::PublicationPending)
        );
        assert_eq!(bob.mint(Value(1)), Err(WalletError::PublicationPending));
        assert_eq!(
            bob.send(alice.address(), Value(1)),
            Err(WalletError::PublicationPending)
        );
        assert_eq!(bob.sign(), Err(WalletError::PublicationPending));
        assert_eq!(bob.state, frozen);
        assert_eq!(bob.ledger_state(), root1);

        // Ratcheted on, the account moves again: it is anchored at its own
        // block, which is the coin's time, so the coin needs no chain.
        let publication_b = archive.inclusion(tx_b.sigil.nullifier()).unwrap();
        bob.ratchet(
            &publication_b,
            &attest(publication_b.root),
            &advance.proof,
            archive.window(),
        )
        .unwrap();
        assert_eq!(bob.state.anchor, publication_b.root);
        assert_eq!(bob.state.anchor, proof.time());
        bob.receive_proof(&proof, &MmrConsistencyProof::identity())
            .unwrap();
        assert_eq!(bob.balance(), Value(7));
    }

    /// A receiver behind the coin's time moves onto it, on the same terms as
    /// any other ledger-state advance; a cold one adopts it on trust. The
    /// wallet accepts exactly the cases the incoming-coin relation does.
    #[test]
    fn a_receiver_behind_the_coins_time_moves_onto_it() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil};

        let mut archive = Archive::new_for_testing(2);
        archive.ingest_block(1, [bundle(&[sigil(1)])]);
        let root1 = archive.ledger().root();
        let (mut alice, mut bob, mut carol) = (wallet(1), wallet(2), wallet(3));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(2, [bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication,
                &attest(publication.root),
                &chain(&archive, &alice, &publication),
                archive.window(),
            )
            .unwrap();
        let root2 = publication.root;
        let proof = alice
            .coin_proof(&CoinCode::new(&coin), archive.window())
            .unwrap();

        // Bob holds root 1, before the coin's time: the identity chains
        // nothing, and the forward proof moves him onto the coin's time.
        bob.set_ledger_state(root1);
        assert_eq!(
            bob.receive_proof(
                &proof,
                &glass_core::ledger::mmr::MmrConsistencyProof::identity()
            ),
            Err(WalletError::UnchainableRoot)
        );
        let forward = archive.root_consistency_between(&root1, &root2).unwrap();
        bob.receive_proof(&proof, &forward.proof).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.state.ledger_state, root2);

        // Carol is cold: the coin's time is her first root, taken on trust.
        let (coin_c, tx_c) = pay_on(&mut alice, &archive, carol.address(), Value(2));
        archive.ingest_block(3, [bundle(&[tx_c.sigil])]);
        let publication_c = archive.inclusion(tx_c.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication_c,
                &attest(publication_c.root),
                &chain(&archive, &alice, &publication_c),
                archive.window(),
            )
            .unwrap();
        let proof_c = alice
            .coin_proof(&CoinCode::new(&coin_c), archive.window())
            .unwrap();
        assert_eq!(carol.ledger_state(), StateRoot::genesis());
        let from_genesis = archive
            .root_consistency_between(&StateRoot::genesis(), &publication_c.root)
            .unwrap();
        carol.receive_proof(&proof_c, &from_genesis.proof).unwrap();
        assert_eq!(carol.balance(), Value(2));
        assert_eq!(carol.state.ledger_state, publication_c.root);
    }

    /// Receiving by proof mirrors the incoming-coin relation's ledger tie: a
    /// wallet at the coin's time needs nothing more, one ahead of it needs
    /// the consistency proof placing that time in its history, and a coin is
    /// credited once however it is timed.
    #[test]
    fn receiving_by_proof_places_the_coins_time_in_the_wallets_history() {
        use glass_core::archive::Archive;
        use glass_core::testing::{bundle, sigil};

        let mut archive = Archive::new_for_testing(2);
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(1, [bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication,
                &attest(publication.root),
                &chain(&archive, &alice, &publication),
                archive.window(),
            )
            .unwrap();
        let root1 = publication.root;
        let proof = alice
            .coin_proof(&CoinCode::new(&coin), archive.window())
            .unwrap();

        // Bob is ahead of the coin's time.
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        let root2 = archive.ledger().root();
        bob.set_ledger_state(root2);
        assert_eq!(
            bob.receive_proof(
                &proof,
                &glass_core::ledger::mmr::MmrConsistencyProof::identity()
            ),
            Err(WalletError::UnchainableRoot)
        );
        // With the wrong chain (root 1 is not extended by root 1's own
        // predecessor) still refused; with the right one, credited.
        let wrong = archive
            .root_consistency_between(&StateRoot::genesis(), &root1)
            .unwrap();
        assert_eq!(
            bob.receive_proof(&proof, &wrong.proof),
            Err(WalletError::UnchainableRoot)
        );
        let right = archive.root_consistency_between(&root1, &root2).unwrap();
        bob.receive_proof(&proof, &right.proof).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.state.ledger_state, root2);

        // The same coin timed differently — as a receiver-side lookup would
        // time it — is the same payment, and is refused.
        let retimed = Coin {
            anchor: root2,
            ..coin
        };
        assert_ne!(retimed, proof.coin);
        assert_eq!(
            bob.receive(&retimed),
            Err(WalletError::Balance(BalanceError::AlreadyReceived))
        );
        assert_eq!(bob.balance(), Value(3));

        // A wallet exactly at the coin's time needs no proof.
        let mut carol = wallet(3);
        let (coin_c, tx_c) = pay_on(&mut alice, &archive, carol.address(), Value(2));
        archive.ingest_block(3, [bundle(&[tx_c.sigil])]);
        let publication_c = archive.inclusion(tx_c.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication_c,
                &attest(publication_c.root),
                &chain(&archive, &alice, &publication_c),
                archive.window(),
            )
            .unwrap();
        let proof_c = alice
            .coin_proof(&CoinCode::new(&coin_c), archive.window())
            .unwrap();
        carol.set_ledger_state(publication_c.root);
        carol
            .receive_proof(
                &proof_c,
                &glass_core::ledger::mmr::MmrConsistencyProof::identity(),
            )
            .unwrap();
        assert_eq!(carol.balance(), Value(2));
        let _ = root1;
    }

    /// Before the sigil lands, a coin is handed over pending: the prepared
    /// sigil, the coin's opening and the receipt. The payee keeps it, and
    /// once the sigil lands completes it into exactly the proof the sender
    /// makes after its own ratchet — which the payee never waits for.
    #[test]
    fn a_pending_coin_is_handed_over_before_the_sigil_lands_and_completed_by_the_payee() {
        let mut archive = test_archive();
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        let code = CoinCode::new(&coin);

        // Nothing is handed over on the sender's word alone: the receipt
        // comes first.
        assert_eq!(alice.pending_coin(&code), Err(WalletError::NoReceipt));
        assert_eq!(alice.handoff(&code, B), Err(WalletError::NoReceipt));
        let receipt = glass_core::testing::test_publisher().receipt(&tx.sigil);
        alice.set_receipt(receipt);
        let pending = alice
            .pending_coin(&code)
            .unwrap()
            .expect("under the pending sigil");
        assert_eq!(pending.prepared, *alice.pending_prepared().unwrap());
        assert_eq!(pending.coin, coin);
        assert_eq!(pending.receipt, receipt);
        assert!(pending.verify());
        assert!(matches!(
            alice.handoff(&code, B),
            Ok(CoinHandoff::Pending(ref p)) if **p == pending
        ));
        // A coin this account never sent is nobody's to hand over.
        let stranger = CoinCode {
            identifier: [9u8; 32],
            ..code
        };
        assert_eq!(alice.pending_coin(&stranger), Ok(None));
        assert_eq!(alice.handoff(&stranger, B), Err(WalletError::NotFinalised));

        // Bob keeps it — once; it is not in his balance, and it survives the
        // keyfile.
        assert_eq!(bob.receive_pending(pending.clone(), Some(7)), Ok(true));
        assert_eq!(bob.receive_pending(pending.clone(), Some(8)), Ok(false));
        assert_eq!(bob.incoming().len(), 1);
        assert_eq!(bob.incoming()[0].posted_at, Some(7));
        assert_eq!(bob.balance(), Value(0));
        let reloaded = Wallet::from_keyfile(&bob.to_keyfile()).unwrap();
        assert_eq!(reloaded, bob);
        assert_eq!(reloaded.incoming(), bob.incoming());

        // The sigil lands. Bob completes the proof from the publication and
        // the chain from the exclusion root — Alice has not ratcheted.
        archive.ingest_block(1, [glass_core::testing::bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        let chain = archive
            .root_consistency_between(&pending.prepared.end, &publication.root)
            .unwrap()
            .proof;
        let proof = pending
            .clone()
            .complete(publication.clone(), publication.root, chain.clone(), B)
            .unwrap();
        assert!(alice.ratchet_pending());
        bob.set_ledger_state(publication.root);
        bob.receive_proof(&proof, &MmrConsistencyProof::identity())
            .unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert!(
            bob.incoming().is_empty(),
            "the proof settles the pending coin"
        );

        // Alice's ratchet produces the same proof, from her finalisation.
        alice
            .ratchet(
                &publication,
                &attest(publication.root),
                &chain,
                archive.window(),
            )
            .unwrap();
        assert_eq!(alice.coin_proof(&code, B).unwrap(), proof);
        assert!(matches!(
            alice.handoff(&code, B),
            Ok(CoinHandoff::Proof(ref p)) if **p == proof
        ));
        assert_eq!(alice.pending_coin(&code), Ok(None));
    }

    /// A pending coin is kept only if it verifies, is addressed here and is
    /// not received already; a dropped sigil takes its coins with it, and a
    /// keyfile holding a pending coin for someone else is refused.
    #[test]
    fn a_pending_coin_is_kept_only_when_it_verifies_and_is_addressed_here() {
        let (mut alice, mut bob, carol) = (wallet(1), wallet(2), wallet(3));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        alice.set_receipt(glass_core::testing::test_publisher().receipt(&tx.sigil));
        let pending = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();

        // Someone else's coin, a tampered coin, a coin already received.
        assert_eq!(
            carol.clone().receive_pending(pending.clone(), None),
            Err(WalletError::Balance(BalanceError::WrongRecipient))
        );
        let mut inflated = pending.clone();
        inflated.coin.amount = Value(99);
        assert!(!inflated.verify());
        assert_eq!(
            bob.receive_pending(inflated, None),
            Err(WalletError::CoinProofRejected)
        );
        let mut paid = bob.clone();
        paid.receive(&timed(coin)).unwrap();
        assert_eq!(
            paid.receive_pending(pending.clone(), None),
            Err(WalletError::Balance(BalanceError::AlreadyReceived))
        );

        // Kept, then dropped with its sigil.
        assert_eq!(bob.receive_pending(pending.clone(), None), Ok(true));
        assert!(
            bob.drop_incoming(&glass_core::testing::sigil(77))
                .is_empty()
        );
        assert_eq!(bob.incoming().len(), 1);
        let dropped = bob.drop_incoming(&pending.prepared.sigil);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].pending, pending);
        assert!(bob.incoming().is_empty());
        bob.receive_pending(pending.clone(), None).unwrap();
        bob.drop_incoming_coin(&pending);
        assert!(bob.incoming().is_empty());

        // A keyfile whose pending coin is not addressed to its wallet.
        bob.receive_pending(pending, None).unwrap();
        let mut persisted: Persisted =
            glass_core::wire::decode_exact(&bob.to_keyfile()).expect("a wallet round-trips");
        assert!(Wallet::from_keyfile(&bob.to_keyfile()).is_ok());
        persisted.account.incoming[0].pending.coin.recipient = carol.address();
        let bytes = bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
            .expect("serialises");
        assert_eq!(
            Wallet::from_keyfile(&bytes).err(),
            Some(WalletError::BadKeyfile)
        );
    }

    #[test]
    fn delivery_and_confirmation_progress_are_independent_and_persisted() {
        let (mut alice, bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        alice.send(bob.address(), Value(2)).unwrap();
        alice.send(bob.address(), Value(3)).unwrap();
        let tx = alice.sign().unwrap();
        alice.mark_published(&tx.sigil.nullifier());
        alice.mark_delivered(0);
        alice.mark_delivery_failed(1);
        assert_eq!(alice.unconfirmed_payments().count(), 2);
        assert!(
            alice
                .history()
                .iter()
                .all(|t| t.confirmation == Confirmation::Published)
        );
        assert!(alice.mark_l2_confirmed(&tx.sigil.nullifier()));
        assert!(!alice.mark_l2_confirmed(&tx.sigil.nullifier()));
        let mut alice = Wallet::from_keyfile(&alice.to_keyfile()).unwrap();
        assert!(
            alice
                .history()
                .iter()
                .all(|t| t.confirmation == Confirmation::L2Confirmed)
        );
        assert_eq!(alice.history()[0].status, Status::Delivered);
        assert_eq!(alice.history()[1].status, Status::DeliveryFailed);
        alice.mark_published(&tx.sigil.nullifier());
        assert!(
            alice
                .history()
                .iter()
                .all(|t| t.confirmation == Confirmation::L2Confirmed)
        );
        assert_eq!(alice.history()[0].status, Status::Delivered);
        assert_eq!(alice.history()[1].status, Status::DeliveryFailed);
        let mut archive = test_archive();
        land(&mut alice, &mut archive, 1, &tx);
        assert!(
            alice
                .history()
                .iter()
                .all(|t| t.confirmation == Confirmation::Confirmed)
        );
        assert_eq!(alice.unconfirmed_payments().count(), 0);
        assert_eq!(alice.history()[0].status, Status::Delivered);
        assert_eq!(alice.history()[1].status, Status::DeliveryFailed);
        assert_eq!(alice.undelivered_payments().count(), 2);
        assert!(!alice.history()[0].proof_delivered);
        alice.mark_delivered(0);
        let alice = Wallet::from_keyfile(&alice.to_keyfile()).unwrap();
        assert!(alice.history()[0].proof_delivered);
        assert!(!alice.history()[1].proof_delivered);
        assert_eq!(
            alice
                .undelivered_payments()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            [1]
        );
    }

    #[test]
    fn replacement_candidates_survive_reload_and_candidate_scoped_drops() {
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        alice.set_receipt(glass_core::testing::test_publisher().receipt(&tx.sigil));
        let old = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();
        let mut replacement = old.clone();
        // Candidate isolation is independent of the recursive stub: two
        // signatures under one key may hand over the same immutable coin.
        replacement.prepared.sigil = alice.ephemeral_privkey().sign_account_state(
            &AccountStateCommitment::dummy(99),
            old.prepared.end.digest(),
        );
        replacement.receipt =
            glass_core::testing::test_publisher().receipt(&replacement.prepared.sigil);
        assert!(bob.receive_pending(old.clone(), None).unwrap());
        assert!(bob.receive_pending(replacement.clone(), None).unwrap());
        assert!(!bob.receive_pending(old.clone(), None).unwrap());
        let mut bob = Wallet::from_keyfile(&bob.to_keyfile()).unwrap();
        assert_eq!(bob.incoming().len(), 2);
        bob.drop_incoming_coin(&old);
        assert_eq!(bob.incoming()[0].pending, replacement);
        bob.receive_pending(old.clone(), None).unwrap();
        assert_eq!(bob.drop_incoming(&old.prepared.sigil).len(), 1);
        assert_eq!(bob.incoming()[0].pending, replacement);
        // Successful credit, unlike refusal, consumes every candidate of a coin.
        let mut archive = test_archive();
        archive.ingest_block(1, [glass_core::testing::bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        let chain = archive
            .root_consistency_between(&old.prepared.end, &publication.root)
            .unwrap()
            .proof;
        let proof = old
            .complete(publication.clone(), publication.root, chain, B)
            .unwrap();
        bob.set_ledger_state(publication.root);
        bob.receive_proof(&proof, &MmrConsistencyProof::identity())
            .unwrap();
        assert!(bob.incoming().is_empty());
        assert_eq!(bob.balance(), Value(3));
    }

    #[test]
    fn incoming_limits_survive_reload_and_bound_backup_inputs() {
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value((INCOMING_KEPT + 1) as u64)).unwrap();
        let coins: Vec<_> = (0..=INCOMING_KEPT)
            .map(|_| alice.send(bob.address(), Value(1)).unwrap())
            .collect();
        let tx = alice.sign().unwrap();
        alice.set_receipt(glass_core::testing::test_publisher().receipt(&tx.sigil));
        for coin in &coins[..INCOMING_KEPT] {
            bob.receive_pending(
                alice.pending_coin(&CoinCode::new(coin)).unwrap().unwrap(),
                None,
            )
            .unwrap();
        }
        let next = alice
            .pending_coin(&CoinCode::new(coins.last().unwrap()))
            .unwrap()
            .unwrap();
        let mut bob = Wallet::from_keyfile(&bob.to_keyfile()).unwrap();
        assert_eq!(
            bob.receive_pending(next.clone(), None),
            Err(WalletError::IncomingFull)
        );
        let mut persisted: Persisted = glass_core::wire::decode_exact(&bob.to_keyfile()).unwrap();
        persisted.account.incoming.push(IncomingCoin {
            pending: next.clone(),
            posted_at: None,
        });
        assert_eq!(
            Wallet::from_keyfile(&glass_core::wire::encode(&persisted)).err(),
            Some(WalletError::BadKeyfile)
        );
        // A rejected overflow never evicts a retained payment. Capacity is reusable.
        bob.drop_incoming_coin(&bob.incoming()[0].pending.clone());
        bob.receive_pending(next, None).unwrap();
        assert_eq!(bob.incoming().len(), INCOMING_KEPT);
        let backup = bob.seal_backup(&mut rand::make_rng());
        assert_eq!(
            bob.open_backup(&backup).unwrap().incoming().len(),
            INCOMING_KEPT
        );
    }

    #[test]
    fn incoming_replacement_candidates_have_a_per_coin_limit() {
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        alice.set_receipt(glass_core::testing::test_publisher().receipt(&tx.sigil));
        let pending = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();
        for index in 0..=INCOMING_PER_COIN {
            let mut candidate = pending.clone();
            candidate.prepared.sigil = alice.ephemeral_privkey().sign_account_state(
                &AccountStateCommitment::dummy(index as u128),
                candidate.prepared.end.digest(),
            );
            candidate.receipt =
                glass_core::testing::test_publisher().receipt(&candidate.prepared.sigil);
            if index < INCOMING_PER_COIN {
                assert!(bob.receive_pending(candidate, None).unwrap());
            } else {
                assert_eq!(
                    bob.receive_pending(candidate, None),
                    Err(WalletError::IncomingFull)
                );
            }
        }
        assert_eq!(
            Wallet::from_keyfile(&bob.to_keyfile())
                .unwrap()
                .incoming()
                .len(),
            INCOMING_PER_COIN
        );
    }

    #[test]
    fn coin_codes_round_trip_and_reject_garbage() {
        let code = CoinCode {
            identifier: [7u8; 32],
            recipient: [3u8; 32],
            amount: 42,
        };
        assert_eq!(code.to_string().parse::<CoinCode>().unwrap(), code);
        // The recipient survives the round trip and opens the coin.
        assert_eq!(code.coin().recipient, Address([3u8; 32]));
        assert!("not hex".parse::<CoinCode>().is_err());
        // Trailing data must not decode.
        assert!(format!("{code}00").parse::<CoinCode>().is_err());
    }

    #[test]
    fn anchor_advances_only_on_a_valid_consistency_proof() {
        use glass_core::ledger::{Archival, Ledger, LedgerConfig};
        use glass_core::testing::{bundle, sigil};

        // A ledger produces the roots + consistency proofs a client chains on.
        let mut ledger = Ledger::<Archival>::new_for_testing(LedgerConfig::new(4));
        ledger.ingest_block(1, [bundle(&[sigil(1)])]);
        let root1 = ledger.root();
        let leaves1 = ledger.history_leaf_count();

        let mut w = wallet(1);
        // First anchor: from the genesis root the wallet holds from birth.
        w.update_ledger_state(
            root1,
            &ledger.history_consistency_proof(1, leaves1).unwrap(),
        )
        .unwrap();
        assert_eq!(w.state.ledger_state, root1);

        // Ledger advances two blocks.
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        ledger.ingest_block(3, [bundle(&[sigil(3)])]);
        let root3 = ledger.root();
        let leaves3 = ledger.history_leaf_count();
        let proof = ledger.history_consistency_proof(leaves1, leaves3).unwrap();

        // Without the proof (or with a wrong one), the new root is refused.
        assert_eq!(
            w.clone().update_ledger_state(
                root3,
                &glass_core::ledger::mmr::MmrConsistencyProof::identity()
            ),
            Err(WalletError::UnchainableRoot)
        );
        // A forged root that the proof does not attest is refused.
        let forged = StateRoot([9u8; 32]);
        assert_eq!(
            w.clone().update_ledger_state(forged, &proof),
            Err(WalletError::UnchainableRoot)
        );
        // The genuine successor, with its proof, advances the anchor.
        w.update_ledger_state(root3, &proof).unwrap();
        assert_eq!(w.state.ledger_state, root3);
        // An unchanged root needs only the identity.
        w.update_ledger_state(
            root3,
            &glass_core::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
        assert_eq!(w.state.ledger_state, root3);
    }
    #[test]
    fn backup_state_equality_ignores_only_lookup_metadata() {
        let mut original = wallet(1);
        original.mint(Value(5)).unwrap();
        original.send(wallet(2).address(), Value(2)).unwrap();
        let signed = original.sign().unwrap();
        let mut metadata = original.clone();
        metadata.count_revision();
        metadata.set_publication_cursor(9);
        metadata
            .record_publication_lookup(PublicationKey::Sent(signed.sigil.nullifier()), Some(100));
        assert!(metadata.same_backup_state(&original));
        assert!(original.same_backup_state(&metadata));
        let mut receipt = metadata.clone();
        receipt.set_receipt(glass_core::testing::test_validator().receipt(&signed.sigil));
        assert!(!receipt.same_backup_state(&original));
        let mut linked = metadata.clone();
        linked.link_publication(&signed.sigil.nullifier(), &"ab".repeat(32));
        assert!(!linked.same_backup_state(&metadata));
        let other = wallet(3);
        assert!(!other.same_backup_state(&original));
    }

    #[test]
    fn publication_retry_metadata_round_trips_without_changing_pending_signed_state() {
        let mut wallet = build_at([3; 32], 1, StateRoot::genesis().digest());
        wallet.mint(Value(5)).unwrap();
        wallet
            .send(super::tests::wallet(2).address(), Value(2))
            .unwrap();
        let signed = wallet.sign().unwrap();
        wallet.set_receipt(glass_core::testing::test_validator().receipt(&signed.sigil));
        let pending = wallet.pending.clone();
        wallet.set_publication_cursor(5);
        let key = PublicationKey::Sent(signed.sigil.nullifier());
        wallet.record_publication_lookup(key, Some(100));
        let restored = Wallet::from_keyfile(&wallet.to_keyfile()).unwrap();
        assert_eq!(restored.publication_cursor(), 5);
        assert!(!restored.publication_lookup_due(key, Some(104)));
        assert!(restored.publication_lookup_due(key, Some(105)));
        assert_eq!(restored.pending, pending);
        assert_eq!(restored, wallet);
        let mut old = wallet.to_keyfile();
        old[0] = 13;
        assert!(Wallet::keyfile_is_older(&old));
        assert!(Wallet::from_keyfile(&old).is_err());
    }

    #[test]
    fn publication_slow_retry_survives_reopen_and_does_not_delay_new_keys() {
        let mut w = wallet(1);
        let key = PublicationKey::Received(StateRoot::genesis().digest());
        let mut now = 100;
        for attempt in 0..PUBLICATION_BACKOFF_STEPS + 3 {
            assert!(w.publication_lookup_due(key, Some(now)));
            w.record_publication_lookup(key, Some(now));
            let wait = if attempt + 1 >= PUBLICATION_BACKOFF_STEPS {
                PUBLICATION_SLOW_RETRY_SECONDS
            } else {
                5 << attempt
            };
            assert!(!w.publication_lookup_due(key, Some(now + wait - 1)));
            now += wait;
            w = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
            assert_eq!(
                w.publication_retries[&key].attempts,
                (attempt + 1).min(PUBLICATION_BACKOFF_STEPS)
            );
        }
        assert!(w.publication_lookup_due(key, Some(now)));
        assert!(!w.publication_lookup_due(key, None));
        assert!(w.publication_lookup_due(PublicationKey::Sent(w.next_nullifier()), Some(now)));
    }

    #[test]
    fn publication_retry_without_a_clock_waits_for_one_after_the_first_attempt() {
        let mut w = wallet(1);
        let key = PublicationKey::Sent(w.next_nullifier());
        assert!(w.publication_lookup_due(key, None));
        w.record_publication_lookup(key, None);
        assert!(!w.publication_lookup_due(key, None));
        assert!(w.publication_lookup_due(key, Some(5)));
    }

    #[test]
    fn successful_links_remove_only_their_retry_records() {
        let mut w = wallet(1);
        w.mint(Value(5)).unwrap();
        w.send(wallet(2).address(), Value(2)).unwrap();
        let sent = PublicationKey::Sent(w.sign().unwrap().sigil.nullifier());
        let anchor = w.anchor();
        let received = PublicationKey::Received(anchor.0);
        let unrelated = PublicationKey::Sent(wallet(3).next_nullifier());
        let mut incoming = w.history.last().unwrap().clone();
        incoming.direction = Direction::Received;
        incoming.anchor = Some(anchor);
        incoming.txid = None;
        w.history.push(incoming);
        for key in [sent, received, unrelated] {
            w.record_publication_lookup(key, Some(100));
        }
        let PublicationKey::Sent(nullifier) = sent else {
            unreachable!()
        };
        w.link_publication(&nullifier, &"ab".repeat(32));
        assert!(!w.publication_retries.contains_key(&sent));
        assert!(w.publication_retries.contains_key(&received));
        w.link_received(&anchor, &"cd".repeat(32));
        assert!(!w.publication_retries.contains_key(&received));
        assert!(w.publication_retries.contains_key(&unrelated));
        // The legacy single-transfer setter has the same cleanup invariant.
        w.record_publication_lookup(received, Some(200));
        w.link_last_transfer("ef".repeat(32));
        assert!(!w.publication_retries.contains_key(&received));
    }

    /// A wallet keeps one bundle per handle, the newest replacing the
    /// handle's earlier one, and a keyfile holding a malformed or repeated
    /// one, or a bundle that is not a request, is refused.
    #[test]
    fn kept_bundles_are_one_per_handle_and_checked_on_load() {
        let mut w = wallet(1);
        let key = hex::encode(IDSeed([4; 32]).name_key().derive_pubkey().to_bytes());
        let payee_wallet = wallet(2);
        let request = |index: u32| {
            crate::request::PaymentRequest::new(
                crate::request::Chain::Local,
                payee_wallet.address_at(index),
            )
            .encode()
            .unwrap()
        };
        let payee = |handle: &str, request: &str| TipPayee {
            handle: handle.into(),
            user_id: "9".into(),
            key: key.clone(),
            request: request.into(),
            last_resort: false,
        };
        let (first, second, x, y) = (request(1), request(2), request(3), request(4));
        w.keep_payee(payee("carol", &first));
        w.keep_payee(payee("dave", &request(5)));
        w.keep_payee(payee("carol", &second));
        assert_eq!(w.payees().len(), 2);
        assert_eq!(w.payee("carol").unwrap().request, second);
        let reopened = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reopened.payees(), w.payees());
        assert!(w.forget_payee("carol") && !w.forget_payee("carol"));
        // A plain local cache: what bundles a copy keeps has no part in
        // which of two copies' backups is the later.
        let mut later = w.clone();
        later.count_revision();
        let mut earlier = w.clone();
        earlier.keep_payee(payee("erin", &x));
        assert!(earlier.precedes(&later));
        let refused = |payees: Vec<TipPayee>| {
            let mut persisted: Persisted =
                glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
            persisted.account.payees = payees;
            let bytes = bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
                .expect("serialises");
            Wallet::from_keyfile(&bytes).err() == Some(WalletError::BadKeyfile)
        };
        assert!(!refused(vec![payee("carol", &x)]));
        assert!(refused(vec![payee("carol", &x), payee("carol", &y)]));
        assert!(refused(vec![payee("@Carol", &x)]));
        assert!(refused(vec![TipPayee {
            key: "00".into(),
            ..payee("carol", &x)
        }]));
        assert!(refused(vec![payee("carol", "not a request")]));
        // An X id is digits: nothing that could reorder what it is shown
        // beside.
        for id in ["", "9\u{202e}1", "x9", &"9".repeat(PAYEE_USER_ID_BYTES + 1)] {
            assert!(
                refused(vec![TipPayee {
                    user_id: id.into(),
                    ..payee("carol", &x)
                }]),
                "{id:?}"
            );
        }
        assert!(refused(vec![payee(
            "carol",
            &"q".repeat(PAYEE_REQUEST_BYTES + 1)
        )]));
    }

    /// A tip's handle is kept with its sent payment through a reload, and a
    /// keyfile labelling a received coin, or naming no
    /// handle the names service would take, is refused.
    #[test]
    fn a_tips_handle_is_its_payments_own_and_checked_on_load() {
        let mut w = wallet(1);
        w.mint(Value(5)).unwrap();
        w.send(wallet(2).address(), Value(2)).unwrap();
        w.tip_last_transfer("dave", None);
        let reopened = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(
            reopened.last_transfer().unwrap().tip.as_deref(),
            Some("dave")
        );
        let refused = |change: fn(&mut Transfer)| {
            let mut persisted: Persisted =
                glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
            change(persisted.account.history.last_mut().unwrap());
            let bytes = bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
                .expect("serialises");
            Wallet::from_keyfile(&bytes).err() == Some(WalletError::BadKeyfile)
        };
        assert!(!refused(|t| t.tip = None));
        assert!(refused(|t| t.tip = Some("@Dave".into())));
        assert!(refused(|t| t.direction = Direction::Received));
    }

    /// A top-up's pending batch, and a take-back's refund address, are kept
    /// through a reload; a keyfile whose batch names an address not issued,
    /// out of order, or more than one top-up uploads, or whose refund
    /// address is not issued, is refused.
    #[test]
    fn a_pending_upload_and_a_refund_address_are_kept_and_checked_on_load() {
        let mut w = wallet(1);
        w.issue_through(9);
        w.set_upload_pending(Some(PendingUpload {
            indexes: vec![3, 4, 9],
            previous: Some("ab".repeat(32)),
        }));
        let mut record = escrow("erin", 0, wallet(2).address(), EscrowState::Open);
        record.refund = Some(5);
        assert!(w.add_escrow(record));
        let reopened = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reopened, w);
        assert_eq!(reopened.upload_pending().unwrap().indexes, [3, 4, 9]);
        let refused = |change: &dyn Fn(&mut AccountRecord)| {
            let mut persisted: Persisted =
                glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
            change(&mut persisted.account);
            let bytes = bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
                .expect("serialises");
            Wallet::from_keyfile(&bytes).err() == Some(WalletError::BadKeyfile)
        };
        let batch = |indexes: Vec<u32>| {
            move |a: &mut AccountRecord| {
                a.upload_pending = Some(PendingUpload {
                    indexes: indexes.clone(),
                    previous: None,
                })
            }
        };
        assert!(!refused(&|a| a.upload_pending = None));
        assert!(!refused(&batch(vec![0])));
        assert!(refused(&batch(vec![10])), "not issued");
        assert!(refused(&batch(vec![4, 3])), "out of order");
        assert!(refused(&batch(vec![3, 3])), "twice");
        assert!(refused(&batch(Vec::new())), "empty");
        assert!(refused(&|a| {
            a.addresses_issued = 100;
            a.upload_pending = Some(PendingUpload {
                indexes: (0..crate::names::MAX_TOP_UP as u32 + 2).collect(),
                previous: None,
            });
        }));
        assert!(refused(&|a| {
            a.upload_pending.as_mut().unwrap().previous =
                Some("a".repeat(PENDING_PREVIOUS_CHARS + 1))
        }));
        assert!(refused(&|a| a.escrows[0].refund = Some(10)), "not issued");
    }

    fn escrow(handle: &str, epoch: u32, address: Address, state: EscrowState) -> Escrow {
        Escrow {
            user_id: None,
            handle: handle.into(),
            epoch,
            address,
            courier: "http://courier.test".into(),
            tipped_at: None,
            expires_at: None,
            uploaded: false,
            state,
            proof: None,
            sweep: None,
            refund: None,
        }
    }

    /// A wallet holding as many escrow records as it keeps, each open,
    /// refuses another rather than save a keyfile it would refuse to load;
    /// a closed one makes room, whatever its handle, and one being swept
    /// does not.
    #[test]
    fn a_new_escrow_past_the_bound_is_refused_unless_a_record_can_go() {
        let mut w = wallet(1);
        w.mint(Value(ESCROWS_KEPT as u64)).unwrap();
        let handle = |i: usize| format!("h{i}");
        let mut payee = wallet(2);
        for i in 0..ESCROWS_KEPT {
            let address = payee.new_address();
            let epoch = w.next_escrow_epoch();
            assert!(w.add_escrow(escrow(&handle(i), epoch, address, EscrowState::Open)));
            w.send(address, Value(1)).unwrap();
        }
        let address = wallet(3).new_address();
        let epoch = w.next_escrow_epoch();
        assert_eq!(w.escrow_capacity(), 0);
        assert!(!w.can_add_escrow());
        assert!(!w.add_escrow(escrow("another", epoch, address, EscrowState::Open)));
        assert_eq!(w.escrows().len(), ESCROWS_KEPT);
        Wallet::from_keyfile(&w.to_keyfile()).expect("the keyfile still loads");
        // Closed, but each being swept: nothing can go.
        for e in w.escrows_mut() {
            e.state = EscrowState::Spent { at: None };
            e.sweep = Some(Vec::new());
        }
        assert!(!w.add_escrow(escrow("another", epoch, address, EscrowState::Open)));
        // One closed with no sweep goes for a handle of any name.
        w.escrows_mut()[7].sweep = None;
        assert_eq!(w.escrow_capacity(), 1);
        assert!(w.can_add_escrow());
        assert!(w.add_escrow(escrow("another", epoch, address, EscrowState::Open)));
        assert_eq!(w.escrows().len(), ESCROWS_KEPT);
        assert!(!w.escrows().iter().any(|e| e.handle == handle(7)));
        // An epoch used before is never taken again.
        let reused = escrow("another", epoch, wallet(4).new_address(), EscrowState::Open);
        w.escrows_mut()[0].sweep = None;
        assert!(!w.add_escrow(reused));
        for e in w.escrows_mut() {
            e.sweep = None;
        }
        Wallet::from_keyfile(&w.to_keyfile()).expect("the keyfile still loads");
    }

    /// The escrow account `parent`'s escrow `at` derives, its tip minted to
    /// it and a sweep of it signed: what a take-back cut short after
    /// signing leaves in the record.
    fn signed_escrow_account(parent: &Wallet, at: usize) -> Wallet {
        let escrow = &parent.escrows()[at];
        let entropy = IDSeed(parent.seed).escrow_secret(&escrow.handle, escrow.epoch);
        let mut rng: StdRng = rand::make_rng();
        let mut account = Wallet::from_mnemonic(
            &mut rng,
            &Mnemonic::from_entropy(&entropy).unwrap(),
            StateRoot::genesis(),
        );
        account.mint(Value(3)).unwrap();
        account.send(parent.address(), Value(3)).unwrap();
        account.sign().unwrap();
        account.count_revision();
        account
    }

    /// A parent wallet with one open escrow record for `handle`, at the
    /// address of the escrow account its seed derives.
    fn parent_with_escrow(handle: &str) -> Wallet {
        let mut parent = wallet(41);
        let entropy = IDSeed(parent.seed).escrow_secret(handle, 0);
        let mut rng: StdRng = rand::make_rng();
        let address = Wallet::from_mnemonic(
            &mut rng,
            &Mnemonic::from_entropy(&entropy).unwrap(),
            StateRoot::genesis(),
        )
        .address();
        assert!(parent.add_escrow(escrow(handle, 0, address, EscrowState::Open)));
        parent
    }

    /// A take-back's signed sweep, kept in its escrow record, is the only
    /// copy of a signed but unlanded sigil: a copy saved more often that
    /// lacks it, its record still open, does not succeed the copy holding
    /// it, so a backup never replaces it with one that lost the sweep. A
    /// copy that kept the sweep (as it was, or moved on), or whose record
    /// says this very sweep lost to another, does; one whose record is only
    /// closed, or gone, without that evidence (or the refund credited,
    /// which a test over the ledger checks) does not.
    #[test]
    fn a_copy_that_lost_a_signed_escrow_sweep_does_not_succeed_it() {
        let base = parent_with_escrow("erin");
        let account = signed_escrow_account(&base, 0);
        let mut signed = base.clone();
        signed.escrows[0].sweep = Some(signed.escrow_record(&account));
        signed.count_revision();
        assert!(signed.escrow_account(&signed.escrows[0]).unwrap() == account);
        // Another copy, saved more often, that never signed it.
        let mut unsigned = base.clone();
        for _ in 0..3 {
            unsigned.count_revision();
        }
        assert!(!signed.precedes(&unsigned));
        // A later save of the same sweep, or the account moved on.
        let mut kept = signed.clone();
        kept.count_revision();
        assert!(signed.precedes(&kept));
        let mut moved = account.clone();
        moved.count_revision();
        let mut resaved = signed.clone();
        resaved.escrows[0].sweep = Some(resaved.escrow_record(&moved));
        resaved.count_revision();
        assert!(signed.precedes(&resaved));
        // The sweep's record let go once it closed: on the record's word
        // that this very sweep lost, and on nothing less.
        let coin = account
            .history()
            .iter()
            .rfind(|t| t.direction == Direction::Sent)
            .unwrap()
            .coin;
        for (state, succeeds) in [
            (
                EscrowState::TakenBack {
                    at: None,
                    expired: false,
                },
                false,
            ),
            (EscrowState::Spent { at: None }, false),
            (
                EscrowState::TakeBackLost {
                    at: None,
                    sweep: [9; 32],
                },
                false,
            ),
            (
                EscrowState::TakeBackLost {
                    at: None,
                    sweep: coin,
                },
                true,
            ),
        ] {
            let mut closed = signed.clone();
            closed.escrows[0].sweep = None;
            closed.escrows[0].state = state;
            closed.count_revision();
            assert_eq!(signed.precedes(&closed), succeeds, "{state:?}");
        }
        let mut gone = signed.clone();
        gone.escrows.clear();
        gone.count_revision();
        assert!(!signed.precedes(&gone));
        // Another account's sweep in its place is not this one's.
        let mut other = signed.clone();
        let mut stranger = wallet(43);
        stranger.count_revision();
        other.escrows[0].sweep = Some(other.escrow_record(&stranger));
        other.count_revision();
        assert!(!signed.precedes(&other));
    }

    /// The evidence that a signed take-back lost outlives its escrow record:
    /// once the closed record has gone to make room for newer tips, the
    /// copy that recorded the loss still succeeds the copy holding the
    /// sweep signed, through a reload too.
    #[test]
    fn a_lost_sweep_still_counts_once_its_record_is_dropped() {
        let base = parent_with_escrow("erin");
        let account = signed_escrow_account(&base, 0);
        let mut signed = base.clone();
        signed.escrows[0].sweep = Some(signed.escrow_record(&account));
        signed.count_revision();
        let coin = account
            .history()
            .iter()
            .rfind(|t| t.direction == Direction::Sent)
            .unwrap()
            .coin;
        let mut closed = signed.clone();
        closed.escrows[0].sweep = None;
        closed.escrows[0].state = EscrowState::TakeBackLost {
            at: None,
            sweep: coin,
        };
        closed.record_lost_sweep(coin);
        closed.count_revision();
        assert!(signed.precedes(&closed));
        let mut payee = wallet(2);
        for i in 0..ESCROWS_KEPT {
            let epoch = closed.next_escrow_epoch();
            let mut record = escrow(
                &format!("h{i}"),
                epoch,
                payee.new_address(),
                EscrowState::Open,
            );
            record.state = EscrowState::Spent { at: None };
            assert!(closed.add_escrow(record));
        }
        assert!(!closed.escrows.iter().any(|e| e.handle == "erin"));
        closed.count_revision();
        assert!(signed.precedes(&closed));
        let reopened = Wallet::from_keyfile(&closed.to_keyfile()).unwrap();
        assert!(signed.precedes(&reopened));
    }

    /// A take-back's escrow account is kept in its record without its
    /// seed: neither the keyfile's record nor the backup holds the escrow
    /// account's seed or its words, and the account reopens from the
    /// parent's seed as it was.
    #[test]
    fn an_escrow_sweep_record_holds_no_seed() {
        let mut parent = parent_with_escrow("erin");
        let account = signed_escrow_account(&parent, 0);
        let record = parent.escrow_record(&account);
        parent.escrows[0].sweep = Some(record.clone());
        let entropy = IDSeed(parent.seed).escrow_secret("erin", 0);
        let seed = seed_of(entropy);
        let holds = |bytes: &[u8], secret: &[u8]| bytes.windows(secret.len()).any(|w| w == secret);
        for bytes in [record.as_slice(), &parent.backup_plaintext()] {
            assert!(!holds(bytes, &seed) && !holds(bytes, &entropy));
        }
        assert!(parent.escrow_account(&parent.escrows[0]).unwrap() == account);
        let reopened = Wallet::from_keyfile(&parent.to_keyfile()).unwrap();
        assert!(reopened.escrow_account(&reopened.escrows[0]).unwrap() == account);
    }

    /// Closed escrow records go to make room whoever they were for: a
    /// wallet that tipped as many handles as it keeps records, each tip
    /// closed, can tip another, and the new account's epoch is one no
    /// earlier record had, so no escrow account is opened twice.
    #[test]
    fn closed_escrows_make_room_for_new_handles_without_reusing_an_epoch() {
        let mut w = wallet(1);
        let mut payee = wallet(2);
        for i in 0..ESCROWS_KEPT {
            let epoch = w.next_escrow_epoch();
            let mut record = escrow(
                &format!("h{i}"),
                epoch,
                payee.new_address(),
                EscrowState::Open,
            );
            record.state = EscrowState::Spent { at: None };
            assert!(w.add_escrow(record));
        }
        assert!(w.can_add_escrow());
        let epoch = w.next_escrow_epoch();
        assert_eq!(epoch, ESCROWS_KEPT as u32);
        assert!(w.add_escrow(escrow("h0", epoch, payee.new_address(), EscrowState::Open)));
        assert_eq!(w.escrows().len(), ESCROWS_KEPT);
        // The record that went was the oldest, h0's own; the next epoch is
        // still past every one used, through a reload.
        let reopened = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reopened.next_escrow_epoch(), ESCROWS_KEPT as u32 + 1);
        // A keyfile naming an epoch at or past its count is refused.
        let mut persisted: Persisted = glass_core::wire::decode_exact(&w.to_keyfile()).unwrap();
        persisted.account.escrows_opened = epoch;
        let bytes = bincode::serde::encode_to_vec(&persisted, bincode::config::standard()).unwrap();
        assert_eq!(
            Wallet::from_keyfile(&bytes).err(),
            Some(WalletError::BadKeyfile)
        );
    }

    /// A claim's hint gives back the index of the claim's address, issued
    /// or not, to this wallet alone, and only for that address; taking it
    /// up counts the addresses issued through it.
    #[test]
    fn a_payout_hint_finds_its_address_however_far_ahead() {
        let mut w = wallet(31);
        for index in [0, 5, 300, 1_000_000] {
            let hint = w.payout_hint(index);
            assert_eq!(hint.len(), 8);
            assert_eq!(w.hinted_index(w.address_at(index), &hint), Some(index));
            assert_eq!(w.hinted_index(w.address_at(index + 1), &hint), None);
            assert_eq!(wallet(32).hinted_index(w.address_at(index), &hint), None);
        }
        // The hint is not the index in the clear.
        assert_ne!(w.payout_hint(300), hex::encode(300u32.to_le_bytes()));
        assert_eq!(w.hinted_index(w.address_at(3), "zz"), None);
        let issued = w.addresses_issued();
        w.issue_through(300);
        assert_eq!(w.addresses_issued(), 301.max(issued));
        w.issue_through(2);
        assert_eq!(w.addresses_issued(), 301.max(issued));
    }

    /// A keyfile whose escrow record keeps a sweep that does not open as
    /// that escrow account (here cut short) is refused, not opened with a
    /// record a take-back would take for an unsigned one.
    #[test]
    fn a_keyfile_with_an_unreadable_escrow_sweep_is_refused() {
        let mut parent = parent_with_escrow("erin");
        let account = signed_escrow_account(&parent, 0);
        let mut record = parent.escrow_record(&account);
        parent.escrows[0].sweep = Some(record.clone());
        Wallet::from_keyfile(&parent.to_keyfile()).expect("a whole record opens");
        record.truncate(record.len() / 2);
        parent.escrows[0].sweep = Some(record);
        assert_eq!(
            Wallet::from_keyfile(&parent.to_keyfile()).err(),
            Some(WalletError::BadKeyfile)
        );
    }
}
