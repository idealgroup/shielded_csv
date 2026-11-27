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
//!   [`AccountRecord::identity`] pins and every address opens to;
//! - the account's **diversified addresses**, `H(Q_i ‖ H(identity ‖ blind_i))`
//!   with a per-index key `Q_i` and blind derived from the seed — see
//!   [`Wallet::new_address`]. Many
//!   are valid at once and are mutually unlinkable, so a payer holding one
//!   cannot link it to payments made to another;
//! - the **key schedule** ([`IDSeed::ephemeral_privkey`]), BIP32 children of
//!   a master hashed from the seed and the accumulator, which supplies the
//!   three consecutive keys an account state carries. Its first is the
//!   **genesis key** ([`IDSeed::genesis_privkey`]), which nullifies the first
//!   transition and which the identity binds.
//!
//! The ID's accumulator is the **ledger's [`StateRoot`] digest** at creation —
//! the history tree root, the one append-only, consistency-provable commitment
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
//! [`AccountRecord`] is persisted as a bincode keyfile, but nothing secret in it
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
//! The account's anchor ([`AccountRecord::anchor`]) is the root the ledger had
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
//! wallet's finalised count moves to the sent count), and the key schedule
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

use std::collections::{BTreeMap, BTreeSet};

use bip39::Mnemonic;
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305,
    aead::{Aead, Payload},
};
use rand::{RngExt, rngs::StdRng};

use crate::contacts::{Card, ContactId, Contacts, ReceivedRequest};
use crate::request::{Chain, PaymentRequest, RequestError, is_courier_url};
use serde::{Deserialize, Serialize};

use glass_core::account::{AccountRecord, AccountState, BalanceError};
use glass_core::claim::coin::{Coin, CoinId};
use glass_core::claim::coin::{CoinHandoff, PendingCoin};
use glass_core::claim::sigil::{AccountStateCommitment, Nullifier, Sigil, Signature};
use glass_core::claim::withdrawal::{WithdrawalClaim, WithdrawalOpening, withdrawal_key};
use glass_core::hash::Digest;
use glass_core::ledger::StateRoot;
use glass_core::ledger::accumulator::{
    AppendOnlyAccumulator, History, HistoryExtension, SentOpening,
};
use glass_core::parameters::{NetworkId, UNIQUENESS_WINDOW};
use glass_core::relations::coin::CoinWitness;
use glass_core::relations::prepare_sigil::PreparedSigil;
use glass_core::relations::state_transition::{Account, AccountValidityProof};
use glass_core::relations::{AccountProver, Mock, RelationError};
use glass_core::resource::id::{Address, IDSeed, MailboxId, MailboxOpening, PrivateKey, PublicKey};
use glass_core::resource::value::Value;
use glass_core::transaction::{Transaction, TxProof};
use glass_core::validator::AttestedRoot;
use glass_core::vrpc::{InclusionResponse, RangeNonInclusionResponse};

pub use crate::history::{Confirmation, Direction, Status, Transfer};
pub use crate::publisher::PublisherClient;

/// A client wallet: a BIP32 seed plus a real [`AccountState`], the blind of
/// its record and its validity proof, and the prover `P` every transition is proved with.
#[derive(Clone, PartialEq, Eq)]
pub struct Wallet<P: AccountProver = Mock> {
    seed: [u8; 32],
    /// This copy's lineage ([`Self::instance`]): random, made afresh by
    /// every creation, restore and keyfile import, and kept by every save.
    instance: [u8; 16],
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
    /// The identity of the network the account was made on
    /// ([`Self::on_network`]). The bound accumulator is a root of that
    /// network alone, so the account is of no use on any other; this says
    /// which, for whoever opens the keyfile under some configuration.
    network: NetworkId,
    /// The keys this account has ratcheted on, oldest first: the nullifier
    /// each published sigil exposed. Each sigil ratchets the account once
    /// ([`Self::ratchet`] refuses a key already here), and the count is the
    /// number of ratchets — which the rotation index equals.
    ratcheted: Vec<Nullifier>,
    /// How many diversified addresses have been issued; blind indices
    /// `0..addresses_issued` are this account's.
    addresses_issued: u32,
    /// The saved courier routes for each restored lookahead window, keyed by
    /// the window's first address index. Retained across later restores.
    lookahead_couriers: BTreeMap<u32, Vec<String>>,
    /// The contacts, the public card, and the records of requests contacts
    /// sent with the tombstones settled ones leave.
    contacts: Contacts,
    /// The sigil [`Self::finalise`] signed over `state`, prepared, until
    /// [`Self::ratchet`] takes its publication up. Every transition on the
    /// account is refused meanwhile ([`WalletError::PublicationPending`]),
    /// so `state` stays the Σ it commits to. It is kept so a failed
    /// submission is retried with exactly the sigil already signed, never a
    /// second one under the same key, so the ratchet can match the
    /// publication against it, and so its coins can be handed over pending.
    pending: Option<Pending<P>>,
    /// The payment a `pay` is making, from the save that holds its coins
    /// until that `pay` has returned: what a wallet opened with it still
    /// here goes by ([`PaymentAttempt`]).
    attempt: Option<PaymentAttempt<P>>,
    /// The last finalisation ratcheted on: the prepared sigil and its
    /// publication, from which [`Self::coin_proof`] proves any finalised
    /// coin. `None` until the first ratchet.
    finalisation: Option<Finalisation<P>>,
    /// Coins handed to this wallet pending their sigil's publication
    /// ([`Self::receive_pending`]), oldest first, until each is credited or
    /// its sigil can no longer land.
    incoming: Vec<IncomingCoin<P>>,
    /// The validity proof of `state`: what the relation that last advanced
    /// the account returned, and what the next transition verifies.
    proof: AccountValidityProof<P>,
    /// The prover every transition runs through, and every proof the wallet
    /// takes in is decided by. Not persisted: [`Mock`]'s window is the one
    /// its account proof carries.
    prover: P,
    /// The BIP39 entropy the seed was derived from, for backup; `None` for a
    /// wallet built from a raw seed.
    entropy: Option<[u8; 16]>,
    history: Vec<Transfer>,
    /// The account: its committed record and the coins behind it.
    state: AccountState,
    /// The sent coins that are withdrawals ([`Self::withdraw`]), with the
    /// openings the bridge pays against, oldest first.
    withdrawals: Vec<Withdrawal>,
    /// Opaque application data, at most [`MAX_APP_DATA_BYTES`]; the wallet
    /// never reads it. Kept in the keyfile and the backup.
    app_data: Vec<u8>,
    /// The Lightning payments made through the Lightning payout service
    /// ([`crate::WalletService::pay_lightning`]), oldest first.
    lightning: Vec<LightningPayment>,
    /// Notes between payer and payee, by coin identifier: what a payment of
    /// this wallet's sends with its coin, and what a coin it took came with
    /// ([`Self::note`]).
    notes: BTreeMap<[u8; 32], Vec<u8>>,
    /// The issued address indices whose mailboxes also take coins whose
    /// recipient the note they come with derives ([`Self::accept_noted_at`]).
    noted_addresses: BTreeSet<u32>,
    /// Completed coin proofs a mailbox that takes note-derived coins refused
    /// for want of the note that opens them, verified and kept, oldest
    /// first, until a pending handoff of the same coin brings that note
    /// ([`Self::keep_proof`]). At most [`KEPT_PROOFS`] of them, one per coin.
    kept_proofs: Vec<CoinProof<P>>,
    /// How many times the wallet has been saved, which orders its backups
    /// ([`Self::count_revision`]).
    revision: u64,
    /// Next publication-key position to refresh, across wallet reopen.
    publication_cursor: u64,
    /// Display-lookup backoff, shared by reopened wallets and tabs.
    publication_retries: BTreeMap<PublicationKey, PublicationRetry>,
}

/// Redacted: the seed, its entropy and the state blind are never printed.
impl<P: AccountProver> std::fmt::Debug for Wallet<P> {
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
// Format 41 adds the keyfile's instance ([`Wallet::instance`]), which a
// restore or an import makes afresh, so a copy put in place of another of the
// same seed is told apart from it, and the requests dismissed with an
// introduction, by its card and their hashes.
// Format 42 keeps the notes sent and received with coins, a pending coin's
// with each of its candidates; the issued addresses whose mailboxes take
// coins paid to the address their note derives; with a pending coin so
// paid, the issued index of the mailbox that took it, under which its note
// opens it again on every reload; the completed proofs such a mailbox
// refused for want of the note that opens them, kept until a pending handoff
// of the same coin brings it; and the Lightning payments made through
// the Lightning payout service. It no longer holds Lightning withdrawal
// openings or pending payout state, and holds consensus version 22's ledger
// roots.
// Format 40 records the courier each card given with a payment names, and
// keeps one record of each request a contact sent, with where its messages
// were found, in place of the bounded received history, its decline queue
// and its tombstones of settled requests; a dropped settled record leaves a
// tombstone.
// Format 39 adds the share-card setting and the cards given with payments,
// and a transfer's attached or received card.
// Format 38 adds the opaque application data a front end keeps with the
// wallet (bounded by `MAX_APP_DATA_BYTES`), in the keyfile and the backup.
// Format 37 adds the outcomes of requests sent and listed, and the declines
// owed to contacts.
// Format 36 adds the payment a `pay` is making, kept until it has returned,
// and the caller's intent each sent payment was made under.
// Format 35 drops the finalised index from the account state, its commitment
// and the account proof (consensus version 21); the finalised count is read
// off the last finalisation.
// Format 34 holds coins under consensus version 20's addresses: a coin's
// recipient is the address binding alone, so a format 33 keyfile's coins
// and history name addresses no relation opens.
// Format 33 requires deployment-bound payment requests and version-19 ledger roots.
// Format 32 holds state under consensus version 18's hashes: every
// commitment, identifier and root a format 31 keyfile holds changed.
// Format 31 adds the consensus uniqueness window to the account, prepared
// sigil and coin proof statements, so a proof verifies only under the window
// it was made for.
// Format 30 stored the account proof statement for the PCD interface.
// Format 29 uses compact publication proofs and the corresponding ledger roots.
// Format 28 persists contact-card rotations, the first card held for each
// contact and restored lookahead courier routes.
// Format 27 adds the contacts, the public card and the request tombstones,
// and the card that tells a payee who paid.
// Format 26 keeps the mailbox opening of the address each sent payment paid, which a
// post to its courier carries. Format 25 follows the mailbox-key preimage: old
// addresses no longer open.
// Format 24 adds the identity of the network the account was made on, under
// consensus version 14's hashes: the account commitment, coin identifiers and
// leaves, and the roots an account binds all changed, so a format 23 keyfile
// holds state no relation accepts.
// Format 23 adds typed Lightning withdrawal openings and pending payout state.
// Format 22 drops the DA height and confirmations from a paid withdrawal's
// outcome: the bridge no longer tells them. Format 21 adds the withdrawal
// token an unacknowledged claim goes to a
// gated bridge with, and the hashes of the tokens each withdrawal used. Format 20 adds withdrawal openings and outcomes to format 19's
// prepared handoffs, publication retries and independent delivery tracking.
// Formats 18 and 19 track completed-proof and successful-handoff delivery;
// neither includes withdrawal state. Older formats are refused without migration.
/// The most opaque application data a wallet carries ([`Wallet::set_app_data`]).
pub const MAX_APP_DATA_BYTES: usize = 64 * 1024;

const KEYFILE_FORMAT: u32 = 42;

/// How many addresses beyond a backup's count a wallet restored from it
/// collects: cards revealed after its last upload (spec: Mailbox keys).
const RESTORE_LOOKAHEAD: u32 = 2;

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

/// The most completed coin proofs a wallet keeps for a note to come
/// ([`Wallet::keep_proof`]), and the most bytes they take together, encoded:
/// the oldest gives way to a newer one.
pub const KEPT_PROOFS: usize = 8;
pub const KEPT_PROOF_BYTES: usize = 128 * 1024;

/// The nonce an encrypted backup starts with (XChaCha20-Poly1305).
const BACKUP_NONCE_BYTES: usize = 24;

/// A finalisation awaiting its ratchet: the sigil [`Wallet::finalise`]
/// signed, prepared — the spec's `PrepareSigil` proved over it and the
/// exclusion range it was signed on, so that the ratchet and every pending
/// coin's proof need only its publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct Pending<P: AccountProver = Mock> {
    pub prepared: PreparedSigil<P>,
    /// The receipt for the sigil, once it was admitted (the publisher's under
    /// L1 sequencing, the validator's under validator sequencing): its
    /// promise that the sigil will be ingested. Handed to each payee with
    /// its pending coin.
    pub receipt: Option<Signature>,
}

/// The payment a `pay` or a `withdraw` is making, saved with its coins and
/// dropped once that call has returned, whatever it returned. A wallet opened with one still
/// here was stopped part-way (the process killed, a browser tab closed), and
/// nobody was told how the payment stood.
///
/// If no sigil was signed since, nothing binds the account to the coins and
/// they are unmade ([`Wallet::unmake_payment`]): the account goes back to the
/// state and proof kept here, so paying again pays once; a withdrawal's
/// opening and token go with its coin. Once a sigil is signed the payment
/// stands, and the next `pay` or `withdraw` is refused once, naming it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct PaymentAttempt<P: AccountProver = Mock> {
    /// The payments it made: the wallet's newest transfers when it was
    /// recorded.
    payments: Vec<u64>,
    /// The account before the coins, the blind its commitment opens with
    /// (a prover may reblind each transition), and its validity proof.
    state: AccountRecord,
    blind: u128,
    proof: AccountValidityProof<P>,
    /// The paid and dismissed request tombstones before it, in order: put
    /// back whole if it is unmade.
    tombstones: Vec<Digest>,
    /// The requests listed before it, with the outcomes they had: paying one
    /// marks it paid, so they are put back whole if it is unmade.
    received: Vec<ReceivedRequest>,
}

/// The longest intent a sent payment may be made under
/// ([`Transfer::intent`]), in bytes.
pub const INTENT_ID_BYTES: usize = 128;

/// A finalisation ratcheted on: the prepared sigil, its publication proof,
/// and the consistency proof from the exclusion root to the publication root
/// — the witness [`Wallet::coin_proof`] proves every finalised coin from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct Finalisation<P: AccountProver = Mock> {
    pub prepared: PreparedSigil<P>,
    pub publication: InclusionResponse,
    pub chain: HistoryExtension,
}

/// A coin handed to this wallet before its sigil landed, verified and kept
/// until it can be credited ([`Wallet::receive_pending`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct IncomingCoin<P: AccountProver = Mock> {
    pub pending: PendingCoin<P>,
    /// Instructions delivered with this candidate, retained until it lands or is dropped.
    pub note: Option<Vec<u8>>,
    /// For a coin paid to the address its note derives
    /// ([`Address::of_note`]) rather than to an issued one: the issued index
    /// of the mailbox that took it, one that accepts such coins
    /// ([`Wallet::accept_noted_at`]). The coin opens under `note` there
    /// ([`Wallet::opening_blind`]), checked again on every reload. `None`
    /// for a coin to an issued address.
    pub noted_at: Option<u32>,
    /// When the courier took it, in Unix seconds, if it came through one.
    pub posted_at: Option<u64>,
}

impl<P: AccountProver> IncomingCoin<P> {
    /// The mailbox and note a note-derived coin was taken under
    /// ([`Self::noted_at`]).
    pub fn noted(&self) -> Option<(u32, &[u8])> {
        self.noted_at.zip(self.note.as_deref())
    }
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

    /// The last known claim status, using the bridge's status names.
    pub fn state_name(&self) -> &'static str {
        match &self.outcome {
            Some(WithdrawalOutcome::Recorded { .. }) => "payout_recorded",
            Some(WithdrawalOutcome::Expired) => "expired",
            Some(WithdrawalOutcome::Rejected(_)) => "rejected",
            None if self.claimed() => "acknowledged",
            None => "unclaimed",
        }
    }
}

/// How the bridge settled a withdrawal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WithdrawalOutcome {
    /// An on-chain payout record. `recorded_at` is the Unix time the
    /// bridge recorded it.
    Recorded { recorded_at: u64 },
    /// No retained inclusion was found before the anchor became stale.
    /// On a pruned node this does not establish that it never landed.
    Expired,
    /// The bridge could not complete the coin's proof from the landed sigil.
    Rejected(String),
}

/// A Lightning payment made through the Lightning payout service: a payment of this
/// wallet's to the service's standing request, with its instructions as the
/// coin's note, which the service pays on over Lightning or pays back ([`crate::WalletService::pay_lightning`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LightningPayment {
    /// The withdrawal's id, chosen by this wallet: how the service knows the
    /// payment, and the status it is asked for.
    pub payout: String,
    pub to: LightningDestination,
    /// What the Lightning payee is paid, in sats: what this wallet paid.
    pub amount: Value,
    /// The Bitcoin network Lightning is paid on, as the service's terms
    /// named it when quoting (`signet`, `bitcoin`): an invoice of another is
    /// never taken for this payment's.
    pub network: String,
    /// The payout service's URL, as this wallet was configured with it when
    /// the withdrawal was recorded. Retries and status checks use this URL
    /// ([`crate::WalletService::refresh_lightning`]), and nowhere else, since
    /// the withdrawal's id alone is what that service answers with its
    /// destination and status.
    pub service: String,
    /// The service's standing request, which this wallet paid.
    pub request: String,
    /// This wallet's request the coin goes back to if it is not paid out.
    pub refund: String,
    /// The instructions' salt ([`crate::lightning::Instructions::salt`]),
    /// drawn once when the withdrawal is recorded: a retry sends the same
    /// instructions, so its coin pays the same address.
    pub salt: String,
    /// The caller's name for the payment, which a retry gives again
    /// ([`crate::WalletService::pay_lightning`]).
    pub intent: Option<String>,
    /// The history id of the payment to the service, once it is made.
    pub payment: Option<u64>,
    pub state: LightningState,
    /// Why the service's last attempt failed, as it last said.
    pub reason: Option<String>,
}

impl LightningPayment {
    /// The instructions its payment to the service carries, sealed with
    /// the coin as its note.
    pub fn instructions(&self) -> crate::lightning::Instructions {
        crate::lightning::Instructions {
            withdrawal: self.payout.clone(),
            to: self.to.text().to_owned(),
            amount: self.amount.0,
            network: self.network.clone(),
            refund: self.refund.clone(),
            metadata_hash: match &self.to {
                LightningDestination::Address { metadata_hash, .. } => {
                    Some(hex::encode(metadata_hash))
                }
                LightningDestination::Invoice { .. } => None,
            },
            salt: self.salt.clone(),
        }
    }

    /// Whether it is a payment of `amount` to `to`, a Lightning address or
    /// invoice as [`crate::WalletService::pay_lightning`] takes it, under an
    /// address's `metadata` if one is given, which is matched by its
    /// SHA-256 ([`LightningDestination::Address::metadata_hash`]).
    pub fn asks(&self, to: &str, amount: Value, metadata: Option<&str>) -> bool {
        self.amount == amount
            && match &self.to {
                LightningDestination::Address {
                    address,
                    metadata_hash,
                } => {
                    address.eq_ignore_ascii_case(to)
                        && metadata.is_none_or(|m| {
                            glass_core::lightning::lnurl_metadata_hash(m) == *metadata_hash
                        })
                }
                LightningDestination::Invoice { invoice } => invoice.eq_ignore_ascii_case(to),
            }
    }
}

/// Where a Lightning payment goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LightningDestination {
    /// A Lightning address, lower-cased, and the SHA-256 of its service's
    /// LNURL-pay metadata as the wallet took it, under which alone it is
    /// paid. The digest is all the payment needs: its instructions name it,
    /// an invoice made under the metadata commits to it as its description
    /// hash, and a retry's metadata is matched by it. The metadata itself
    /// may be up to tens of kilobytes, which the keyfile and its backup
    /// would otherwise carry for every payment.
    Address {
        address: String,
        metadata_hash: Digest,
    },
    /// A BOLT11 invoice, canonical.
    Invoice { invoice: String },
}

impl LightningDestination {
    /// The address, or the invoice.
    pub fn text(&self) -> &str {
        match self {
            Self::Address { address, .. } => address,
            Self::Invoice { invoice } => invoice,
        }
    }
}

/// Where a Lightning payment stands, as this wallet last learnt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LightningState {
    /// Recorded, and saved, before its payment to the service is made; the
    /// payment is not made yet.
    Recorded,
    /// Paid to the service, which is paying it on.
    Sending,
    /// Paid over Lightning: the invoice paid, and the preimage its payment
    /// hash is the SHA-256 of, checked.
    Paid {
        invoice: String,
        preimage: Digest,
        fee_msat: u64,
    },
    /// Lightning failed; the service is paying the coins back.
    Refunding,
    /// The service paid the coins back.
    Refunded,
    /// The service's wallet dropped the coin as never to land: nothing was
    /// paid over Lightning, and the service holds nothing to return. Not
    /// final: should the coin land after all (this wallet re-signs a sigil
    /// that can no longer land, with the payment in it), the service pays it
    /// or returns it.
    Lost,
    /// The service holds the coin and cannot return it (no usable refund
    /// request); its operator may settle it. Not final.
    Kept,
}

impl LightningState {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Recorded => "recorded",
            Self::Sending => "sending",
            Self::Paid { .. } => "paid",
            Self::Refunding => "refunding",
            Self::Refunded => "refunded",
            Self::Lost => "lost",
            Self::Kept => "kept",
        }
    }

    /// Whether nothing more will happen to it. A lost or kept payment is
    /// not final: the service is still asked about it.
    pub fn is_final(&self) -> bool {
        matches!(self, Self::Paid { .. } | Self::Refunded)
    }

    /// How far along it is: recorded; sending, lost or kept (the service
    /// holds the payment, or never got it, and has neither paid it nor begun
    /// to return it), which replace one another as the service says;
    /// refunding; then paid or refunded.
    pub fn progress(&self) -> u8 {
        match self {
            Self::Recorded => 0,
            Self::Sending | Self::Lost | Self::Kept => 1,
            Self::Refunding => 2,
            Self::Paid { .. } | Self::Refunded => 3,
        }
    }

    /// Whether the service's later word `next` replaces this state. A
    /// payment moves forward only ([`Self::progress`]), so an answer older
    /// than one already kept (two scans crossing) never moves it back, and
    /// nothing replaces a final state. The one step back taken is `Lost`
    /// over `Refunding`: lost is the service's word about the coin itself
    /// (it never landed, so there is nothing to return), and a payer told its coins are coming back would wait
    /// for them for good. The polling caller checks that this lookup began
    /// after the wallet recorded the pending refund. `Kept` does not replace `Refunding`: a coin is kept
    /// only for want of a usable refund request, which one being refunded
    /// has, so that answer is in error, and either way the service holds the
    /// coin.
    pub fn yields_to(&self, next: &Self) -> bool {
        !self.is_final()
            && (next.progress() >= self.progress()
                || (*self == Self::Refunding && *next == Self::Lost))
    }
}

/// The persisted form of a wallet: the seed and the account it resumes.
/// Also the constructor argument for [`Wallet::build`], so there is one list
/// of fields rather than two.
#[derive(Serialize, Deserialize)]
#[serde(bound = "")]
struct Persisted<P: AccountProver> {
    /// Always [`KEYFILE_FORMAT`].
    format: u32,
    seed: [u8; 32],
    /// The BIP39 entropy the seed derives from.
    entropy: Option<[u8; 16]>,
    /// [`Wallet::instance`]: the keyfile's, not the backup's.
    instance: [u8; 16],
    account: SavedAccount<P>,
}

/// What a wallet's backup holds, encrypted ([`Wallet::seal_backup`]): the
/// account without the seed.
#[derive(Serialize, Deserialize)]
#[serde(bound = "")]
struct Backup<P: AccountProver> {
    /// Always [`KEYFILE_FORMAT`].
    format: u32,
    account: SavedAccount<P>,
}

/// The account as the keyfile and the backup both hold it: the committed
/// [`AccountRecord`] plus the wallet-only material around it, everything a
/// wallet resumes from but the seed and its entropy. It holds no private
/// key.
///
/// The record is stored whole rather than as the handful of fields a reload
/// cannot re-derive. Every secret in it — the nullifying keys — still
/// derives from `(seed, id_accumulator, index)`
/// ([`Wallet::rotate_keys`]), so what is *recoverable* from a seed is
/// unchanged; carrying the struct just keeps one field list instead of two as
/// the state grows its finalisation half.
#[derive(Serialize, Deserialize)]
#[serde(bound = "")]
struct SavedAccount<P: AccountProver> {
    /// How many times the wallet has been saved.
    revision: u64,
    /// Next publication-key position to refresh, across wallet reopen.
    publication_cursor: u64,
    /// Display-lookup backoff, shared by reopened wallets and tabs.
    publication_retries: BTreeMap<PublicationKey, PublicationRetry>,
    index: u32,
    /// The state-commitment blind (address blinds derive from the seed).
    state_blind: u128,
    /// The committed account record: balance, coin accumulator roots, and
    /// ledger anchors.
    state: AccountRecord,
    /// The nullifiers the account has ratcheted on, oldest first.
    ratcheted: Vec<Nullifier>,
    /// The ledger accumulator the account's ID is bound to. *Is* the account's
    /// identity, with the seed: losing it would derive a different account.
    id_accumulator: Digest,
    /// The identity of the network the account was made on, whose root
    /// `id_accumulator` is ([`Wallet::network`]).
    network: NetworkId,
    /// How many diversified addresses have been issued. The blinds re-derive
    /// from the seed, so the counter suffices to reconstruct the addresses.
    addresses_issued: u32,
    /// The saved courier routes for each restored lookahead window, keyed by
    /// the window's first address index. Retained across later restores.
    lookahead_couriers: BTreeMap<u32, Vec<String>>,
    /// The contacts, the public card, and the records of requests contacts
    /// sent with the tombstones settled ones leave.
    contacts: Contacts,
    /// The finalisation awaiting its ratchet (see [`Wallet`]).
    pending: Option<Pending<P>>,
    /// The payment a `pay` is making (see [`Wallet`]).
    attempt: Option<PaymentAttempt<P>>,
    /// The last finalisation ratcheted on.
    finalisation: Option<Finalisation<P>>,
    /// Coins pending their sigil's publication.
    incoming: Vec<IncomingCoin<P>>,
    /// The state's validity proof.
    proof: AccountValidityProof<P>,
    history: Vec<Transfer>,
    /// The plaintext coins behind the record's accumulator roots: the
    /// [`AccountState`]'s, its trees rebuilt on load ([`Wallet::build`]).
    received_coins: Vec<Coin>,
    sent_coins: Vec<Coin>,
    /// The withdrawals among the sent coins, with their openings.
    withdrawals: Vec<Withdrawal>,
    /// Opaque application data, at most [`MAX_APP_DATA_BYTES`]; the wallet
    /// never reads it. Kept in the keyfile and the backup.
    app_data: Vec<u8>,
    /// The Lightning payments made through the Lightning payout service.
    lightning: Vec<LightningPayment>,
    /// Notes sent or received with coins, by coin identifier.
    notes: BTreeMap<[u8; 32], Vec<u8>>,
    /// The issued indices whose mailboxes take note-derived coins.
    noted_addresses: BTreeSet<u32>,
    /// Completed coin proofs refused for want of their note, kept until it
    /// comes ([`Wallet::keep_proof`]).
    kept_proofs: Vec<CoinProof<P>>,
}

impl Wallet {
    /// A **cold** wallet on no network: fresh seed, zero balance, ID bound
    /// to the genesis root of the unbound identity
    /// ([`NetworkId::unbound`](glass_core::parameters::NetworkId::unbound)),
    /// where unbound test ledgers start. For tests
    /// and fixtures. A wallet for a network binds that network's genesis
    /// root, or a later root of it, through [`Self::generate_at`]: a
    /// genesis root is a constant of its network, so that is as offline
    /// and always available as this.
    ///
    /// Binding a genesis root costs only a longer lifetime-uniqueness range
    /// for the genesis key — one spanning all history — and never blocks
    /// address issuance.
    pub fn generate(rng: &mut StdRng) -> Self {
        Self::generate_at(
            rng,
            StateRoot::genesis_of(&glass_core::parameters::NetworkId::unbound()),
        )
    }

    /// The account `mnemonic` derives at `root`: the seed is the first 32
    /// bytes of the BIP39 seed (empty passphrase). Only the keys are
    /// deterministic; the state is a fresh genesis, so this restores an
    /// account that never spent or received.
    ///
    /// The account proof is made under the default consensus window
    /// [`UNIQUENESS_WINDOW`]. On a network configured with another window,
    /// use [`Self::from_mnemonic_with_window`]: `Network::check` refuses a
    /// wallet whose proof window differs from the network's.
    pub fn from_mnemonic(rng: &mut StdRng, mnemonic: &Mnemonic, root: StateRoot) -> Self {
        Self::from_mnemonic_with_window(rng, mnemonic, root, UNIQUENESS_WINDOW)
    }

    /// As [`Self::from_mnemonic`], with the account proof made under the
    /// verifier's configured consensus window `uniqueness_window`, which must
    /// be the window of the network the wallet is restored on. The caller
    /// authenticates `root` as for [`Self::generate_at`].
    ///
    /// # Panics
    ///
    /// Panics when `uniqueness_window` is zero, or when `mnemonic` is not 12
    /// words.
    pub fn from_mnemonic_with_window(
        rng: &mut StdRng,
        mnemonic: &Mnemonic,
        root: StateRoot,
        uniqueness_window: u32,
    ) -> Self {
        Self::from_mnemonic_with_prover(rng, mnemonic, root, Mock { uniqueness_window })
            .expect("Genesis holds under a positive window")
    }

    /// A **warm** wallet: as [`Self::generate`], but with its ID bound to
    /// `root`'s digest — the best accumulator the device knows, cached from a
    /// prior sync or fetched now.
    ///
    /// The ID binds the ledger accumulator (the history tree root): it is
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
    ///
    /// The account proof is made under the default consensus window
    /// [`UNIQUENESS_WINDOW`]. On a network configured with another window,
    /// use [`Self::generate_at_with_window`]: `Network::check` refuses a
    /// wallet whose proof window differs from the network's.
    pub fn generate_at(rng: &mut StdRng, root: StateRoot) -> Self {
        Self::generate_at_with_window(rng, root, UNIQUENESS_WINDOW)
    }

    /// Generate a wallet using the verifier's configured consensus window.
    /// The caller authenticates `root` as for [`Self::generate_at`].
    ///
    /// # Panics
    ///
    /// Panics when `uniqueness_window` is zero.
    pub fn generate_at_with_window(
        rng: &mut StdRng,
        root: StateRoot,
        uniqueness_window: u32,
    ) -> Self {
        Self::generate_at_with_prover(rng, root, Mock { uniqueness_window })
            .expect("Genesis holds under a positive window")
    }
}

impl<P: AccountProver> Wallet<P> {
    /// As [`Self::generate_at`], with every transition proved and every
    /// proof decided by `prover`, which holds the network's public
    /// parameters (its consensus window). The caller authenticates `root`.
    /// [`WalletError::Relation`] when `prover` refuses genesis (for
    /// [`Mock`], a zero window).
    pub fn generate_at_with_prover(
        rng: &mut StdRng,
        root: StateRoot,
        prover: P,
    ) -> Result<Self, WalletError> {
        let entropy: [u8; 16] = rng.random();
        Self::generate_with(rng, entropy, root, prover)
    }

    /// As [`Self::from_mnemonic`], proved with `prover`. The caller
    /// authenticates `root` as for [`Self::generate_at`].
    ///
    /// [`WalletError::Relation`] when `prover` refuses genesis (for
    /// [`Mock`], a zero window).
    ///
    /// # Panics
    ///
    /// Panics when `mnemonic` is not 12 words.
    pub fn from_mnemonic_with_prover(
        rng: &mut StdRng,
        mnemonic: &Mnemonic,
        root: StateRoot,
        prover: P,
    ) -> Result<Self, WalletError> {
        let mut entropy = [0u8; 16];
        let (bytes, len) = mnemonic.to_entropy_array();
        assert_eq!(len, 16, "a 12-word mnemonic");
        entropy.copy_from_slice(&bytes[..16]);
        Self::generate_with(rng, entropy, root, prover)
    }

    /// The prover the wallet proves its transitions with and decides the
    /// proofs it takes in by.
    pub fn prover(&self) -> &P {
        &self.prover
    }

    /// The BIP39 mnemonic (12 words) the seed derives from — the backup
    /// half beside the account proof. `None` for a wallet built from a raw
    /// seed.
    pub fn mnemonic(&self) -> Option<Mnemonic> {
        self.entropy
            .map(|entropy| Mnemonic::from_entropy(&entropy).expect("16 bytes of entropy"))
    }

    /// [`Self::generate_at_with_window`] with the seed derived from `entropy` — the 12
    /// words' worth [`Self::mnemonic`] shows for backup — as the first 32
    /// bytes of the BIP39 seed (empty passphrase), proved with `prover`.
    fn generate_with(
        rng: &mut StdRng,
        entropy: [u8; 16],
        root: StateRoot,
        prover: P,
    ) -> Result<Self, WalletError> {
        let (id_accumulator, ledger_state) = (root.digest(), root);
        let seed = seed_of(entropy);
        let state = AccountRecord::genesis(
            IDSeed(seed).identity(&id_accumulator),
            IDSeed(seed)
                .ephemeral_privkey(&id_accumulator, 0)
                .derive_pubkey(),
            IDSeed(seed)
                .ephemeral_privkey(&id_accumulator, 1)
                .derive_pubkey(),
            ledger_state,
        );
        let account = prover
            .genesis(IDSeed(seed).salt(), state, rng.random())
            .map_err(WalletError::Relation)?;
        // The prover's output is opened by the blind it returns.
        let state_blind = account.blind();
        let Account { state, proof, .. } = account;
        Ok(Self::build(
            Persisted {
                format: KEYFILE_FORMAT,
                seed,
                entropy: Some(entropy),
                instance: rng.random(),
                account: SavedAccount {
                    revision: 0,
                    publication_cursor: 0,
                    publication_retries: BTreeMap::new(),
                    index: 0,
                    state_blind,
                    state,
                    ratcheted: Vec::new(),
                    id_accumulator,
                    network: NetworkId::unbound(),
                    addresses_issued: 1,
                    lookahead_couriers: BTreeMap::new(),
                    contacts: Contacts::default(),
                    pending: None,
                    attempt: None,
                    finalisation: None,
                    incoming: Vec::new(),
                    proof,
                    history: Vec::new(),
                    received_coins: Vec::new(),
                    sent_coins: Vec::new(),
                    withdrawals: Vec::new(),
                    app_data: Vec::new(),
                    lightning: Vec::new(),
                    notes: BTreeMap::new(),
                    noted_addresses: BTreeSet::new(),
                    kept_proofs: Vec::new(),
                },
            },
            prover,
        )
        .expect("a freshly generated wallet is consistent"))
    }

    /// Rebuild a wallet from its persisted form, refusing one whose fields
    /// disagree: the last finalisation must be the state's own anchor, since
    /// the coin proofs this wallet issues name the former and the relations
    /// check the latter. `prover` decides every proof it holds.
    fn build(
        Persisted {
            seed,
            entropy,
            instance,
            account: p,
            ..
        }: Persisted<P>,
        prover: P,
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
        // The identity and every key in the record are functions of the
        // seed, the ID accumulator and the rotation counter, so re-derive
        // them: a keyfile can then never carry a key that disagrees with its
        // seed.
        let mut record = p.state;
        record.identity = IDSeed(seed).identity(&p.id_accumulator);
        Self::rotate_keys(&mut record, seed, &p.id_accumulator, p.index);
        // The plaintext coins are the witnesses behind the record's roots, so
        // the roots have to be theirs.
        let state = AccountState::new(record, p.received_coins, p.sent_coins)
            .ok_or(WalletError::BadKeyfile)?;
        if !p.contacts.valid_rotations(p.addresses_issued)
            || !p.contacts.valid_requests(p.addresses_issued)
        {
            return Err(WalletError::BadKeyfile);
        }
        let mut next_window = 1;
        for (&first, couriers) in &p.lookahead_couriers {
            let end = first
                .checked_add(RESTORE_LOOKAHEAD)
                .ok_or(WalletError::BadKeyfile)?;
            if first < next_window
                || end > p.addresses_issued
                || couriers.is_empty()
                || !couriers.is_sorted_by(|left, right| left < right)
                || couriers.iter().any(|courier| !is_courier_url(courier))
            {
                return Err(WalletError::BadKeyfile);
            }
            next_window = end;
        }
        if p.app_data.len() > MAX_APP_DATA_BYTES
            || p.noted_addresses
                .last()
                .is_some_and(|&index| index >= p.addresses_issued.max(1))
        {
            return Err(WalletError::BadKeyfile);
        }
        let wallet = Self {
            seed,
            instance,
            index: p.index,
            state_blind: p.state_blind,
            id_accumulator: p.id_accumulator,
            network: p.network,
            ratcheted: p.ratcheted,
            addresses_issued: p.addresses_issued.max(1),
            lookahead_couriers: p.lookahead_couriers,
            contacts: p.contacts,
            pending: p.pending,
            attempt: p.attempt,
            finalisation: p.finalisation,
            incoming: p.incoming,
            proof: p.proof,
            prover,
            entropy,
            history: p.history,
            state,
            withdrawals: p.withdrawals,
            app_data: p.app_data,
            lightning: p.lightning,
            notes: p.notes,
            noted_addresses: p.noted_addresses,
            kept_proofs: p.kept_proofs,
            revision: p.revision,
            publication_cursor: p.publication_cursor,
            publication_retries: p.publication_retries,
        };
        // A pending sigil is the one `finalise` signed over this very state:
        // by its key, over its commitment, at its ledger state, with its
        // exclusion evidence ending there, and prepared over this state's
        // sent coins. The ratchet matches the publication against the sigil,
        // so the sigil has to be the state's own.
        if let Some(Pending { prepared, .. }) = &wallet.pending
            && (prepared.sigil.pubkey != wallet.state.record().pubkey
                || prepared.sigil.msg != wallet.commitment()
                || prepared.sigil.anchor != wallet.state.record().ledger_state.digest()
                || prepared.end != wallet.state.record().ledger_state
                || prepared.sent_root != wallet.state.record().sent_root()
                || prepared.sent_count != wallet.state.record().sent_count()
                || !wallet.prover.verify_prepared(prepared))
        {
            return Err(WalletError::BadKeyfile);
        }
        // The last finalisation is the one the state anchors at, and
        // finalised a prefix of the coins the wallet holds.
        if let Some(finalisation) = &wallet.finalisation {
            let prepared = &finalisation.prepared;
            if wallet.ratcheted.is_empty()
                || finalisation.publication.root != wallet.state.record().anchor
                || wallet.state.sent_root_as_of(prepared.sent_count) != Some(prepared.sent_root)
                || !wallet.prover.verify_prepared(prepared)
            {
                return Err(WalletError::BadKeyfile);
            }
        } else if !wallet.ratcheted.is_empty() {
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
        // Every pending incoming coin verifies and is addressed here: to an
        // issued address, or to the one its note derives at the mailbox that
        // took it ([`Self::opening_blind`]).
        if wallet.incoming.iter().any(|incoming| {
            incoming
                .note
                .as_ref()
                .is_some_and(|note| note.len() > crate::message::MAX_NOTE_BYTES)
                || (incoming.noted_at.is_some() && incoming.note.is_none())
                || !incoming.pending.verify(&wallet.prover)
                || wallet
                    .opening_blind(incoming.pending.coin.recipient, incoming.noted())
                    .is_none()
        }) {
            return Err(WalletError::BadKeyfile);
        }
        // The kept proofs are within their bounds, one per coin, of coins not
        // credited here, and each verifies under this wallet's prover and
        // window, as it did when it was kept ([`Self::keep_proof`]).
        if wallet.kept_proofs.len() > KEPT_PROOFS
            || wallet
                .kept_proofs
                .iter()
                .map(|proof| glass_core::wire::encode(proof).len())
                .sum::<usize>()
                > KEPT_PROOF_BYTES
            || wallet.kept_proofs.iter().enumerate().any(|(at, proof)| {
                let identifier = proof.coin.identifier;
                wallet.kept_proofs[..at]
                    .iter()
                    .any(|earlier| earlier.coin.identifier == identifier)
                    || wallet.has_received(&identifier)
                    || proof.uniqueness_window != wallet.uniqueness_window()
                    || !wallet.prover.verify_coin(proof)
            })
        {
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
        // Every Lightning payment made names a sent payment of this wallet.
        if wallet.lightning.iter().any(|p| {
            p.payment.is_some_and(|payment| {
                !wallet
                    .history
                    .get(payment as usize)
                    .is_some_and(|t| t.id == payment && t.direction == Direction::Sent)
            })
        }) {
            return Err(WalletError::BadKeyfile);
        }
        // Decide the saved account's proof. Network::check compares the
        // window its statement carries to the locally configured consensus
        // when opening a service.
        if !wallet.account().verify(&wallet.prover) {
            return Err(WalletError::BadKeyfile);
        }
        Ok(wallet)
    }

    /// Point `record`'s key material at rotation index `index`: the two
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
    /// Called from [`Self::build`] on the loaded record, which re-derives
    /// what the index already implies; [`Self::ratchet`] reaches the same
    /// keys through [`AccountState::ratchet`] before it bumps the index.
    fn rotate_keys(
        record: &mut AccountRecord,
        seed: [u8; 32],
        id_accumulator: &Digest,
        index: u32,
    ) {
        let seed = IDSeed(seed);
        record.pubkey = seed
            .ephemeral_privkey(id_accumulator, index)
            .derive_pubkey();
        record.nullifier_pubkey = seed
            .ephemeral_privkey(id_accumulator, index + 1)
            .derive_pubkey();
    }

    /// The account's identity digest — what all of its addresses open to, and
    /// what its committed state pins.
    pub fn identity(&self) -> Digest {
        self.state.record().identity
    }

    /// The account's first receiving address (blind index 0), always issued.
    pub fn address(&self) -> Address {
        self.address_at(0)
    }

    /// The opening of the first receiving address.
    pub fn opening(&self) -> MailboxOpening {
        self.opening_at(0)
    }

    /// The account's diversified address at blind index `index`. Addresses are
    /// mutually unlinkable and all simultaneously valid; see [`Address`].
    pub fn address_at(&self, index: u32) -> Address {
        self.opening_at(index).address()
    }

    /// The mailbox opening `(Q, b)` of the address at `index`: what the
    /// wallet shares in place of the bare address.
    pub fn opening_at(&self, index: u32) -> MailboxOpening {
        let seed = IDSeed(self.seed);
        MailboxOpening {
            key: seed.mailbox_key(index).derive_pubkey(),
            binding: Address::binding(&self.state.record().identity, &seed.address_blind(index)),
        }
    }

    /// The secret mailbox key of the address at `index`: it signs the
    /// requests and mailbox access of that address alone.
    pub fn mailbox_key(&self, index: u32) -> PrivateKey {
        IDSeed(self.seed).mailbox_key(index)
    }

    /// A request for the issued address at `index`, signed by that address's
    /// mailbox key and carrying a fresh random nonce. Fails for an address this
    /// wallet has not issued: it signs requests for its own addresses only.
    pub fn signed_request(
        &self,
        chain: Chain,
        index: u32,
        courier: Option<String>,
        amount: Option<Value>,
        memo: Option<String>,
    ) -> Result<PaymentRequest, RequestError> {
        self.sign_request(
            index,
            PaymentRequest {
                courier,
                amount,
                memo,
                ..self.request_for(chain, index)
            },
        )
    }

    /// A contact card for the issued address at `index`: an any-amount
    /// request marked as a card, signed like [`Self::signed_request`].
    pub fn signed_card(
        &self,
        chain: Chain,
        index: u32,
        courier: Option<String>,
    ) -> Result<PaymentRequest, RequestError> {
        self.sign_request(
            index,
            PaymentRequest {
                courier,
                card: true,
                ..self.request_for(chain, index)
            },
        )
    }

    /// A request for the issued address at `index`, as
    /// [`Self::signed_request`], that carries this account's identity
    /// ([`PaymentRequest::identity`]): a coin paid to it with a note may pay
    /// the address that note derives ([`Address::of_note`]). Its mailbox
    /// must accept such coins ([`Self::accept_noted_at`]). Publishes the
    /// identity to whoever holds the request.
    pub fn signed_noted_request(
        &self,
        chain: Chain,
        index: u32,
        courier: Option<String>,
        amount: Option<Value>,
        memo: Option<String>,
    ) -> Result<PaymentRequest, RequestError> {
        self.sign_request(
            index,
            PaymentRequest {
                courier,
                amount,
                memo,
                identity: Some(self.identity()),
                ..self.request_for(chain, index)
            },
        )
    }

    /// `request`, for the issued address at `index`, signed by that address's
    /// mailbox key under a fresh random nonce, with every term it carries kept as it
    /// is: its courier, amount and memo, its card mark, its identity, and any
    /// record this version does not know. The one way this wallet signs a request, so
    /// re-signing one with a term changed carries all the others, a term
    /// added later included.
    pub fn sign_request(
        &self,
        index: u32,
        request: PaymentRequest,
    ) -> Result<PaymentRequest, RequestError> {
        if index >= self.addresses_issued {
            return Err(RequestError::Malformed("address is not issued"));
        }
        if request.opening != self.opening_at(index) {
            return Err(RequestError::Malformed("not the address at that index"));
        }
        // A request opts in to note-derived coins only under this account's
        // identity, at a mailbox that takes them.
        if request
            .identity
            .is_some_and(|identity| identity != self.identity() || !self.accepts_noted_at(index))
        {
            return Err(RequestError::Malformed(
                "the identity is not this account's at a mailbox taking noted coins",
            ));
        }
        PaymentRequest {
            nonce: rand::make_rng::<StdRng>().random(),
            signature: None,
            ..request
        }
        .signed(&self.mailbox_key(index))
    }

    /// A bare request for the address at `index`, unsigned, with no terms.
    fn request_for(&self, chain: Chain, index: u32) -> PaymentRequest {
        PaymentRequest::new(chain, self.network(), self.opening_at(index), [0; 16])
    }

    /// Issue a **fresh** diversified address, bumping the issued counter.
    /// Hand a different one to every payer to keep them from linking payments.
    pub fn new_address(&mut self) -> Address {
        let index = self.addresses_issued;
        self.addresses_issued += 1;
        self.address_at(index)
    }

    /// The contacts, the public card, and the records of requests contacts
    /// sent with the tombstones settled ones leave.
    pub fn contacts(&self) -> &Contacts {
        &self.contacts
    }

    pub(crate) fn contacts_mut(&mut self) -> &mut Contacts {
        &mut self.contacts
    }

    /// How many addresses this wallet has issued.
    pub fn addresses_issued(&self) -> u32 {
        self.addresses_issued
    }

    /// Additional courier routes saved for this address when it was recovered
    /// from beyond a backup's issued-address count.
    pub(crate) fn lookahead_couriers(&self, index: u32) -> &[String] {
        self.lookahead_couriers
            .range(..=index)
            .next_back()
            .filter(|(first, _)| index - *first < RESTORE_LOOKAHEAD)
            .map_or(&[], |(_, couriers)| couriers.as_slice())
    }

    /// The index of the issued address whose courier mailbox is `mailbox`
    /// ([`MailboxOpening::mailbox`]), if it is one of this account's own: a
    /// scan over the issued indices (fine at demo scale; a real wallet would
    /// index it). `None` means the mailbox is not this account's.
    pub fn index_of_mailbox(&self, mailbox: MailboxId) -> Option<u32> {
        (0..self.addresses_issued).find(|&index| self.opening_at(index).mailbox() == mailbox)
    }

    /// The index of the issued address a coin to `paid` pays, if it is one
    /// of this account's own: as [`Self::index_of_mailbox`], by the address
    /// itself.
    pub fn index_of_address(&self, paid: Address) -> Option<u32> {
        (0..self.addresses_issued).find(|&index| self.address_at(index) == paid)
    }

    /// The blind opening `paid` as this account's, the witness
    /// [`AccountRecord::receive`] takes: the one rule every place that takes
    /// a coin in goes by (pending intake, both credits, and the reload of
    /// every pending coin kept). Without `noted`, only an issued address
    /// opens, under its seed-derived blind ([`IDSeed::address_blind`]).
    /// With `noted`, the issued index of the mailbox that took the coin and
    /// the exact note, only the address that note derives
    /// ([`Address::of_note`]) opens, under the note's blind
    /// ([`Address::note_blind`]), where that mailbox accepts such coins
    /// ([`Self::accept_noted_at`]); never an issued address, so a coin to
    /// one is never taken as note-derived, at whatever mailbox. The tags of
    /// the two blinds differ, so a note never opens an issued address.
    pub(crate) fn opening_blind(
        &self,
        paid: Address,
        noted: Option<(u32, &[u8])>,
    ) -> Option<Digest> {
        let issued = self.index_of_address(paid);
        let Some((index, note)) = noted else {
            return issued.map(|index| IDSeed(self.seed).address_blind(index));
        };
        if issued.is_some() {
            return None;
        }
        let blind = Address::note_blind(note);
        (self.accepts_noted_at(index)
            && note.len() <= crate::message::MAX_NOTE_BYTES
            && Address::open(&self.state.record().identity, &blind) == paid)
            .then_some(blind)
    }

    /// Let the mailbox of the issued address at `index` take, besides coins
    /// to its own address, coins whose recipient is the address the note
    /// they come with derives under this account's identity
    /// ([`Address::of_note`]); a request for it says so by carrying the
    /// identity ([`Self::signed_noted_request`]). Kept in the keyfile and
    /// the backup. Only the mailboxes so marked take such coins: one that
    /// any mailbox took would tell whoever knows the identity, by its
    /// acceptance, which mailboxes are this account's.
    pub fn accept_noted_at(&mut self, index: u32) -> Result<(), RequestError> {
        if index >= self.addresses_issued {
            return Err(RequestError::Malformed("address is not issued"));
        }
        self.noted_addresses.insert(index);
        Ok(())
    }

    /// Whether the mailbox of the issued address at `index` takes
    /// note-derived coins ([`Self::accept_noted_at`]).
    pub fn accepts_noted_at(&self, index: u32) -> bool {
        index < self.addresses_issued && self.noted_addresses.contains(&index)
    }

    /// Whether a coin to `paid` that came with `note` to mailbox `mailbox`
    /// would be taken there as the note-derived coin that note opens: the
    /// mailbox is of an issued address that takes such coins, and `paid` is
    /// no issued address but the one `note` derives under this account's
    /// identity, by the rule every intake goes by ([`Self::opening_blind`]).
    pub fn takes_noted(&self, mailbox: MailboxId, paid: Address, note: &[u8]) -> bool {
        self.index_of_mailbox(mailbox)
            .is_some_and(|index| self.opening_blind(paid, Some((index, note))).is_some())
    }

    /// Whether `paid`, the address a coin this wallet holds pays (a received
    /// transfer's counterparty, a pending candidate's recipient), is the one
    /// `note`, the note kept with it ([`Self::note`]), derives under this
    /// account's identity ([`Address::of_note`]): a coin bound to its note,
    /// which only those exact bytes open, rather than one to an issued
    /// address, whose note nothing commits to. One hash, no scan.
    pub fn derived_from_note(&self, paid: Address, note: &[u8]) -> bool {
        Address::of_note(&self.identity(), note) == paid
    }

    /// The saved pending candidate of coin `identifier`, paid to `paid`, that
    /// opens as a note-derived coin ([`Self::opening_blind`]): its mailbox's
    /// index and note. With `at`, only one taken at that mailbox.
    pub(crate) fn saved_noted(
        &self,
        identifier: &CoinId,
        paid: Address,
        at: Option<u32>,
    ) -> Option<(u32, Vec<u8>)> {
        self.incoming.iter().find_map(|incoming| {
            let (index, note) = incoming.noted()?;
            (incoming.pending.coin.identifier == *identifier
                && incoming.pending.coin.recipient == paid
                && at.is_none_or(|at| at == index)
                && self.opening_blind(paid, Some((index, note))).is_some())
            .then(|| (index, note.to_vec()))
        })
    }

    /// The current balance.
    pub fn balance(&self) -> Value {
        self.state.record().balance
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

    /// The identity of the network this account was made on. Kept in the
    /// keyfile and the backup, so that a wallet opened or restored under
    /// another network's configuration is refused before it is used: its
    /// roots are not that network's, it could prove nothing there, and an
    /// address it issued would take payments it can never spend.
    pub fn network(&self) -> NetworkId {
        self.network
    }

    /// The window used by this wallet's account proof. A wallet read from
    /// storage must be checked against the configured network before use.
    pub(crate) fn uniqueness_window(&self) -> u32 {
        self.proof.uniqueness_window
    }

    /// This freshly made account as one of `network`, whose root the caller
    /// bound it to ([`Self::generate_at`]). The constructors leave the
    /// unbound identity of test ledgers.
    pub fn on_network(mut self, network: NetworkId) -> Self {
        self.network = network;
        self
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

    /// The account's anchor ([`AccountRecord::anchor`]): the root the ledger
    /// had right after the block the current ephemeral key became spendable
    /// in, and the start of its lifetime-uniqueness range. For a genesis key
    /// that is the root the identity binds, and for every later key the root
    /// the publication proof verified under at [`Self::ratchet`].
    pub fn anchor(&self) -> StateRoot {
        self.state.record().anchor
    }

    /// The ledger root the account currently trusts — its `ledgerState`.
    pub fn ledger_state(&self) -> StateRoot {
        self.state.record().ledger_state
    }

    /// Set the ledger state directly, with no consistency check: a test
    /// fixture for placing a wallet at a known root. Real callers go through
    /// [`Self::update_ledger_state`]. The proof statement moves with it, as a
    /// transition would leave it: its ledger root and its commitment to the
    /// new state.
    #[cfg(test)]
    pub(crate) fn set_ledger_state(&mut self, root: StateRoot) {
        self.state.update_ledger_state(root);
        self.proof.ledger_state = root;
        self.proof.commitment = self.commitment();
    }

    /// The account as the relations see it: the state and its validity proof.
    pub fn account(&self) -> Account<P> {
        Account::new(
            self.state.record().clone(),
            self.state_blind,
            self.proof.clone(),
        )
    }

    /// Prove the transition the account state has just made from `prior`,
    /// the record it held before: `relation` proves, with the wallet's
    /// prover, the move from the account at `prior` to the record now held.
    /// If it refuses, the state returns to `prior` ([`AccountState::undo`])
    /// and the account is left as it was.
    fn advance(
        &mut self,
        prior: AccountRecord,
        relation: impl FnOnce(&P, Account<P>, AccountRecord) -> Result<Account<P>, RelationError>,
    ) -> Result<(), WalletError> {
        let account = Account::new(prior.clone(), self.state_blind, self.proof.clone());
        match relation(&self.prover, account, self.state.record().clone()) {
            Ok(account) => {
                debug_assert_eq!(&account.state, self.state.record());
                // The prover's output is opened by the blind it returns,
                // which may not be the predecessor's.
                self.state_blind = account.blind();
                self.proof = account.proof;
                Ok(())
            }
            Err(error) => {
                self.state.undo(prior);
                Err(WalletError::Relation(error))
            }
        }
    }

    /// Advance the account's trusted ledger state to `new_root`, but only
    /// if it is a genuine append-only successor of the one held — so an
    /// untrusted server cannot feed the wallet a stale or forged root. Every
    /// wallet holds a real root from birth, the genesis root at the least,
    /// so there is no first root taken on trust: `consistency` must prove
    /// `new_root` extends the held root ([`History::verify_consistency`])
    /// — the identity proof when the root is unchanged.
    ///
    /// The caller must have already verified `new_root` is validator-signed;
    /// this only establishes it succeeds the root the wallet already trusts.
    /// The spec's *Update ledger state*, checked by its relation.
    pub fn update_ledger_state(
        &mut self,
        new_root: StateRoot,
        consistency: &HistoryExtension,
    ) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        if !History::verify_consistency(
            &new_root.digest(),
            &self.state.record().ledger_state.digest(),
            consistency,
        ) {
            return Err(WalletError::UnchainableRoot);
        }
        let prior = self.state.record().clone();
        self.state.update_ledger_state(new_root);
        self.advance(prior, |prover, prior, claimed| {
            prover.update_ledger(prior, claimed, consistency.clone())
        })
    }

    /// Credit unbacked demo value directly to the balance. This leaves the
    /// proof statement at the last relation's output. The current stub checks
    /// allow this credit until the complete-state opening is enforced.
    pub fn mint(&mut self, amount: Value) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        self.state.mint(amount).map_err(WalletError::Balance)
    }

    /// [`Self::receive_noted`] of a coin to an issued address.
    #[cfg(test)]
    pub(crate) fn receive(&mut self, coin: &Coin) -> Result<(), WalletError> {
        self.receive_noted(coin, None)
    }

    /// Receive a coin addressed to any of this wallet's issued addresses,
    /// or, with `noted`, to the address its note derives at a mailbox that
    /// takes such coins.
    ///
    /// Finds the blind that opens `coin.recipient` as one of *our* addresses
    /// ([`Self::opening_blind`], given `noted`) and
    /// hands it to [`AccountState::receive`], which re-derives and compares
    /// against the account's own pinned identity. A coin addressed to another
    /// account has no such opening here, whatever the caller knows about that
    /// account — see [`AccountRecord::receive`].
    ///
    /// Only a finalised coin — one carrying its time — is credited: a sender
    /// must be finalised before its coins can be received, and a coin with
    /// no time is not the form any sender's account holds. A coin is one
    /// payment however it is timed: the state refuses a repeated identifier.
    ///
    /// A test fixture: it credits without proving the move. Real callers go
    /// through [`Self::receive_proof`], which makes the same checks.
    #[cfg(test)]
    fn receive_noted(
        &mut self,
        coin: &Coin,
        noted: Option<(u32, &[u8])>,
    ) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        if !coin.is_finalised() {
            return Err(WalletError::Unfinalised);
        }
        let blind = self
            .opening_blind(coin.recipient, noted)
            .ok_or(WalletError::Balance(BalanceError::WrongRecipient))?;
        self.state
            .receive(coin, &blind)
            .map_err(WalletError::Balance)?;
        self.record_received(coin);
        Ok(())
    }

    /// Record `coin`, just credited, in the history.
    fn record_received(&mut self, coin: &Coin) {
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
            recipient_opening: None,
            sender_card: None,
            intent: None,
            card_shared: false,
            payer_card: None,
            payee: None,
        });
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
        self.state
            .received_coins()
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
    /// chose another destination), the mailbox opening of the address it
    /// pays, and the contact it went to ([`Transfer::payee`]).
    pub fn route_last_transfer(
        &mut self,
        courier: Option<String>,
        requested: Option<String>,
        recipient: MailboxOpening,
        sender_card: Option<u32>,
        card_shared: bool,
        payee: Option<ContactId>,
    ) {
        if let Some(last) = self.history.last_mut() {
            last.courier = courier;
            last.request_courier = requested;
            last.recipient_opening = Some(recipient);
            last.sender_card = sender_card;
            last.card_shared = card_shared;
            last.payee = payee;
        }
    }

    /// Keep `card`, which the payer of the received coin `coin` attached, with
    /// its transfer, unless one is kept already. Whether a card was kept.
    pub fn attach_payer_card(&mut self, coin: &Digest, card: Card) -> bool {
        match self
            .history
            .iter_mut()
            .find(|t| t.direction == Direction::Received && t.coin == *coin)
        {
            Some(transfer) if transfer.payer_card.is_none() => {
                transfer.payer_card = Some(card);
                true
            }
            _ => false,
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
    /// roots stand ([`History::verify_consistency`], hash-only) —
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
        proof: &CoinProof<P>,
        consistency: &HistoryExtension,
    ) -> Result<(), WalletError> {
        self.receive_proof_with_note(proof, consistency, None, None)
    }

    /// The note the pending candidates of `proof`'s coin agree on, if any:
    /// what a proof that comes with none of its own keeps.
    fn candidate_note(&self, proof: &CoinProof<P>) -> Option<Vec<u8>> {
        let of_coin = |candidate: &&IncomingCoin<P>| {
            candidate.pending.coin == proof.coin && candidate.pending.index == proof.index
        };
        // The candidates at the proof's own finalisation decide: they are
        // of the very sigil it proves. With none there, every candidate of
        // the coin does, at whichever finalisation of its sender: a proof
        // from a later one holds the same coin at the same index under a
        // longer root ([`Self::kept_proof_for`]).
        let own: Vec<_> = self
            .incoming
            .iter()
            .filter(of_coin)
            .filter(|candidate| {
                candidate.pending.prepared.sent_root == proof.sent_root
                    && candidate.pending.prepared.sent_count == proof.sent_count
            })
            .collect();
        let candidates = if own.is_empty() {
            self.incoming.iter().filter(of_coin).collect()
        } else {
            own
        };
        let first = candidates.first()?;
        candidates
            .iter()
            .all(|other| other.note == first.note)
            .then(|| first.note.clone())
            .flatten()
    }

    /// [`Self::receive_proof`], keeping `note` with the coin credited; with
    /// none, the note its pending candidates agree on
    /// ([`Self::candidate_note`]), so a proof handed over without one does
    /// not drop the note its pending handoff came with.
    ///
    /// A coin to no issued address is credited only as a note-derived one
    /// ([`Self::opening_blind`]), and the recipient decides which note is
    /// its own: `note` taken at the mailbox `noted_at` if it opens the
    /// recipient there, else the note of a saved pending candidate that
    /// does ([`Self::saved_noted`]), whose acceptance the proof inherits.
    /// A note that opens no recipient is not that coin's note.
    pub(crate) fn receive_proof_with_note(
        &mut self,
        proof: &CoinProof<P>,
        consistency: &MmrConsistencyProof,
        note: Option<Vec<u8>>,
        noted_at: Option<u32>,
    ) -> Result<(), WalletError> {
        let paid = proof.coin.recipient;
        let (note, noted) = if self.index_of_address(paid).is_some() {
            (note.or_else(|| self.candidate_note(proof)), None)
        } else {
            let given = noted_at
                .zip(note)
                .filter(|(index, note)| self.opening_blind(paid, Some((*index, note))).is_some());
            match given.or_else(|| self.saved_noted(&proof.coin.identifier, paid, None)) {
                Some((index, note)) => (Some(note), Some(index)),
                None => return Err(WalletError::Balance(BalanceError::WrongRecipient)),
            }
        };
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        if !self.prover.verify_coin(proof) {
            return Err(WalletError::CoinProofRejected);
        }
        let placed = self
            .placed_ledger_state(proof.time(), consistency)
            .ok_or(WalletError::UnchainableRoot)?;
        let coin = proof.credited();
        let opening = noted.zip(note.as_deref());
        let blind = self
            .opening_blind(coin.recipient, opening)
            .ok_or(WalletError::Balance(BalanceError::WrongRecipient))?;
        if self.has_received(&coin.identifier) {
            return Err(WalletError::Balance(BalanceError::AlreadyReceived));
        }
        if !coin.is_finalised() {
            return Err(WalletError::Unfinalised);
        }
        let prior = self.state.record().clone();
        let absence = self
            .state
            .receive(&coin, &blind)
            .map_err(WalletError::Balance)?;
        self.state.update_ledger_state(placed);
        self.advance(prior, |prover, state, claimed| {
            prover.receive(
                state,
                claimed,
                proof.clone(),
                blind,
                absence,
                consistency.clone(),
            )
        })?;
        self.record_received(&coin);
        if let Some(note) = note {
            self.keep_note(coin.identifier, note);
        }
        self.incoming
            .retain(|incoming| incoming.pending.coin.identifier != coin.identifier);
        self.kept_proofs
            .retain(|kept| kept.coin.identifier != coin.identifier);
        Ok(())
    }

    /// Keep a coin handed over before its sigil landed, to be credited once
    /// it has ([`Self::incoming`]): the coin opens under the sent coins its
    /// prepared sigil exposes ([`PendingCoin::opens_under`]), is addressed to
    /// one of this wallet's addresses, and is not already received or kept.
    /// That its receipt is the network's admitting party's, and that the
    /// prepared sigil's proof verifies ([`AccountProver::verify_prepared`]), are the
    /// caller's checks: the first since the key is the network's, the second
    /// so that a proof already verified for the sigil is not verified again.
    /// True when newly kept; false when it was kept
    /// already. Needs no transition, so a pending ratchet does not refuse
    /// it.
    pub fn receive_pending(
        &mut self,
        pending: PendingCoin<P>,
        posted_at: Option<u64>,
    ) -> Result<bool, WalletError> {
        self.receive_pending_with_note(pending, posted_at, None, None)
    }

    /// [`Self::receive_pending`], keeping `note` with the candidate. A coin
    /// to no issued address is kept only as a note-derived one taken at the
    /// mailbox `noted_at` ([`Self::opening_blind`]), which is kept with it.
    /// The same candidate held already with no note takes `note`
    /// ([`Self::take_candidate_note`]): a coin to an issued address may come
    /// first without its note and again with it, and the note may be all a
    /// service paid this way has to go by. True then too, as for a coin newly
    /// kept; [`WalletError::IncomingFull`] if the note does not fit.
    pub(crate) fn receive_pending_with_note(
        &mut self,
        pending: PendingCoin<P>,
        posted_at: Option<u64>,
        note: Option<Vec<u8>>,
        noted_at: Option<u32>,
    ) -> Result<bool, WalletError> {
        if pending.prepared.uniqueness_window != self.uniqueness_window()
            || !pending.opens_under(&pending.prepared.sent_root, pending.prepared.sent_count)
        {
            return Err(WalletError::CoinProofRejected);
        }
        let paid = pending.coin.recipient;
        // A mailbox is kept only with the note it took the coin under.
        let noted_at = noted_at.filter(|_| note.is_some());
        if self
            .opening_blind(paid, noted_at.zip(note.as_deref()))
            .is_none()
        {
            return Err(WalletError::Balance(BalanceError::WrongRecipient));
        }
        if self.has_received(&pending.coin.identifier) {
            return Err(WalletError::Balance(BalanceError::AlreadyReceived));
        }
        if self.incoming.iter().any(|i| {
            i.pending.coin.identifier == pending.coin.identifier
                && i.pending.prepared == pending.prepared
        }) {
            return match note {
                Some(note) => self.take_candidate_note(&pending, &note),
                None => Ok(false),
            };
        }
        let incoming = IncomingCoin {
            pending,
            posted_at,
            note,
            noted_at,
        };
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

    /// Give `note` to the candidate held here that is `pending` itself (the
    /// same coin under the same prepared sigil) and came with no note: the
    /// note a duplicate handoff of it brings, from the courier or from the
    /// backup of another copy of this wallet
    /// ([`crate::WalletService::back_up`]). Nothing else of the candidate
    /// changes. A candidate held with a note keeps its own, so which note a
    /// coin is credited with never changes behind the user; a note-derived
    /// candidate always holds the note its recipient derives from. True if
    /// the note was taken; [`WalletError::IncomingFull`] if it does not fit
    /// within [`INCOMING_BYTES`].
    fn take_candidate_note(
        &mut self,
        pending: &PendingCoin<P>,
        note: &[u8],
    ) -> Result<bool, WalletError> {
        let Some(at) = self.incoming.iter().position(|i| {
            i.pending.coin.identifier == pending.coin.identifier
                && i.pending.prepared == pending.prepared
                && i.note.is_none()
        }) else {
            return Ok(false);
        };
        if note.len() > crate::message::MAX_NOTE_BYTES {
            return Ok(false);
        }
        let mut noted = self.incoming[at].clone();
        noted.note = Some(note.to_vec());
        let bytes = self
            .incoming
            .iter()
            .enumerate()
            .map(|(i, held)| glass_core::wire::encode(if i == at { &noted } else { held }).len())
            .sum::<usize>();
        if bytes > INCOMING_BYTES {
            return Err(WalletError::IncomingFull);
        }
        self.incoming[at] = noted;
        Ok(true)
    }

    /// The coins handed to this wallet pending their sigil's publication,
    /// oldest first.
    pub fn incoming(&self) -> &[IncomingCoin<P>] {
        &self.incoming
    }

    /// What the coins waiting to be received at `address` would bring: each
    /// coin once, however many sigil candidates hand it over (a replacement
    /// shares the coin, [`Self::incoming`]).
    pub fn pending_at(&self, address: Address) -> Value {
        let mut coins = Vec::new();
        Value(
            self.incoming
                .iter()
                .filter(|i| i.pending.coin.recipient == address)
                .filter(|i| {
                    let code = CoinCode::new(&i.pending.coin);
                    let fresh = !coins.contains(&code);
                    coins.push(code);
                    fresh
                })
                .map(|i| i.pending.coin.amount.0)
                .sum(),
        )
    }

    /// Drop only this sigil's candidates. A replacement shares its nullifier.
    /// A candidate whose coin has a kept proof ([`Self::kept_proof_for`]) is
    /// not dropped: that proof may still credit the coin, and the candidate
    /// holds the note that opens it. It goes once the proof does (refused,
    /// aged out of the set, or its coin credited), at the next drop.
    pub fn drop_incoming(&mut self, sigil: &Sigil) -> Vec<IncomingCoin<P>> {
        let (dropped, kept) = std::mem::take(&mut self.incoming)
            .into_iter()
            .partition(|i| {
                &i.pending.prepared.sigil == sigil && self.kept_proof_for(&i.pending).is_none()
            });
        self.incoming = kept;
        dropped
    }

    /// Refusal of one candidate does not invalidate another for the same coin.
    /// Nor is one dropped while its coin has a kept proof, as
    /// [`Self::drop_incoming`]. True if it was dropped.
    pub fn drop_incoming_coin(&mut self, pending: &PendingCoin<P>) -> bool {
        if self.kept_proof_for(pending).is_some() {
            return false;
        }
        let before = self.incoming.len();
        self.incoming.retain(|i| {
            i.pending.coin.identifier != pending.coin.identifier
                || i.pending.prepared != pending.prepared
        });
        self.incoming.len() != before
    }

    /// The completed coin proofs kept for a note to come, oldest first
    /// ([`Self::keep_proof`]).
    pub fn kept_proofs(&self) -> &[CoinProof<P>] {
        &self.kept_proofs
    }

    /// Keep `proof`, a completed coin proof that a mailbox taking
    /// note-derived coins refused, the caller having checked everything a
    /// credit would check but its opening (its window, its anchor, its
    /// proof), so that a pending handoff of the same coin that brings the
    /// note opening it is credited from it ([`Self::kept_proof_for`]). Not
    /// kept: a coin already credited or kept, a proof of another window,
    /// and one larger than [`KEPT_PROOF_BYTES`]. The oldest kept give way
    /// to it, past [`KEPT_PROOFS`] or the bytes they may take. True when
    /// kept.
    pub(crate) fn keep_proof(&mut self, proof: CoinProof<P>) -> bool {
        self.add_kept_proof(proof, true)
    }

    /// [`Self::keep_proof`] for a proof another copy of this wallet kept,
    /// taken over from its backup: kept only while there is room, never in
    /// place of one this wallet kept.
    pub(crate) fn take_over_proof(&mut self, proof: CoinProof<P>) -> bool {
        self.add_kept_proof(proof, false)
    }

    fn add_kept_proof(&mut self, proof: CoinProof<P>, evict: bool) -> bool {
        let identifier = proof.coin.identifier;
        let size = glass_core::wire::encode(&proof).len();
        if self.has_received(&identifier)
            || self
                .kept_proofs
                .iter()
                .any(|kept| kept.coin.identifier == identifier)
            || proof.uniqueness_window != self.uniqueness_window()
            || size > KEPT_PROOF_BYTES
        {
            return false;
        }
        let bytes = |kept: &[CoinProof<P>]| {
            kept.iter()
                .map(|proof| glass_core::wire::encode(proof).len())
                .sum::<usize>()
        };
        let full = |kept: &[CoinProof<P>]| {
            kept.len() >= KEPT_PROOFS || bytes(kept) + size > KEPT_PROOF_BYTES
        };
        if !evict && full(&self.kept_proofs) {
            return false;
        }
        while full(&self.kept_proofs) {
            self.kept_proofs.remove(0);
        }
        self.kept_proofs.push(proof);
        true
    }

    /// The kept proof of `pending`'s coin, if one is kept ([`Self::keep_proof`]):
    /// the same coin, as its sender appended it (identifier, recipient and
    /// amount), at the same index of its sender's sent coins. Not
    /// necessarily under the sent coins `pending`'s sigil exposes: a sender
    /// proves a coin from whichever finalisation it last ratcheted on, and a
    /// later one holds the same coin at the same index under a longer root.
    /// So a proof settles every candidate of its coin, as a proof that
    /// arrives by courier does ([`Self::receive_proof_with_note`]); what the
    /// credit needs of the candidate is only its note, and the proof is
    /// verified again when it credits.
    pub(crate) fn kept_proof_for(&self, pending: &PendingCoin<P>) -> Option<CoinProof<P>> {
        self.kept_proofs
            .iter()
            .find(|proof| proof.coin == pending.coin && proof.index == pending.index)
            .cloned()
    }

    /// Forget the kept proof of coin `identifier`, if any. True if there was
    /// one.
    pub(crate) fn drop_kept_proof(&mut self, identifier: &CoinId) -> bool {
        let before = self.kept_proofs.len();
        self.kept_proofs
            .retain(|proof| proof.coin.identifier != *identifier);
        self.kept_proofs.len() != before
    }

    /// Where the ledger state ends once a coin timed at `time` is placed in
    /// this wallet's history by `consistency` — the incoming-coin relation's
    /// tie, in the same three cases: the held root stands when it is `time`
    /// (the identity proof) or extends it; `time` is adopted when it extends
    /// the held root; and `None` when neither direction chains.
    fn placed_ledger_state(
        &self,
        time: StateRoot,
        consistency: &HistoryExtension,
    ) -> Option<StateRoot> {
        let held = self.state.record().ledger_state;
        if History::verify_consistency(&held.digest(), &time.digest(), consistency) {
            return Some(held);
        }
        if History::verify_consistency(&time.digest(), &held.digest(), consistency) {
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
    pub fn pending_prepared(&self) -> Option<&PreparedSigil<P>> {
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
        if uniqueness_window != self.uniqueness_window()
            || exclusion.root != attested.root()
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

    /// Record that a `pay` or `withdraw` is making the payments added since `before`,
    /// which is this wallet without them ([`PaymentAttempt`]).
    pub(crate) fn begin_payment(&mut self, before: &Self) {
        self.attempt = Some(PaymentAttempt {
            payments: (before.history.len() as u64..self.history.len() as u64).collect(),
            state: before.state.record().clone(),
            blind: before.state_blind,
            proof: before.proof.clone(),
            tombstones: before.contacts.paid_tombstones().to_vec(),
            received: before.contacts.received().to_vec(),
        });
    }

    /// The sent payment made under intent `id` ([`Transfer::intent`]), if
    /// this wallet made one. Kept with the payment in history, for as long
    /// as the wallet keeps it.
    pub fn intent_payment(&self, id: &str) -> Option<u64> {
        self.history
            .iter()
            .find(|t| t.direction == Direction::Sent && t.intent.as_deref() == Some(id))
            .map(|t| t.id)
    }

    /// Record the most recent transfer as made under `intent`.
    pub(crate) fn intend_last_transfer(&mut self, intent: Option<String>) {
        if let Some(last) = self.history.last_mut() {
            last.intent = intent;
        }
    }

    /// The `pay` has returned: its payment is no longer under way. Whether
    /// one was recorded.
    pub(crate) fn end_payment(&mut self) -> bool {
        self.attempt.take().is_some()
    }

    /// The payments of a `pay` that never returned, if this wallet holds
    /// one's record ([`PaymentAttempt`]).
    pub fn interrupted_payment(&self) -> Option<&[u64]> {
        self.attempt.as_ref().map(|attempt| &attempt.payments[..])
    }

    /// Unmake the payment of a `pay` that never returned, if no sigil has
    /// been signed since its coins were made: the account goes back to the
    /// state it had before them, with that state's proof, and the transfers
    /// and their coins go. Returns the payments unmade.
    ///
    /// `None`, and nothing changes, with no such payment, with a sigil
    /// pending, or if the wallet is anything but the recorded state plus
    /// exactly those coins: the payments must be its newest transfers and
    /// its newest sent coins, none of them finalised, on the same anchor and
    /// received coins, and the recorded state must verify under its proof
    /// and commit to the sent coins that are left. Only the trusted ledger
    /// state may have moved, and it moves back.
    ///
    /// A withdrawal among them goes too, with its opening and the token
    /// kept for its claim. The claim is made only after the sigil is
    /// signed; before it the bridge was only asked whether it would take
    /// the token or pay the invoice, which reserves nothing. So the token
    /// is still good, and is no longer counted as used
    /// ([`Self::used_withdrawal_token`]).
    pub(crate) fn unmake_payment(&mut self) -> Option<Vec<u64>> {
        let attempt = self.attempt.as_ref()?;
        if self.pending.is_some() {
            return None;
        }
        let made = attempt.payments.len();
        let transfers = self.history.len().checked_sub(made)?;
        let coins = self.state.sent_coins().len().checked_sub(made)?;
        let unsigned = attempt
            .payments
            .iter()
            .copied()
            .eq(transfers as u64..self.history.len() as u64)
            && self.history[transfers..]
                .iter()
                .zip(&self.state.sent_coins()[coins..])
                .all(|(t, coin)| t.direction == Direction::Sent && t.coin == coin.identifier)
            // No coin a finalisation has taken in is unmade.
            && coins >= self.finalised_count()
            && attempt.state.anchor == self.state.record().anchor
            && attempt.state.received == self.state.record().received
            && self.state.sent_root_as_of(coins as u64) == Some(attempt.state.sent_root())
            && Account::new(attempt.state.clone(), attempt.blind, attempt.proof.clone())
                .verify(&self.prover);
        if !unsigned {
            return None;
        }
        let attempt = self.attempt.take().expect("checked above");
        let mut record = attempt.state;
        // The keys are the rotation index's, which has not moved.
        Self::rotate_keys(&mut record, self.seed, &self.id_accumulator, self.index);
        self.state.undo(record);
        self.state_blind = attempt.blind;
        self.proof = attempt.proof;
        // A coin unmade takes its note with it: the next payment can make a
        // coin of the same identifier, which must not carry this one's note.
        for transfer in &self.history[transfers..] {
            self.notes.remove(&transfer.coin);
        }
        self.history.truncate(transfers);
        self.contacts.restore_tombstones(attempt.tombstones);
        self.contacts.restore_received(attempt.received);
        self.withdrawals
            .retain(|w| (w.payment as usize) < transfers);
        Some(attempt.payments)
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
        let prior = self.state.record().clone();
        let coin = self
            .state
            .send(recipient, amount)
            .map_err(WalletError::Balance)?;
        self.advance(prior, |prover, state, claimed| {
            prover.send(state, claimed, coin)
        })?;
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
            recipient_opening: None,
            sender_card: None,
            intent: None,
            card_shared: false,
            payer_card: None,
            payee: None,
        });
        Ok(coin)
    }

    /// Withdraw `amount` to the destination `opening` commits to: a
    /// [`Self::send`] to the withdrawal commitment, the opening kept so the
    /// claim can be made ([`Self::withdrawal_claim`]). The caller checks the
    /// script and amount against the bridge's policy first: a coin to a
    /// script it cannot pay is spent and unpayable.
    /// It also decides whether a script withdrawn to before may be used
    /// again ([`Self::withdrawn_to`]); nothing here refuses one.
    pub fn withdraw(
        &mut self,
        opening: WithdrawalOpening,
        amount: Value,
    ) -> Result<Coin, WalletError> {
        opening
            .validate()
            .map_err(|_| WalletError::WithdrawalScriptTooLong)?;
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
                let id = glass_core::hash::hash(glass_core::hash::Untagged, &[&token]);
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
        let id = glass_core::hash::hash(glass_core::hash::Untagged, &[token]);
        self.withdrawals.iter().any(|w| w.token_ids.contains(&id))
    }

    /// The Lightning payments made through the Lightning payout service, oldest first.
    pub fn lightning_payments(&self) -> &[LightningPayment] {
        &self.lightning
    }

    /// Keep a Lightning payment, recorded and not yet paid.
    pub fn add_lightning_payment(&mut self, payment: LightningPayment) {
        self.lightning.push(payment);
    }

    /// The Lightning payment of payout `lightning`.
    pub fn lightning_payment_mut(&mut self, payout: &str) -> Option<&mut LightningPayment> {
        self.lightning.iter_mut().find(|p| p.payout == payout)
    }

    /// Forget a recorded Lightning payment whose payment was never made.
    pub fn drop_unpaid_lightning(&mut self, payout: &str) {
        self.lightning
            .retain(|p| p.payout != payout || p.payment.is_some());
    }

    /// The note that goes, or came, with coin `coin`: what a payment of this
    /// wallet's sends its payee with the coin, or what the payer of a coin
    /// this wallet took sent with it.
    pub fn note(&self, coin: &[u8; 32]) -> Option<&[u8]> {
        self.notes.get(coin).map(Vec::as_slice).or_else(|| {
            self.incoming
                .iter()
                .find(|item| item.pending.coin.identifier == *coin)?
                .note
                .as_deref()
        })
    }

    /// Keep `note` with coin `coin`.
    pub(crate) fn keep_note(&mut self, coin: [u8; 32], note: Vec<u8>) {
        self.notes.insert(coin, note);
    }

    /// The withdrawals made, oldest first.
    pub fn withdrawals(&self) -> &[Withdrawal] {
        &self.withdrawals
    }

    /// The earliest withdrawal to the L1 output script `script`, by its
    /// payment's history id: what refuses a second withdrawal to it.
    pub fn withdrawn_to(&self, script: &[u8]) -> Option<u64> {
        self.withdrawals
            .iter()
            .find(|w| w.opening.onchain_script() == script)
            .map(|w| w.payment)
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
        self.state
            .sent_coins()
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
    ) -> Result<WithdrawalClaim<P>, WalletError> {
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
    /// — the spec's `PrepareSigil`, proved with the wallet's prover — and
    /// the prepared sigil kept ([`Self::pending_prepared`]): the ratchet and
    /// every pending coin's proof build on it, and need only the publication.
    ///
    /// Refused while an earlier finalisation awaits its ratchet: the next
    /// state's anchor is the root that publication lands in, unknown until
    /// then, so a second sigil could not be signed over any valid state.
    /// The prover proves under its own consensus window and refuses an
    /// account under another.
    pub fn finalise(
        &mut self,
        exclusion: RangeNonInclusionResponse,
    ) -> Result<Transaction, WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        if exclusion.root != self.state.record().ledger_state
            || exclusion.nullifier != self.next_nullifier()
        {
            return Err(WalletError::NotLifetimeUnique);
        }
        // The sigil signs Σ — the state being finalised, coins already in
        // `sentCoins` — with Σ's own key (`ξ = (Σ.pubkey, cm(Σ), sig,
        // anchor)`); that commitment is what `prepare_sigil` opens, and the
        // ratchet opens again.
        let sigil = self.ephemeral_privkey().sign_account_state(
            &self.commitment(),
            self.state.record().ledger_state.digest(),
        );
        let prepared = self
            .prover
            .prepare_sigil(
                &self.account(),
                self.state_blind,
                sigil,
                exclusion.root,
                &exclusion.range,
                // finalise requires the exclusion endpoint to equal ledgerState.
                &HistoryExtension::default(),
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
    /// [`AccountRecord::anchor`] and [`AccountRecord::ledger_state`] both move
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
    /// from the prepared sigil: the publication, within `B` blocks of the
    /// exclusion root, and the state, under the prover's window.
    ///
    /// Returns the coins as they now sit in `finalisedOutgoingCoins` — times
    /// set — and keeps the finalisation ([`Finalisation`]) for
    /// [`Self::coin_proof`]. A payee handed the coins pending needs none of
    /// this: it completes its proofs from the same publication.
    pub fn ratchet(
        &mut self,
        publication: &InclusionResponse,
        attested: &AttestedRoot,
        consistency: &HistoryExtension,
    ) -> Result<Vec<Coin>, WalletError> {
        // A sigil ratchets the account exactly once. Ratcheting again on the
        // same publication would rotate the keys a second time and re-time
        // nothing, so it is refused outright.
        if self
            .ratcheted
            .contains(&publication.inclusion.record.nullifier)
        {
            return Err(WalletError::AlreadyRatcheted);
        }
        let Some(pending) = self.pending.as_ref() else {
            return Err(WalletError::NothingToRatchet);
        };
        // The publication must be of the pending sigil itself — its key,
        // commitment, anchor, nonce and signature; the ratchet relation
        // matches all but the signature — not merely a transition under the
        // same key, which a node could serve once the nullifier has aged out
        // of the window.
        let nullifier = self.next_nullifier();
        if publication.root != attested.root() || !publication.verify(&nullifier) {
            return Err(WalletError::PublicationRejected);
        }
        if !publication.matches_sigil(&pending.prepared.sigil) {
            return Err(WalletError::NotOurPublication);
        }
        let prepared = pending.prepared.clone();
        let published_at = publication.root;
        // The ratchet relation moves `ledgerState` onto the publication root
        // by an append-only advance from what the account held; so does the
        // wallet.
        if !History::verify_consistency(
            &published_at.digest(),
            &self.state.record().ledger_state.digest(),
            consistency,
        ) {
            return Err(WalletError::UnchainableRoot);
        }
        // The account anchors at the root right after the sigil's block — the
        // publication proof verifies the block as that root's newest leaf
        // (`InclusionResponse::verify`) — which is where the key rotated in
        // became spendable. The key schedule shifts down one slot, to the
        // keys at the next rotation index ([`Self::rotate_keys`]). Every coin
        // sent so far is finalised by this publication: `send` is refused
        // while a ratchet is pending, so the list is exactly what the sigil
        // committed to. The count the wallet treats as finalised moves to its
        // end with the `Finalisation` recorded below.
        let first = self.finalised_count();
        let prior = self.state.record().clone();
        self.state.ratchet(
            IDSeed(self.seed)
                .ephemeral_privkey(&self.id_accumulator, self.index + 2)
                .derive_pubkey(),
            published_at,
        );
        let blind = self.state_blind;
        self.advance(prior, |prover, finalised, claimed| {
            prover.ratchet(
                finalised,
                claimed,
                blind,
                &prepared,
                &publication.inclusion,
                consistency.clone(),
                consistency.clone(),
            )
        })?;
        self.index += 1;
        self.pending = None;
        self.finalisation = Some(Finalisation {
            prepared,
            publication: publication.clone(),
            chain: consistency.clone(),
        });
        self.ratcheted.push(nullifier);
        let finalised: Vec<Coin> = self.state.sent_coins()[first..]
            .iter()
            .map(|coin| coin.anchored(published_at))
            .collect();
        // Preserve pending-handoff status; proof_delivered independently keeps
        // completed proofs eligible for delivery after this ratchet.
        for t in &mut self.history {
            if t.direction == Direction::Sent && t.nullifier == Some(nullifier) {
                t.confirmation = Confirmation::Confirmed;
                t.anchor = Some(published_at);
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
        Ok(finalised)
    }

    /// The index in the sent coins of the coin `code` names, if this account
    /// has finalised it: sent, published in a sigil, and ratcheted on
    /// ([`Self::ratchet`]). `None` for a coin never sent by this account or
    /// still pending.
    fn finalised_coin_index(&self, code: &CoinCode) -> Option<usize> {
        self.state.sent_coins()[..self.finalised_count()]
            .iter()
            .position(|c| c.identifier == code.identifier)
    }

    /// The coins this account has received, in order.
    pub fn received_coins(&self) -> &[Coin] {
        self.state.received_coins()
    }

    /// Every coin this account has sent, in order; those below
    /// [`Self::finalised_count`] are finalised.
    pub fn sent_coins(&self) -> &[Coin] {
        self.state.sent_coins()
    }

    /// How many leading sent coins this account has finalised: the sent
    /// count of the state its last ratcheted sigil committed to, zero before
    /// the first ratchet. Wallet bookkeeping read off the kept
    /// [`Finalisation`]; the account state holds no such field, and a coin
    /// proof shows finalisation by opening a leaf below the count the
    /// prepared sigil exposes.
    pub fn finalised_count(&self) -> usize {
        self.finalisation
            .as_ref()
            .map_or(0, |f| f.prepared.sent_count as usize)
    }

    /// The sent coins this account has finalised, timed at its anchor: the
    /// form a coin proof hands over and a receiver credits.
    pub fn finalised_coins(&self) -> impl Iterator<Item = Coin> + '_ {
        self.state.sent_coins()[..self.finalised_count()]
            .iter()
            .map(|coin| coin.anchored(self.state.record().anchor))
    }

    /// The coin `code` names as this account hands it over — timed at the
    /// account's current anchor — or `None` for a coin not among its
    /// finalised sent coins: never sent by it, or its publication not yet
    /// ratcheted on ([`Self::ratchet`]).
    pub fn finalised_coin(&self, code: &CoinCode) -> Option<Coin> {
        self.finalised_coin_index(code)
            .map(|index| self.state.sent_coins()[index].anchored(self.state.record().anchor))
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
    /// time, so nothing is fetched; the prover checks the publication under
    /// its own consensus window `B`.
    ///
    /// The opening is made against the sent root the prepared sigil exposes
    /// — the coins up to its count — so a coin sent since the ratchet does
    /// not change it.
    pub fn coin_proof(&self, code: &CoinCode) -> Result<CoinProof<P>, WalletError> {
        let index = self
            .finalised_coin_index(code)
            .ok_or(WalletError::NotFinalised)?;
        let finalisation = self
            .finalisation
            .as_ref()
            .ok_or(WalletError::NotFinalised)?;
        // The relation matches the sigil's published fields only; its
        // signature is matched here, as the ratchet matched it.
        if !finalisation
            .publication
            .matches_sigil(&finalisation.prepared.sigil)
        {
            return Err(WalletError::Relation(RelationError::Violated(
                "publication proof does not match the signed sigil",
            )));
        }
        let (coin, opening) = self.sent_coin_under(&finalisation.prepared, index);
        self.prover
            .coin_proof(CoinWitness {
                prepared: finalisation.prepared.clone(),
                publication: finalisation.publication.inclusion.clone(),
                published_at: finalisation.publication.root,
                chain: finalisation.chain.clone(),
                coin,
                index: index as u64,
                opening,
            })
            .map_err(WalletError::Relation)
    }

    /// The coin at `index` as this account recorded it — not as a code
    /// restates it: a handoff carries the sender's own terms — and its
    /// opening under the sent root `prepared` exposes.
    fn sent_coin_under(&self, prepared: &PreparedSigil<P>, index: usize) -> (Coin, SentOpening) {
        let opening = self
            .state
            .sent_opening(index as u64, prepared.sent_count)
            .expect("the coin is below the prepared count");
        (self.state.sent_coins()[index], opening)
    }

    /// The pending coin for the coin `code` names: the pending sigil as
    /// prepared, the coin's opening in the sent coins it commits to, and the
    /// receipt — what a payee is handed before the sigil lands, and
    /// completes the coin proof from once it has. `None` for a coin not under
    /// the pending sigil; refused while no receipt is held
    /// ([`WalletError::NoReceipt`]), since without the admitting party's
    /// promise the payee would hold a coin that may never land.
    pub fn pending_coin(&self, code: &CoinCode) -> Result<Option<PendingCoin<P>>, WalletError> {
        let Some(pending) = &self.pending else {
            return Ok(None);
        };
        let Some(index) = self.state.sent_coins()[..pending.prepared.sent_count as usize]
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
    ) -> Result<CoinHandoff<P>, WalletError> {
        // Either handoff is stated under the wallet's window: one asked for
        // under another is refused, finalised or pending.
        if uniqueness_window != self.uniqueness_window() {
            return Err(WalletError::CoinProofRejected);
        }
        if self.finalised_coin_index(code).is_some() {
            return self
                .coin_proof(code)
                .map(|proof| CoinHandoff::Proof(Box::new(proof)));
        }
        let pending = self.pending_coin(code)?.ok_or(WalletError::NotFinalised)?;
        if pending.prepared.uniqueness_window != uniqueness_window {
            return Err(WalletError::CoinProofRejected);
        }
        Ok(CoinHandoff::Pending(Box::new(pending)))
    }

    /// Check a [`RangeNonInclusionResponse`] proves the wallet's *next*
    /// nullifier unspent from the account's own anchor
    /// ([`AccountRecord::anchor`]) up to the response's root, which must be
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
        (uniqueness_window == self.uniqueness_window()
            && response.root == attested.root()
            && response.verify(
                &self.next_nullifier(),
                &self.state.record().anchor,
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
        self.state.record().commit(self.state_blind)
    }

    fn saved_account(&self) -> SavedAccount<P> {
        SavedAccount {
            revision: self.revision,
            publication_cursor: self.publication_cursor,
            publication_retries: self.publication_retries.clone(),
            index: self.index,
            state_blind: self.state_blind,
            state: self.state.record().clone(),
            ratcheted: self.ratcheted.clone(),
            id_accumulator: self.id_accumulator,
            network: self.network,
            addresses_issued: self.addresses_issued,
            lookahead_couriers: self.lookahead_couriers.clone(),
            contacts: self.contacts.clone(),
            pending: self.pending.clone(),
            attempt: self.attempt.clone(),
            finalisation: self.finalisation.clone(),
            incoming: self.incoming.clone(),
            proof: self.proof.clone(),
            history: self.history.clone(),
            received_coins: self.state.received_coins().to_vec(),
            sent_coins: self.state.sent_coins().to_vec(),
            withdrawals: self.withdrawals.clone(),
            app_data: self.app_data.clone(),
            lightning: self.lightning.clone(),
            notes: self.notes.clone(),
            noted_addresses: self.noted_addresses.clone(),
            kept_proofs: self.kept_proofs.clone(),
        }
    }

    /// The opaque application data kept with the wallet.
    pub fn app_data(&self) -> &[u8] {
        &self.app_data
    }

    /// Replace the application data, which the keyfile and the backup carry
    /// but the wallet never reads.
    pub fn set_app_data(&mut self, data: Vec<u8>) -> Result<(), WalletError> {
        if data.len() > MAX_APP_DATA_BYTES {
            return Err(WalletError::AppDataTooLarge);
        }
        self.app_data = data;
        Ok(())
    }

    /// Which copy of the wallet this is: 16 random bytes in the keyfile,
    /// made afresh by every creation, restore (from the words or a backup)
    /// and keyfile import ([`Self::renew_instance`]), and kept by every save
    /// and reload of the keyfile. Two tabs sharing one keyfile share it; a
    /// copy put in place of another, even of the same seed, has another.
    /// Front ends bind what they show to it. It is in no backup, and no part
    /// of the account or of anything signed or proved.
    pub fn instance(&self) -> [u8; 16] {
        self.instance
    }

    /// Make this a new copy of the wallet: a fresh [`Self::instance`], as an
    /// import of a keyfile gets before it is stored.
    pub fn renew_instance(&mut self) {
        self.instance = rand::make_rng::<StdRng>().random();
    }

    /// Serialise for keyfile storage.
    pub fn to_keyfile(&self) -> Vec<u8> {
        let persisted = Persisted {
            format: KEYFILE_FORMAT,
            seed: self.seed,
            entropy: self.entropy,
            instance: self.instance,
            account: self.saved_account(),
        };
        bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
            .expect("wallet serialises")
    }
}

impl Wallet {
    /// Parse a wallet from its keyfile bytes and validate its stored proof
    /// statements for consistency, with the mock prover under the window its
    /// account proof carries. Use [`crate::service::Network::check`] before
    /// using the wallet on a configured network.
    pub fn from_keyfile(bytes: &[u8]) -> Result<Self, WalletError> {
        Self::decode_keyfile(bytes).and_then(|p| {
            let prover = Mock {
                uniqueness_window: p.account.proof.uniqueness_window,
            };
            Self::build(p, prover)
        })
    }

    /// Whether `bytes` are a keyfile an older version of the wallet saved:
    /// they start with a format below [`KEYFILE_FORMAT`]. Such a keyfile
    /// holds nothing this version can spend, so a service may set it aside
    /// and start afresh; the current format, and anything that is no keyfile
    /// at all, are not older.
    pub fn keyfile_is_older(bytes: &[u8]) -> bool {
        glass_core::wire::decode_prefix::<u32>(bytes)
            .is_some_and(|(format, _)| format < KEYFILE_FORMAT)
    }
}

impl<P: AccountProver> Wallet<P> {
    fn decode_keyfile(bytes: &[u8]) -> Result<Persisted<P>, WalletError> {
        glass_core::wire::decode_exact::<Persisted<P>>(bytes)
            .filter(|p| p.format == KEYFILE_FORMAT)
            .ok_or(WalletError::BadKeyfile)
    }

    /// Parse a wallet from its keyfile bytes with `prover`, refusing one
    /// whose stored proofs do not verify under it or whose fields disagree.
    /// Use [`crate::service::Network::check`] before using the wallet on a
    /// configured network.
    pub fn from_keyfile_with_prover(bytes: &[u8], prover: P) -> Result<Self, WalletError> {
        Self::decode_keyfile(bytes).and_then(|p| Self::build(p, prover))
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
        state.instance = other.instance;
        state.revision = other.revision;
        state.publication_cursor = other.publication_cursor;
        state
            .publication_retries
            .clone_from(&other.publication_retries);
        state == *other
    }

    /// Whether this wallet is an earlier state of `later`: the same account,
    /// saved fewer times, with every ratchet, coin, address, transfer and
    /// restored routing window it records present in `later` too. The later
    /// state must preserve contact-card assignments and rotation progress,
    /// and hold every request a contact sent here, moved on at most: one
    /// open here open or settled there, one settled here settled there too.
    /// Its pending sigil, if any, must be ratcheted on there or still pending
    /// under the same key, as
    /// itself or re-signed at a newer anchor once it went stale. Two copies of
    /// one wallet that have each moved on are not, nor is a copy that signed a
    /// sigil under a key a later-saved copy has not signed under: replacing it
    /// would lose the only record of that sigil, without which the account
    /// can neither ratchet nor sign again.
    pub fn precedes(&self, later: &Self) -> bool {
        self.id_accumulator == later.id_accumulator
            && self.uniqueness_window() == later.uniqueness_window()
            && self.revision < later.revision
            && later.ratcheted.starts_with(&self.ratcheted)
            && later
                .state
                .received_coins()
                .starts_with(self.state.received_coins())
            && later
                .state
                .sent_coins()
                .starts_with(self.state.sent_coins())
            && self.addresses_issued <= later.addresses_issued
            && self.noted_addresses.is_subset(&later.noted_addresses)
            && self
                .lookahead_couriers
                .iter()
                .all(|(first, couriers)| later.lookahead_couriers.get(first) == Some(couriers))
            && self.history.len() <= later.history.len()
            && later.contacts.preserves_rotations(&self.contacts)
            && later.contacts.preserves_requests(&self.contacts)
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

    /// The secret behind [`Self::backup_key`]: it signs backup reads and
    /// uploads. Not to be logged or shown.
    pub fn backup_signing_key(&self) -> PrivateKey {
        IDSeed(self.seed).backup_key()
    }

    fn backup_plaintext(&self) -> Vec<u8> {
        let backup = Backup {
            format: KEYFILE_FORMAT,
            account: self.saved_account(),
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
    pub fn sign_backup(&self, origin: &str, previous: &Digest, backup: &[u8]) -> Signature {
        glass_core::backup::sign_backup(&self.backup_signing_key(), origin, previous, backup)
    }
}

impl Wallet {
    /// The secret key that names and reads the backup of the wallet
    /// `mnemonic` derives.
    pub fn backup_key_for(mnemonic: &Mnemonic) -> Result<PrivateKey, WalletError> {
        Ok(IDSeed(seed_of(entropy_of(mnemonic)?)).backup_key())
    }

    /// Restore the wallet `mnemonic` backed up in `backup`, decided by
    /// [`Mock`] under the window the backup's account proof carries; see
    /// [`Self::from_backup_with_prover`].
    pub fn from_backup(mnemonic: &Mnemonic, backup: &[u8]) -> Result<Self, WalletError> {
        Self::restore_with(mnemonic, backup, |window| Mock {
            uniqueness_window: window,
        })
    }
}

impl<P: AccountProver> Wallet<P> {
    /// Restore the wallet `mnemonic` backed up in `backup` with `prover`,
    /// refusing a backup whose proofs do not verify under it: the account the
    /// backup holds, with identity, keys and addresses derived from the seed
    /// and the backup's ID accumulator, checked as a keyfile is. Use
    /// [`crate::service::Network::check`] before using it on a configured
    /// network. It counts two more addresses issued than the backup does
    /// ([`RESTORE_LOOKAHEAD`]).
    pub fn from_backup_with_prover(
        mnemonic: &Mnemonic,
        backup: &[u8],
        prover: P,
    ) -> Result<Self, WalletError> {
        Self::restore_with(mnemonic, backup, |_| prover)
    }

    /// [`Self::from_backup_with_prover`] with the prover chosen from the
    /// window the backup's account proof carries.
    fn restore_with(
        mnemonic: &Mnemonic,
        backup: &[u8],
        prover: impl FnOnce(u32) -> P,
    ) -> Result<Self, WalletError> {
        let entropy = entropy_of(mnemonic)?;
        let mut wallet = Self::restore(seed_of(entropy), Some(entropy), backup, prover)?;
        // Lookahead addresses have no saved contact assignment. Snapshot
        // the wallet's advertised routes before a contact update can replace
        // them ahead of the first pull.
        let first = wallet.addresses_issued;
        let end = first
            .checked_add(RESTORE_LOOKAHEAD)
            .ok_or(WalletError::BadBackup)?;
        let mut couriers: Vec<_> = wallet
            .contacts
            .courier()
            .into_iter()
            .chain(wallet.contacts.list().iter().flat_map(|contact| {
                contact.courier.iter().chain(&contact.told).chain(
                    contact
                        .pending_rotation
                        .iter()
                        .flat_map(|rotation| &rotation.couriers),
                )
            }))
            .cloned()
            .collect();
        couriers.sort_unstable();
        couriers.dedup();
        if !couriers.is_empty() {
            wallet.lookahead_couriers.insert(first, couriers);
        }
        wallet.addresses_issued = end;
        wallet.contacts.set_all_due();
        Ok(wallet)
    }

    /// The wallet a backup by this wallet's seed holds: an earlier or later
    /// state of this one, or another account of the same seed.
    /// It takes this wallet's instance: it is read to be compared with this
    /// one, not put in its place.
    pub fn open_backup(&self, backup: &[u8]) -> Result<Self, WalletError> {
        let prover = self.prover.clone();
        Self::restore(self.seed, self.entropy, backup, |_| prover).map(|mut theirs| {
            theirs.instance = self.instance;
            theirs
        })
    }

    fn restore(
        seed: [u8; 32],
        entropy: Option<[u8; 16]>,
        backup: &[u8],
        prover: impl FnOnce(u32) -> P,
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
        let Some(backup) = glass_core::wire::decode_exact::<Backup<P>>(&plaintext)
            .filter(|b| b.format == KEYFILE_FORMAT)
        else {
            // It opened under this seed, so a wallet of this seed sealed it.
            // It is an older one only if its leading format number says so;
            // anything else this wallet does not read is not a backup it can
            // tell apart from another.
            return Err(match glass_core::wire::decode_prefix::<u32>(&plaintext) {
                Some((format, _)) if format < KEYFILE_FORMAT => WalletError::OlderBackup,
                _ => WalletError::BadBackup,
            });
        };
        let prover = prover(backup.account.proof.uniqueness_window);
        Self::build(
            Persisted {
                format: KEYFILE_FORMAT,
                seed,
                entropy,
                // A restore is a new copy of the wallet.
                instance: rand::make_rng::<StdRng>().random(),
                account: backup.account,
            },
            prover,
        )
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
        glass_core::wire::decode_exact(&bytes).ok_or(WalletError::BadCoinCode)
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
    /// ([`AccountProver::verify_coin`]).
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
    /// [`Wallet::withdrawal_claim`] for a payment that is no withdrawal.
    NotAWithdrawal,
    WithdrawalScriptTooLong,
    /// [`Wallet::set_app_data`] with more than [`MAX_APP_DATA_BYTES`].
    AppDataTooLarge,
}

impl std::fmt::Display for WalletError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalletError::IncomingFull => write!(
                f,
                "pending incoming queue is full; retry after candidates complete or expire"
            ),
            WalletError::BadKeyfile => write!(f, "keyfile is not a valid wallet"),
            WalletError::AppDataTooLarge => write!(
                f,
                "the app data is larger than {} KiB",
                MAX_APP_DATA_BYTES / 1024
            ),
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
        wallet_with_window(secret, B)
    }

    fn wallet_with_window(secret: u8, uniqueness_window: u32) -> Wallet {
        build_at_with_window(
            [secret; 32],
            secret as u128,
            StateRoot::genesis().digest(),
            uniqueness_window,
        )
    }

    /// A wallet loaded with a given prover keeps it, and a keyfile or backup
    /// whose proofs do not verify under it is refused.
    #[test]
    fn loading_with_a_prover_refuses_proofs_it_does_not_verify() {
        let wallet = wallet_with_window(41, B);
        let keyfile = wallet.to_keyfile();
        let same = Mock {
            uniqueness_window: B,
        };
        let other = Mock {
            uniqueness_window: B + 1,
        };
        let loaded = Wallet::from_keyfile_with_prover(&keyfile, same).unwrap();
        assert_eq!(loaded.prover(), &same);
        assert_eq!(loaded.to_keyfile(), keyfile);
        assert_eq!(
            Wallet::from_keyfile_with_prover(&keyfile, other).err(),
            Some(WalletError::BadKeyfile)
        );

        let mnemonic = Mnemonic::from_entropy(&[7; 16]).unwrap();
        let mut rng = rand::make_rng::<StdRng>();
        let made =
            Wallet::from_mnemonic_with_prover(&mut rng, &mnemonic, StateRoot::genesis(), same)
                .unwrap();
        let backup = made.seal_backup(&mut rng);
        assert!(Wallet::from_backup_with_prover(&mnemonic, &backup, same).is_ok());
        assert_eq!(
            Wallet::from_backup_with_prover(&mnemonic, &backup, other).err(),
            Some(WalletError::BadBackup)
        );
    }

    /// A prover that refuses genesis is an error, not a panic.
    #[test]
    fn a_prover_refusing_genesis_makes_no_wallet() {
        let zero = Mock {
            uniqueness_window: 0,
        };
        let mut rng = rand::make_rng::<StdRng>();
        assert!(matches!(
            Wallet::generate_at_with_prover(&mut rng, StateRoot::genesis(), zero),
            Err(WalletError::Relation(_))
        ));
        let mnemonic = Mnemonic::from_entropy(&[7; 16]).unwrap();
        assert!(matches!(
            Wallet::from_mnemonic_with_prover(&mut rng, &mnemonic, StateRoot::genesis(), zero),
            Err(WalletError::Relation(_))
        ));
    }

    /// The wallet keeps the blind each proved account comes back with, so
    /// its commitment opens to the state it saves.
    /// A payment unmade under a prover that reblinds each transition goes
    /// back to the blind the account before it opened with, so its
    /// commitment opens again and the next transition proves.
    #[test]
    fn an_unmade_payment_restores_the_blind_its_prover_returned() {
        let prover = glass_core::testing::Shim {
            mock: MOCK,
            rejects: false,
            reblind: true,
            rejects_coins: false,
            refuses_genesis: false,
        };
        let mut rng = rand::make_rng::<StdRng>();
        let mut w =
            Wallet::generate_at_with_prover(&mut rng, StateRoot::genesis(), prover).unwrap();
        w.mint(Value(10)).unwrap();
        let before = w.clone();
        w.send(wallet(2).address(), Value(3)).unwrap();
        assert_ne!(w.state_blind, before.state_blind);
        w.begin_payment(&before);
        assert_eq!(w.unmake_payment(), Some(vec![0]));
        assert_eq!(w.state_blind, before.state_blind);
        assert!(w.account().verify(&prover));
        w.send(wallet(2).address(), Value(3)).unwrap();
        assert!(w.account().verify(&prover));
    }

    /// A payment unmade as interrupted forgets the notes of its coins: the
    /// next payment, which can make a coin of the same identifier, sends
    /// none of them.
    #[test]
    fn an_unmade_payment_forgets_its_notes() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let before = w.clone();
        let coin = w.send(wallet(2).address(), Value(3)).unwrap();
        w.keep_note(coin.identifier, b"instructions".to_vec());
        w.begin_payment(&before);
        assert_eq!(w.unmake_payment(), Some(vec![0]));
        assert_eq!(w.note(&coin.identifier), None);
        let again = w.send(wallet(2).address(), Value(3)).unwrap();
        assert_eq!(again.identifier, coin.identifier);
        assert_eq!(w.note(&again.identifier), None);
    }

    /// Paying a contact's request marks its record paid; a payment unmade
    /// as interrupted puts the record back open, so it is not ignored.
    #[test]
    fn an_unmade_payment_reopens_the_requests_it_paid() {
        use crate::contacts::{Arrival, RequestState};
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let mut payee = wallet(2);
        payee.new_address();
        let request = payee
            .signed_request(Chain::Local, payee.addresses_issued() - 1, None, None, None)
            .unwrap();
        let hash = request.request_hash().unwrap();
        let arrival = Arrival {
            courier: "http://courier.test".into(),
            index: 0,
            entry: [1; 32],
            posted_at: 1,
        };
        assert!(
            w.contacts_mut()
                .take_request(&request, hash, 0, request.mailbox(), arrival)
        );
        let before = w.clone();
        w.send(request.opening.address(), Value(3)).unwrap();
        w.contacts_mut().paid(hash, 2);
        w.begin_payment(&before);
        assert_eq!(w.unmake_payment(), Some(vec![0]));
        assert_eq!(w.contacts().received(), before.contacts().received());
        assert_eq!(w.contacts().received()[0].state, RequestState::Open);
        assert!(!w.contacts().is_tombstoned(&hash, 0));
    }

    #[test]
    fn the_wallet_keeps_the_blind_its_prover_returns() {
        let prover = glass_core::testing::Shim {
            mock: MOCK,
            rejects: false,
            reblind: true,
            rejects_coins: false,
            refuses_genesis: false,
        };
        let mut rng = rand::make_rng::<StdRng>();
        let mut w =
            Wallet::generate_at_with_prover(&mut rng, StateRoot::genesis(), prover).unwrap();
        assert_eq!(w.proof.commitment, w.state.record().commit(w.state_blind));
        let genesis_blind = w.state_blind;
        w.update_ledger_state(w.state.record().ledger_state, &HistoryExtension::default())
            .unwrap();
        assert_eq!(w.state_blind, genesis_blind.wrapping_add(1));
        assert_eq!(w.proof.commitment, w.state.record().commit(w.state_blind));
        let reloaded = Wallet::from_keyfile_with_prover(&w.to_keyfile(), prover).unwrap();
        assert_eq!(reloaded.account().blind(), w.state_blind);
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
            self.finalise(range)
        }

        /// [`Wallet::finalise`] with the range `ranges` serves for the
        /// pending key from the account's anchor to the ledger state held.
        fn sign_on(&mut self, ranges: &impl Ranges) -> Result<Transaction, WalletError> {
            let range = ranges.range_as_of(self);
            self.finalise(range)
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
            self.ledger().config().consensus.uniqueness_window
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
    const MOCK: Mock = Mock {
        uniqueness_window: B,
    };

    /// The range an empty ledger serves for `w`'s next key from the genesis
    /// root: real evidence for a wallet still at the genesis root, which is
    /// where every test wallet starts.
    fn stand_in_range(w: &Wallet) -> RangeNonInclusionResponse {
        glass_core::archive::Archive::new_for_testing(w.uniqueness_window())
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
        w.ratchet(&publication, &attest(publication.root), &chain)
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
    ) -> HistoryExtension {
        archive
            .root_consistency_between(&w.ledger_state(), &publication.root)
            .unwrap()
            .proof
    }

    fn test_archive() -> glass_core::archive::Archive {
        glass_core::archive::Archive::new_for_testing(B)
    }

    /// A genesis wallet on `seed`, bound to `accumulator`. `build` re-derives
    /// the state's identity and key material, so this passes the genesis state
    /// through the same construction [`Wallet::generate_at`] uses.
    fn build_at(seed: [u8; 32], state_blind: u128, accumulator: Digest) -> Wallet {
        build_at_with_window(seed, state_blind, accumulator, B)
    }

    fn build_at_with_window(
        seed: [u8; 32],
        state_blind: u128,
        accumulator: Digest,
        uniqueness_window: u32,
    ) -> Wallet {
        let Account { state, proof, .. } = Mock { uniqueness_window }
            .genesis(
                IDSeed(seed).salt(),
                AccountRecord::genesis(
                    IDSeed(seed).identity(&accumulator),
                    IDSeed(seed)
                        .ephemeral_privkey(&accumulator, 0)
                        .derive_pubkey(),
                    IDSeed(seed)
                        .ephemeral_privkey(&accumulator, 1)
                        .derive_pubkey(),
                    StateRoot(accumulator),
                ),
                state_blind,
            )
            .unwrap();
        Wallet::build(
            Persisted {
                format: KEYFILE_FORMAT,
                seed,
                entropy: None,
                instance: [0; 16],
                account: SavedAccount {
                    revision: 0,
                    publication_cursor: 0,
                    publication_retries: BTreeMap::new(),
                    index: 0,
                    state_blind,
                    state,
                    id_accumulator: accumulator,
                    network: NetworkId::unbound(),
                    ratcheted: Vec::new(),
                    addresses_issued: 1,
                    lookahead_couriers: BTreeMap::new(),
                    contacts: Contacts::default(),
                    pending: None,
                    attempt: None,
                    finalisation: None,
                    incoming: Vec::new(),
                    proof,
                    history: Vec::new(),
                    received_coins: Vec::new(),
                    sent_coins: Vec::new(),
                    withdrawals: Vec::new(),
                    app_data: Vec::new(),
                    lightning: Vec::new(),
                    notes: BTreeMap::new(),
                    noted_addresses: BTreeSet::new(),
                    kept_proofs: Vec::new(),
                },
            },
            Mock { uniqueness_window },
        )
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
        w.sign_on(&archive).unwrap();
        w.count_revision();
        assert_ne!(
            Wallet::from_mnemonic(&mut rng, &words, StateRoot::genesis()).identity(),
            w.identity()
        );

        w.set_app_data(b"{\"v\":1}".to_vec()).unwrap();
        let backup = w.seal_backup(&mut rng);
        assert_ne!(backup, w.seal_backup(&mut rng), "a fresh nonce each time");
        assert_eq!(
            Wallet::from_backup(&words, &backup).unwrap().app_data(),
            b"{\"v\":1}"
        );
        assert_eq!(
            Wallet::from_keyfile(&w.to_keyfile()).unwrap().app_data(),
            b"{\"v\":1}"
        );
        // A restore collects two addresses beyond the backup's, and owes
        // every contact an update.
        let mut restored = w.clone();
        restored.addresses_issued += RESTORE_LOOKAHEAD;
        restored.contacts.set_all_due();
        let from_backup = Wallet::from_backup(&words, &backup).unwrap();
        // A copy of its own: the instance is the keyfile's, never the backup's.
        assert_ne!(from_backup.instance(), w.instance());
        restored.instance = from_backup.instance();
        assert_eq!(from_backup, restored);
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

    /// App data is bounded: a larger blob is refused, and so is a keyfile
    /// that carries one.
    #[test]
    fn app_data_is_bounded() {
        let mut w = wallet(1);
        assert_eq!(
            w.set_app_data(vec![0; MAX_APP_DATA_BYTES + 1]),
            Err(WalletError::AppDataTooLarge)
        );
        assert!(w.app_data().is_empty());
        w.set_app_data(vec![7; MAX_APP_DATA_BYTES]).unwrap();
        assert_eq!(Wallet::from_keyfile(&w.to_keyfile()).unwrap(), w);
        w.app_data.push(0);
        assert_eq!(
            Wallet::from_keyfile(&w.to_keyfile()),
            Err(WalletError::BadKeyfile)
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

    /// The instance names a copy of the wallet: every save and reload of its
    /// keyfile keeps it, and a creation, a restore and an import each make a
    /// fresh one, even of the same seed or the same file.
    #[test]
    fn the_instance_is_kept_by_saves_and_fresh_for_each_copy() {
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate(&mut rng);
        let words = w.mnemonic().unwrap();
        let instance = w.instance();
        assert_ne!(Wallet::generate(&mut rng).instance(), instance);
        w.new_address();
        w.count_revision();
        let saved = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(saved.instance(), instance, "a save keeps it");
        assert_eq!(saved, w);
        let restored = Wallet::from_backup(&words, &w.seal_backup(&mut rng)).unwrap();
        assert_eq!(restored.identity(), w.identity());
        assert_ne!(restored.instance(), instance, "a restore is another copy");
        let mut imported = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        imported.renew_instance();
        assert_ne!(
            imported.instance(),
            instance,
            "so is an import of the same file"
        );
        assert_eq!(
            Wallet::from_keyfile(&imported.to_keyfile())
                .unwrap()
                .instance(),
            imported.instance()
        );
        assert!(imported.same_backup_state(&w), "it changes nothing else");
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
    fn the_format_before_deployment_bound_payments_is_refused() {
        // The format 32 fixture, as the revision that hashes with SHA3-256
        // and has no deployment-bound payments wrote it. Not a real wallet.
        let bytes = include_bytes!("../tests/fixtures/pending-format32-no-sent.bin");
        assert!(Wallet::keyfile_is_older(bytes));
        assert_eq!(Wallet::from_keyfile(bytes), Err(WalletError::BadKeyfile));
    }

    #[test]
    fn a_format_39_keyfile_with_a_shared_card_is_refused_as_older() {
        // Format 39 as the revision before shared cards recorded their
        // courier wrote it: one card given with a payment, kept as a bare
        // index. Not a real wallet. Refused by its format, before its
        // contacts would fail to decode under the current layout.
        let bytes = include_bytes!("../tests/fixtures/format39-shared-card.bin");
        assert!(Wallet::keyfile_is_older(bytes));
        assert_eq!(Wallet::from_keyfile(bytes), Err(WalletError::BadKeyfile));
        // With its format rewritten to the current one it is no keyfile of
        // this version at all, which is not older.
        let mut current = bytes.to_vec();
        current[0] = KEYFILE_FORMAT as u8;
        assert!(!Wallet::keyfile_is_older(&current));
        assert_eq!(Wallet::from_keyfile(&current), Err(WalletError::BadKeyfile));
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

    /// A send the prover refuses leaves the wallet as it was, the coin taken
    /// back from the coins and their tree: the same send then proves and
    /// makes the same coin, and the same sent tree, as a wallet that never
    /// tried.
    #[test]
    fn a_refused_send_leaves_the_wallet_as_it_was() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let payee = wallet(2).address();
        let mut clean = w.clone();
        let proof = w.proof.clone();
        w.proof.ledger_state = StateRoot([9u8; 32]);
        let before = w.clone();
        assert_eq!(
            w.send(payee, Value(3)),
            Err(WalletError::Relation(RelationError::Violated(
                "account validity proof does not verify"
            )))
        );
        assert_eq!(w, before);
        w.proof = proof;
        assert_eq!(w.send(payee, Value(3)), clean.send(payee, Value(3)));
        assert_eq!(w, clean);
        assert_eq!(w.state.sent_opening(0, 1), clean.state.sent_opening(0, 1));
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
    /// rebuilt by replaying `AccountRecord::send` on the snapshot before it,
    /// checked to yield the same coins, and checked against the Σ the wallet
    /// itself kept for the ratchet. The first publication carries two coins, the spec's
    /// shape: several outgoing-coin transitions on one state, then one
    /// ratchet that finalises them all.
    #[test]
    fn a_wallet_satisfies_the_whole_relation_chain() {
        use glass_core::resource::id::IDSeed;

        let mut vrpc = glass_core::testing::range_vrpc();
        let filler = |n: u128| glass_core::testing::bundle(&[glass_core::testing::sigil(n)]);
        let root_now = |v: &glass_core::vrpc::FullVrpc| v.non_inclusion(Nullifier::RESERVED).root;

        vrpc.ingest_block(1, [filler(9_000_001)]);
        let root1 = root_now(&vrpc);

        let mut w = wallet(11);
        let salt = IDSeed(w.seed).salt();
        let blind = w.state_blind;
        let genesis_state = w.state.record().clone();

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
        let mut senders_coins = glass_core::ledger::accumulator::SentCoins::default();
        senders_coins.append(sent.outgoing_leaf());
        let coin_proof = glass_core::relations::coin::CoinProof {
            coin: sent,
            index: 0,
            opening:
                glass_core::ledger::accumulator::AppendOnlyAccumulator::get_inclusion_proof_as_of(
                    &senders_coins,
                    0,
                    1,
                )
                .unwrap(),
            sent_root: glass_core::claim::coin::SentCoinsRoot(senders_coins.get_root()),
            sent_count: 1,
            anchor: root1,
            uniqueness_window: B,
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
        let received_state = w.state.record().clone();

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
        assert_eq!(*w.state.record(), sent_more_state);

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
            )
            .unwrap();
        assert_eq!(
            handed_over,
            vec![
                sent.anchored(first_publication_root),
                sent_more.anchored(first_publication_root)
            ]
        );
        let first_ratcheted_state = w.state.record().clone();

        // --- relations 0, 4, 5, 3 --------------------------------------
        let absence = AccountState::new(genesis_state.clone(), Vec::new(), Vec::new())
            .expect("no coins")
            .received_absence(&incoming.identifier)
            .expect("not yet received");
        let account = MOCK.genesis(salt, genesis_state, blind).unwrap();
        let account = MOCK
            .receive(
                account,
                received_state,
                coin_proof,
                address_blind,
                absence,
                genesis_to_root1,
            )
            .unwrap();
        let account = MOCK.send(account, sent_state, sent).unwrap();
        let account = MOCK.send(account, sent_more_state, sent_more).unwrap();
        // --- relation PrepareSigil, then 2: the ratchet ------------------
        let first_prepared = MOCK
            .prepare_sigil(
                &account,
                blind,
                first_sigil,
                first_exclusion.root,
                &first_exclusion.range,
                &HistoryExtension::default(),
            )
            .unwrap();
        let account = MOCK
            .ratchet(
                account,
                first_ratcheted_state.clone(),
                blind,
                &first_prepared,
                &first_publication.inclusion,
                first_consistency.proof.clone(),
                first_consistency,
            )
            .unwrap();
        assert_eq!(account.state, *w.state.record());
        assert_eq!(account.proof.commitment, w.proof.commitment);
        assert_eq!(account.proof.ledger_state, w.proof.ledger_state);

        // --- relation 2: a ledger-state advance -------------------------
        vrpc.ingest_block(3, [filler(9_000_003)]);
        let root3 = root_now(&vrpc);
        let advance = vrpc
            .root_consistency_between(&w.ledger_state(), &root3)
            .expect("a real gap");
        w.update_ledger_state(root3, &advance.proof).unwrap();
        let advanced_state = w.state.record().clone();
        let account = MOCK
            .update_ledger(account, advanced_state, advance)
            .unwrap();
        assert_eq!(account.state, *w.state.record());
        assert_eq!(account.proof.commitment, w.commitment());
        assert_eq!(account.proof.ledger_state, root3);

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
        assert_eq!(*w.state.record(), sent_again_state);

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
        )
        .unwrap();

        let account = MOCK.send(account, sent_again_state, sent_again).unwrap();
        let second_prepared = MOCK
            .prepare_sigil(
                &account,
                blind,
                second_sigil,
                second_exclusion.root,
                &second_exclusion.range,
                &HistoryExtension::default(),
            )
            .unwrap();
        let account = MOCK
            .ratchet(
                account,
                w.state.record().clone(),
                blind,
                &second_prepared,
                &second_publication.inclusion,
                second_consistency.proof.clone(),
                second_consistency,
            )
            .unwrap();

        assert_eq!(account.state, *w.state.record());
        assert_eq!(account.proof.commitment, w.proof.commitment);
        assert_eq!(account.proof.ledger_state, w.proof.ledger_state);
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
        let before = w.state.record().clone();
        let exclusion = vrpc
            .range_non_inclusion(Nullifier::from(before.pubkey), &before.anchor)
            .expect("a real range within retention");

        // `prior` for the ratchet relation is the state *after* the coin was
        // added — what `AccountRecord::send` produces on its own, and what
        // the wallet's `finalise` signs.
        let recipient = wallet(4).address();
        let mut with_coin = before.clone();
        let expected_coin = with_coin.send(recipient, Value(3)).unwrap();

        let (coin, tx) = pay_on(&mut w, &vrpc, recipient, Value(3));
        assert_eq!(coin, expected_coin);
        let prior = w.account();
        assert_eq!(prior.state, with_coin);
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
            .ratchet(&publication, &attest(publication.root), &consistency)
            .unwrap();
        // What `finalise` hands back is the coin as it now sits in
        // `finalisedOutgoingCoins` — the transferable form, time set.
        assert_eq!(handed_over, vec![coin.anchored(publication.root)]);
        assert_eq!(w.finalised_count(), 1);
        assert_eq!(
            w.finalised_coins().collect::<Vec<_>>(),
            vec![handed_over[0]]
        );
        assert!(handed_over[0].is_finalised());
        assert!(!coin.is_finalised());

        // The prior held root 1; the publication root is a real advance from
        // it, so the relation takes the same consistency proof the wallet did.
        let advance = vrpc
            .root_consistency_between(&held, &publication.root)
            .unwrap();
        let prepared = MOCK
            .prepare_sigil(
                &prior,
                w.state_blind,
                sigil,
                exclusion.root,
                &exclusion.range,
                &HistoryExtension::default(),
            )
            .unwrap();
        let accepted = MOCK
            .ratchet(
                prior,
                w.state.record().clone(),
                w.state_blind,
                &prepared,
                &publication.inclusion,
                advance.proof.clone(),
                advance,
            )
            .unwrap();
        assert_eq!(accepted.state, *w.state.record());
        assert_eq!(w.state.record().anchor, w.state.record().ledger_state);
        assert_eq!(w.sent_coins(), &[coin]);
        assert_eq!(w.finalised_count(), 1);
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
        let mut finalised = w.state.record().clone();
        finalised.send(recipient, Value(3)).unwrap();

        let (_, tx) = pay(&mut w, recipient, Value(3));
        assert_eq!(tx.sigil.msg, finalised.commit(w.state_blind));
        // The sigil nullifies Σ's own key, the one it commits to — and the
        // wallet still holds Σ until the ratchet.
        assert_eq!(tx.sigil.pubkey, finalised.pubkey);
        assert!(w.ratchet_pending());
        assert_eq!(*w.state.record(), finalised);
        // Not the successor state, which the *next* sigil will commit to.
        land(&mut w, &mut test_archive(), 1, &tx);
        assert_ne!(tx.sigil.msg, w.state.record().commit(w.state_blind));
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
        let (spending, upcoming) = (w.state.record().pubkey, w.state.record().nullifier_pubkey);
        assert_ne!(spending, upcoming);

        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        // The key the sigil exposed is the one the state named `pubkey`; it
        // stays the state's key until the ratchet.
        assert_eq!(tx.sigil.nullifier(), Nullifier::from(spending));
        assert_eq!(w.last_nullifier(), Some(Nullifier::from(spending)));
        assert_eq!(w.state.record().pubkey, spending);
        // The ratchet shifts the schedule: the upcoming key moves to the
        // front, and a further key enters behind it.
        let mut archive = test_archive();
        land(&mut w, &mut archive, 1, &tx);
        assert_eq!(w.last_nullifier(), Some(Nullifier::from(spending)));
        assert_eq!(w.state.record().pubkey, upcoming);
        assert_ne!(w.state.record().nullifier_pubkey, upcoming);

        // The next finalisation exposes what is now `pubkey`, so each key is
        // named a full transition before the sigil that reveals it.
        let next = w.state.record().nullifier_pubkey;
        let (_, tx) = pay_on(&mut w, &archive, wallet(2).address(), Value(3));
        assert_eq!(tx.sigil.nullifier(), Nullifier::from(upcoming));
        land(&mut w, &mut archive, 2, &tx);
        assert_eq!(w.state.record().pubkey, next);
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
        let mut finalised = w.state.record().clone();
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
        assert_eq!(reloaded.state.record().ledger_state, root);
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
        assert_eq!(a.state.record().identity, a.identity());
        assert_eq!(
            a.address(),
            Address::open(&a.identity(), &IDSeed(seed).address_blind(0))
        );

        // Genesis-key stability: the accumulator is fixed at generate, so later
        // anchoring cannot move the nullifier under a wallet that has already
        // handed out its address.
        let mut w = Wallet::generate(&mut rng);
        let (nullifier, address, identity) = (w.next_nullifier(), w.address(), w.identity());
        w.set_ledger_state(root(9));
        w.update_ledger_state(
            root(9),
            &glass_core::ledger::accumulator::HistoryExtension::default(),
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
            mallory
                .state
                .receive(&coin, &IDSeed(bob.seed).address_blind(1)),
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
        let mut w = Wallet::generate_at_with_window(
            &mut rng,
            root1,
            ledger.config().consensus.uniqueness_window,
        );
        assert_eq!(w.state.record().ledger_state, root1);

        // A root that does not prove itself a successor is refused outright.
        assert_eq!(
            w.clone().update_ledger_state(
                StateRoot([9u8; 32]),
                &glass_core::ledger::accumulator::HistoryExtension::default()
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
                &glass_core::ledger::accumulator::HistoryExtension::default()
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
        let mut w = Wallet::generate_at_with_window(&mut rng, anchor, B);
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
            &glass_core::ledger::accumulator::HistoryExtension::default(),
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

    /// The relations read no signature: the wallet matches the signed sigil
    /// to the publication itself, at the ratchet and at every coin proof, so
    /// a sigil whose response scalar alone was altered is refused by both.
    #[test]
    fn a_sigil_with_a_bad_signature_is_refused_by_the_wallet() {
        use glass_core::testing::with_bad_response;

        let mut archive = test_archive();
        let (mut alice, bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(1, [glass_core::testing::bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        let chain = chain(&archive, &alice, &publication);

        let mut forged = alice.clone();
        let pending = forged.pending.as_mut().unwrap();
        pending.prepared.sigil = with_bad_response(pending.prepared.sigil);
        assert_eq!(
            forged.ratchet(&publication, &attest(publication.root), &chain),
            Err(WalletError::NotOurPublication)
        );

        alice
            .ratchet(&publication, &attest(publication.root), &chain)
            .unwrap();
        let code = CoinCode::new(&coin);
        assert!(alice.coin_proof(&code).is_ok());
        let finalisation = alice.finalisation.as_mut().unwrap();
        finalisation.prepared.sigil = with_bad_response(finalisation.prepared.sigil);
        assert_eq!(
            alice.coin_proof(&code),
            Err(WalletError::Relation(RelationError::Violated(
                "publication proof does not match the signed sigil"
            )))
        );
    }

    /// The keyfile of a wallet holding both a finalisation and a pending
    /// sigil, pinned by length and digest: it persists a prepared sigil, a
    /// publication, a consistency proof and an account proof.
    #[test]
    fn a_keyfile_with_a_pending_and_a_finalisation_is_pinned() {
        let mut archive = test_archive();
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        land(&mut w, &mut archive, 1, &tx);
        pay_on(&mut w, &archive, wallet(2).address(), Value(2));
        assert!(w.pending.is_some() && w.finalisation.is_some());
        let keyfile = w.to_keyfile();
        assert_eq!(
            (
                keyfile.len(),
                hex::encode(glass_core::hash::hash(
                    glass_core::hash::Untagged,
                    &[&keyfile]
                ))
            ),
            (
                8228,
                "8845bbe9a6f57f9ca28dee649190af0509c782d5f224da91e831d854397c6645".to_string()
            )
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
        let mut w = Wallet::generate_at_with_window(&mut rng, anchor, B);
        w.mint(Value(10)).unwrap();
        w.update_ledger_state(
            anchor,
            &glass_core::ledger::accumulator::HistoryExtension::default(),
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
                alice.state.record().hash(),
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

        const B: u32 = 3;
        let mut archive = Archive::new_for_testing(B);

        // Two filler blocks, then the spend lands in block 3 (ordinal 3).
        archive.ingest_block(1, [bundle(&[sigil(1)])]);
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        let (mut alice, mut bob) = (wallet_with_window(1, B), wallet_with_window(2, B));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(3, [bundle(&[tx.sigil])]);
        let code = CoinCode::new(&coin);

        // Unconfirmed, the coin has no time and cannot be proven.
        assert_eq!(alice.finalised_coin(&code), None);
        assert_eq!(alice.coin_proof(&code), Err(WalletError::NotFinalised));

        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        assert!(publication.verify(&tx.sigil.nullifier()));
        let finalised = alice
            .ratchet(
                &publication,
                &attest(publication.root),
                &chain(&archive, &alice, &publication),
            )
            .unwrap();
        let proof = alice.coin_proof(&code).unwrap();

        // The coin's time is the account's anchor, at the publication's
        // point; the coin it hands over, timed, is the finalised one.
        assert_eq!(proof.time(), alice.state.record().anchor);
        assert!(!proof.coin.is_finalised());
        assert_eq!(proof.anchor, alice.state.record().anchor);
        assert_eq!(proof.anchor, publication.root);
        // The statement is the sent coins the sigil committed to: the one
        // coin, finalised.
        assert_eq!(proof.sent_root, alice.state.record().sent_root());
        assert_eq!(proof.sent_count, 1);
        assert_eq!(proof.credited(), finalised[0]);
        assert_eq!(proof.ledger_state(), publication.root);

        // The receiver verifies the handoff string, checks the anchor against
        // the validator's signed root, then credits the coin.
        let wire: CoinProof = proof.to_string().parse().unwrap();
        assert_eq!(wire, proof);
        assert!(
            Mock {
                uniqueness_window: B
            }
            .verify_coin(&wire)
        );
        assert!(wire.anchor_is_attested(
            &attest(publication.root),
            &glass_core::ledger::accumulator::HistoryExtension::default()
        ));
        assert!(!wire.anchor_is_attested(
            &attest(StateRoot::genesis()),
            &glass_core::ledger::accumulator::HistoryExtension::default()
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
        let proof = alice.coin_proof(&inflated).unwrap();
        assert_eq!(proof.coin.amount, Value(3));
        // ...and a coin this account never finalised has no proof.
        let stranger = CoinCode {
            identifier: [0xab; 32],
            ..code
        };
        assert_eq!(alice.coin_proof(&stranger), Err(WalletError::NotFinalised));

        // Garbage does not parse.
        assert_eq!(
            "not hex".parse::<CoinProof>().err(),
            Some(glass_core::claim::coin::ParseCoinProofError)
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
        let (mut alice, bob) = (
            wallet_with_window(1, archive.window()),
            wallet_with_window(2, archive.window()),
        );
        alice.mint(Value(10)).unwrap();
        let (_coin, tx) = pay_on(&mut alice, &archive, bob.address(), Value(3));
        archive.ingest_block(1, [bundle(&[tx.sigil])]);
        // Two more blocks before the publication is fetched.
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        archive.ingest_block(3, [bundle(&[sigil(3)])]);

        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        assert_eq!(publication.inclusion.block.ordinal, 1);
        alice
            .ratchet(
                &publication,
                &attest(publication.root),
                &chain(&archive, &alice, &publication),
            )
            .unwrap();
        assert_eq!(alice.ledger_state(), publication.root);
        assert_eq!(alice.state.record().anchor, publication.root);

        // The next advance chains from that root.
        archive.ingest_block(4, [bundle(&[sigil(4)])]);
        let tip = archive.ledger().root();
        let consistency = archive
            .root_consistency_between(&alice.ledger_state(), &tip)
            .unwrap();
        alice.update_ledger_state(tip, &consistency.proof).unwrap();
        assert_eq!(alice.state.record().ledger_state, tip);
        // The coin is still provable from the root it was finalised at.
        alice.coin_proof(&CoinCode::new(&_coin)).unwrap();
    }

    /// A coin finalised by an earlier ratchet keeps that ratchet's root as
    /// its time; the account, finalised again since, proves it from its
    /// current anchor by chaining the two.
    #[test]
    fn an_older_coin_is_proven_from_a_later_anchor_by_consistency() {
        use glass_core::archive::Archive;
        use glass_core::testing::bundle;

        let mut archive = Archive::new_for_testing(2);
        let (mut alice, mut bob) = (
            wallet_with_window(1, archive.window()),
            wallet_with_window(2, archive.window()),
        );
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
            )
            .unwrap();
        let root2 = publication2.root;
        assert_ne!(root1, root2);
        assert_eq!(alice.state.record().anchor, root2);

        // The old coin is timed at the account's current anchor, root 2 — a
        // root containing its finalisation at root 1 — so its proof needs
        // nothing chained.
        assert_eq!(alice.finalised_coin(&old_code).unwrap().anchor, root2);
        let proof = alice.coin_proof(&old_code).unwrap();
        assert_eq!(proof.time(), root2);
        assert_eq!(proof.anchor, root2);
        // The old coin opens at its own index against the current two-coin
        // sent root, below the finalised count, and the proof carries both.
        assert_eq!(proof.sent_root, alice.state.record().sent_root());
        assert_eq!(proof.sent_count, 2);
        assert_eq!(proof.index, 0);
        assert!(
            Mock {
                uniqueness_window: archive.window()
            }
            .verify_coin(&proof)
        );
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
                &HistoryExtension::default(),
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
                &HistoryExtension::default(),
            ),
            Err(WalletError::PublicationRejected)
        );
        let someone_elses = archive.inclusion(sigil(1).nullifier()).unwrap();
        assert_eq!(
            w.ratchet(
                &someone_elses,
                &attest(someone_elses.root),
                &HistoryExtension::default(),
            ),
            Err(WalletError::PublicationRejected)
        );
        assert!(w.ratchet_pending());
        w.ratchet(
            &publication,
            &attest(publication.root),
            &chain(&archive, &w, &publication),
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
        let (mut alice, bob) = (
            wallet_with_window(1, archive.window()),
            wallet_with_window(2, archive.window()),
        );
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(1, [bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication,
                &attest(publication.root),
                &chain(&archive, &alice, &publication),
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
            alice.ratchet(&again, &attest(again.root), &HistoryExtension::default(),),
            Err(WalletError::AlreadyRatcheted)
        );
        assert_eq!(alice.ratcheted().len(), 1);
        assert_eq!(alice.state.record().anchor, publication.root);
        let code = CoinCode::new(&coin);
        assert_eq!(alice.coin_proof(&code).unwrap().anchor, publication.root);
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

        let mut persisted: Persisted<Mock> =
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
        let mut persisted: Persisted<Mock> =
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

    #[test]
    fn demo_mint_keeps_the_previous_proof_statement() {
        let mut w = wallet(1);
        let proof = w.proof.clone();
        w.mint(Value(10)).unwrap();
        assert_eq!(w.balance(), Value(10));
        assert_eq!(w.proof, proof);
        assert_ne!(w.proof.commitment, w.commitment());

        let mut reopened = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reopened.balance(), Value(10));
        assert_eq!(reopened.proof, proof);
        reopened.send(wallet(2).address(), Value(4)).unwrap();
        assert_eq!(reopened.balance(), Value(6));
        assert_eq!(reopened.proof.commitment, reopened.commitment());
        assert_eq!(reopened.proof.ledger_state, reopened.ledger_state());
    }

    /// A keyfile's fields have to agree with each other beyond the seed
    /// derivations: an unratcheted account's anchor is the root its ID binds,
    /// and a pending sigil is signed over the stored state.
    #[test]
    fn a_keyfile_whose_anchor_or_pending_sigil_disagrees_with_its_state_is_refused() {
        fn tampered(persisted: &Persisted<Mock>) -> Option<WalletError> {
            let bytes = bincode::serde::encode_to_vec(persisted, bincode::config::standard())
                .expect("serialises");
            Wallet::from_keyfile(&bytes).err()
        }

        // An ID bound to a root other than the account's anchor.
        let w = wallet(1);
        let mut persisted: Persisted<Mock> =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        assert_eq!(tampered(&persisted), None);
        persisted.account.id_accumulator = [7u8; 32];
        assert_eq!(tampered(&persisted), Some(WalletError::BadKeyfile));

        // A pending sigil that does not commit to the stored state.
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        w.send(wallet(2).address(), Value(1)).unwrap();
        w.sign().unwrap();
        let mut persisted: Persisted<Mock> =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        assert_eq!(tampered(&persisted), None);
        persisted.account.state.balance = Value(8);
        assert_eq!(tampered(&persisted), Some(WalletError::BadKeyfile));

        // A pending sigil prepared over other sent coins than the state's.
        let mut persisted: Persisted<Mock> =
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
        let mut persisted: Persisted<Mock> =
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

    #[test]
    fn reopening_checks_the_finalised_prefix_and_requires_its_record() {
        let mut wallet = wallet(1);
        let mut archive = test_archive();
        wallet.mint(Value(5)).unwrap();
        let (_, tx) = pay(&mut wallet, Address([2; 32]), Value(1));
        land(&mut wallet, &mut archive, 1, &tx);
        wallet.send(Address([3; 32]), Value(1)).unwrap();
        let bytes = wallet.to_keyfile();
        assert_eq!(Wallet::from_keyfile(&bytes).unwrap().finalised_count(), 1);
        for count in [Some(0), Some(2), None] {
            let mut saved: Persisted<Mock> = glass_core::wire::decode_exact(&bytes).unwrap();
            match count {
                Some(count) => {
                    saved
                        .account
                        .finalisation
                        .as_mut()
                        .unwrap()
                        .prepared
                        .sent_count = count
                }
                None => saved.account.finalisation = None,
            }
            let tampered = bincode::serde::encode_to_vec(&saved, bincode::config::standard())
                .expect("serialises");
            assert_eq!(
                Wallet::from_keyfile(&tampered).err(),
                Some(WalletError::BadKeyfile)
            );
        }
    }

    /// A publication with nothing pending is a bare ratchet: legal, finalises
    /// no coins, and moves the anchor like any other.
    #[test]
    fn a_bare_ratchet_finalises_nothing_and_moves_the_anchor() {
        let mut w = wallet(1);
        let before = w.state.record().clone();
        let tx = w.sign().unwrap();
        assert!(w.ratchet_pending());
        assert_eq!(*w.state.record(), before);
        assert!(w.ratchet_pending());

        let mut archive = test_archive();
        let publication = land(&mut w, &mut archive, 1, &tx);
        assert!(!w.ratchet_pending());
        assert_eq!(w.state.record().anchor, publication.root);
        assert!(w.sent_coins().is_empty());
        assert_eq!(w.finalised_count(), 0);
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
                &HistoryExtension::default(),
            ),
            Err(WalletError::UnchainableRoot)
        );
        let unrelated = archive
            .root_consistency_between(&StateRoot::genesis(), &root1)
            .unwrap();
        assert_eq!(
            w.ratchet(&publication, &attest(publication.root), &unrelated.proof,),
            Err(WalletError::UnchainableRoot)
        );
        assert!(w.ratchet_pending());
        // With it, finalised.
        let chain = archive
            .root_consistency_between(&root1, &publication.root)
            .unwrap();
        w.ratchet(&publication, &attest(publication.root), &chain.proof)
            .unwrap();
        assert_eq!(w.state.record().anchor, publication.root);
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
        let (mut alice, mut bob) = (
            wallet_with_window(1, archive.window()),
            wallet_with_window(2, archive.window()),
        );
        alice.mint(Value(10)).unwrap();
        alice.set_ledger_state(root1);
        bob.mint(Value(5)).unwrap();
        bob.set_ledger_state(root1);

        // Alice pays Bob and Bob finalises a payment of his own, so Bob has
        // a publication pending when Alice's coin proof reaches him.
        let (coin, tx_a) = pay_on(&mut alice, &archive, bob.address(), Value(3));
        let (_, tx_b) = pay_on(&mut bob, &archive, alice.address(), Value(1));
        let frozen = bob.state.record().clone();
        assert!(bob.ratchet_pending());
        assert_eq!(*bob.state.record(), frozen);

        archive.ingest_block(2, [bundle(&[tx_a.sigil, tx_b.sigil])]);
        let publication_a = archive.inclusion(tx_a.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication_a,
                &attest(publication_a.root),
                &chain(&archive, &alice, &publication_a),
            )
            .unwrap();
        let proof = alice.coin_proof(&CoinCode::new(&coin)).unwrap();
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
        assert_eq!(*bob.state.record(), frozen);
        assert_eq!(bob.ledger_state(), root1);

        // Ratcheted on, the account moves again: it is anchored at its own
        // block, which is the coin's time, so the coin needs no chain.
        let publication_b = archive.inclusion(tx_b.sigil.nullifier()).unwrap();
        bob.ratchet(&publication_b, &attest(publication_b.root), &advance.proof)
            .unwrap();
        assert_eq!(bob.state.record().anchor, publication_b.root);
        assert_eq!(bob.state.record().anchor, proof.time());
        bob.receive_proof(&proof, &HistoryExtension::default())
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
        let (mut alice, mut bob, mut carol) = (
            wallet_with_window(1, archive.window()),
            wallet_with_window(2, archive.window()),
            wallet_with_window(3, archive.window()),
        );
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(2, [bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication,
                &attest(publication.root),
                &chain(&archive, &alice, &publication),
            )
            .unwrap();
        let root2 = publication.root;
        let proof = alice.coin_proof(&CoinCode::new(&coin)).unwrap();

        // Bob holds root 1, before the coin's time: the identity chains
        // nothing, and the forward proof moves him onto the coin's time.
        bob.set_ledger_state(root1);
        assert_eq!(
            bob.receive_proof(
                &proof,
                &glass_core::ledger::accumulator::HistoryExtension::default()
            ),
            Err(WalletError::UnchainableRoot)
        );
        let forward = archive.root_consistency_between(&root1, &root2).unwrap();
        bob.receive_proof(&proof, &forward.proof).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.state.record().ledger_state, root2);

        // Carol is cold: the coin's time is her first root, taken on trust.
        let (coin_c, tx_c) = pay_on(&mut alice, &archive, carol.address(), Value(2));
        archive.ingest_block(3, [bundle(&[tx_c.sigil])]);
        let publication_c = archive.inclusion(tx_c.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication_c,
                &attest(publication_c.root),
                &chain(&archive, &alice, &publication_c),
            )
            .unwrap();
        let proof_c = alice.coin_proof(&CoinCode::new(&coin_c)).unwrap();
        assert_eq!(carol.ledger_state(), StateRoot::genesis());
        let from_genesis = archive
            .root_consistency_between(&StateRoot::genesis(), &publication_c.root)
            .unwrap();
        carol.receive_proof(&proof_c, &from_genesis.proof).unwrap();
        assert_eq!(carol.balance(), Value(2));
        assert_eq!(carol.state.record().ledger_state, publication_c.root);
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
        let (mut alice, mut bob) = (
            wallet_with_window(1, archive.window()),
            wallet_with_window(2, archive.window()),
        );
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        archive.ingest_block(1, [bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication,
                &attest(publication.root),
                &chain(&archive, &alice, &publication),
            )
            .unwrap();
        let root1 = publication.root;
        let proof = alice.coin_proof(&CoinCode::new(&coin)).unwrap();

        // Bob is ahead of the coin's time.
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        let root2 = archive.ledger().root();
        bob.set_ledger_state(root2);
        assert_eq!(
            bob.receive_proof(
                &proof,
                &glass_core::ledger::accumulator::HistoryExtension::default()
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
        let mut wrong_window = proof.clone();
        wrong_window.uniqueness_window += 1;
        assert_eq!(
            bob.receive_proof(&wrong_window, &right.proof),
            Err(WalletError::CoinProofRejected)
        );
        assert_eq!(bob.balance(), Value(0));
        assert_eq!(bob.ledger_state(), root2);
        bob.receive_proof(&proof, &right.proof).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.state.record().ledger_state, root2);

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
        let mut carol = wallet_with_window(3, archive.window());
        let (coin_c, tx_c) = pay_on(&mut alice, &archive, carol.address(), Value(2));
        archive.ingest_block(3, [bundle(&[tx_c.sigil])]);
        let publication_c = archive.inclusion(tx_c.sigil.nullifier()).unwrap();
        alice
            .ratchet(
                &publication_c,
                &attest(publication_c.root),
                &chain(&archive, &alice, &publication_c),
            )
            .unwrap();
        let proof_c = alice.coin_proof(&CoinCode::new(&coin_c)).unwrap();
        carol.set_ledger_state(publication_c.root);
        carol
            .receive_proof(
                &proof_c,
                &glass_core::ledger::accumulator::HistoryExtension::default(),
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
        assert!(pending.verify(&MOCK));
        assert_eq!(
            alice.handoff(&code, B + 1),
            Err(WalletError::CoinProofRejected)
        );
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
            .complete(publication.clone(), publication.root, chain.clone(), &MOCK)
            .unwrap();
        assert!(alice.ratchet_pending());
        bob.set_ledger_state(publication.root);
        bob.receive_proof(&proof, &HistoryExtension::default())
            .unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert!(
            bob.incoming().is_empty(),
            "the proof settles the pending coin"
        );

        // Alice's ratchet produces the same proof, from her finalisation.
        alice
            .ratchet(&publication, &attest(publication.root), &chain)
            .unwrap();
        assert_eq!(alice.coin_proof(&code).unwrap(), proof);
        assert!(matches!(
            alice.handoff(&code, B),
            Ok(CoinHandoff::Proof(ref p)) if **p == proof
        ));
        // Another window is refused finalised as it was pending.
        assert_eq!(
            alice.handoff(&code, B + 1),
            Err(WalletError::CoinProofRejected)
        );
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
        assert!(!inflated.verify(&MOCK));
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
        let mut persisted: Persisted<Mock> =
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
        assert!(
            bob.receive_pending_with_note(old.clone(), None, Some(b"first".to_vec()), None)
                .unwrap()
        );
        assert!(
            bob.receive_pending_with_note(
                replacement.clone(),
                None,
                Some(b"replacement".to_vec()),
                None
            )
            .unwrap()
        );
        assert!(!bob.receive_pending(old.clone(), None).unwrap());
        let mut bob = Wallet::from_keyfile(&bob.to_keyfile()).unwrap();
        assert_eq!(bob.incoming().len(), 2);
        // Two candidates, one coin: it would bring its amount once.
        assert_eq!(bob.pending_at(bob.address()), Value(3));
        assert_eq!(bob.note(&coin.identifier), Some(b"first".as_slice()));
        bob.drop_incoming_coin(&old);
        assert_eq!(bob.note(&coin.identifier), Some(b"replacement".as_slice()));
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
            .complete(publication.clone(), publication.root, chain, &MOCK)
            .unwrap();
        bob.set_ledger_state(publication.root);
        bob.receive_proof(&proof, &HistoryExtension::default())
            .unwrap();
        assert!(bob.incoming().is_empty());
        assert_eq!(bob.balance(), Value(3));
    }

    /// A coin to the address its note derives is kept only at a mailbox
    /// that takes such coins, under the exact note that opens it; the
    /// mailbox's index and the note are kept with it and checked again on
    /// every reload; and its proof, handed over later with no note,
    /// inherits them and is credited with that note.
    #[test]
    fn a_note_derived_coin_opens_under_its_note_at_an_opted_in_mailbox() {
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        bob.new_address();
        let note = b"what the service needs".to_vec();
        let derived = Address::of_note(&bob.identity(), &note);
        assert!(bob.index_of_address(derived).is_none());
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, derived, Value(3));
        alice.set_receipt(glass_core::testing::test_publisher().receipt(&tx.sigil));
        let pending = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();
        let refused = Err(WalletError::Balance(BalanceError::WrongRecipient));
        // No mailbox takes it before one is opted in.
        assert_eq!(
            bob.receive_pending_with_note(pending.clone(), None, Some(note.clone()), Some(1)),
            refused
        );
        bob.accept_noted_at(1).unwrap();
        assert!(bob.accept_noted_at(2).is_err());
        let mut other = note.clone();
        other[0] ^= 1;
        for (note, at) in [
            (Some(other), Some(1)),
            (None, Some(1)),
            (Some(note.clone()), Some(0)),
            (Some(note.clone()), None),
        ] {
            assert_eq!(
                bob.receive_pending_with_note(pending.clone(), None, note, at),
                refused
            );
        }
        assert!(
            bob.receive_pending_with_note(pending.clone(), None, Some(note.clone()), Some(1))
                .unwrap()
        );
        assert_eq!(bob.incoming()[0].noted(), Some((1, note.as_slice())));
        // It counts toward no issued address's pending total.
        assert_eq!(bob.pending_at(bob.address_at(1)), Value(0));
        assert_eq!(bob.pending_at(derived), Value(3));

        // Reloaded, it opens again; a keyfile whose kept note, or mailbox,
        // no longer opens it is refused, as is an opt-in of an unissued
        // address.
        let mut bob = Wallet::from_keyfile(&bob.to_keyfile()).unwrap();
        assert!(bob.accepts_noted_at(1));
        assert_eq!(bob.note(&coin.identifier), Some(note.as_slice()));
        let persisted =
            || -> Persisted<Mock> { glass_core::wire::decode_exact(&bob.to_keyfile()).unwrap() };
        let mut changed_note = persisted();
        changed_note.account.incoming[0].note.as_mut().unwrap()[0] ^= 1;
        let mut changed_index = persisted();
        changed_index.account.incoming[0].noted_at = Some(0);
        let mut not_opted_in = persisted();
        not_opted_in.account.noted_addresses.clear();
        let mut unissued = persisted();
        unissued.account.noted_addresses.insert(2);
        for keyfile in [changed_note, changed_index, not_opted_in, unissued] {
            assert_eq!(
                Wallet::from_keyfile(&glass_core::wire::encode(&keyfile)).err(),
                Some(WalletError::BadKeyfile)
            );
        }

        // Its proof, with no note of its own, inherits the kept candidate's.
        let mut archive = test_archive();
        archive.ingest_block(1, [glass_core::testing::bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        let chain = archive
            .root_consistency_between(&pending.prepared.end, &publication.root)
            .unwrap()
            .proof;
        let proof = pending
            .complete(publication.clone(), publication.root, chain, &MOCK)
            .unwrap();
        bob.set_ledger_state(publication.root);
        // A note that does not open it is not its note: the kept one is.
        let mut wrong = note.clone();
        wrong[1] ^= 1;
        bob.receive_proof_with_note(
            &proof,
            &MmrConsistencyProof::identity(),
            Some(wrong),
            Some(1),
        )
        .unwrap();
        assert!(bob.incoming().is_empty());
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.history()[0].counterparty, derived);
        let bob = Wallet::from_keyfile(&bob.to_keyfile()).unwrap();
        assert_eq!(bob.note(&coin.identifier), Some(note.as_slice()));
        assert!(bob.derived_from_note(bob.history()[0].counterparty, &note));
    }

    /// A coin is note-derived only when the address it pays is the one its
    /// kept note derives: held pending, and after a reload. A coin with a
    /// note to an issued address is not, and is never taken as note-derived:
    /// handed over with a mailbox's index for its note, it is refused, as a
    /// keyfile holding one so is.
    #[test]
    fn only_a_coin_to_the_address_its_note_derives_is_note_derived() {
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        bob.new_address();
        bob.accept_noted_at(1).unwrap();
        let note = b"instructions".to_vec();
        alice.mint(Value(10)).unwrap();
        let derived = alice
            .send(Address::of_note(&bob.identity(), &note), Value(3))
            .unwrap();
        let plain = alice.send(bob.address(), Value(2)).unwrap();
        let tx = alice.sign().unwrap();
        alice.set_receipt(glass_core::testing::test_publisher().receipt(&tx.sigil));
        let pending = |coin| alice.pending_coin(&CoinCode::new(coin)).unwrap().unwrap();
        // A coin to issued address 0, under a note at opted-in mailbox 1, or
        // at its own.
        for at in [Some(1), Some(0)] {
            assert_eq!(
                bob.receive_pending_with_note(pending(&plain), None, Some(note.clone()), at),
                Err(WalletError::Balance(BalanceError::WrongRecipient))
            );
        }
        assert!(
            bob.receive_pending_with_note(pending(&derived), None, Some(note.clone()), Some(1))
                .unwrap()
        );
        assert!(
            bob.receive_pending_with_note(pending(&plain), None, Some(note.clone()), None)
                .unwrap()
        );
        assert_eq!(bob.note(&plain.identifier), Some(note.as_slice()));
        let derived_from_note = |bob: &Wallet| {
            bob.incoming()
                .iter()
                .map(|i| {
                    let note = bob.note(&i.pending.coin.identifier).unwrap();
                    (
                        i.pending.coin.identifier,
                        bob.derived_from_note(i.pending.coin.recipient, note),
                    )
                })
                .collect::<Vec<_>>()
        };
        let expected = vec![(derived.identifier, true), (plain.identifier, false)];
        assert_eq!(derived_from_note(&bob), expected);
        let bob = Wallet::from_keyfile(&bob.to_keyfile()).unwrap();
        assert_eq!(derived_from_note(&bob), expected);
        // A keyfile keeping the issued address's coin under a mailbox's
        // index is refused.
        let mut persisted: Persisted<Mock> =
            glass_core::wire::decode_exact(&bob.to_keyfile()).unwrap();
        persisted.account.incoming[1].noted_at = Some(1);
        assert_eq!(
            Wallet::from_keyfile(&glass_core::wire::encode(&persisted)).err(),
            Some(WalletError::BadKeyfile)
        );
    }

    /// Whether a coin to an address with a note would be taken as
    /// note-derived at a mailbox: only at an opted-in mailbox of this
    /// account, for the address that exact note derives.
    #[test]
    fn a_noted_coin_is_taken_only_where_and_as_its_note_derives() {
        let mut bob = wallet(2);
        bob.new_address();
        let note = b"n";
        let derived = Address::of_note(&bob.identity(), note);
        assert!(!bob.takes_noted(bob.opening_at(1).mailbox(), derived, note));
        bob.accept_noted_at(1).unwrap();
        assert!(bob.takes_noted(bob.opening_at(1).mailbox(), derived, note));
        assert!(!bob.takes_noted(bob.opening_at(1).mailbox(), derived, b"m"));
        assert!(!bob.takes_noted(bob.opening_at(0).mailbox(), derived, note));
        assert!(!bob.takes_noted(bob.opening_at(2).mailbox(), derived, note));
        assert!(!bob.takes_noted(bob.opening_at(1).mailbox(), bob.address_at(1), note));
        let other = wallet(3);
        assert!(!bob.takes_noted(
            bob.opening_at(1).mailbox(),
            Address::of_note(&other.identity(), note),
            note
        ));
    }

    /// A proof of a note-derived coin with no kept candidate is credited
    /// only under the note that opens it at a mailbox that takes such
    /// coins: not with no note, nor with another one.
    #[test]
    fn a_note_derived_proof_needs_the_note_that_opens_it() {
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        bob.accept_noted_at(0).unwrap();
        let note = b"n".to_vec();
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(
            &mut alice,
            Address::of_note(&bob.identity(), &note),
            Value(3),
        );
        alice.set_receipt(glass_core::testing::test_publisher().receipt(&tx.sigil));
        let pending = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();
        let mut archive = test_archive();
        archive.ingest_block(1, [glass_core::testing::bundle(&[tx.sigil])]);
        let publication = archive.inclusion(tx.sigil.nullifier()).unwrap();
        let chain = archive
            .root_consistency_between(&pending.prepared.end, &publication.root)
            .unwrap()
            .proof;
        let proof = pending
            .complete(publication.clone(), publication.root, chain, &MOCK)
            .unwrap();
        bob.set_ledger_state(publication.root);
        let tie = MmrConsistencyProof::identity();
        let refused = Err(WalletError::Balance(BalanceError::WrongRecipient));
        assert_eq!(bob.receive_proof(&proof, &tie), refused);
        assert_eq!(
            bob.receive_proof_with_note(&proof, &tie, Some(b"m".to_vec()), Some(0)),
            refused
        );
        assert_eq!(
            bob.receive_proof_with_note(&proof, &tie, Some(note.clone()), None),
            refused
        );
        bob.receive_proof_with_note(&proof, &tie, Some(note.clone()), Some(0))
            .unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.note(&coin.identifier), Some(note.as_slice()));
    }

    /// A request opts in to note-derived coins under this account's
    /// identity, only for an address whose mailbox takes them; a re-signed
    /// one keeps the identity.
    #[test]
    fn a_noted_request_carries_the_identity_at_an_opted_in_address_only() {
        let mut w = wallet(1);
        w.new_address();
        assert!(
            w.signed_noted_request(Chain::Local, 1, None, None, None)
                .is_err()
        );
        w.accept_noted_at(1).unwrap();
        let request = w
            .signed_noted_request(Chain::Local, 1, None, Some(Value(5)), None)
            .unwrap();
        assert_eq!(request.identity, Some(w.identity()));
        request.verify_for(Chain::Local, w.network()).unwrap();
        let again = w
            .sign_request(
                1,
                PaymentRequest {
                    amount: Some(Value(6)),
                    ..request.clone()
                },
            )
            .unwrap();
        assert_eq!(again.identity, Some(w.identity()));
        assert!(
            w.sign_request(
                0,
                PaymentRequest {
                    opening: w.opening_at(0),
                    ..request.clone()
                }
            )
            .is_err()
        );
        assert!(
            w.sign_request(
                1,
                PaymentRequest {
                    identity: Some([0; 32]),
                    ..request.clone()
                }
            )
            .is_err()
        );
        assert_eq!(
            w.signed_request(Chain::Local, 1, None, None, None)
                .unwrap()
                .identity,
            None
        );
    }

    /// The proofs a wallet keeps for a note are bounded: the newest
    /// [`KEPT_PROOFS`], one per coin, never one of a coin credited or of
    /// another window; a credit forgets the coin's. They survive a reload
    /// and are in the backup, and a keyfile holding a copy, one over the
    /// bound, one of a credited coin or one that does not verify is refused.
    #[test]
    fn kept_proofs_are_bounded_survive_reload_and_are_refused_when_doctored() {
        let mut archive = test_archive();
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        let elsewhere = wallet(3).address();
        alice.mint(Value(100)).unwrap();
        let mut coins: Vec<_> = (0..=KEPT_PROOFS)
            .map(|_| alice.send(elsewhere, Value(1)).unwrap())
            .collect();
        coins.push(alice.send(bob.address(), Value(5)).unwrap());
        let tx = alice.sign().unwrap();
        alice.set_receipt(glass_core::testing::test_publisher().receipt(&tx.sigil));
        let pending = alice
            .pending_coin(&CoinCode::new(coins.last().unwrap()))
            .unwrap()
            .unwrap();
        let publication = land(&mut alice, &mut archive, 1, &tx);
        let proofs: Vec<CoinProof> = coins
            .iter()
            .map(|coin| alice.coin_proof(&CoinCode::new(coin)).unwrap())
            .collect();
        let (others, own) = proofs.split_at(KEPT_PROOFS + 1);
        let own = &own[0];
        for proof in others {
            assert!(bob.keep_proof(proof.clone()));
        }
        // The oldest gave way; a copy, and one of another window, are not kept.
        assert_eq!(bob.kept_proofs(), &others[1..]);
        assert!(!bob.keep_proof(others[KEPT_PROOFS].clone()));
        let mut other_window = own.clone();
        other_window.uniqueness_window += 1;
        assert!(!bob.keep_proof(other_window));
        // A takeover never evicts: the set is full.
        let mut taken = bob.clone();
        assert!(!taken.take_over_proof(others[0].clone()));
        assert!(taken.drop_kept_proof(&others[1].coin.identifier));
        assert!(taken.take_over_proof(others[0].clone()));

        // Reloaded and restored, the set is the same.
        let reloaded = Wallet::from_keyfile(&bob.to_keyfile()).unwrap();
        assert_eq!(reloaded.kept_proofs(), bob.kept_proofs());
        let backup = bob.seal_backup(&mut rand::make_rng());
        assert_eq!(
            bob.open_backup(&backup).unwrap().kept_proofs(),
            bob.kept_proofs()
        );

        // A proof of a coin then credited is forgotten, and not kept again.
        bob.drop_kept_proof(&others[1].coin.identifier);
        assert!(bob.keep_proof(own.clone()));
        assert_eq!(bob.kept_proof_for(&pending).as_ref(), Some(own));
        // A candidate of a coin with a kept proof is held through a drop,
        // and goes with the next one once the proof is gone.
        assert!(bob.receive_pending(pending.clone(), None).unwrap());
        assert!(bob.drop_incoming(&pending.prepared.sigil).is_empty());
        assert!(!bob.drop_incoming_coin(&pending));
        assert_eq!(bob.incoming().len(), 1);
        assert!(bob.drop_kept_proof(&own.coin.identifier));
        assert_eq!(bob.drop_incoming(&pending.prepared.sigil).len(), 1);
        assert!(bob.keep_proof(own.clone()));
        bob.set_ledger_state(publication.root);
        bob.receive_proof(own, &MmrConsistencyProof::identity())
            .unwrap();
        assert_eq!(bob.balance(), Value(5));
        assert!(bob.kept_proof_for(&pending).is_none());
        assert_eq!(bob.kept_proofs().len(), KEPT_PROOFS - 1);
        assert!(!bob.keep_proof(own.clone()));

        let persisted =
            || -> Persisted<Mock> { glass_core::wire::decode_exact(&bob.to_keyfile()).unwrap() };
        let mut copy = persisted();
        let first = copy.account.kept_proofs[0].clone();
        copy.account.kept_proofs.push(first);
        let mut over = persisted();
        over.account.kept_proofs.push(others[0].clone());
        over.account.kept_proofs.push(others[1].clone());
        let mut credited = persisted();
        credited.account.kept_proofs.push(own.clone());
        let mut unverified = persisted();
        unverified.account.kept_proofs[0].uniqueness_window += 1;
        // The bound itself is within reach: one more than it is not.
        let mut at_bound = persisted();
        at_bound.account.kept_proofs.push(others[0].clone());
        assert!(Wallet::from_keyfile(&glass_core::wire::encode(&at_bound)).is_ok());
        for (case, keyfile) in [
            ("a copy", copy),
            ("over the bound", over),
            ("a credited coin", credited),
            ("another window", unverified),
        ] {
            assert_eq!(
                Wallet::from_keyfile(&glass_core::wire::encode(&keyfile)).err(),
                Some(WalletError::BadKeyfile),
                "{case}"
            );
        }
    }

    /// A proof that comes with no note takes the note every pending
    /// candidate of its coin agrees on, whichever finalisation of the sender
    /// it is from: one from a later finalisation, under a longer root, takes
    /// it too. Candidates that disagree (another note, or none) give it no
    /// note.
    #[test]
    fn a_proof_takes_the_note_its_candidates_agree_on_across_finalisations() {
        let mut archive = test_archive();
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        alice.set_receipt(glass_core::testing::test_publisher().receipt(&tx.sigil));
        let pending = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();
        land(&mut alice, &mut archive, 1, &tx);
        let (_, tx) = pay_on(&mut alice, &archive, wallet(3).address(), Value(1));
        land(&mut alice, &mut archive, 2, &tx);
        let later = alice.coin_proof(&CoinCode::new(&coin)).unwrap();
        assert_ne!(later.sent_count, pending.prepared.sent_count);
        let note = b"the refund request".to_vec();
        let candidate = |note: Option<&[u8]>| IncomingCoin {
            pending: pending.clone(),
            note: note.map(<[u8]>::to_vec),
            noted_at: None,
            posted_at: None,
        };
        bob.incoming = vec![candidate(Some(&note))];
        assert_eq!(bob.candidate_note(&later), Some(note.clone()));
        bob.incoming = vec![candidate(Some(&note)), candidate(Some(&note))];
        assert_eq!(bob.candidate_note(&later), Some(note.clone()));
        bob.incoming = vec![candidate(Some(&note)), candidate(Some(b"another"))];
        assert_eq!(bob.candidate_note(&later), None);
        bob.incoming = vec![candidate(Some(&note)), candidate(None)];
        assert_eq!(bob.candidate_note(&later), None);
        // A candidate at the proof's own finalisation decides before any at
        // another: its note, or its lack of one, is the proof's.
        let own = |note: Option<&[u8]>| {
            let mut own = candidate(note);
            own.pending.prepared.sent_root = later.sent_root;
            own.pending.prepared.sent_count = later.sent_count;
            own
        };
        bob.incoming = vec![candidate(None), own(Some(&note))];
        assert_eq!(bob.candidate_note(&later), Some(note.clone()));
        bob.incoming = vec![candidate(Some(&note)), own(None)];
        assert_eq!(bob.candidate_note(&later), None);
        // The same coin elsewhere in the sender's coins is another coin.
        let mut elsewhere = later.clone();
        elsewhere.index += 1;
        bob.incoming = vec![candidate(Some(&note))];
        assert_eq!(bob.candidate_note(&elsewhere), None);
    }

    /// The same candidate held with no note takes the note a duplicate of it
    /// brings, and keeps its own against another; nothing else changes.
    #[test]
    fn a_duplicate_handoff_gives_its_note_to_the_same_candidate_held_without_one() {
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        alice.set_receipt(glass_core::testing::test_publisher().receipt(&tx.sigil));
        let pending = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();
        assert!(bob.receive_pending(pending.clone(), Some(7)).unwrap());
        assert!(!bob.receive_pending(pending.clone(), None).unwrap());
        assert!(
            bob.receive_pending_with_note(pending.clone(), None, Some(b"first".to_vec()), None)
                .unwrap()
        );
        assert!(
            !bob.receive_pending_with_note(pending.clone(), None, Some(b"second".to_vec()), None)
                .unwrap()
        );
        assert_eq!(bob.incoming().len(), 1);
        assert_eq!(bob.incoming()[0].note.as_deref(), Some(&b"first"[..]));
        assert_eq!(bob.incoming()[0].posted_at, Some(7));
        let bob = Wallet::from_keyfile(&bob.to_keyfile()).unwrap();
        assert_eq!(bob.note(&coin.identifier), Some(&b"first"[..]));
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
        let mut persisted: Persisted<Mock> =
            glass_core::wire::decode_exact(&bob.to_keyfile()).unwrap();
        persisted.account.incoming.push(IncomingCoin {
            pending: next.clone(),
            posted_at: None,
            note: None,
            noted_at: None,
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
        assert_eq!(w.state.record().ledger_state, root1);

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
                &glass_core::ledger::accumulator::HistoryExtension::default()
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
        assert_eq!(w.state.record().ledger_state, root3);
        // An unchanged root needs only the identity.
        w.update_ledger_state(
            root3,
            &glass_core::ledger::accumulator::HistoryExtension::default(),
        )
        .unwrap();
        assert_eq!(w.state.record().ledger_state, root3);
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
}
