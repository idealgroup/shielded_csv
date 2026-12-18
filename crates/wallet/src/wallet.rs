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
//! bound to a ledger — fixed once at [`Wallet::generate`] and never moved:
//!
//! - the **identity** ([`IDSeed::identity`]), the account id
//!   `H_ID(ledger ‖ nf(genesis key) ‖ C_0)`, `C_0` the commitment to the
//!   genesis MAC key, which the committed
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
//! The ID's ledger is the **ledger** ([`LedgerRef`]) at creation, whose
//! signed [`StateRoot`] digest the key schedule binds — the history tree,
//! the one append-only, consistency-provable commitment every node shape
//! signs (see [`Wallet::generate_at`]). Because it is a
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
//! [`AccountRecord`] is persisted as a bincode keyfile, with the coins and
//! finalisations behind its trees, but nothing secret in it is *only* there:
//! keys, the salt and address blinds all re-derive from the seed plus the two
//! counters, so a seed-plus-counter recovery restores them.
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
//! # MAC keys and a contested sigil
//!
//! Each key index has a MAC key beside its Schnorr key ([`ID::mac_key`]),
//! derived from the seed: the sigil carries its tag, and the account's key
//! slots commit to it (`docs/shielded-csv-sigil-mac.md` §3). The sigil
//! commits to the account's core, which Exclude and Disprove leave as it is,
//! so while it is pending the wallet may still run those two: when entries
//! under its nullifier landed before it, [`Wallet::contest_step`] gives the
//! Disprove and Exclude steps that bring the excluded point up to it, and
//! [`Wallet::contest`] runs them and prepares the same sigil again (§7).
//!
//! # Anchor
//!
//! The account's anchor ([`AccountRecord::anchor`]) is the ledger through
//! which its current key is proven unpublished: a ratchet sets it to the
//! ledger the sigil was published in, and an Exclude step
//! ([`Wallet::exclude`]) moves it over blocks proven free of the key. It is
//! where a lifetime non-inclusion range for the key starts
//! ([`Wallet::verify_lifetime_uniqueness`]). Catching the account up — the
//! anchor and the ledger state moved to a newer ledger — is an Exclude step;
//! there is no other ledger update.
//!
//! # Sending, finalising, and ratcheting
//!
//! The wallet follows the account transitions one at a time.
//! [`Wallet::send`] is a Send: it debits the balance and appends the coin,
//! with fillers in the Send's other slots, to the pending tree, signing
//! nothing. Any number of sends accumulate on the current state.
//! [`Wallet::finalise`] then prepares the caught-up state (the prepare
//! proof, [`Prepared`]) and signs the one sigil that publishes it — every
//! pending coin included. [`Wallet::ratchet`] (the CLI's `ratchet`) takes up
//! its publication: the pending tree becomes a finalisation of the account,
//! the account moves to the ledger the sigil was published in, and the key
//! schedule rotates. Until then, every transition on the state — `send`,
//! `finalise`, receiving a coin, an Exclude step — is refused
//! ([`WalletError::PublicationPending`]): the pending sigil commits to a
//! fixed state, and the next state's anchor is the ledger it lands in, so
//! nothing can be built on top of it before it is ratcheted on. Ratcheting
//! records the key the sigil exposed ([`Wallet::ratcheted`]), so no
//! publication is ratcheted on twice ([`WalletError::AlreadyRatcheted`]).
//!
//! # Handoffs
//!
//! Once the publisher's receipt is held, every coin the pending sigil
//! finalises can be handed over at once as a [`PendingCoin`]
//! ([`Wallet::pending_coin`]): the prepare proof, the coin's opening in the
//! pending tree it states, the signed sigil and the receipt. The payee
//! verifies it, and completes the coin itself once the sigil lands, from
//! the publication proof alone; the sender need not be online, nor ratchet
//! first. A coin of a finalisation the account has ratcheted on is handed
//! over by [`Wallet::coin_proof`]: a prepare proof of that finalisation,
//! made on demand from the account's finalisations, and the coin's opening;
//! the wallet keeps no proof for it.
//!
//! On the receiving side, [`Wallet::receive_pending`] keeps a verified
//! pending coin ([`Wallet::incoming`]) until its sigil lands, and
//! [`Wallet::receive_proof`] credits a coin — completed from a pending coin
//! or handed over whole — merging its time into this wallet's ledger state
//! in the direction the caller proves ([`relations::Chain`]). A coin is one payment by
//! its ID, which the account's received set records, so it is credited once
//! whatever time it is handed over with.

use std::collections::{BTreeMap, BTreeSet};

use bip39::Mnemonic;
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305,
    aead::{Aead, Payload},
};
use rand::{RngExt, rngs::StdRng};

use crate::contacts::{Card, ContactId, Contacts, Contacts47, Contacts48, ReceivedRequest};
use crate::request::{Chain, PaymentRequest, RequestError, is_courier_url};
use serde::{Deserialize, Serialize};

use glass_core::account::{
    AccountRecord, AccountState, BalanceError, ExcludedPoint, Finalisation, Mode,
};
use glass_core::claim::coin::{Coin, Received};
use glass_core::claim::coin::{CoinHandoff, CoinId, PendingCoin};
use glass_core::claim::sigil::list::{Entry, ListBlock, segment, tag};
use glass_core::claim::sigil::{
    AccountStateCommitment, Nullifier, Receipt, Sigil, Signature, sigil_digest,
};
use glass_core::claim::withdrawal::{WithdrawalClaim, WithdrawalOpening, withdrawal_key};
use glass_core::hash::Digest;
use glass_core::ledger::{HistoricalNonInclusion, LedgerRef, StateRoot};
use glass_core::parameters::{
    Consensus, DISPROVE_ENTRIES, NetworkId, SEND_SLOTS, UNIQUENESS_WINDOW,
};
use glass_core::relations::landing::Landing;
use glass_core::relations::prepare::{Form, PrepareStatement, PrepareWitness, Prepared};
use glass_core::relations::state_transition::{
    Account, AccountValidityProof,
    deposit::DepositCoin,
    disprove::{Disproof, Fold, Own},
    exclude::Exclusion,
};
use glass_core::relations::{self, AccountProver, Mock, RelationError};
use glass_core::resource::id::{
    Address, ID, IDSeed, MailboxId, MailboxOpening, PrivateKey, PublicKey,
};
use glass_core::resource::value::Value;
use glass_core::transaction::{Transaction, TxProof};
use glass_core::validator::AttestedRoot;
use glass_core::vrpc::{CandidateExpiryResponse, ListResponse, RangeNonInclusionResponse};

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
    /// The ledger the account's ID is bound to: the ledger at creation (the
    /// network's genesis when none is supplied). Fixed at generation, never
    /// changed: the identity binds it and the key schedule its signed root
    /// ([`Self::id_accumulator`]).
    id_ledger: LedgerRef,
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
    /// Boxed: a wallet is copied into many of the service's futures, which a
    /// test holds on its thread's stack.
    pending: Option<Box<Pending<P>>>,
    /// The payment a `pay` is making, from the save that holds its coins
    /// until that `pay` has returned: what a wallet opened with it still
    /// here goes by ([`PaymentAttempt`]).
    attempt: Option<PaymentAttempt<P>>,
    /// Coins handed to this wallet pending their sigil's publication
    /// ([`Self::receive_pending`]), oldest first, until each is credited,
    /// its sigil can no longer land, or its payment fails
    /// ([`Self::fail_incoming_coin`]).
    incoming: Vec<IncomingCoin<P>>,
    /// The coins of payments that failed: their sigil landed, but not as the
    /// first valid entry under its nullifier after the point their prepare
    /// proof excluded to ([`Self::fail_incoming_coin`]). Oldest first, one a
    /// coin, at most [`INCOMING_KEPT`].
    failed_incoming: Vec<CoinCode>,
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
    /// Completed coins a mailbox that takes note-derived coins refused
    /// for want of the note that opens them, verified and kept, oldest
    /// first, until a pending handoff of the same coin brings that note
    /// ([`Self::keep_proof`]). At most [`KEPT_PROOFS`] of them, one per coin.
    kept_proofs: Vec<SentCoin<P>>,
    /// The escrow accounts this wallet tipped unregistered handles through
    /// ([`Escrow`]), oldest first.
    escrows: Vec<Escrow<P>>,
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
    /// Which of this wallet's addresses it handed a names service, and for
    /// which X account ([`NamedRange`]): what labels a payment received at
    /// one as a tip.
    named: Vec<NamedRange>,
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
            .field("id_ledger", &self.id_ledger)
            .field("index", &self.index)
            .field("revision", &self.revision)
            .field("pending", &self.pending)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// The format [`Persisted`] and [`Backup`] are written in.
/// [`Wallet::from_keyfile`] and [`Wallet::from_backup`] refuse any other.
// Format 44 keyfiles and backups lack format 45's tip records, so they no
// longer decode and are refused as older.
// Format 45 adds the escrow accounts the wallet tipped unregistered X
// handles through, one per tip, each with its tip's coin and, while a
// take-back runs, the escrow account without its seed ([`Escrow`]); a count
// of the escrow accounts opened across all handles (the next escrow's
// epoch) and the coins of its take-back sweeps that lost
// ([`Wallet::lost_sweeps`]), both kept apart from the records; the bundles
// it keeps for registered handles ([`TipPayee`]); the handle a sent
// payment tipped ([`Transfer::tip`]) and the tip list it belongs to
// ([`crate::history::TipBatch`]); the bundles a top-up issued that no
// accepted upload named yet ([`PendingUpload`]), with the X account it was
// built for; each escrow's refund address ([`Escrow::refund`]); and which
// of its addresses it handed a names service, for which account
// ([`NamedRange`]).
// Format 46 keeps, with each withdrawal, the address and key of the bridge it
// was made for ([`Withdrawal::bridge`], [`Withdrawal::bridge_key`]), neither
// of which the wallet has pinned in its network settings.
// Format 47 holds state under consensus version 24: each received coin
// records its kind (sent or deposit), which fixes the ID its received set
// holds; publications name nullifiers by digest and a publisher as optional.
// Format 48 adds the contacts removed: each mailbox each was given (its
// cards, and the address of each request sent it with that request's hash),
// each with the couriers it is still collected at. A request's record may
// name a removed contact.
// Format 56 holds an account's append-tree frontiers as open or full
// (consensus version 29).
// Format 55 holds sigils and list entries with a 16-byte tag.
// Format 54 holds sigils anchored by their anchor's leaf count, 8 bytes,
// in place of its 32-byte root (consensus version 28).
// Format 53 keeps the coins of failed incoming payments
// (`Wallet::failed_incoming`), without their proofs or sigils.
// Format 52 keeps a pending sigil's receipt in its sequencing mode's form
// (`Receipt`: the L1 publisher's BIP340 signature or the validator's service
// signature).
// Format 51 holds the MAC-authenticated account (`docs/shielded-csv-sigil-mac.md`
// §3): the record's core, excluded point `(q, anchor, x)`, mode and key
// slots `(nf_cur, c_cur, next_slot)`; a pending sigil with its tag `t` and a
// prepare proof stating its entry, sigil anchor, excluded point and form;
// and coins carrying a landing in place of a publication. The MAC keys are
// derived from the seed and not stored. A new network: formats before 51
// are refused, with no migration.
// Format 50 holds proofs that carry their proof system: a binary saves its
// wallet under its network's prover (`glass_morps::network::NetworkProver`).
// Format 49 keeps the requests introductions carried that the wallet paid,
// once each introduction is dismissed as settled: the introducer's card
// mailbox, the signed request, and when it was first posted and paid
// ([`crate::contacts::PaidIntroduced`]), the payment that paid each signed
// request, and the contact whose card key authenticated each coin's handoff
// ([`crate::contacts::Contacts::payer`]).
// Format 41 adds the keyfile's instance ([`Wallet::instance`]), which a
// restore or an import makes afresh, so a copy put in place of another of the
// same seed is told apart from it, and the requests dismissed with an
// introduction, by its card and their hashes.
// Format 44 adds the payer-approved routing fee cap to Lightning payments.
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
// Format 43 holds state under consensus version 23: the account record with
// its pending and finalisation trees, every coin sent (fillers included)
// and the finalisations in place of prepared sigils, coin proofs and
// publications; every commitment, identifier and root changed. It keeps
// format 42's notes, note-taking mailboxes and Lightning payments; the
// coins a mailbox refused for want of their note are kept as sent coins,
// not coin proofs.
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

const KEYFILE_FORMAT: u32 = 56;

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

/// A finalisation awaiting its ratchet: the prepare proof
/// [`Wallet::finalise`] made of the caught-up state, and the sigil it
/// signed over that state, so that the ratchet and every pending coin need
/// only its publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct Pending<P: AccountProver = Mock> {
    pub prepared: Prepared<P>,
    /// The sigil `prepared` names, signed by the current key.
    pub sigil: Sigil,
    /// The receipt for the sigil, once it was admitted (the publisher's under
    /// L1 sequencing, the validator's under validator sequencing): its
    /// promise that the sigil will be ingested. Handed to each payee with
    /// its pending coin.
    pub receipt: Option<Receipt>,
}

/// The next step the pending sigil's watcher takes
/// ([`Wallet::contest_step`], `docs/shielded-csv-sigil-mac.md` §7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContestStep {
    /// Nothing: the sigil has not landed, or landed first on the excluded
    /// point its prepare proof states.
    Idle,
    /// Exclude through the block at ordinal `through`: the anchor moves to
    /// the ledger that block is the newest of.
    Exclude { through: u64 },
    /// This Disprove step.
    Disprove(Disproof),
    /// Prepare the pending sigil again, at its own sigil anchor.
    Prepare,
}

/// A [`ContestStep`] with what running it takes ([`Wallet::contest`]).
pub enum Contest<'a> {
    Exclude {
        to: LedgerRef,
        tiles: &'a [HistoricalNonInclusion],
        chain: relations::Chain,
    },
    Disprove(&'a Disproof),
    Prepare,
}

/// The sigil entry a prepare proof states, if it states one.
fn pending_entry_of<P: AccountProver>(prepared: &Prepared<P>) -> Option<Entry> {
    match prepared.statement {
        PrepareStatement::Sigil { entry, .. } => Some(entry),
        PrepareStatement::Finalised(_) => None,
    }
}

/// The payment a `pay` or a `withdraw` is making, saved with its coins and
/// dropped once that call has returned, whatever it returned. A wallet opened with one still
/// here was stopped part-way (the process killed, a browser tab closed), and
/// nobody was told how the payment stood.
///
/// If no sigil was signed since, nothing binds the account to the coins and
/// they are unmade ([`Wallet::unmake_payment`]): the account goes back to the
/// state and proof kept here, so paying again pays once; a withdrawal's
/// opening and token go with its coin, and a tip's escrow record with its.
/// Once a sigil is signed the payment stands, and the next `pay` or
/// `withdraw` is refused once, naming it.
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
    /// The escrow records before it, when it changed them (a tip into escrow
    /// opens one, and may drop a closed one to make room): put back whole if
    /// it is unmade. The count of escrow accounts opened is not put back, so
    /// no epoch is used twice.
    escrows: Option<Vec<Escrow<P>>>,
}

/// The longest intent a sent payment may be made under
/// ([`Transfer::intent`]), in bytes.
pub const INTENT_ID_BYTES: usize = 128;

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
    /// The address of the bridge the coin was made for: the network's
    /// `withdraw` when it was made. The claim, with its opening and any
    /// withdrawal token, is handed to this bridge and asked after there,
    /// whatever bridge the wallet is configured with later.
    pub bridge: String,
    /// The key of that bridge, as its status gave it before the coin was
    /// made. Every acknowledgement of this withdrawal's claim is checked
    /// against it, whatever key the bridge reports later.
    pub bridge_key: PublicKey,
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
    /// Maximum routing fee approved in whole sats, reserved with the recipient amount.
    pub fee_cap_sats: u64,
    /// What the Lightning payee receives.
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
            fee_cap_sats: self.fee_cap_sats,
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
/// The longest kept bundle, encoded: the longest a names service hands out.
pub const PAYEE_REQUEST_BYTES: usize = crate::names::MAX_BUNDLE_BYTES;
/// The longest X user id kept with one.
pub const PAYEE_USER_ID_BYTES: usize = 32;

/// Whether `id` reads as an X account's numeric id, as a names service
/// names one: 1 to [`PAYEE_USER_ID_BYTES`] ASCII digits, so it shows as
/// itself wherever it is printed.
pub(crate) fn is_x_id(id: &str) -> bool {
    (1..=PAYEE_USER_ID_BYTES).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

/// The longest names service origin a keyfile keeps with an escrow or a
/// pending upload.
pub(crate) const NAMES_ORIGIN_CHARS: usize = 256;

/// Whether `origin` is a names service origin as the wallet keeps one: its
/// own [`crate::names::service_origin`], within [`NAMES_ORIGIN_CHARS`].
fn is_origin(origin: &str) -> bool {
    origin.len() <= NAMES_ORIGIN_CHARS
        && crate::names::service_origin(origin).as_deref() == Some(origin)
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
    /// The bundle ([`crate::names::sign_bundle`]): a payment request with
    /// `key`'s signature over it.
    pub request: String,
    /// Legacy keyfiles may keep a shared address. Resolving the handle
    /// replaces such a bundle before the wallet can tip it again.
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
#[serde(bound = "")]
pub struct Escrow<P: AccountProver = Mock> {
    /// The handle, normalised ([`crate::names::normalise_handle`]).
    pub handle: String,
    pub epoch: u32,
    /// The escrow account's address: the tip's counterparty in the history.
    pub address: Address,
    /// The courier the tip's request named (the service's), to which its
    /// payment delivered the coin as any payment does.
    pub courier: String,
    /// The origin of the names service the tip was escrowed for
    /// ([`crate::names::service_origin`]), whose status named the courier
    /// and expiry: the only service the escrow's secret is ever handed to.
    /// While another is configured, the tip stays landing, nothing is sent
    /// ([`crate::service::TipChange::OtherService`]), and it can still be
    /// taken back.
    pub names: String,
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
    /// The tip's coin as its sender hands it over, under a prepare proof of
    /// its finalisation, kept from the ratchet that finalised it: what the
    /// service credits the account from, and what a take-back credits its
    /// own copy from, neither depending on the courier. Dropped once the
    /// account is closed.
    pub proof: Option<SentCoin<P>>,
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
    /// The X account (its numeric id) the batch was built for: its bundles
    /// are signed by that account's name key, and a top-up for another
    /// account never uploads them.
    pub(crate) account: String,
    /// The origin of the names service the batch was built for
    /// ([`crate::names::service_origin`]), whose upload hint it names: a
    /// top-up at another service passes it over, as one for another account
    /// does, so its addresses never reach a second service.
    pub(crate) names: String,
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

/// What an address of this wallet's was handed a names service for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NamedUse {
    /// Uploaded in a bundle for the account: a payment to it is a tip a
    /// sender paid the account's handle directly.
    Bundle,
    /// Named by a claim of the account's escrowed tips: a payment to it is
    /// a claimed tip's payout.
    Claim,
}

/// A run of this wallet's address indexes, `start..end`, handed a names
/// service for the X account `account` (its numeric id), each in the role
/// `used`: recorded in the save that issues them, before any is sent, so a
/// payment received at one is labelled as the tip it is after a reload or
/// a restore from a backup ([`Wallet::named_use`]). Display only: it
/// decides nothing about what the wallet accepts or spends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedRange {
    pub account: String,
    pub used: NamedUse,
    pub start: u32,
    pub end: u32,
}

/// The most address indexes a wallet keeps labelled ([`NamedRange`]),
/// across every range: past it the lowest go first, and the payments to
/// them are no longer labelled.
pub const NAMED_KEPT: u32 = 4_000;
/// The most ranges a wallet keeps ([`NamedRange`]); the lowest go first.
pub const NAMED_RANGES_KEPT: usize = 1_000;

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
#[serde(bound(serialize = "C: Serialize", deserialize = "C: Deserialize<'de>"))]
struct Persisted<P: AccountProver, C = Contacts> {
    /// Always [`KEYFILE_FORMAT`].
    format: u32,
    seed: [u8; 32],
    /// The BIP39 entropy the seed derives from.
    entropy: Option<[u8; 16]>,
    /// [`Wallet::instance`]: the keyfile's, not the backup's.
    instance: [u8; 16],
    account: SavedAccount<P, C>,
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
/// cannot re-derive. Every key it names — the nullifiers' digests — still
/// derives from `(seed, id_ledger, index)`
/// ([`Wallet::rotate_keys`]), so what is *recoverable* from a seed is
/// unchanged; carrying the struct just keeps one field list instead of two as
/// the state grows its finalisation half.
#[derive(Serialize, Deserialize)]
#[serde(bound(serialize = "C: Serialize", deserialize = "C: Deserialize<'de>"))]
struct SavedAccount<P: AccountProver, C = Contacts> {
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
    /// The ledger the account's ID is bound to. *Is* the account's
    /// identity, with the seed: losing it would derive a different account.
    id_ledger: LedgerRef,
    /// The identity of the network the account was made on, whose ledger
    /// `id_ledger` is ([`Wallet::network`]).
    network: NetworkId,
    /// How many diversified addresses have been issued. The blinds re-derive
    /// from the seed, so the counter suffices to reconstruct the addresses.
    addresses_issued: u32,
    /// The saved courier routes for each restored lookahead window, keyed by
    /// the window's first address index. Retained across later restores.
    lookahead_couriers: BTreeMap<u32, Vec<String>>,
    /// The contacts, the public card, and the records of requests contacts
    /// sent with the tombstones settled ones leave.
    contacts: C,
    /// The finalisation awaiting its ratchet (see [`Wallet`]).
    pending: Option<Box<Pending<P>>>,
    /// The payment a `pay` is making (see [`Wallet`]).
    attempt: Option<PaymentAttempt<P>>,
    /// Coins pending their sigil's publication.
    incoming: Vec<IncomingCoin<P>>,
    /// The coins of failed incoming payments.
    failed_incoming: Vec<CoinCode>,
    /// The state's validity proof.
    proof: AccountValidityProof<P>,
    history: Vec<Transfer>,
    /// The plaintext coins and finalisations behind the record's trees: the
    /// [`AccountState`]'s, its trees rebuilt on load ([`Wallet::build`]).
    received_coins: Vec<Received>,
    /// A Send's unused slots are saved as their seeds alone
    /// ([`saved_sent`]).
    #[serde(with = "saved_sent")]
    sent_coins: Vec<Coin>,
    finalisations: Vec<Finalisation>,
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
    /// Completed coins refused for want of their note, kept until it comes
    /// ([`Wallet::keep_proof`]).
    kept_proofs: Vec<SentCoin<P>>,
    /// The escrow accounts tips to unregistered handles went to.
    escrows: Vec<Escrow<P>>,
    /// How many escrow accounts the wallet has opened.
    escrows_opened: u32,
    /// The coins of this wallet's take-back sweeps that lost.
    lost_sweeps: Vec<CoinId>,
    /// The bundles kept for registered handles this wallet tipped.
    payees: Vec<TipPayee>,
    /// The bundles a top-up issued that no accepted upload named yet.
    upload_pending: Option<PendingUpload>,
    /// The addresses handed a names service, by account.
    named: Vec<NamedRange>,
}

/// The sent coins as a keyfile and a backup hold them. A Send fills the
/// slots its payments leave with fillers ([`Coin::filler`]), which differ
/// from one another only in their seeds, so a filler is saved as its seed
/// and read back as the filler of that seed. A standalone payment then
/// keeps one whole coin and fifteen seeds, under two fifths of sixteen
/// whole coins. Any other coin is saved whole, so the list read is the list
/// written.
mod saved_sent {
    use glass_core::claim::coin::Coin;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    enum Saved {
        Coin(Coin),
        Filler([u8; 32]),
    }

    fn filler(seed: [u8; 32]) -> Coin {
        Coin {
            seed,
            ..Coin::filler()
        }
    }

    pub fn serialize<S: Serializer>(coins: &[Coin], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(coins.iter().map(|coin| {
            if *coin == filler(coin.seed) {
                Saved::Filler(coin.seed)
            } else {
                Saved::Coin(*coin)
            }
        }))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Coin>, D::Error> {
        Ok(Vec::<Saved>::deserialize(deserializer)?
            .into_iter()
            .map(|saved| match saved {
                Saved::Coin(coin) => coin,
                Saved::Filler(seed) => filler(seed),
            })
            .collect())
    }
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
        Self::generate_at(rng, LedgerRef::genesis_of(&NetworkId::unbound()))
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
    pub fn from_mnemonic(rng: &mut StdRng, mnemonic: &Mnemonic, ledger: LedgerRef) -> Self {
        Self::from_mnemonic_with_window(rng, mnemonic, ledger, UNIQUENESS_WINDOW)
    }

    /// As [`Self::from_mnemonic`], with the account proof made under the
    /// verifier's configured consensus window `uniqueness_window`, which must
    /// be the window of the network the wallet is restored on. The caller
    /// authenticates `ledger` as for [`Self::generate_at`].
    ///
    /// # Panics
    ///
    /// Panics when `uniqueness_window` is zero, or when `mnemonic` is not 12
    /// words.
    pub fn from_mnemonic_with_window(
        rng: &mut StdRng,
        mnemonic: &Mnemonic,
        ledger: LedgerRef,
        uniqueness_window: u32,
    ) -> Self {
        Self::from_mnemonic_with_prover(rng, mnemonic, ledger, Mock { uniqueness_window })
            .expect("Genesis holds under a positive window")
    }

    /// A **warm** wallet: as [`Self::generate`], but with its ID bound to
    /// `ledger` — the best ledger the device knows, cached from a prior sync
    /// or fetched now.
    ///
    /// The ID binds the ledger (the history tree): it is append-only, so the
    /// bound ledger stays provable as a prefix of any later signed root by a
    /// consistency proof, and every node shape signs its root.
    ///
    /// The account's `ledger_state` and `anchor` are `ledger` too — the
    /// Genesis constraint. The caller must therefore have verified `ledger`
    /// (e.g. checked the validator's signature over [`StateRoot::of`] it):
    /// from here every newer ledger has to prove itself an append-only
    /// successor, by an Exclude step ([`Self::exclude`]) or a coin's time
    /// ([`Self::receive_proof`]).
    ///
    /// Any real root is sound; a stale one only lengthens the genesis range.
    /// Nothing here needs connectivity — the caller resolves where `root`
    /// came from.
    ///
    /// The account proof is made under the default consensus window
    /// [`UNIQUENESS_WINDOW`]. On a network configured with another window,
    /// use [`Self::generate_at_with_window`]: `Network::check` refuses a
    /// wallet whose proof window differs from the network's.
    pub fn generate_at(rng: &mut StdRng, ledger: LedgerRef) -> Self {
        Self::generate_at_with_window(rng, ledger, UNIQUENESS_WINDOW)
    }

    /// Generate a wallet using the verifier's configured consensus window.
    /// The caller authenticates `ledger` as for [`Self::generate_at`].
    ///
    /// # Panics
    ///
    /// Panics when `uniqueness_window` is zero.
    pub fn generate_at_with_window(
        rng: &mut StdRng,
        ledger: LedgerRef,
        uniqueness_window: u32,
    ) -> Self {
        Self::generate_at_with_prover(rng, ledger, Mock { uniqueness_window })
            .expect("Genesis holds under a positive window")
    }
}

impl<P: AccountProver> Wallet<P> {
    /// As [`Self::generate_at`], with every transition proved and every
    /// proof decided by `prover`, which holds the network's public
    /// parameters (its consensus window). The caller authenticates `ledger`.
    /// [`WalletError::Relation`] when `prover` refuses genesis (for
    /// [`Mock`], a zero window).
    pub fn generate_at_with_prover(
        rng: &mut StdRng,
        ledger: LedgerRef,
        prover: P,
    ) -> Result<Self, WalletError> {
        let entropy: [u8; 16] = rng.random();
        Self::generate_with(rng, entropy, ledger, prover)
    }

    /// As [`Self::from_mnemonic`], proved with `prover`. The caller
    /// authenticates `ledger` as for [`Self::generate_at`].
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
        ledger: LedgerRef,
        prover: P,
    ) -> Result<Self, WalletError> {
        let mut entropy = [0u8; 16];
        let (bytes, len) = mnemonic.to_entropy_array();
        assert_eq!(len, 16, "a 12-word mnemonic");
        entropy.copy_from_slice(&bytes[..16]);
        Self::generate_with(rng, entropy, ledger, prover)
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
        ledger: LedgerRef,
        prover: P,
    ) -> Result<Self, WalletError> {
        let seed = seed_of(entropy);
        let state = AccountRecord::genesis(&ID {
            randomness: IDSeed(seed),
            ledger,
        });
        let account = prover
            .genesis(state, rng.random(), rng.random())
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
                    id_ledger: ledger,
                    network: NetworkId::unbound(),
                    addresses_issued: 1,
                    lookahead_couriers: BTreeMap::new(),
                    contacts: Contacts::default(),
                    pending: None,
                    attempt: None,
                    incoming: Vec::new(),
                    failed_incoming: Vec::new(),
                    proof,
                    history: Vec::new(),
                    received_coins: Vec::new(),
                    sent_coins: Vec::new(),
                    finalisations: Vec::new(),
                    withdrawals: Vec::new(),
                    app_data: Vec::new(),
                    lightning: Vec::new(),
                    notes: BTreeMap::new(),
                    noted_addresses: BTreeSet::new(),
                    kept_proofs: Vec::new(),
                    escrows: Vec::new(),
                    escrows_opened: 0,
                    lost_sweeps: Vec::new(),
                    payees: Vec::new(),
                    upload_pending: None,
                    named: Vec::new(),
                },
            },
            prover,
        )
        .expect("a freshly generated wallet is consistent"))
    }

    /// Rebuild a wallet from its persisted form, refusing one whose fields
    /// disagree: the coins and finalisations must be the ones the record's
    /// trees hold, one finalisation a ratchet, and a pending sigil the one
    /// prepared over the state. `prover` decides every proof it holds.
    fn build<C: Into<Contacts>>(
        Persisted {
            seed,
            entropy,
            instance,
            account: p,
            ..
        }: Persisted<P, C>,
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
        // Each ratchet appends one finalisation.
        if p.ratcheted.len() != p.finalisations.len() {
            return Err(WalletError::BadKeyfile);
        }
        // The identity and every key in the record are functions of the
        // seed, the ID ledger and the rotation counter, so re-derive them: a
        // keyfile can then never carry a key that disagrees with its seed.
        let mut record = p.state;
        let id = ID {
            randomness: IDSeed(seed),
            ledger: p.id_ledger,
        };
        record.identity = id.identity();
        Self::rotate_keys(&mut record, &id, p.index);
        // The plaintext coins and finalisations are the witnesses behind the
        // record's trees, so the roots have to be theirs.
        let state = AccountState::new(record, p.received_coins, p.sent_coins, p.finalisations)
            .ok_or(WalletError::BadKeyfile)?;
        let mut contacts: Contacts = p.contacts.into();
        contacts.drop_unpayable_requests();
        if !contacts.valid_rotations(p.addresses_issued)
            || !contacts.valid_requests(p.addresses_issued)
            || !contacts.valid_removed(p.addresses_issued)
        {
            return Err(WalletError::BadKeyfile);
        }
        // An interrupted payment puts back the requests listed before it
        // when it is unmade: drop the same ones from that snapshot.
        let mut attempt = p.attempt;
        if let Some(attempt) = &mut attempt {
            attempt.received.retain(|r| r.request.is_payable());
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
            id_ledger: p.id_ledger,
            network: p.network,
            ratcheted: p.ratcheted,
            addresses_issued: p.addresses_issued.max(1),
            lookahead_couriers: p.lookahead_couriers,
            contacts,
            pending: p.pending,
            attempt,
            incoming: p.incoming,
            failed_incoming: p.failed_incoming,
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
            escrows: p.escrows,
            escrows_opened: p.escrows_opened,
            lost_sweeps: p.lost_sweeps,
            payees: p.payees,
            upload_pending: p.upload_pending,
            named: p.named,
            revision: p.revision,
            publication_cursor: p.publication_cursor,
            publication_retries: p.publication_retries,
        };
        // A pending sigil is the one `finalise` signed over this very core:
        // its prepare proof states this core's sigil — its key, core, sigil
        // anchor and tag — and pending tree, and the sigil is that one,
        // signed by the key. The excluded point and the form are not
        // compared: Disprove and Exclude move them after signing, and a
        // newer prepare proof states the newer ones
        // (`docs/shielded-csv-sigil-mac.md` §6.4).
        if let Some(Pending {
            prepared, sigil, ..
        }) = wallet.pending.as_deref()
        {
            let record = wallet.state.record();
            let PrepareStatement::Sigil {
                entry,
                nf,
                core,
                sigil_anchor,
                pending,
                ..
            } = prepared.statement
            else {
                return Err(WalletError::BadKeyfile);
            };
            if entry != wallet.sigil_entry(&sigil_anchor)
                || nf != record.nf_cur
                || core != wallet.core().0
                || pending != record.pending_root()
                || sigil.nullifier() != wallet.next_nullifier()
                || sigil.msg != wallet.core()
                || sigil.anchor != sigil_anchor.n
                || !sigil.verify(&StateRoot::of(&sigil_anchor))
                || sigil.t != entry.t
                || !wallet.prover.verify_prepared(prepared)
            {
                return Err(WalletError::BadKeyfile);
            }
        }
        // Bound persisted candidates too: keyfiles and backups are untrusted inputs.
        if wallet.incoming.len() > INCOMING_KEPT
            || wallet.failed_incoming.len() > INCOMING_KEPT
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
                    .filter(|j| j.pending.coin.coin.seed == i.pending.coin.coin.seed)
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
                    .opening_blind(incoming.pending.coin.coin.recipient, incoming.noted())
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
                let seed = proof.coin.seed;
                wallet.kept_proofs[..at]
                    .iter()
                    .any(|earlier| earlier.coin.seed == seed)
                    || wallet.has_received(&proof.coin.id())
                    || proof.prepared.uniqueness_window != wallet.uniqueness_window()
                    || proof.check(&wallet.prover).is_err()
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
                    || !is_origin(&e.names)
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
                    .is_some_and(|p| p.len() > PENDING_PREVIOUS_CHARS)
                || !is_origin(&pending.names)
                || !is_x_id(&pending.account))
        {
            return Err(WalletError::BadKeyfile);
        }
        // Named ranges are bounded, ascending and apart, each a non-empty
        // run of issued addresses for an X account.
        if wallet.named.len() > NAMED_RANGES_KEPT
            || wallet
                .named
                .iter()
                .map(|r| r.end.saturating_sub(r.start))
                .sum::<u32>()
                > NAMED_KEPT
            || wallet.named.iter().any(|r| {
                r.start >= r.end || r.end > wallet.addresses_issued || !is_x_id(&r.account)
            })
            || wallet.named.windows(2).any(|w| w[0].end > w[1].start)
        {
            return Err(WalletError::BadKeyfile);
        }
        // Transfers are addressed by their position, including when recording
        // delivery. A tip labels a sent payment with a valid handle.
        if wallet.history.iter().enumerate().any(|(index, t)| {
            t.id != index as u64
                || t.tip.as_ref().is_some_and(|handle| {
                    t.direction != Direction::Sent
                        || crate::names::normalise_handle(handle).as_deref()
                            != Some(handle.as_str())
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
                    || crate::request::PaymentRequest::decode(crate::names::bundle_request(
                        &p.request,
                    ))
                    .is_err()
                    || !is_x_id(&p.user_id)
            })
        {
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

    /// Point `record`'s key material at rotation index `index`: the current
    /// key slot and the next one's digest (`docs/shielded-csv-sigil-mac.md`
    /// §3.1).
    ///
    /// ```text
    /// nf_cur, c_cur = nf(key(index)), H_KEYCOMMIT(K(index))   the next spend's
    /// next_slot     = H_KEYSLOT(nf(key(index + 1)), C(index + 1))
    /// ```
    ///
    /// with `K(i)` the MAC key of index `i` ([`ID::mac_key`]), so a ratchet
    /// is a bump of `index` and nothing else: both slots shift down one. The key just spent (`key(index - 1)`) is not carried in the
    /// committed state — see [`Self::last_nullifier`] for how it is
    /// recovered. All of it is derived, never drawn — the account
    /// reconstructs whole from `(seed, id_ledger, index)`, where the spec
    /// draws a fresh key per finalisation.
    ///
    /// Called from [`Self::build`] on the loaded record, which re-derives
    /// what the index already implies; [`Self::ratchet`] reaches the same
    /// keys through [`AccountState::ratchet`] before it bumps the index.
    fn rotate_keys(record: &mut AccountRecord, id: &ID, index: u32) {
        record.nf_cur = id.nullifier_digest(index);
        record.c_cur = id.mac_commitment(index);
        record.next_slot = id.key_slot(index + 1);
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
        opening_at(&IDSeed(self.seed), &self.state.record().identity, index)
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
        sign_with(request, &self.mailbox_key(index))
    }

    /// [`Self::signed_request`] for the address at `index` whether or not it
    /// is issued yet: for a caller that issues the address with the request,
    /// in the same save, as a bundle upload or a claim at a names service
    /// does.
    pub(crate) fn request_at(
        &self,
        chain: Chain,
        index: u32,
        courier: Option<String>,
        amount: Option<Value>,
        memo: Option<String>,
    ) -> Result<PaymentRequest, RequestError> {
        let nonce: [u8; 16] = rand::make_rng::<StdRng>().random();
        PaymentRequest {
            courier,
            amount,
            memo,
            ..PaymentRequest::new(chain, self.network(), self.opening_at(index), nonce)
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

    /// Remove contact `id` at `at`, `default` being the wallet's courier
    /// ([`Contacts::remove`]). The requests it sent are dismissed in the
    /// snapshot of an interrupted payment too, so undoing that payment does
    /// not reopen them.
    pub(crate) fn remove_contact(&mut self, id: ContactId, default: Option<&str>, at: u64) {
        if self.contacts.remove(id, default, at)
            && let Some(attempt) = &mut self.attempt
        {
            Contacts::dismiss_removed_requests(&mut attempt.received, id, at);
        }
    }

    /// Take over the routes `theirs`, an earlier state of this wallet about
    /// to be replaced, collects removed contacts' mailboxes at, `default`
    /// being the wallet's courier ([`Contacts::take_over_removed_routes`]).
    /// True if any was added.
    pub(crate) fn take_over_removed_routes(
        &mut self,
        theirs: &Self,
        default: Option<&str>,
    ) -> bool {
        self.contacts
            .take_over_removed_routes(&theirs.contacts, default)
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

    /// The saved pending candidate of the coin of seed `seed`, paid to `paid`, that
    /// opens as a note-derived coin ([`Self::opening_blind`]): its mailbox's
    /// index and note. With `at`, only one taken at that mailbox.
    pub(crate) fn saved_noted(
        &self,
        seed: &Digest,
        paid: Address,
        at: Option<u32>,
    ) -> Option<(u32, Vec<u8>)> {
        self.incoming.iter().find_map(|incoming| {
            let (index, note) = incoming.noted()?;
            (incoming.pending.coin.coin.seed == *seed
                && incoming.pending.coin.coin.recipient == paid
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
        self.id().ephemeral_privkey(self.index)
    }

    /// A sigil under the current key whose tag the account's MAC key does
    /// not give, with core `[core; 32]` and tag `[t; 16]`: spam a party that
    /// can sign under the key publishes (`docs/shielded-csv-sigil-mac.md`
    /// §1). Its core orders it in its block (by anchor, key, core and tag).
    #[cfg(test)]
    pub(crate) fn spam(&self, core: u8, t: u8) -> Sigil {
        self.ephemeral_privkey().sign_account_state(
            &AccountStateCommitment([core; 32]),
            &LedgerRef::genesis(),
            [t; 16],
        )
    }

    /// The account's ID: its seed and the ledger it is bound to.
    fn id(&self) -> ID {
        ID {
            randomness: IDSeed(self.seed),
            ledger: self.id_ledger,
        }
    }

    /// The signed root of the ledger this account's ID is bound to, which
    /// its key schedule binds ([`IDSeed::master_xpriv`]); fixed at
    /// [`Self::generate`].
    pub fn id_accumulator(&self) -> Digest {
        StateRoot::of(&self.id_ledger).digest()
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

    /// The root of the account's anchor ([`AccountRecord::anchor`]): the
    /// ledger through which its current key is proven unpublished, where its
    /// lifetime-uniqueness range starts.
    pub fn anchor(&self) -> StateRoot {
        StateRoot::of(&self.state.record().anchor)
    }

    /// The root of the ledger the account currently trusts — its
    /// `ledgerState` ([`Self::ledger`]).
    pub fn ledger_state(&self) -> StateRoot {
        StateRoot::of(&self.state.record().ledger_state)
    }

    /// The ledger the account currently trusts, as its record holds it.
    pub fn ledger(&self) -> LedgerRef {
        self.state.record().ledger_state
    }

    /// Set the ledger state and anchor directly, with no proof: a test
    /// fixture for placing a wallet at a known ledger. Real callers go
    /// through [`Self::exclude`]. The proof statement's commitment moves with
    /// it, as a transition would leave it.
    #[cfg(test)]
    pub(crate) fn set_ledger_state(&mut self, ledger: LedgerRef) {
        let mut record = self.state.record().clone();
        (record.anchor, record.ledger_state) = (ledger, ledger);
        self.state = AccountState::new(
            record,
            self.state.received_coins().to_vec(),
            self.state.sent_coins().to_vec(),
            self.state.finalisations().to_vec(),
        )
        .expect("the same trees");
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
    /// prover and a fresh seed ([`prover_seed`]), the move from the account
    /// at `prior` to the record now held, and opens a changed core by the
    /// blind it is handed ([`IDSeed::state_blind`] of the new core's
    /// content). If it refuses, the state returns
    /// to `prior` ([`AccountState::undo`]) and the account is left as it
    /// was.
    fn advance(
        &mut self,
        prior: AccountRecord,
        relation: impl FnOnce(
            &P,
            Account<P>,
            AccountRecord,
            u128,
            [u8; 32],
        ) -> Result<Account<P>, RelationError>,
    ) -> Result<(), WalletError> {
        let account = Account::new(prior.clone(), self.state_blind, self.proof.clone());
        let claimed = self.state.record().clone();
        let next_blind = (self.id().randomness).state_blind(self.state_blind, &claimed.core(0));
        match relation(&self.prover, account, claimed, next_blind, prover_seed()) {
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

    /// One Exclude step: move the anchor to `to` over `tiles`, the window
    /// tiles opened under `to` that prove the current key unpublished in
    /// every block after the anchor through `to`'s newest, oldest first, at
    /// most [`EXCLUSION_TILES`](glass_core::parameters::EXCLUSION_TILES)
    /// (padded by repeating the first, [`Exclusion::padded`]). The ledger
    /// state moves to the newer of it and `to`, which `chain` must place on
    /// one chain ([`relations::Chain::newer`]) — so an untrusted server cannot feed the
    /// wallet a stale or forged ledger. A dormant account runs several steps;
    /// catching up is a step to the newer ledger.
    ///
    /// The caller must have already verified `to` is validator-signed; this
    /// only establishes it is on the chain the wallet already trusts.
    pub fn exclude(
        &mut self,
        to: LedgerRef,
        tiles: &[HistoricalNonInclusion],
        chain: relations::Chain,
    ) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        self.exclude_over(to, tiles, chain)
    }

    /// [`Self::exclude`] whether or not a sigil is pending: Exclude leaves
    /// the core a pending sigil commits to as it is, and moves the head to
    /// the one its tiles show ([`Exclusion::head`],
    /// `docs/shielded-csv-sigil-mac.md` §6.2).
    fn exclude_over(
        &mut self,
        to: LedgerRef,
        tiles: &[HistoricalNonInclusion],
        chain: relations::Chain,
    ) -> Result<(), WalletError> {
        let step = Exclusion::padded(to, chain, tiles).ok_or(WalletError::NotLifetimeUnique)?;
        if step.chain.newer(&self.ledger(), &to).is_none() {
            return Err(WalletError::UnchainableRoot);
        }
        let record = self.state.record();
        let q = step
            .head(&record.nf_cur, record.q)
            .map_err(WalletError::Relation)?;
        let prior = record.clone();
        self.state.exclude(to, q);
        self.advance(prior, |prover, state, claimed, _, seed| {
            prover.exclude(state, claimed, &step, seed)
        })
    }

    /// One Disprove step (`docs/shielded-csv-sigil-mac.md` §6.3), as
    /// [`Self::contest_step`] gives it: the head, segment and mode move to
    /// what `step` folds them to. The core is left as it is, so a pending
    /// sigil does not refuse it.
    fn disprove(&mut self, step: &Disproof) -> Result<(), WalletError> {
        let (q, x, mode) = step
            .fold(self.state.record(), self.state_blind)
            .map_err(WalletError::Relation)?;
        let prior = self.state.record().clone();
        self.state.disprove(q, x, mode);
        self.advance(prior, |prover, state, claimed, _, seed| {
            prover.disprove(state, claimed, step, seed)
        })
    }

    /// The pending sigil's entry and its sigil anchor, as its prepare proof
    /// states them.
    fn pending_entry(&self) -> Option<(Entry, LedgerRef, ExcludedPoint, Form)> {
        match self.pending.as_ref()?.prepared.statement {
            PrepareStatement::Sigil {
                entry,
                sigil_anchor,
                excluded,
                form,
                ..
            } => Some((entry, sigil_anchor, excluded, form)),
            PrepareStatement::Finalised(_) => None,
        }
    }

    /// The watcher of the pending sigil (`docs/shielded-csv-sigil-mac.md`
    /// §7): what to do next, read off `list`, its nullifier's list from the
    /// first block after the pending prepare proof's excluded anchor, which
    /// the caller has verified to the tip ([`ListResponse::verify`]).
    ///
    /// [`ContestStep::Idle`] while the sigil has not landed, or landed first
    /// on that excluded point (the statement's form `within` counts its own
    /// block as first): the payee completes from the proof it holds. Else
    /// the steps that bring the account's excluded point up to the sigil, one
    /// at a time and in this order: the block Disprove is folding is
    /// finished first (§10.3); an Exclude through the block before the next
    /// block holding entries; a Disprove of that block; and in the sigil's
    /// own block, Disprove from the sigil (`own`) through the entries ahead
    /// of it. Then [`ContestStep::Prepare`]. Every block in `list` is
    /// sealed, so no step folds a block still open. A list that does not
    /// link over the account's head is [`WalletError::ListRejected`].
    ///
    /// An entry under the nullifier whose tag verifies under the account's
    /// MAC key and is not the pending sigil's, ahead of it or with it absent,
    /// is another copy's sigil: the account was spent by that copy, and the
    /// answer is [`WalletError::NotOurPublication`], never a Disprove. One
    /// that lands after the pending sigil is no matter: this one is first.
    pub fn contest_step(&self, list: &ListResponse) -> Result<ContestStep, WalletError> {
        let (entry, sigil_anchor, excluded, form) =
            self.pending_entry().ok_or(WalletError::NothingToRatchet)?;
        let nf = Nullifier(self.state.record().nf_cur);
        let after = |anchor: &LedgerRef| {
            let first = list.blocks.partition_point(|b| b.ordinal < anchor.n);
            &list.blocks[first..]
        };
        // The first entry after the excluded point that bears this
        // account's tag: the pending sigil, or another copy's.
        let Some((landed, ahead)) = after(&excluded.anchor)
            .iter()
            .enumerate()
            .find_map(|(i, b)| Some((i, b.entries.iter().position(|e| self.tagged(e))?)))
        else {
            return Ok(ContestStep::Idle);
        };
        let own = &after(&excluded.anchor)[landed];
        if own.entries[ahead] != entry {
            let since = ListResponse {
                blocks: after(&excluded.anchor).to_vec(),
                ..list.clone()
            };
            return Err(match since.verify(&nf, &excluded.q) {
                true => WalletError::NotOurPublication,
                false => WalletError::ListRejected,
            });
        }
        if landed == 0 && (ahead == 0 || form == Form::Within) {
            return Ok(ContestStep::Idle);
        }
        let record = self.state.record();
        let blocks = after(&record.anchor);
        let landed = blocks
            .iter()
            .position(|b| b.ordinal == own.ordinal)
            .ok_or(WalletError::ListRejected)?;
        // The blocks after the anchor already linked into the head: those
        // the rest of the list links over it from.
        let linked = (0..=landed)
            .find(|&linked| {
                let rest = ListResponse {
                    blocks: blocks[linked..].to_vec(),
                    ..list.clone()
                };
                rest.verify(&nf, &record.q)
            })
            .ok_or(WalletError::ListRejected)?;
        let k = self.mac_key();
        let steps = |own: Option<Own>, entries: &[Entry], end: Option<u64>| {
            let mut slots: Vec<Fold> = entries
                .iter()
                .rev()
                .map(|&entry| Fold {
                    entry: Some(entry),
                    end: None,
                })
                .collect();
            if let Some(end) = end {
                slots.push(Fold {
                    entry: None,
                    end: Some(end),
                });
            }
            slots.truncate(DISPROVE_ENTRIES);
            ContestStep::Disprove(Disproof { k, own, slots })
        };
        // The entries of `block` still to fold over the segment held.
        let unfolded = |block: &ListBlock| {
            (0..=block.entries.len())
                .find(|&m| segment(&block.entries[m..]) == record.x)
                .ok_or(WalletError::ListRejected)
        };
        match record.mode {
            Mode::Partial => {
                let block = blocks.get(linked).ok_or(WalletError::ListRejected)?;
                let m = unfolded(block)?;
                Ok(steps(None, &block.entries[..m], Some(block.ordinal)))
            }
            Mode::Own => {
                let m = unfolded(own)?;
                Ok(match m {
                    0 => ContestStep::Prepare,
                    m => steps(None, &own.entries[..m], None),
                })
            }
            Mode::None => {
                let next = &blocks[linked];
                if record.anchor.n < next.ordinal {
                    return Ok(ContestStep::Exclude {
                        through: next.ordinal - 1,
                    });
                }
                if linked < landed {
                    return Ok(steps(None, &next.entries, Some(next.ordinal)));
                }
                Ok(match ahead {
                    0 => ContestStep::Prepare,
                    _ => steps(
                        Some(Own {
                            sigil_anchor,
                            rest: segment(&own.entries[ahead + 1..]),
                        }),
                        &own.entries[..ahead],
                        None,
                    ),
                })
            }
        }
    }

    /// Run a step [`Self::contest_step`] gave: Disprove it, Exclude over
    /// `tiles` to `to` for an [`ContestStep::Exclude`] (the tiles opened
    /// under `to`, oldest first, as [`Self::exclude`] takes them), or
    /// Prepare the pending sigil again at its own sigil anchor, so the same
    /// `d` and `t` over the newer excluded point (§6.4). The prepare proof
    /// replaces the pending one, and every pending coin handed over from now
    /// on carries it ([`Self::pending_coin`]).
    pub fn contest(&mut self, step: Contest<'_>) -> Result<(), WalletError> {
        if self.pending.is_none() {
            return Err(WalletError::NothingToRatchet);
        }
        match step {
            Contest::Exclude { to, tiles, chain } => self.exclude_over(to, tiles, chain),
            Contest::Disprove(step) => self.disprove(step),
            Contest::Prepare => {
                let (_, sigil_anchor, ..) =
                    self.pending_entry().ok_or(WalletError::NothingToRatchet)?;
                let prepared = self.prepare_sigil(sigil_anchor)?;
                let pending = self.pending.as_mut().expect("checked above");
                debug_assert_eq!(
                    pending_entry_of(&prepared),
                    pending_entry_of(&pending.prepared),
                    "the same sigil anchor gives the same sigil"
                );
                pending.prepared = prepared;
                Ok(())
            }
        }
    }

    /// Credit unbacked demo value directly to the balance, proved with the
    /// prover's mock-only Mint ([`AccountProver::mint`]), which a real
    /// prover refuses.
    pub fn mint(&mut self, amount: Value) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        let prior = self.state.record().clone();
        self.state.mint(amount).map_err(WalletError::Balance)?;
        self.advance(prior, |prover, state, claimed, next, seed| {
            prover.mint(state, claimed, next, seed)
        })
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
    /// A coin is one payment however it is timed: the state refuses a
    /// repeated identifier.
    ///
    /// A test fixture: it credits without proving the move or checking the
    /// coin's publication, at the ledger state the wallet holds. Real callers
    /// go through [`Self::receive_proof`], which checks the coin
    /// ([`SentCoin::check`]).
    #[cfg(test)]
    fn receive_noted(
        &mut self,
        coin: &Coin,
        noted: Option<(u32, &[u8])>,
    ) -> Result<(), WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        let blind = self
            .opening_blind(coin.recipient, noted)
            .ok_or(WalletError::Balance(BalanceError::WrongRecipient))?;
        self.state
            .receive(coin, &blind, self.ledger())
            .map_err(WalletError::Balance)?;
        self.record_received();
        self.proof.commitment = self.commitment();
        Ok(())
    }

    /// Record the coin just credited, the last received, in the history.
    fn record_received(&mut self) {
        let coin = *self
            .state
            .received_coins()
            .last()
            .expect("just received")
            .coin();
        self.record(Transfer {
            id: self.history.len() as u64,
            direction: Direction::Received,
            amount: coin.amount,
            counterparty: coin.recipient,
            coin: coin.seed,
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
            tip: None,
            tip_batch: None,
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

    /// Whether a coin with this ID has been credited.
    pub fn has_received(&self, id: &CoinId) -> bool {
        self.state.has_received(id)
    }

    /// The most recent transfer.
    pub fn last_transfer(&self) -> Option<&Transfer> {
        self.history.last()
    }

    /// Stamp transfer `id` with the platform's clock.
    pub fn stamp_transfer(&mut self, id: u64, timestamp: Option<u64>) {
        if let Some(transfer) = self.history.get_mut(id as usize) {
            transfer.timestamp = timestamp;
        }
    }

    /// Name the courier transfer `id`'s coin proof is delivered to, and the
    /// one its payment request named (the same unless the payer chose
    /// another destination), the mailbox opening of the address it pays,
    /// and the contact it went to ([`Transfer::payee`]).
    #[allow(clippy::too_many_arguments)]
    pub fn route_transfer(
        &mut self,
        id: u64,
        courier: Option<String>,
        requested: Option<String>,
        recipient: MailboxOpening,
        sender_card: Option<u32>,
        card_shared: bool,
        payee: Option<ContactId>,
    ) {
        if let Some(transfer) = self.history.get_mut(id as usize) {
            transfer.courier = courier;
            transfer.request_courier = requested;
            transfer.recipient_opening = Some(recipient);
            transfer.sender_card = sender_card;
            transfer.card_shared = card_shared;
            transfer.payee = payee;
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

    /// Record that transfer `id`, a sent payment, tipped the X handle
    /// `handle` (normalised), as part of the tip list `batch` if any.
    pub(crate) fn tip_transfer(
        &mut self,
        id: u64,
        handle: &str,
        batch: Option<crate::history::TipBatch>,
    ) {
        if let Some(transfer) = self.history.get_mut(id as usize) {
            debug_assert_eq!(transfer.direction, Direction::Sent);
            transfer.tip = Some(handle.to_owned());
            transfer.tip_batch = batch;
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

    /// Credit a [`SentCoin`], as the Receive relation would: the coin
    /// checks ([`SentCoin::check`]), and its time is placed against this
    /// wallet's ledger state by `chain`, in the direction it names
    /// ([`relations::Chain::newer`], hash-only; prefix is reflexive, so the proof of no
    /// leaves places equal ledgers). A wallet ahead of the coin's time keeps
    /// its ledger state; one behind it moves onto the coin's time.
    ///
    /// Whether the coin's time is a root the validator signed is the
    /// caller's check, made before this ([`SentCoin::anchor_is_attested`]).
    /// A pending coin kept for the same seed is dropped: the coin settles it.
    /// The coin's time, once credited.
    pub fn receive_proof(
        &mut self,
        proof: &SentCoin<P>,
        chain: &relations::Chain,
    ) -> Result<LedgerRef, WalletError> {
        self.receive_proof_with_note(proof, chain, None, None)
    }

    /// The note the pending candidates of `proof`'s coin agree on, if any:
    /// what a proof that comes with none of its own keeps.
    fn candidate_note(&self, proof: &SentCoin<P>) -> Option<Vec<u8>> {
        let of_coin = |candidate: &&IncomingCoin<P>| {
            candidate.pending.coin.coin == proof.coin
                && candidate.pending.coin.opening.path.index == proof.opening.path.index
        };
        // The candidates at the proof's own finalisation decide: they are
        // of the very sigil it proves. With none there, every candidate of
        // the coin does, at whichever finalisation of its sender: a coin
        // from a later one holds the same leaf at the same index of a longer
        // pending tree ([`Self::kept_proof_for`]).
        let own: Vec<_> = self
            .incoming
            .iter()
            .filter(of_coin)
            .filter(|candidate| {
                candidate.pending.coin.prepared.statement.pending()
                    == proof.prepared.statement.pending()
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
        proof: &SentCoin<P>,
        chain: &relations::Chain,
        note: Option<Vec<u8>>,
        noted_at: Option<u32>,
    ) -> Result<LedgerRef, WalletError> {
        let paid = proof.coin.recipient;
        let (note, noted) = if self.index_of_address(paid).is_some() {
            (note.or_else(|| self.candidate_note(proof)), None)
        } else {
            let given = noted_at
                .zip(note)
                .filter(|(index, note)| self.opening_blind(paid, Some((*index, note))).is_some());
            match given.or_else(|| self.saved_noted(&proof.coin.seed, paid, None)) {
                Some((index, note)) => (Some(note), Some(index)),
                None => return Err(WalletError::Balance(BalanceError::WrongRecipient)),
            }
        };
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        let time = proof
            .check(&self.prover)
            .map_err(|_| WalletError::CoinProofRejected)?;
        if chain.newer(&self.ledger(), &time).is_none() {
            return Err(WalletError::UnchainableRoot);
        }
        let coin = proof.coin;
        let opening = noted.zip(note.as_deref());
        let blind = self
            .opening_blind(coin.recipient, opening)
            .ok_or(WalletError::Balance(BalanceError::WrongRecipient))?;
        let prior = self.state.record().clone();
        let absence = self
            .state
            .receive(&coin, &blind, time)
            .map_err(WalletError::Balance)?;
        self.advance(prior, |prover, state, claimed, next, seed| {
            prover.receive(state, claimed, proof, blind, &absence, chain, next, seed)
        })?;
        self.record_received();
        if let Some(note) = note {
            self.keep_note(coin.seed, note);
        }
        self.incoming
            .retain(|incoming| incoming.pending.coin.coin.seed != coin.seed);
        self.failed_incoming
            .retain(|failed| failed.identifier != coin.seed);
        self.kept_proofs.retain(|kept| kept.coin.seed != coin.seed);
        Ok(time)
    }

    /// Credit a deposit coin, as the ReceiveDeposit relation would: the
    /// deposit checks from public data ([`DepositCoin::check`]), it pays one
    /// of this wallet's issued addresses, and its time is placed against the
    /// ledger state by `chain` ([`relations::Chain::newer`]). Its received
    /// ID is the deposit's ([`Received::id`]). Whether the time is a root
    /// the validator signed is the caller's check. The coin's time, once
    /// credited.
    pub fn receive_deposit(
        &mut self,
        deposit: &DepositCoin,
        chain: &relations::Chain,
    ) -> Result<LedgerRef, WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        let time = deposit
            .check()
            .map_err(|_| WalletError::CoinProofRejected)?;
        if chain.newer(&self.ledger(), &time).is_none() {
            return Err(WalletError::UnchainableRoot);
        }
        let coin = deposit.coin;
        let blind = self
            .opening_blind(coin.recipient, None)
            .ok_or(WalletError::Balance(BalanceError::WrongRecipient))?;
        let prior = self.state.record().clone();
        let absence = self
            .state
            .receive_deposit(&coin, &blind, time)
            .map_err(WalletError::Balance)?;
        self.advance(prior, |prover, state, claimed, next, seed| {
            prover.receive_deposit(state, claimed, deposit, blind, &absence, chain, next, seed)
        })?;
        self.record_received();
        Ok(time)
    }

    /// Keep a coin handed over before its sigil landed, to be credited once
    /// it has ([`Self::incoming`]): the coin opens in the pending tree its
    /// prepare proof states ([`PendingRoot::opens`]), is addressed to one of
    /// this wallet's addresses, and is not already received or kept. That
    /// its receipt is the network's admitting party's, and that the prepare
    /// proof verifies and names its sigil ([`PendingCoin::verify`]), are the
    /// caller's checks: the first since the key is the network's, the second
    /// so that a proof already verified for the sigil is not verified again.
    ///
    /// [`PendingRoot::opens`]: glass_core::claim::coin::PendingRoot::opens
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
        let sent = &pending.coin;
        if sent.prepared.uniqueness_window != self.uniqueness_window()
            || !sent
                .prepared
                .statement
                .pending()
                .opens(&sent.coin.outgoing_leaf(), &sent.opening)
        {
            return Err(WalletError::CoinProofRejected);
        }
        let paid = sent.coin.recipient;
        // A mailbox is kept only with the note it took the coin under.
        let noted_at = noted_at.filter(|_| note.is_some());
        if self
            .opening_blind(paid, noted_at.zip(note.as_deref()))
            .is_none()
        {
            return Err(WalletError::Balance(BalanceError::WrongRecipient));
        }
        if self.has_received(&sent.coin.id()) {
            return Err(WalletError::Balance(BalanceError::AlreadyReceived));
        }
        if self.incoming.iter().any(|i| {
            i.pending.coin.coin.seed == sent.coin.seed
                && i.pending.coin.prepared == sent.prepared
                && i.pending.sigil == pending.sigil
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
                .filter(|i| i.pending.coin.coin.seed == incoming.pending.coin.coin.seed)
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
            i.pending.coin.coin.seed == pending.coin.coin.seed
                && i.pending.coin.prepared == pending.coin.prepared
                && i.pending.sigil == pending.sigil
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
                .filter(|i| i.pending.coin.coin.recipient == address)
                .filter(|i| {
                    let code = CoinCode::new(&i.pending.coin.coin);
                    let fresh = !coins.contains(&code);
                    coins.push(code);
                    fresh
                })
                .map(|i| i.pending.coin.coin.amount.0)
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
            .partition(|i| &i.pending.sigil == sigil && self.kept_proof_for(&i.pending).is_none());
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
            i.pending.coin.coin.seed != pending.coin.coin.seed
                || i.pending.coin.prepared != pending.coin.prepared
                || i.pending.sigil != pending.sigil
        });
        self.incoming.len() != before
    }

    /// Fail the payment `pending` hands over, whose sigil landed but not as
    /// the first valid entry under its nullifier after the point its
    /// prepare proof excluded to: drop the candidate as
    /// [`Self::drop_incoming_coin`] does, and keep its coin among
    /// [`Self::failed_incoming`], the oldest going past [`INCOMING_KEPT`].
    /// The sender may hand the coin over again with a newer prepare proof,
    /// taken as a fresh arrival, and crediting it removes the record. True
    /// if it was dropped.
    pub fn fail_incoming_coin(&mut self, pending: &PendingCoin<P>) -> bool {
        if !self.drop_incoming_coin(pending) {
            return false;
        }
        let code = CoinCode::new(&pending.coin.coin);
        self.failed_incoming
            .retain(|failed| failed.identifier != code.identifier);
        if self.failed_incoming.len() == INCOMING_KEPT {
            self.failed_incoming.remove(0);
        }
        self.failed_incoming.push(code);
        true
    }

    /// The coins of failed incoming payments, oldest first
    /// ([`Self::fail_incoming_coin`]).
    pub fn failed_incoming(&self) -> &[CoinCode] {
        &self.failed_incoming
    }

    /// The completed coins kept for a note to come, oldest first
    /// ([`Self::keep_proof`]).
    pub fn kept_proofs(&self) -> &[SentCoin<P>] {
        &self.kept_proofs
    }

    /// Keep `proof`, a completed coin that a mailbox taking note-derived
    /// coins refused, the caller having checked everything a credit would
    /// check but its opening (its window, its time, its check), so that a pending handoff of the same coin that brings the
    /// note opening it is credited from it ([`Self::kept_proof_for`]). Not
    /// kept: a coin already credited or kept, a proof of another window,
    /// and one larger than [`KEPT_PROOF_BYTES`]. The oldest kept give way
    /// to it, past [`KEPT_PROOFS`] or the bytes they may take. True when
    /// kept.
    pub(crate) fn keep_proof(&mut self, proof: SentCoin<P>) -> bool {
        self.add_kept_proof(proof, true)
    }

    /// [`Self::keep_proof`] for a proof another copy of this wallet kept,
    /// taken over from its backup: kept only while there is room, never in
    /// place of one this wallet kept.
    pub(crate) fn take_over_proof(&mut self, proof: SentCoin<P>) -> bool {
        self.add_kept_proof(proof, false)
    }

    fn add_kept_proof(&mut self, proof: SentCoin<P>, evict: bool) -> bool {
        let size = glass_core::wire::encode(&proof).len();
        if self.has_received(&proof.coin.id())
            || self
                .kept_proofs
                .iter()
                .any(|kept| kept.coin.seed == proof.coin.seed)
            || proof.prepared.uniqueness_window != self.uniqueness_window()
            || size > KEPT_PROOF_BYTES
        {
            return false;
        }
        let bytes = |kept: &[SentCoin<P>]| {
            kept.iter()
                .map(|proof| glass_core::wire::encode(proof).len())
                .sum::<usize>()
        };
        let full = |kept: &[SentCoin<P>]| {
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

    /// The kept coin of `pending`'s coin, if one is kept ([`Self::keep_proof`]):
    /// the same coin, as its sender appended it (seed, recipient and amount),
    /// at the same index of its sender's pending tree. Not necessarily in the
    /// pending tree `pending`'s sigil states: a sender hands a coin over from
    /// whichever finalisation took it in, and a later one holds the same
    /// leaf at the same index of a longer tree.
    /// So a proof settles every candidate of its coin, as a proof that
    /// arrives by courier does ([`Self::receive_proof_with_note`]); what the
    /// credit needs of the candidate is only its note, and the proof is
    /// verified again when it credits.
    pub(crate) fn kept_proof_for(&self, pending: &PendingCoin<P>) -> Option<SentCoin<P>> {
        self.kept_proofs
            .iter()
            .find(|proof| {
                proof.coin == pending.coin.coin
                    && proof.opening.path.index == pending.coin.opening.path.index
            })
            .cloned()
    }

    /// Forget the kept coin of seed `seed`, if any. True if there was one.
    pub(crate) fn drop_kept_proof(&mut self, seed: &Digest) -> bool {
        let before = self.kept_proofs.len();
        self.kept_proofs.retain(|proof| proof.coin.seed != *seed);
        self.kept_proofs.len() != before
    }

    /// The sigil awaiting its ratchet — the one that publishes the state as
    /// it stands — or `None` when nothing is pending.
    pub fn pending_sigil(&self) -> Option<&Sigil> {
        self.pending.as_ref().map(|pending| &pending.sigil)
    }

    /// The prepare proof of the pending sigil, whose statement a payee
    /// completes a pending coin from.
    pub fn pending_prepared(&self) -> Option<&Prepared<P>> {
        self.pending.as_ref().map(|pending| &pending.prepared)
    }

    /// The receipt for the pending sigil, if it was admitted.
    pub fn pending_receipt(&self) -> Option<&Receipt> {
        self.pending.as_ref()?.receipt.as_ref()
    }

    /// Keep the receipt for the pending sigil; the caller has
    /// verified it.
    pub fn set_receipt(&mut self, receipt: Receipt) {
        if let Some(pending) = &mut self.pending {
            pending.receipt = Some(receipt);
        }
    }

    /// The pending sigil as a [`Transaction`] to submit again: what a retry
    /// after a failed submission sends, so the state is never signed twice.
    pub fn pending_transaction(&self) -> Option<Transaction> {
        self.pending
            .as_ref()
            .map(|pending| Transaction::new(pending.sigil, TxProof))
    }

    /// Drop a pending sigil that can never land, so the state can be signed
    /// afresh. `expiry` must show, under the root `attested`, that the
    /// sigil's last admissible block under `consensus` has passed with no
    /// entry under its nullifier equal to the sigil's: its expiry evidence ([`CandidateExpiryResponse::verify`],
    /// `docs/shielded-csv-sigil-mac.md` §10 item 12), the evidence a payee
    /// drops the sigil's pending coin on.
    pub fn abandon_dead_finalisation(
        &mut self,
        attested: &AttestedRoot,
        expiry: &CandidateExpiryResponse,
        consensus: &Consensus,
    ) -> Result<(), WalletError> {
        let (sigil, (entry, sigil_anchor, ..)) =
            match (self.pending_sigil().copied(), self.pending_entry()) {
                (Some(sigil), Some(entry)) => (sigil, entry),
                _ => return Err(WalletError::NothingToRatchet),
            };
        if !expiry.verify_against_root(
            &attested.root(),
            &sigil.nullifier(),
            &entry,
            &StateRoot::of(&sigil_anchor),
            consensus,
        ) {
            return Err(WalletError::ExclusionRejected);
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
            escrows: (before.escrows != self.escrows).then(|| before.escrows.clone()),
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

    /// Record transfer `id` as made under `intent`.
    pub(crate) fn intend_transfer(&mut self, id: u64, intent: Option<String>) {
        if let Some(transfer) = self.history.get_mut(id as usize) {
            transfer.intent = intent;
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
    /// exactly those Sends: the payments must be its newest transfers, in
    /// order the payment coins of its newest Sends, none of them finalised,
    /// and the recorded state must verify under its proof and its trees be
    /// the coins and finalisations that are left. Only the anchor and the
    /// trusted ledger state may have moved, and they move back.
    ///
    /// A withdrawal among them goes too, with its opening and the token
    /// kept for its claim. The claim is made only after the sigil is
    /// signed; before it the bridge was only asked whether it would take
    /// the token or pay the invoice, which reserves nothing. So the token
    /// is still good, and is no longer counted as used
    /// ([`Self::used_withdrawal_token`]). A tip into escrow among them takes
    /// its escrow record with it: the records go back to what they were
    /// before the payment ([`PaymentAttempt::escrows`]).
    pub(crate) fn unmake_payment(&mut self) -> Option<Vec<u64>> {
        let attempt = self.attempt.as_ref()?;
        if self.pending.is_some() {
            return None;
        }
        let made = attempt.payments.len();
        let transfers = self.history.len().checked_sub(made)?;
        // The sent coins the recorded state held: no finalisation has
        // happened since, as none is pending.
        let coins = self.state.finalised_sent().len()
            + usize::try_from(attempt.state.pending_root().n).ok()?;
        let unsigned = attempt
            .payments
            .iter()
            .copied()
            .eq(transfers as u64..self.history.len() as u64)
            && self.history[transfers..]
                .iter()
                .map(|t| (t.direction, t.coin))
                .eq(self
                    .state
                    .sent_coins()
                    .get(coins..)?
                    .iter()
                    .filter(|coin| !coin.is_filler())
                    .map(|coin| (Direction::Sent, coin.seed)))
            && AccountState::new(
                attempt.state.clone(),
                self.state.received_coins().to_vec(),
                self.state.sent_coins()[..coins].to_vec(),
                self.state.finalisations().to_vec(),
            )
            .is_some()
            && Account::new(attempt.state.clone(), attempt.blind, attempt.proof.clone())
                .verify(&self.prover);
        if !unsigned {
            return None;
        }
        let attempt = self.attempt.take().expect("checked above");
        let mut record = attempt.state;
        // The keys are the rotation index's, which has not moved.
        Self::rotate_keys(&mut record, &self.id(), self.index);
        self.state.undo(record);
        self.state_blind = attempt.blind;
        self.proof = attempt.proof;
        // A coin unmade takes its note with it: the next payment can make a
        // coin of the same identifier, which must not carry this one's note.
        for transfer in &self.history[transfers..] {
            self.notes.remove(&transfer.coin);
        }
        self.history.truncate(transfers);
        self.contacts.unmade_payments(transfers as u64);
        self.contacts.restore_tombstones(attempt.tombstones);
        self.contacts.restore_received(attempt.received);
        self.withdrawals
            .retain(|w| (w.payment as usize) < transfers);
        if let Some(escrows) = attempt.escrows {
            self.escrows = escrows;
        }
        Some(attempt.payments)
    }

    /// Spend `amount` to `recipient`: [`Self::send_all`] of one payment.
    pub fn send(&mut self, recipient: Address, amount: Value) -> Result<Coin, WalletError> {
        Ok(self.send_all(&[(recipient, amount)])?[0])
    }

    /// Spend each `(recipient, amount)` of `payments`, in order: Sends of
    /// up to [`SEND_SLOTS`] payments each, the slots left in the last made
    /// up with fillers ([`AccountState::send`]). Debits the balance, appends
    /// the coins to the pending tree, records one transfer a payment, and
    /// returns the payments' coins. Nothing is signed and no key moves — any
    /// number of these accumulate on the current state until
    /// [`Self::finalise`] publishes them together. A Send past the pending
    /// tree's capacity is refused ([`BalanceError::PendingFull`]), with the
    /// Sends before it kept: a caller restores its own copy.
    ///
    /// Refused while a ratchet is pending: the state a published sigil
    /// commits to is fixed until that sigil is ratcheted on, and a coin
    /// added now would belong to no state the relations could reach.
    pub fn send_all(&mut self, payments: &[(Address, Value)]) -> Result<Vec<Coin>, WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        let mut sent = Vec::with_capacity(payments.len());
        for batch in payments.chunks(SEND_SLOTS) {
            let prior = self.state.record().clone();
            let coins = self.state.send(batch).map_err(WalletError::Balance)?;
            self.advance(prior, |prover, state, claimed, next, seed| {
                prover.send(state, claimed, &coins, next, seed)
            })?;
            for (&(recipient, amount), coin) in batch.iter().zip(coins) {
                self.record_sent(recipient, amount, coin);
                sent.push(coin);
            }
        }
        Ok(sent)
    }

    /// Record the payment of `amount` to `recipient` as `coin`.
    fn record_sent(&mut self, recipient: Address, amount: Value, coin: Coin) {
        self.record(Transfer {
            id: self.history.len() as u64,
            direction: Direction::Sent,
            amount,
            counterparty: recipient,
            coin: coin.seed,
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
            tip: None,
            tip_batch: None,
        });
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
        bridge: String,
        bridge_key: PublicKey,
    ) -> Result<Coin, WalletError> {
        opening
            .validate()
            .map_err(|_| WalletError::WithdrawalScriptTooLong)?;
        let coin = self.send(opening.commitment(), amount)?;
        let payment = self.last_transfer().expect("just recorded").id;
        self.withdrawals.push(Withdrawal {
            payment,
            opening,
            bridge,
            bridge_key,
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
                .find(|item| item.pending.coin.coin.seed == *coin)?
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
            .find(|c| c.seed == transfer.coin)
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

    /// Finalise the current state: prove it caught up and prepare its sigil
    /// (the prepare proof, `f = false`), sign the sigil that publishes it —
    /// every coin sent since the last ratchet included — with the current
    /// key, and return the [`Transaction`] to submit. The key does not move
    /// here; the ratchet on the sigil's publication rotates it
    /// ([`Self::ratchet`]). With no coins pending this finalises the state
    /// as it stands, which is legal: an account may re-finalise itself at
    /// any time.
    ///
    /// The state must be caught up, its anchor its ledger state: the caller
    /// moves it there with Exclude steps ([`Self::exclude`]) from a range
    /// proving the key unpublished since the anchor, and the prover refuses
    /// a state that is not ([`WalletError::Relation`]). The prepare proof is
    /// kept with the sigil ([`Self::pending_prepared`]): the ratchet and
    /// every pending coin build on it, and need only the publication.
    ///
    /// Refused while an earlier finalisation awaits its ratchet: the next
    /// state's anchor is the ledger that publication lands in, unknown until
    /// then, so a second sigil could not be signed over any valid state.
    /// The prover proves under its own consensus window and refuses an
    /// account under another.
    pub fn finalise(&mut self) -> Result<Transaction, WalletError> {
        if self.ratchet_pending() {
            return Err(WalletError::PublicationPending);
        }
        // The sigil anchor is the account's anchor (`docs/shielded-csv-sigil-mac.md`
        // §3.2): consensus admits the sigil in the blocks after it.
        let sigil_anchor = self.state.record().anchor;
        let prepared = self.prepare_sigil(sigil_anchor)?;
        // The sigil signs the core its prepare proof names — coins already
        // in the pending tree — with that state's own key, at its anchor,
        // and carries the tag the proof states.
        let sigil = self.ephemeral_privkey().sign_account_state(
            &self.core(),
            &sigil_anchor,
            self.sigil_entry(&sigil_anchor).t,
        );
        self.pending = Some(Box::new(Pending {
            prepared,
            sigil,
            receipt: None,
        }));
        Ok(Transaction::new(sigil, TxProof))
    }

    /// The prepare proof of this state's sigil at `sigil_anchor`, tagged
    /// under [`Self::mac_key`] (`docs/shielded-csv-sigil-mac.md` §6.4).
    fn prepare_sigil(&self, sigil_anchor: LedgerRef) -> Result<Prepared<P>, WalletError> {
        let witness = PrepareWitness::Sigil {
            sigil_anchor,
            k: self.mac_key(),
        };
        self.prover
            .prepare(&self.account(), &witness, prover_seed())
            .map_err(WalletError::Relation)
    }

    /// Ratchet on the publication of the pending finalisation. The pending
    /// tree becomes a finalisation of the account, recorded with the ledger
    /// `ℓ_pub` the sigil landed in, and the account's
    /// [`AccountRecord::anchor`] and [`AccountRecord::ledger_state`] both
    /// move there; every pending sent coin takes that root as its time, and
    /// the key schedule shifts down one slot — the key the sigil exposed is
    /// spent, and the one it committed as upcoming becomes the account's.
    ///
    /// `landing` is where the sigil landed ([`Landing`]): its ledger must be
    /// the one `attested`. The Ratchet relation then checks the transition
    /// from the account's own prepare proof, the newest the wallet holds:
    /// that the sigil is the next entry after the excluded point it states,
    /// within `B` blocks of its anchor (`docs/shielded-csv-sigil-mac.md`
    /// §5, §6.5), and the state, under the prover's window. A sigil that is
    /// not first on that point is brought up to it first
    /// ([`Self::contest_step`]).
    ///
    /// Returns the payments' coins as they now sit among the finalised sent
    /// coins, times set. A payee handed the coins pending needs none of
    /// this: it completes its coins from the same landing.
    pub fn ratchet(
        &mut self,
        landing: &Landing,
        attested: &AttestedRoot,
    ) -> Result<Vec<Coin>, WalletError> {
        let Some(pending) = self.pending.as_ref() else {
            return Err(WalletError::NothingToRatchet);
        };
        // A sigil ratchets the account exactly once.
        let nullifier = self.next_nullifier();
        if self.ratcheted.contains(&nullifier) {
            return Err(WalletError::AlreadyRatcheted);
        }
        if StateRoot::of(&landing.published_at) != attested.root() {
            return Err(WalletError::PublicationRejected);
        }
        let prepared = pending.prepared.clone();
        // Every coin sent so far is finalised by this publication: `send` is
        // refused while a ratchet is pending, so the pending tree is exactly
        // what the sigil committed to.
        let first = self.state.finalised_sent().len();
        let prior = self.state.record().clone();
        let id = self.id();
        self.state
            .ratchet(
                (
                    id.nullifier_digest(self.index + 1),
                    id.mac_commitment(self.index + 1),
                ),
                id.key_slot(self.index + 2),
                landing.published_at,
            )
            .map_err(WalletError::Balance)?;
        self.advance(prior, |prover, account, claimed, next, seed| {
            let blind = account.blind();
            prover.ratchet(
                &prepared,
                account.state,
                blind,
                claimed,
                landing,
                next,
                seed,
            )
        })?;
        self.index += 1;
        self.pending = None;
        self.ratcheted.push(nullifier);
        let published_at = StateRoot::of(&landing.published_at);
        let finalised: Vec<Coin> = self.state.sent_coins()[first..]
            .iter()
            .filter(|coin| !coin.is_filler())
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
        self.keep_escrow_proofs(first);
        Ok(finalised)
    }

    /// Keep the handoff of every coin from sent position `first` on that
    /// went to an open escrow account (each account's one tip)
    /// ([`Self::coin_proof`]): both the hand-over to the names service and a
    /// take-back credit the account from it, whatever the courier still
    /// holds.
    fn keep_escrow_proofs(&mut self, first: usize) {
        let mut kept = Vec::new();
        for coin in &self.state.sent_coins()[first..self.state.finalised_sent().len()] {
            let Some(at) = self.escrows.iter().position(|e| {
                e.state == EscrowState::Open && e.address == coin.recipient && e.proof.is_none()
            }) else {
                continue;
            };
            if let Ok(proof) = self.coin_proof(&CoinCode::new(coin)) {
                kept.push((at, proof));
            }
        }
        for (at, proof) in kept {
            self.escrows[at].proof = Some(proof);
        }
    }

    /// The key a names service binds the X account `account` (its numeric
    /// id) to for this wallet ([`IDSeed::name_key`]): one per account, apart
    /// from every [`Self::address_key`]. Not to be logged or shown.
    pub fn name_key(&self, account: &str) -> PrivateKey {
        IDSeed(self.seed).name_key(account)
    }

    /// Record the address indexes `indexes` (each issued) as handed a names
    /// service for `account` in the role `used` ([`NamedRange`]): those
    /// recorded already are left as they are, so no address is ever
    /// labelled for two accounts. Past [`NAMED_KEPT`] indexes or
    /// [`NAMED_RANGES_KEPT`] ranges the lowest go.
    pub(crate) fn record_named(&mut self, account: &str, used: NamedUse, indexes: &[u32]) {
        for &index in indexes {
            if index >= self.addresses_issued
                || self.named.iter().any(|r| (r.start..r.end).contains(&index))
            {
                continue;
            }
            let at = self.named.partition_point(|r| r.start < index);
            let joins = |r: &NamedRange| r.account == account && r.used == used;
            if at > 0 && joins(&self.named[at - 1]) && self.named[at - 1].end == index {
                self.named[at - 1].end += 1;
                if at < self.named.len()
                    && joins(&self.named[at])
                    && self.named[at].start == index + 1
                {
                    let next = self.named.remove(at);
                    self.named[at - 1].end = next.end;
                }
            } else if at < self.named.len()
                && joins(&self.named[at])
                && self.named[at].start == index + 1
            {
                self.named[at].start = index;
            } else {
                self.named.insert(
                    at,
                    NamedRange {
                        account: account.to_owned(),
                        used,
                        start: index,
                        end: index + 1,
                    },
                );
            }
        }
        while self.named.len() > NAMED_RANGES_KEPT
            || self.named.iter().map(|r| r.end - r.start).sum::<u32>() > NAMED_KEPT
        {
            let first = &mut self.named[0];
            first.start += 1;
            if first.start == first.end {
                self.named.remove(0);
            }
        }
    }

    /// The address indexes handed a names service, by account
    /// ([`NamedRange`]), ascending.
    pub fn named(&self) -> &[NamedRange] {
        &self.named
    }

    /// The X accounts (numeric ids) this wallet's keyfile records handing a
    /// names service addresses for ([`NamedRange::account`]), each once, in
    /// the order their lowest range comes: what a wallet restored from its
    /// backup recovers by, whichever handle each account holds now and
    /// whichever wallet it is bound to. An account whose ranges have all
    /// gone past [`NAMED_KEPT`] is not named.
    pub fn named_accounts(&self) -> Vec<String> {
        let mut accounts: Vec<String> = Vec::new();
        for range in &self.named {
            if !accounts.contains(&range.account) {
                accounts.push(range.account.clone());
            }
        }
        accounts
    }

    /// For each of `addresses`, the X account it was handed a names service
    /// for and in which role ([`NamedRange`]), if it was: one derivation per
    /// recorded index, at most [`NAMED_KEPT`], however many addresses are
    /// asked about.
    pub fn named_use(&self, addresses: &[Address]) -> Vec<Option<(&str, NamedUse)>> {
        if self.named.is_empty() || addresses.is_empty() {
            return vec![None; addresses.len()];
        }
        let mut by_address = BTreeMap::new();
        for range in &self.named {
            for index in range.start..range.end {
                by_address.insert(
                    self.address_at(index).to_bytes(),
                    (range.account.as_str(), range.used),
                );
            }
        }
        addresses
            .iter()
            .map(|a| by_address.get(&a.to_bytes()).copied())
            .collect()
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
    pub fn escrows(&self) -> &[Escrow<P>] {
        &self.escrows
    }

    pub(crate) fn escrows_mut(&mut self) -> &mut Vec<Escrow<P>> {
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
    pub(crate) fn add_escrow(&mut self, escrow: Escrow<P>) -> bool {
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
    pub(crate) fn escrow_record(&self, account: &Self) -> Vec<u8> {
        account.backup_plaintext()
    }

    /// The escrow account `escrow`'s record keeps ([`Escrow::sweep`]), its
    /// seed derived again from this wallet's ([`Self::escrow_secret`]) and
    /// checked as a keyfile is. Not to be logged: it spends the account.
    /// The account must be the escrow account at the record's address, and
    /// one that never tipped: an escrow account holds no records of its own.
    pub fn escrow_account(&self, escrow: &Escrow<P>) -> Result<Self, WalletError> {
        let record = escrow.sweep.as_deref().ok_or(WalletError::BadKeyfile)?;
        let entropy = IDSeed(self.seed).escrow_secret(&escrow.handle, escrow.epoch);
        let backup = glass_core::wire::decode_exact::<Backup<P>>(record)
            .filter(|b| {
                b.format == KEYFILE_FORMAT
                    && b.account.escrows.is_empty()
                    && b.account.lost_sweeps.is_empty()
                    && b.account.payees.is_empty()
            })
            .ok_or(WalletError::BadKeyfile)?;
        let account = Self::build(
            Persisted {
                format: KEYFILE_FORMAT,
                seed: seed_of(entropy),
                entropy: Some(entropy),
                // The owner's copy: the escrow account is kept in its
                // keyfile, and read back the same each time.
                instance: self.instance,
                account: backup.account,
            },
            self.prover().clone(),
        )?;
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
    fn sweeps_kept_by(&self, later: &Self) -> bool {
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
                .map(|t| t.coin_id())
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
        self.state
            .finalised_sent()
            .iter()
            .position(|c| c.seed == code.identifier)
    }

    /// The coins this account has received, in order, each with its kind.
    pub fn received_coins(&self) -> &[Received] {
        self.state.received_coins()
    }

    /// Every coin this account has sent, fillers included, in order; those
    /// in [`AccountState::finalised_sent`] are finalised.
    pub fn sent_coins(&self) -> &[Coin] {
        self.state.sent_coins()
    }

    /// The payments' coins this account has finalised, timed at the
    /// publication that finalised each batch.
    pub fn finalised_coins(&self) -> impl Iterator<Item = Coin> + '_ {
        self.state
            .finalised_batches()
            .flat_map(|(finalisation, coins)| {
                let time = StateRoot::of(&finalisation.published);
                coins
                    .iter()
                    .filter(|coin| !coin.is_filler())
                    .map(move |coin| coin.anchored(time))
            })
    }

    /// The coin `code` names, timed at the publication that finalised it,
    /// or `None` if this account has yet to finalise that coin.
    pub fn finalised_coin(&self, code: &CoinCode) -> Option<Coin> {
        let index = self.finalised_coin_index(code)?;
        let (_, finalisation) = self.finalisation_for(index)?;
        Some(self.state.sent_coins()[index].anchored(StateRoot::of(&finalisation.published)))
    }

    /// The finalisation of a coin by its index in the sent coins.
    fn finalisation_for(&self, mut index: usize) -> Option<(usize, &Finalisation)> {
        self.state
            .finalised_batches()
            .enumerate()
            .find_map(|(position, (finalisation, coins))| {
                if index < coins.len() {
                    return Some((position, finalisation));
                }
                index -= coins.len();
                None
            })
    }

    /// The keys this account has ratcheted on, oldest first — the
    /// nullifiers its published sigils exposed.
    pub fn ratcheted(&self) -> &[Nullifier] {
        &self.ratcheted
    }

    /// The handoff of a coin this account has sent and finalised, from the
    /// finalisation it was ratcheted on: a prepare proof of that
    /// finalisation (`f = true`), made now from the account's finalisations
    /// tree, and the coin's opening in its pending tree, rebuilt from the
    /// sent coins. Any past finalisation serves, so nothing is kept for it
    /// and nothing is fetched; the coin carries no publication, which the
    /// Ratchet that recorded the finalisation checked. The prover proves
    /// under its own consensus window `B`.
    pub fn coin_proof(&self, code: &CoinCode) -> Result<SentCoin<P>, WalletError> {
        self.coin_proof_reusing(code, None)
    }

    /// A delivery pass may have just prepared another coin of this same
    /// finalisation. Only reuse a preparation made locally by this wallet.
    /// The coin and its opening are always rebuilt from the requested index.
    pub(crate) fn coin_proof_reusing(
        &self,
        code: &CoinCode,
        previous: Option<&Prepared<P>>,
    ) -> Result<SentCoin<P>, WalletError> {
        let index = self
            .finalised_coin_index(code)
            .ok_or(WalletError::NotFinalised)?;
        let (k, finalisation) = self
            .finalisation_for(index)
            .ok_or(WalletError::NotFinalised)?;
        if let Some(prepared) = previous
            && self.proves_finalisation(prepared, finalisation)
        {
            return Ok(self.sent_coin(prepared.clone(), index));
        }
        let witness = self.finalisation_witness(k, *finalisation);
        let prepared = self
            .prover
            .prepare(&self.account(), &witness, prover_seed())
            .map_err(WalletError::Relation)?;
        Ok(self.sent_coin(prepared, index))
    }

    /// Whether [`Self::coin_proof_reusing`] would run the prover for the
    /// coin `code` names: it is finalised, and `previous` is not a prepare
    /// proof of its finalisation under the current window. Cheap: it proves
    /// nothing, so a delivery pass can decide before preparing.
    pub(crate) fn coin_proof_needs_prover(
        &self,
        code: &CoinCode,
        previous: Option<&Prepared<P>>,
    ) -> bool {
        self.finalised_coin_index(code)
            .and_then(|index| self.finalisation_for(index))
            .is_some_and(|(_, finalisation)| {
                !previous.is_some_and(|prepared| self.proves_finalisation(prepared, finalisation))
            })
    }

    /// Whether [`Self::coin_proof_reusing`] would hand out `prepared` as it
    /// is for the coin `code` names: the coin is finalised and `prepared`
    /// proves its finalisation under the current window. False for a coin
    /// that is not finalised, which has no proof to reuse.
    pub(crate) fn coin_proof_reuses(&self, code: &CoinCode, prepared: &Prepared<P>) -> bool {
        self.finalised_coin_index(code)
            .and_then(|index| self.finalisation_for(index))
            .is_some_and(|(_, finalisation)| self.proves_finalisation(prepared, finalisation))
    }

    /// Whether `prepared` proves `finalisation` under the current window,
    /// so that any coin of that finalisation can reuse it.
    fn proves_finalisation(&self, prepared: &Prepared<P>, finalisation: &Finalisation) -> bool {
        prepared.uniqueness_window == self.uniqueness_window()
            && prepared.statement == PrepareStatement::Finalised(*finalisation)
    }

    /// Capture the witness and coin openings for one confirmed finalisation.
    /// The worker owns only what this proof needs and cannot mutate or sign for
    /// the wallet. Reject mixed finalisations before returning a proof job.
    /// The finalisation is found once, from the first coin, searching the
    /// latest first, where a freshly ratcheted batch is; the other coins are
    /// looked up in that finalisation's own coins only.
    pub(crate) fn finalised_batch_job(
        &self,
        codes: &[CoinCode],
    ) -> Result<impl FnOnce() -> Result<Vec<SentCoin<P>>, WalletError> + use<P>, WalletError> {
        let first = codes.first().ok_or(WalletError::NotFinalised)?;
        let sent = self.state.sent_coins();
        let mut end = self.state.finalised_sent().len();
        let mut batch = None;
        for (k, finalisation) in self.state.finalisations().iter().enumerate().rev() {
            let start = end - finalisation.pending.n as usize;
            if sent[start..end]
                .iter()
                .any(|coin| coin.seed == first.identifier)
            {
                batch = Some((k, *finalisation, start..end));
                break;
            }
            end = start;
        }
        let (k, finalisation, range) = batch.ok_or(WalletError::NotFinalised)?;
        // Each seed at its first position in the batch.
        let mut positions = BTreeMap::new();
        for index in range.rev() {
            positions.insert(sent[index].seed, index as u64);
        }
        let indices = codes
            .iter()
            .map(|code| positions.get(&code.identifier).copied())
            .collect::<Option<Vec<_>>>()
            .ok_or(WalletError::NotFinalised)?;
        // The batch's tree is built once for all its coins.
        let coins: Vec<_> = indices
            .iter()
            .zip(self.state.sent_openings(&indices))
            .map(|(&index, opening)| {
                (
                    self.state.sent_coins()[index as usize],
                    opening.expect("a sent coin"),
                )
            })
            .collect();
        let witness = self.finalisation_witness(k, finalisation);
        let account = self.account();
        let prover = self.prover.clone();
        Ok(move || {
            let prepared = prover
                .prepare(&account, &witness, prover_seed())
                .map_err(WalletError::Relation)?;
            Ok(coins
                .into_iter()
                .map(|(coin, opening)| SentCoin {
                    prepared: prepared.clone(),
                    coin,
                    opening,
                    landing: None,
                })
                .collect())
        })
    }

    fn finalisation_witness(&self, index: usize, finalisation: Finalisation) -> PrepareWitness {
        PrepareWitness::Finalised {
            finalisation,
            opening: self
                .state
                .finalisation_opening(index as u64)
                .expect("a finalisation the account holds"),
        }
    }

    /// The sent coin at `index` as this account recorded it — not as a code
    /// restates it: a handoff carries the sender's own terms — under
    /// `prepared`, with its opening in the pending tree it was sent into and
    /// no publication.
    fn sent_coin(&self, prepared: Prepared<P>, index: usize) -> SentCoin<P> {
        SentCoin {
            prepared,
            coin: self.state.sent_coins()[index],
            opening: self.state.sent_opening(index as u64).expect("a sent coin"),
            landing: None,
        }
    }

    /// The pending coin for the coin `code` names: the pending sigil's
    /// prepare proof, the coin's opening in the pending tree it states, the
    /// signed sigil and the receipt — what a payee is handed before the
    /// sigil lands, and completes the coin from once it has. `None` for a
    /// coin not under the pending sigil; refused while no receipt is held
    /// ([`WalletError::NoReceipt`]), since without the admitting party's
    /// promise the payee would hold a coin that may never land.
    pub fn pending_coin(&self, code: &CoinCode) -> Result<Option<PendingCoin<P>>, WalletError> {
        let Some(pending) = &self.pending else {
            return Ok(None);
        };
        let start = self.state.finalised_sent().len();
        let Some(index) = self
            .state
            .pending_sent()
            .iter()
            .position(|c| c.seed == code.identifier)
        else {
            return Ok(None);
        };
        let receipt = pending.receipt.clone().ok_or(WalletError::NoReceipt)?;
        Ok(Some(PendingCoin {
            coin: self.sent_coin(pending.prepared.clone(), start + index),
            sigil: pending.sigil,
            receipt,
        }))
    }

    /// What to hand the payee of the coin `code` names: the coin under a
    /// prepare proof of its finalisation if this account has ratcheted on
    /// the sigil that finalised it, else the pending coin if that sigil is
    /// pending with its receipt held.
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
                .map(|coin| CoinHandoff::Coin(Box::new(coin)));
        }
        let pending = self.pending_coin(code)?.ok_or(WalletError::NotFinalised)?;
        if pending.coin.prepared.uniqueness_window != uniqueness_window {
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
            && response.verify(&self.next_nullifier(), &self.anchor(), uniqueness_window))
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
                    .ephemeral_privkey(&self.id_accumulator(), prev)
                    .derive_pubkey(),
            )
        })
    }

    /// Commitment to the current account state, which its validity proof
    /// states.
    #[cfg(test)]
    fn commitment(&self) -> AccountStateCommitment {
        self.state.record().commit(self.state_blind)
    }

    /// The account's core, what its sigil commits to
    /// (`docs/shielded-csv-sigil-mac.md` §3.2).
    fn core(&self) -> AccountStateCommitment {
        AccountStateCommitment(self.state.record().core(self.state_blind))
    }

    /// The entry `(d, t)` of this state's sigil at `sigil_anchor`: its digest
    /// over the core and its tag under [`Self::mac_key`]
    /// (`docs/shielded-csv-sigil-mac.md` §3.2).
    fn sigil_entry(&self, sigil_anchor: &LedgerRef) -> Entry {
        let d = sigil_digest(&self.state.record().nf_cur, &self.core(), sigil_anchor);
        Entry {
            d,
            t: tag(&d, &self.mac_key()),
        }
    }

    /// Whether `entry`'s tag verifies under the current MAC key: a sigil of
    /// this account, signed by this copy of the wallet or another.
    pub fn tagged(&self, entry: &Entry) -> bool {
        entry.t == tag(&entry.d, &self.mac_key())
    }

    /// The MAC key of the current key slot (`docs/shielded-csv-sigil-mac.md`
    /// §2): what tags the sigil and disproves the entries under its
    /// nullifier. Derived from the seed, never stored.
    fn mac_key(&self) -> Digest {
        self.id().mac_key(self.index)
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
            id_ledger: self.id_ledger,
            network: self.network,
            addresses_issued: self.addresses_issued,
            lookahead_couriers: self.lookahead_couriers.clone(),
            contacts: self.contacts.clone(),
            pending: self.pending.clone(),
            attempt: self.attempt.clone(),
            incoming: self.incoming.clone(),
            failed_incoming: self.failed_incoming.clone(),
            proof: self.proof.clone(),
            history: self.history.clone(),
            received_coins: self.state.received_coins().to_vec(),
            sent_coins: self.state.sent_coins().to_vec(),
            finalisations: self.state.finalisations().to_vec(),
            withdrawals: self.withdrawals.clone(),
            app_data: self.app_data.clone(),
            lightning: self.lightning.clone(),
            notes: self.notes.clone(),
            noted_addresses: self.noted_addresses.clone(),
            kept_proofs: self.kept_proofs.clone(),
            escrows: self.escrows.clone(),
            escrows_opened: self.escrows_opened,
            lost_sweeps: self.lost_sweeps.clone(),
            payees: self.payees.clone(),
            upload_pending: self.upload_pending.clone(),
            named: self.named.clone(),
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
        Self::from_keyfile_with(bytes, |window| {
            Ok(Mock {
                uniqueness_window: window,
            })
        })
    }

    /// Open formats 47 and 48 as well as the current keyfile format,
    /// exclusively for a faucet whose wallet is named by the network's
    /// genesis deposit. Format 48 adds contact removal bookkeeping, and
    /// format 49 the paid introduced requests and the contacts who told this
    /// wallet they paid a coin (all in [`Contacts`]; history's layout is
    /// unchanged since format 48), neither changing wallet
    /// identity, proofs or signed payments. The next state save uses the
    /// current format.
    pub(crate) fn from_faucet_keyfile(bytes: &[u8]) -> Result<Self, WalletError> {
        fn open<C: serde::de::DeserializeOwned + Into<Contacts>>(
            bytes: &[u8],
        ) -> Result<Wallet, WalletError> {
            let saved = glass_core::wire::decode_exact::<Persisted<Mock, C>>(bytes)
                .ok_or(WalletError::BadKeyfile)?;
            let prover = Mock {
                uniqueness_window: saved.account.proof.uniqueness_window,
            };
            Wallet::build(saved, prover)
        }
        match glass_core::wire::decode_prefix::<u32>(bytes).map(|(format, _)| format) {
            Some(47) => open::<Contacts47>(bytes),
            Some(48) => open::<Contacts48>(bytes),
            Some(49) => open::<Contacts>(bytes),
            _ => Self::from_keyfile(bytes),
        }
    }

    /// Whether `bytes` are a keyfile an older version of the wallet saved:
    /// they start with a format below [`KEYFILE_FORMAT`]. Such a keyfile
    /// is refused by ordinary wallet opening, so a service may set it aside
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
        Self::from_keyfile_with(bytes, |_| Ok(prover))
    }

    /// [`Self::from_keyfile_with_prover`] with the prover chosen from the
    /// window the keyfile's account proof carries: for a reader that knows
    /// no network. A window `prover` has none for refuses the keyfile.
    pub fn from_keyfile_with(
        bytes: &[u8],
        prover: impl FnOnce(u32) -> Result<P, WalletError>,
    ) -> Result<Self, WalletError> {
        Self::decode_keyfile(bytes).and_then(|p| {
            let prover = prover(p.account.proof.uniqueness_window)?;
            Self::build(p, prover)
        })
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
    /// can neither ratchet nor sign again. The same holds for the escrow
    /// accounts its take-backs run: a copy holding a signed sweep is not
    /// earlier than one that does not account for that sweep on its own
    /// evidence ([`Self::sweeps_kept_by`]).
    pub fn precedes(&self, later: &Self) -> bool {
        self.id_ledger == later.id_ledger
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
            && self.escrows_opened <= later.escrows_opened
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

/// A fresh seed for a prove call, drawn from the OS RNG: the randomness a
/// prover expands its own from. [`Mock`] ignores it.
fn prover_seed() -> [u8; 32] {
    rand::make_rng::<StdRng>().random()
}

/// An account's keys, derived from its mnemonic and the ledger its ID is
/// bound to alone: its addresses, mailbox keys and first nullifier, with no
/// state and no proof. What a party that only names an account (a gift)
/// needs; [`Wallet`] derives the same.
#[derive(Debug, Clone)]
pub struct AccountKeys {
    id: ID,
    identity: Digest,
    network: NetworkId,
}

impl AccountKeys {
    /// The keys of the account `mnemonic` makes with its ID bound to
    /// `ledger`, on `network`, as [`Wallet::from_mnemonic_with_prover`]
    /// makes it.
    pub fn from_mnemonic(
        mnemonic: &Mnemonic,
        ledger: LedgerRef,
        network: NetworkId,
    ) -> Result<Self, WalletError> {
        let id = ID {
            randomness: IDSeed(seed_of(entropy_of(mnemonic)?)),
            ledger,
        };
        let identity = id.identity();
        Ok(Self {
            id,
            identity,
            network,
        })
    }

    /// The mailbox opening of the address at `index` ([`Wallet::opening_at`]).
    pub fn opening_at(&self, index: u32) -> MailboxOpening {
        opening_at(&self.id.randomness, &self.identity, index)
    }

    /// The first receiving address ([`Wallet::address`]).
    pub fn address(&self) -> Address {
        self.opening_at(0).address()
    }

    /// The secret mailbox key of the address at `index`.
    pub fn mailbox_key(&self, index: u32) -> PrivateKey {
        self.id.randomness.mailbox_key(index)
    }

    /// The nullifier the account's first spend publishes: a fresh account's
    /// [`Wallet::next_nullifier`].
    pub fn first_nullifier(&self) -> Nullifier {
        Nullifier::from(self.id.ephemeral_privkey(0).derive_pubkey())
    }

    /// The root of a fresh account's anchor: the ledger its ID is bound to.
    pub fn anchor(&self) -> StateRoot {
        StateRoot::of(&self.id.ledger)
    }

    /// A request for the first address on `chain`, naming `courier`, signed
    /// as [`Wallet::signed_request`] signs it.
    pub fn signed_request(
        &self,
        chain: Chain,
        courier: Option<String>,
    ) -> Result<PaymentRequest, RequestError> {
        let request = PaymentRequest {
            courier,
            ..PaymentRequest::new(chain, self.network, self.opening_at(0), [0; 16])
        };
        sign_with(request, &self.mailbox_key(0))
    }
}

/// The mailbox opening `(Q, b)` of the address at `index` of the account of
/// `seed` and `identity`.
fn opening_at(seed: &IDSeed, identity: &Digest, index: u32) -> MailboxOpening {
    MailboxOpening {
        key: seed.mailbox_key(index).derive_pubkey(),
        binding: Address::binding(identity, &seed.address_blind(index)),
    }
}

/// `request` with a fresh nonce, signed by `key`.
fn sign_with(request: PaymentRequest, key: &PrivateKey) -> Result<PaymentRequest, RequestError> {
    PaymentRequest {
        nonce: rand::make_rng::<StdRng>().random(),
        signature: None,
        ..request
    }
    .signed(key)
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
            identifier: coin.seed,
            recipient: coin.recipient.to_bytes(),
            amount: coin.amount.0,
        }
    }

    /// The [`Coin`] this code names, as the sender addressed it, untimed.
    pub fn coin(&self) -> Coin {
        Coin {
            seed: self.identifier,
            recipient: Address(self.recipient),
            amount: Value(self.amount),
            // A coin code carries no time: the receiver learns it from the
            // coin's check (`SentCoin::check`).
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

pub use glass_core::relations::coin::SentCoin;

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
    /// A coin that decoded but does not check ([`SentCoin::check`]), or a
    /// pending coin that does not open, or one under another window.
    CoinProofRejected,
    /// A publication proof that does not verify under the pinned validator,
    /// or is not for this wallet's nullifier ([`InclusionResponse::verify`]).
    PublicationRejected,
    /// Expiry evidence for the pending sigil that does not verify under the
    /// signed root: it may have landed, or may still land
    /// ([`Wallet::abandon_dead_finalisation`]).
    ExclusionRejected,
    /// A new ledger root could not be proven to extend the wallet's trusted
    /// anchor (stale, forged, or missing consistency proof).
    UnchainableRoot,
    /// A range proof did not show the next nullifier unspent over the whole
    /// lifetime of the current key.
    NotLifetimeUnique,
    /// A nullifier's list that does not link over the account's head, or
    /// does not hold the block Disprove is folding
    /// ([`Wallet::contest_step`]).
    ListRejected,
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
                "the pending sigil is not shown past its last admissible block without landing — it \
                 may have landed or still land; run `ratchet`"
            ),
            WalletError::ListRejected => write!(
                f,
                "the pending sigil's list does not link over the account's excluded head"
            ),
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
    use glass_core::testing::{Ranges, unchained};

    fn wallet(secret: u8) -> Wallet {
        wallet_with_window(secret, B)
    }

    fn wallet_with_window(secret: u8, uniqueness_window: u32) -> Wallet {
        build_at_with_window(
            [secret; 32],
            secret as u128,
            LedgerRef::genesis(),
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
            Wallet::from_mnemonic_with_prover(&mut rng, &mnemonic, LedgerRef::genesis(), same)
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
            Wallet::generate_at_with_prover(&mut rng, LedgerRef::genesis(), zero),
            Err(WalletError::Relation(_))
        ));
        let mnemonic = Mnemonic::from_entropy(&[7; 16]).unwrap();
        assert!(matches!(
            Wallet::from_mnemonic_with_prover(&mut rng, &mnemonic, LedgerRef::genesis(), zero),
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
            refuses_genesis: false,
        };
        let mut rng = rand::make_rng::<StdRng>();
        let mut w =
            Wallet::generate_at_with_prover(&mut rng, LedgerRef::genesis(), prover).unwrap();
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
        w.keep_note(coin.seed, b"instructions".to_vec());
        w.begin_payment(&before);
        assert_eq!(w.unmake_payment(), Some(vec![0]));
        assert_eq!(w.note(&coin.seed), None);
        let again = w.send(wallet(2).address(), Value(3)).unwrap();
        assert_eq!(again.seed, coin.seed);
        assert_eq!(w.note(&again.seed), None);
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
        w.new_address();
        let index = w.addresses_issued() - 1;
        let id = w
            .contacts_mut()
            .add("payee".into(), request.clone(), index, false, 0, None);
        assert_eq!(id, 0);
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
        let mut removed = w.clone();
        removed.remove_contact(id, None, 3);
        let mut removed = Wallet::from_keyfile(&removed.to_keyfile()).unwrap();
        assert_eq!(removed.unmake_payment(), Some(vec![0]));
        let record = &removed.contacts().received()[0];
        assert_eq!(record.state, RequestState::Dismissed);
        assert!(record.dismissed_by_removal);
        assert_eq!(record.changed_at, 3);
        assert_eq!(w.unmake_payment(), Some(vec![0]));
        assert_eq!(w.contacts().received(), before.contacts().received());
        assert_eq!(w.contacts().received()[0].state, RequestState::Open);
        assert!(!w.contacts().is_tombstoned(&hash, 0));
    }

    /// A keyfile saved before request amounts were bounded may hold a
    /// request received or sent above the maximum money: it opens, without
    /// them, and keeps the rest. An interrupted payment saved with it does
    /// not bring the request back when it is unmade.
    #[test]
    fn a_keyfile_holding_a_request_above_the_maximum_money_opens_without_it() {
        use crate::contacts::{Arrival, Card, RequestState, SentRequest};
        use glass_core::parameters::MAX_MONEY;
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let mut payee = wallet(2);
        let mut ask = |amount: u64| {
            payee.new_address();
            let request = PaymentRequest {
                amount: Some(Value(amount)),
                ..payee.request_for(Chain::Local, payee.addresses_issued() - 1)
            };
            // Signed as a wallet signed before the bound, which `signed`
            // refuses now.
            let key = payee.mailbox_key(payee.addresses_issued() - 1);
            let signature = glass_core::courier::sign(&key, &request.request_hash().unwrap());
            PaymentRequest {
                signature: Some(signature),
                ..request
            }
        };
        let (over, most) = (ask(MAX_MONEY + 1), ask(MAX_MONEY));
        let card = payee
            .signed_card(Chain::Local, payee.addresses_issued() - 1, None)
            .unwrap();
        w.new_address();
        let index = w.addresses_issued() - 1;
        let id = w
            .contacts_mut()
            .add("payee".into(), card, index, false, 0, None);
        for (n, request) in [&over, &most].into_iter().enumerate() {
            let arrival = Arrival {
                courier: "http://courier.test".into(),
                index: 0,
                entry: [n as u8; 32],
                posted_at: 1,
            };
            let hash = request.request_hash().unwrap();
            assert!(
                w.contacts_mut()
                    .take_request(request, hash, id, request.mailbox(), arrival)
            );
            w.contacts_mut()
                .get_mut(id)
                .unwrap()
                .requests
                .push(SentRequest {
                    index: 0,
                    request: Card(request.clone()),
                    created_at: 1,
                    state: RequestState::Open,
                    changed_at: 1,
                });
        }
        let before = w.clone();
        w.send(wallet(3).address(), Value(3)).unwrap();
        w.begin_payment(&before);
        let mut opened = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        let received = |w: &Wallet| -> Vec<PaymentRequest> {
            w.contacts()
                .received()
                .iter()
                .map(|r| r.request.0.clone())
                .collect()
        };
        assert_eq!(received(&opened), std::slice::from_ref(&most));
        let sent: Vec<_> = opened
            .contacts()
            .get(id)
            .unwrap()
            .requests
            .iter()
            .map(|r| &r.request.0)
            .collect();
        assert_eq!(sent, [&most]);
        assert_eq!(opened.contacts().open_requests().count(), 1);
        assert_eq!(opened.unmake_payment(), Some(vec![0]));
        assert_eq!(received(&opened), std::slice::from_ref(&most));
        assert_eq!(opened.contacts().open_requests().count(), 1);
    }

    /// A payment to a signed request unmade as interrupted after a reload
    /// takes back its evidence and leaves the contacts as they were before
    /// it, the earlier payments' evidence included.
    #[test]
    fn an_unmade_payment_takes_back_its_payment_to_a_request() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let payee = wallet(2).address();
        w.send(payee, Value(1)).unwrap();
        w.contacts_mut().paid_by([1; 32], 0);
        let before = w.clone();
        w.send(payee, Value(2)).unwrap();
        w.contacts_mut().paid_by([2; 32], 1);
        w.begin_payment(&before);
        let mut reloaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reloaded.unmake_payment(), Some(vec![1]));
        assert_eq!(reloaded.contacts(), before.contacts());
        assert_eq!(
            reloaded
                .contacts()
                .request_payments(&[1; 32])
                .collect::<Vec<_>>(),
            [0]
        );
        assert_eq!(reloaded.contacts().request_payments(&[2; 32]).count(), 0);
    }

    #[test]
    fn the_wallet_keeps_the_blind_its_prover_returns() {
        let prover = glass_core::testing::Shim {
            mock: MOCK,
            rejects: false,
            reblind: true,
            refuses_genesis: false,
        };
        let mut rng = rand::make_rng::<StdRng>();
        let mut w =
            Wallet::generate_at_with_prover(&mut rng, LedgerRef::genesis(), prover).unwrap();
        assert_eq!(w.proof.commitment, w.state.record().commit(w.state_blind));
        let genesis_blind = w.state_blind;
        w.mint(Value(1)).unwrap();
        let handed = (w.id().randomness).state_blind(genesis_blind, &w.state.record().core(0));
        assert_ne!(handed, genesis_blind, "a changed core takes a fresh blind");
        assert_eq!(w.state_blind, handed.wrapping_add(1));
        assert_eq!(w.proof.commitment, w.state.record().commit(w.state_blind));
        let reloaded = Wallet::from_keyfile_with_prover(&w.to_keyfile(), prover).unwrap();
        assert_eq!(reloaded.account().blind(), w.state_blind);
    }

    fn test_bridge_key() -> PublicKey {
        glass_core::claim::withdrawal::BridgeKey::new(
            secp256k1::SecretKey::from_slice(&[24; 32]).unwrap(),
        )
        .public()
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
                Value(1),
                "http://bridge.test".into(),
                test_bridge_key(),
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
                "http://bridge.test".into(),
                test_bridge_key(),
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
        /// [`Wallet::finalise`] for a wallet caught up, as every test wallet
        /// at the genesis root is. Tests that have moved the wallet on catch
        /// it up over their own ledger first ([`Self::sign_on`]).
        fn sign(&mut self) -> Result<Transaction, WalletError> {
            self.finalise()
        }

        /// [`Wallet::finalise`] after one Exclude step over the range
        /// `ranges` serves for the pending key from the account's anchor to
        /// the ledger state held.
        fn sign_on(&mut self, ranges: &impl Ranges) -> Result<Transaction, WalletError> {
            catch_up(self, ranges, self.ledger_state())?;
            self.finalise()
        }
    }

    /// Catch `w` up onto `to`, a root of `ranges`'s ledger: one Exclude
    /// step ([`glass_core::testing::catch_up`]).
    fn catch_up(w: &mut Wallet, ranges: &impl Ranges, to: StateRoot) -> Result<(), WalletError> {
        let (ledger, tiles, chain) = glass_core::testing::catch_up(
            ranges,
            w.next_nullifier(),
            &w.anchor(),
            &w.ledger(),
            &to,
        );
        w.exclude(ledger, &tiles, chain)
    }

    /// `pending`, handed over again under another sigil of `w`'s key: a
    /// prepare statement over the same pending tree with commitment
    /// core `dummy(n)` at another sigil anchor, tagged under `w`'s MAC key,
    /// its stub proof made for it, signed and receipted. What a sender
    /// re-signing its state hands over.
    fn replaced(w: &Wallet, pending: &PendingCoin, n: u128) -> PendingCoin {
        use glass_core::relations::prepare::PrepareProof;
        let mut replacement = pending.clone();
        let sigil_anchor = fake_ledger(n as u8);
        let core = AccountStateCommitment::dummy(n);
        let PrepareStatement::Sigil {
            nf,
            excluded,
            pending: tree,
            ..
        } = pending.coin.prepared.statement
        else {
            unreachable!("a pending coin's statement is a sigil")
        };
        let d = sigil_digest(&nf, &core, &sigil_anchor);
        let entry = Entry {
            d,
            t: tag(&d, &w.mac_key()),
        };
        let statement = PrepareStatement::Sigil {
            entry,
            nf,
            core: core.0,
            sigil_anchor,
            excluded,
            pending: tree,
            form: Form::First,
        };
        replacement.coin.prepared.statement = statement;
        replacement.coin.prepared.proof = PrepareProof(statement.digest());
        replacement.sigil = w
            .ephemeral_privkey()
            .sign_account_state(&core, &sigil_anchor, entry.t);
        replacement.receipt =
            Receipt::L1(glass_core::testing::test_publisher().receipt(&replacement.sigil));
        replacement
    }

    /// Credit `coin` to `w` ([`Wallet::receive_proof`]), its time placed
    /// against `w`'s ledger state ([`glass_core::testing::chain_between`]).
    fn credit(
        w: &mut Wallet,
        ranges: &impl Ranges,
        coin: &SentCoin,
    ) -> Result<LedgerRef, WalletError> {
        let time = coin.time().expect("a coin with its time");
        let chain = glass_core::testing::chain_between(ranges, &w.ledger(), &time);
        w.receive_proof(coin, &chain)
    }

    /// The ledger behind `root` in `ledger`'s history.
    fn ledger_of(
        ledger: &glass_core::ledger::Ledger<impl glass_core::ledger::SigilStore>,
        root: &StateRoot,
    ) -> LedgerRef {
        ledger.ledger_ref_of(root).expect("a root of this ledger")
    }

    /// The consensus window the stand-in ranges are tiled to.
    const B: u32 = glass_core::parameters::UNIQUENESS_WINDOW;
    const MOCK: Mock = Mock {
        uniqueness_window: B,
    };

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

    /// Where the sigil `prepared` states landed in `ledger`, as a service
    /// answers `Proofs::locate`: its published record after the excluded
    /// anchor, its block the newest of its ledger, the segment after it,
    /// and the prefix from that anchor. `None` before it lands.
    pub(super) fn landing_in<I: glass_core::ledger::SigilStore>(
        ledger: &glass_core::ledger::Ledger<I>,
        prepared: &Prepared,
    ) -> Option<Landing> {
        let PrepareStatement::Sigil {
            entry,
            nf,
            excluded,
            ..
        } = prepared.statement
        else {
            return None;
        };
        landing_at(ledger, Nullifier(nf), &excluded.anchor, |e| *e == entry)
    }

    /// [`landing_in`] for the first entry under `nf` after `anchor` that
    /// `landed` picks, whoever's sigil it is.
    fn landing_at<I: glass_core::ledger::SigilStore>(
        ledger: &glass_core::ledger::Ledger<I>,
        nf: Nullifier,
        anchor: &LedgerRef,
        landed: impl Fn(&Entry) -> bool,
    ) -> Option<Landing> {
        let tip = ledger.history_leaf_count() - 1;
        let blocks = ledger.list_blocks(&nf, anchor.n, tip)?;
        let entry = blocks.iter().flat_map(|b| &b.entries).find(|e| landed(e))?;
        let (inclusion, rest) = ledger.landing(&nf, entry, anchor.n).ok()?;
        let prefix = ledger.history_consistency_between_roots(
            &StateRoot::of(anchor).digest(),
            &StateRoot::of(&inclusion.block.ledger()).digest(),
        )?;
        Some(Landing::new(inclusion, rest, prefix))
    }

    /// Where `w`'s pending sigil landed on `archive`.
    fn landing(w: &Wallet, archive: &glass_core::archive::Archive) -> Landing {
        landing_in(
            archive.ledger(),
            w.pending_prepared().expect("a pending sigil"),
        )
        .expect("the pending sigil landed")
    }

    /// The root of the ledger `landing` landed in.
    fn root_of(landing: &Landing) -> StateRoot {
        StateRoot::of(&landing.published_at)
    }

    /// A ratchet `next` refuses with `why`.
    fn refused(why: &'static str) -> Result<Vec<Coin>, WalletError> {
        Err(WalletError::Relation(RelationError::Violated(why)))
    }

    /// Land `tx` on `archive` in block `height` and ratchet on it — the
    /// CLI's `ratchet` — so the wallet can publish again.
    fn land(
        w: &mut Wallet,
        archive: &mut glass_core::archive::Archive,
        height: u32,
        tx: &Transaction,
    ) -> Landing {
        archive.ingest_block(height, [glass_core::testing::bundle(&[tx.sigil])]);
        let landing = landing(w, archive);
        w.ratchet(&landing, &attest(root_of(&landing))).unwrap();
        landing
    }

    fn test_archive() -> glass_core::archive::Archive {
        glass_core::archive::Archive::new_for_testing(B)
    }

    /// A genesis wallet on `seed`, bound to `ledger`. `build` re-derives
    /// the state's identity and key material, so this passes the genesis state
    /// through the same construction [`Wallet::generate_at`] uses.
    fn build_at(seed: [u8; 32], state_blind: u128, ledger: LedgerRef) -> Wallet {
        build_at_with_window(seed, state_blind, ledger, B)
    }

    fn build_at_with_window(
        seed: [u8; 32],
        state_blind: u128,
        ledger: LedgerRef,
        uniqueness_window: u32,
    ) -> Wallet {
        let state = AccountRecord::genesis(&ID {
            randomness: IDSeed(seed),
            ledger,
        });
        let Account { state, proof, .. } = Mock { uniqueness_window }
            .genesis(state, state_blind, [0; 32])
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
                    id_ledger: ledger,
                    network: NetworkId::unbound(),
                    ratcheted: Vec::new(),
                    addresses_issued: 1,
                    lookahead_couriers: BTreeMap::new(),
                    contacts: Contacts::default(),
                    pending: None,
                    attempt: None,
                    incoming: Vec::new(),
                    failed_incoming: Vec::new(),
                    proof,
                    history: Vec::new(),
                    received_coins: Vec::new(),
                    sent_coins: Vec::new(),
                    finalisations: Vec::new(),
                    withdrawals: Vec::new(),
                    app_data: Vec::new(),
                    lightning: Vec::new(),
                    notes: BTreeMap::new(),
                    noted_addresses: BTreeSet::new(),
                    kept_proofs: Vec::new(),
                    escrows: Vec::new(),
                    escrows_opened: 0,
                    lost_sweeps: Vec::new(),
                    payees: Vec::new(),
                    upload_pending: None,
                    named: Vec::new(),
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
        w.stamp_transfer(w.last_transfer().unwrap().id, Some(1_700_000_000));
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
        let again = Wallet::from_mnemonic(&mut rng, &words, LedgerRef::genesis());
        assert_eq!(again.identity(), w.identity());
        assert_eq!(again.address(), w.address());
    }

    /// An account's keys alone, with no prover, derive what a fresh wallet of
    /// the same words and root derives, and sign a request it would sign.
    #[test]
    fn account_keys_are_a_fresh_wallets() {
        let mut rng = rand::make_rng::<StdRng>();
        let words = Mnemonic::from_entropy(&[5; 16]).unwrap();
        let network = NetworkId::unbound();
        let wallet = Wallet::from_mnemonic(&mut rng, &words, LedgerRef::genesis());
        let keys = AccountKeys::from_mnemonic(&words, LedgerRef::genesis(), network).unwrap();
        assert_eq!(keys.address(), wallet.address());
        assert_eq!(keys.opening_at(3), wallet.opening_at(3));
        assert_eq!(keys.mailbox_key(3), wallet.mailbox_key(3));
        assert_eq!(keys.first_nullifier(), wallet.next_nullifier());
        assert_eq!(keys.anchor(), wallet.anchor());
        let request = keys
            .signed_request(Chain::Test, Some("https://c.test".into()))
            .unwrap();
        assert_eq!(request.verify_for(Chain::Test, network), Ok(()));
        let expected = wallet
            .signed_request(Chain::Test, 0, Some("https://c.test".into()), None, None)
            .unwrap();
        assert_eq!(
            PaymentRequest {
                nonce: expected.nonce,
                signature: None,
                ..request
            },
            PaymentRequest {
                signature: None,
                ..expected
            }
        );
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
        // A verified landing L2-confirms the pending sigil's payments,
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
        let mut w = Wallet::generate_at(
            &mut rng,
            archive
                .ledger()
                .ledger_ref_of(&archive.ledger().root())
                .unwrap(),
        );
        let words = w.mnemonic().unwrap();
        w.mint(Value(5)).unwrap();
        w.new_address();
        w.send(wallet(2).address(), Value(2)).unwrap();
        // A tip's handle is the payment's own, so the backup restores it.
        w.tip_transfer(w.last_transfer().unwrap().id, "dave", None);
        w.sign_on(&archive).unwrap();
        w.count_revision();
        assert_ne!(
            Wallet::from_mnemonic(&mut rng, &words, LedgerRef::genesis()).identity(),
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
        assert_eq!(
            from_backup.last_transfer().unwrap().tip.as_deref(),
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
        resigned.pending.as_mut().unwrap().sigil.anchor = 7;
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
            seed.backup_cipher_key().to_vec(),
            seed.backup_key().0.secret_bytes().to_vec(),
            seed.master_xpriv(&w.id_accumulator())
                .private_key
                .secret_bytes()
                .to_vec(),
        ];
        for index in 0..=w.index + 1 {
            secrets.push(
                seed.ephemeral_privkey(&w.id_accumulator(), index)
                    .0
                    .secret_bytes()
                    .to_vec(),
            );
            secrets.push(w.id().mac_key(index).to_vec());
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

    /// Format 51 changed the account record, so a faucet keyfile of format
    /// 47 to 49 no longer decodes, as the faucet's own path or otherwise:
    /// formats before 51 are refused, with no migration.
    #[test]
    fn format_47_to_49_faucet_keyfiles_are_refused() {
        for older in [
            &include_bytes!("../tests/fixtures/pending-format47-no-sent.bin")[..],
            &include_bytes!("../tests/fixtures/pending-format48-no-sent.bin")[..],
            &include_bytes!("../tests/fixtures/pending-format49-no-sent.bin")[..],
        ] {
            assert!(Wallet::keyfile_is_older(older));
            assert_eq!(Wallet::from_keyfile(older), Err(WalletError::BadKeyfile));
            assert_eq!(
                Wallet::from_faucet_keyfile(older),
                Err(WalletError::BadKeyfile)
            );
        }
    }

    /// A paid introduced request recorded in the contacts is saved with the
    /// keyfile, and a reload holds it as it was.
    #[test]
    fn a_paid_introduced_request_survives_a_keyfile_reload() {
        let mut w = wallet(1);
        let introducer = wallet(2);
        w.new_address();
        let request = w
            .signed_request(Chain::Local, 0, None, Some(Value(3)), Some("Coffee".into()))
            .unwrap();
        let card = introducer
            .signed_card(Chain::Local, 0, Some("https://courier.test".into()))
            .unwrap()
            .mailbox();
        assert!(
            w.contacts_mut()
                .record_paid_introduced(card, [(request.clone(), 10, 20)])
        );
        let reloaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        let [record] = reloaded.contacts().paid_introduced() else {
            panic!("one record");
        };
        assert_eq!(record.card, card);
        assert_eq!(record.request.0, request);
        assert_eq!(record.hash(), request.request_hash().ok());
        assert_eq!((record.posted_at, record.paid_at), (10, 20));
        assert!(reloaded == w);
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
        w.proof.commitment = glass_core::claim::sigil::AccountStateCommitment([9u8; 32]);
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
        assert_eq!(w.state.sent_opening(0), clean.state.sent_opening(0));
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
    /// expiry evidence (`docs/shielded-csv-sigil-mac.md` §10 item 12) shows
    /// its last admissible block, `A` blocks past its anchor, passed without
    /// its entry. Until then there is no evidence and it must be resent;
    /// once abandoned, a fresh sigil commits a different state.
    #[test]
    fn a_dead_finalisation_is_abandoned() {
        use glass_core::parameters::MAX_ANCHOR_AGE;
        use glass_core::testing::{bundle, sigil};
        use glass_core::vrpc::candidate_expiry;

        let mut vrpc = glass_core::testing::range_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);
        let root1 = vrpc.non_inclusion(Nullifier::RESERVED).root;
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, glass_core::testing::ledger_ref(&vrpc, &root1));
        w.mint(Value(5)).unwrap();
        let (_, tx) = pay_on(&mut w, &vrpc, wallet(2).address(), Value(1));
        let nullifier = tx.sigil.nullifier();
        assert_eq!(
            tx.sigil.anchor,
            glass_core::testing::ledger_ref(&vrpc, &root1).n
        );

        // One block on: unpublished, but still fresh — no evidence yet.
        let mut anchor = vrpc.ledger().lock().unwrap().tip();
        let filler = |i: u128, anchor: LedgerRef| {
            let mut bytes = [0u8; 32];
            bytes[..16].copy_from_slice(&(1_000_000 + i).to_le_bytes());
            IDSeed(bytes)
                .genesis_privkey(&ZERO_DIGEST)
                .sign_account_state(&AccountStateCommitment::dummy(i), &anchor, [0; 16])
        };
        vrpc.ingest_block(2, [bundle(&[filler(2, anchor)])]);
        assert_eq!(candidate_expiry(vrpc.ledger(), nullifier, &root1), None);
        assert!(w.ratchet_pending());

        // `A` blocks past the anchor: dead.
        for i in 3..=u128::from(MAX_ANCHOR_AGE) + 1 {
            anchor = vrpc.ledger().lock().unwrap().tip();
            vrpc.ingest_block(i as u32, [bundle(&[filler(i, anchor)])]);
        }
        let expiry = candidate_expiry(vrpc.ledger(), nullifier, &root1).unwrap();
        // Evidence for someone else's nullifier proves nothing about this
        // sigil.
        let other = candidate_expiry(vrpc.ledger(), sigil(9).nullifier(), &root1).unwrap();
        assert_eq!(
            w.abandon_dead_finalisation(&attest(other.root), &other, &Consensus::DEFAULT),
            Err(WalletError::ExclusionRejected)
        );
        // Nor does the right evidence when the validator attested another
        // root.
        assert_eq!(
            w.abandon_dead_finalisation(&attest(root1), &expiry, &Consensus::DEFAULT),
            Err(WalletError::ExclusionRejected)
        );
        w.abandon_dead_finalisation(&attest(expiry.root), &expiry, &Consensus::DEFAULT)
            .unwrap();
        assert!(!w.ratchet_pending());
        // The coins are still pending, and the fresh sigil, anchored at the
        // new tip, commits to the same core under another digest and tag
        // (`docs/shielded-csv-sigil-mac.md` §3.2).
        assert_eq!(w.sent_coins().len(), SEND_SLOTS);
        let tip = vrpc.non_inclusion(Nullifier::RESERVED).root;
        catch_up(&mut w, &vrpc, tip).unwrap();
        let fresh = w.finalise().unwrap();
        assert_eq!(fresh.sigil.msg, tx.sigil.msg);
        assert_ne!(fresh.sigil.t, tx.sigil.t);
        assert_eq!(fresh.sigil.nullifier(), nullifier);
        assert_eq!(
            fresh.sigil.anchor,
            glass_core::testing::ledger_ref(&vrpc, &tip).n
        );

        // A sigil that did land is never abandoned: its entry is in the
        // list, so the evidence does not verify.
        vrpc.ingest_block(MAX_ANCHOR_AGE + 2, [bundle(&[fresh.sigil])]);
        for i in u128::from(MAX_ANCHOR_AGE) + 3..=2 * u128::from(MAX_ANCHOR_AGE) + 2 {
            anchor = vrpc.ledger().lock().unwrap().tip();
            vrpc.ingest_block(i as u32, [bundle(&[filler(i, anchor)])]);
        }
        let landed = candidate_expiry(vrpc.ledger(), nullifier, &tip).unwrap();
        assert_eq!(
            w.abandon_dead_finalisation(&attest(landed.root), &landed, &Consensus::DEFAULT),
            Err(WalletError::ExclusionRejected)
        );
    }

    /// A wallet driven through every account transition in the order a
    /// real account meets them: genesis, mint, a received coin, two Sends
    /// on one state, the Ratchet on their landing, a catch-up, a Send,
    /// and the Ratchet that finalises it. Each transition is proved by the
    /// wallet's prover from the account the last one returned, so the chain
    /// only closes if the wallet computes, at every step, exactly the state
    /// the relations accept; every account it holds opens to its own state.
    #[test]
    fn a_wallet_satisfies_the_whole_relation_chain() {
        let mut archive = test_archive();
        archive.ingest_block(
            1,
            [glass_core::testing::bundle(&[glass_core::testing::sigil(
                1,
            )])],
        );
        let mut sender = wallet(3);
        sender.mint(Value(20)).unwrap();
        let mut w = wallet(1);
        let (coin, tx) = pay(&mut sender, w.address(), Value(4));
        let landing = land(&mut sender, &mut archive, 2, &tx);
        let coin = sender.coin_proof(&CoinCode::new(&coin)).unwrap();
        let chain = relations::Chain::Extends(archive.chain(&w.ledger_state(), &root_of(&landing)));
        w.receive_proof(&coin, &chain).unwrap();
        assert!(w.account().verify(&MOCK));
        assert_eq!(w.ledger_state(), root_of(&landing));
        w.send(wallet(2).address(), Value(1)).unwrap();
        w.send(wallet(2).address(), Value(2)).unwrap();
        let tx = w.sign_on(&archive).unwrap();
        land(&mut w, &mut archive, 3, &tx);
        assert!(w.account().verify(&MOCK));
        assert_eq!(w.state.finalised_sent().len(), 2 * SEND_SLOTS);
        archive.ingest_block(
            4,
            [glass_core::testing::bundle(&[glass_core::testing::sigil(
                4,
            )])],
        );
        catch_up(&mut w, &archive, archive.ledger().root()).unwrap();
        assert_eq!(w.anchor(), archive.ledger().root());
        w.send(wallet(2).address(), Value(1)).unwrap();
        let tx = w.sign().unwrap();
        land(&mut w, &mut archive, 5, &tx);
        assert!(w.account().verify(&MOCK));
        assert_eq!(w.balance(), Value(0));
        assert_eq!(w.state.finalisations().len(), 2);
        assert_eq!(Wallet::from_keyfile(&w.to_keyfile()).unwrap(), w);
    }

    /// Seventeen payments at once fill one Send and start a second. Each is
    /// recorded, an unsigned batch unmakes whole, and once ratcheted on
    /// every payment is handed off, the fillers left out.
    #[test]
    fn payments_pack_sixteen_to_a_send() {
        let mut archive = test_archive();
        archive.ingest_block(
            1,
            [glass_core::testing::bundle(&[glass_core::testing::sigil(
                1,
            )])],
        );
        let mut w = wallet(3);
        w.mint(Value(200)).unwrap();
        let payments: Vec<(Address, Value)> =
            (1..=17).map(|i| (wallet(1).address(), Value(i))).collect();
        let before = w.clone();
        let coins = w.send_all(&payments).unwrap();
        assert_eq!(coins.len(), 17);
        assert_eq!(w.sent_coins().len(), 2 * SEND_SLOTS);
        assert_eq!(w.history().len(), before.history().len() + 17);
        w.begin_payment(&before);
        assert_eq!(w.unmake_payment().map(|ids| ids.len()), Some(17));
        assert_eq!(w.balance(), before.balance());
        assert!(w.sent_coins().is_empty());

        let coins = w.send_all(&payments).unwrap();
        let tx = w.sign().unwrap();
        land(&mut w, &mut archive, 2, &tx);
        assert!(
            w.finalised_coins()
                .map(|coin| coin.seed)
                .eq(coins.iter().map(|coin| coin.seed))
        );
        for coin in &coins {
            let proof = w.coin_proof(&CoinCode::new(coin)).unwrap();
            assert_eq!(proof.coin.amount, coin.amount);
            assert!(proof.check(&MOCK).is_ok());
        }
    }

    /// The sigil commits to Σ's core — the state it *finalises*, coin
    /// already in the pending tree and keys not yet rotated — not to the
    /// successor the ratchet leaves behind. That is the core the Ratchet
    /// opens.
    #[test]
    fn sigil_commits_to_the_state_being_finalised() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let recipient = wallet(2).address();

        // Σ, rebuilt independently: the same debit and the same coins.
        let mut finalised = w.state.record().clone();
        finalised
            .send(&finalised.coins_for(&[(recipient, Value(3))]))
            .unwrap();

        let core = |record: &AccountRecord, blind| AccountStateCommitment(record.core(blind));
        let (_, tx) = pay(&mut w, recipient, Value(3));
        assert_eq!(tx.sigil.msg, core(&finalised, w.state_blind));
        // The sigil nullifies Σ's own key, the one it commits to — and the
        // wallet still holds Σ until the ratchet.
        assert_eq!(tx.sigil.nullifier().0, finalised.nf_cur);
        assert!(w.ratchet_pending());
        assert_eq!(*w.state.record(), finalised);
        // Not the successor state, which the *next* sigil will commit to.
        land(&mut w, &mut test_archive(), 1, &tx);
        assert_ne!(tx.sigil.msg, core(w.state.record(), w.state_blind));
        // It is hidden by the wallet's blind — a different opening fails.
        assert_ne!(tx.sigil.msg, core(&finalised, w.state_blind ^ 1));
    }

    /// The account keeps the current key slot `(nf_cur, c_cur)` and the
    /// digest of the next one, and a ratchet shifts each one slot down, with
    /// a further slot entering behind them.
    /// The just-spent key is recovered via [`Wallet::last_nullifier`] rather
    /// than carried in the committed state.
    #[test]
    fn a_send_shifts_the_key_pipeline_down_one_slot() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();

        // A genesis account has spent nothing, so there is no last nullifier yet.
        assert_eq!(w.last_nullifier(), None);
        let id = w.id();
        let (spending, upcoming) = (w.state.record().nf_cur, id.nullifier_digest(1));
        assert_ne!(spending, upcoming);
        assert_eq!(w.state.record().c_cur, id.mac_commitment(0));
        assert_eq!(w.state.record().next_slot, id.key_slot(1));

        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        // The key the sigil exposed is the one the state named `nf_cur`; it
        // stays the state's key until the ratchet.
        assert_eq!(tx.sigil.nullifier().0, spending);
        assert_eq!(w.last_nullifier(), Some(tx.sigil.nullifier()));
        assert_eq!(w.state.record().nf_cur, spending);
        // The ratchet shifts the schedule: the upcoming key moves to the
        // front, and a further key enters behind it.
        let mut archive = test_archive();
        land(&mut w, &mut archive, 1, &tx);
        assert_eq!(w.last_nullifier(), Some(tx.sigil.nullifier()));
        assert_eq!(w.state.record().nf_cur, upcoming);
        assert_eq!(w.state.record().c_cur, id.mac_commitment(1));
        assert_eq!(w.state.record().next_slot, id.key_slot(2));

        // The next finalisation exposes what is now `nf_cur`, so each key is
        // named a full transition before the sigil that reveals it.
        let next = id.nullifier_digest(2);
        let (_, tx) = pay_on(&mut w, &archive, wallet(2).address(), Value(3));
        assert_eq!(tx.sigil.nullifier().0, upcoming);
        land(&mut w, &mut archive, 2, &tx);
        assert_eq!(w.state.record().nf_cur, next);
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
        w.set_ledger_state(ledger_of(archive.ledger(), &root));

        // The anchored send's nullifier is known in advance, and its sigil
        // commits to the anchored state's core, at its anchor.
        let expected_nullifier = w.next_nullifier();
        let mut finalised = w.state.record().clone();
        finalised
            .send(&finalised.coins_for(&[(wallet(2).address(), Value(3))]))
            .unwrap();
        let (_, tx) = pay_on(&mut w, &archive, wallet(2).address(), Value(3));
        assert_eq!(tx.sigil.nullifier(), expected_nullifier);
        // ...and is remembered for a later `ratchet`.
        assert_eq!(w.last_nullifier(), Some(expected_nullifier));
        let core = AccountStateCommitment(finalised.core(w.state_blind));
        assert_eq!(tx.sigil.msg, core);
        assert_eq!(tx.sigil.anchor, finalised.anchor.n);

        // A different ledger state opens to a different account commitment,
        // over the same core: Exclude moves it after signing
        // (`docs/shielded-csv-sigil-mac.md` §3.1).
        let mut other = finalised.clone();
        other.ledger_state = LedgerRef::genesis();
        assert_ne!(other.commit(w.state_blind), finalised.commit(w.state_blind));
        assert_eq!(AccountStateCommitment(other.core(w.state_blind)), core);

        // The anchor survives the keyfile round-trip.
        let reloaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reloaded, w);
        assert_eq!(reloaded.ledger_state(), root);
    }

    /// A ledger no history has, for tests where only its bytes matter.
    fn fake_ledger(byte: u8) -> LedgerRef {
        LedgerRef {
            root: [byte; 32],
            n: 1,
        }
    }

    /// The ID's accumulator is fixed at `generate` and feeds both halves of the
    /// account: the identity its addresses commit to, and the genesis key.
    #[test]
    fn the_id_accumulator_binds_the_identity_and_the_genesis_key() {
        let mut rng: StdRng = rand::make_rng();
        let seed = [7u8; 32];
        let build_at = |ledger: LedgerRef| build_at(seed, 1, ledger);

        // Same seed, different accumulator → a different account entirely:
        // different identity, different addresses, different genesis nullifier.
        // That is the ambiguity the spec's ID section exists to remove.
        let (a, b) = (build_at(fake_ledger(1)), build_at(fake_ledger(2)));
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
        w.set_ledger_state(fake_ledger(9));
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
                .receive(&coin, &IDSeed(bob.seed).address_blind(1), mallory.ledger()),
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
        let warm = Wallet::generate_at(&mut rng, ledger_of(archive.ledger(), &tip_root));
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
        let root1 = ledger.root();

        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at_with_window(
            &mut rng,
            ledger_of(&ledger, &root1),
            ledger.config().consensus.uniqueness_window,
        );
        assert_eq!(w.ledger_state(), root1);

        // A ledger that does not prove itself a successor is refused outright.
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        let root2 = ledger.root();
        let range = ledger.range_to(w.next_nullifier(), &w.anchor(), &root2);
        let to = range.range.tiles.last().unwrap().block.ledger();
        let unchained = relations::Chain::Extends(unchained());
        assert_eq!(
            w.clone().exclude(to, &range.range.tiles, unchained.clone()),
            Err(WalletError::UnchainableRoot)
        );

        // The genuine successor with its consistency proof advances.
        catch_up(&mut w, &ledger, root2).unwrap();
        assert_eq!(w.ledger_state(), root2);

        // A first spend's sigil is anchored to the bound root's lineage: the
        // wallet had a real anchor from birth.
        w.mint(Value(2)).unwrap();
        let (_, tx) = pay_on(&mut w, &ledger, wallet(2).address(), Value(1));
        assert_eq!(
            Some(tx.sigil.anchor),
            ledger.history_leaf_count_of(&root2.digest())
        );

        // Cold generation binds the genesis root, which is real history too:
        // its first advance also needs a consistency proof.
        let mut cold = Wallet::generate(&mut rng);
        assert_eq!(cold.ledger_state(), StateRoot::genesis());
        let range = ledger.range_to(cold.next_nullifier(), &cold.anchor(), &root2);
        assert_eq!(
            cold.clone().exclude(to, &range.range.tiles, unchained),
            Err(WalletError::UnchainableRoot)
        );
        catch_up(&mut cold, &ledger, root2).unwrap();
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
        let mut w =
            Wallet::generate_at_with_window(&mut rng, ledger_of(archive.ledger(), &anchor), B);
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

        // Generated warm: the genesis key's anchor is the root the ID bound.
        let root1 = archive.ledger().root();
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate_at(&mut rng, ledger_of(archive.ledger(), &root1));
        w.mint(Value(10)).unwrap();
        assert_eq!(w.anchor(), root1);
        assert_eq!(w.anchor(), root1);

        // Publishing rotates in the next key; finalising moves nothing, and
        // the ratchet anchors the key at the root of the block the sigil
        // landed in.
        let (_, tx) = pay_on(&mut w, &archive, wallet(2).address(), Value(1));
        assert_eq!(w.anchor(), root1);
        let landed = land(&mut w, &mut archive, 2, &tx);
        assert_eq!(w.anchor(), root_of(&landed));
        assert_eq!(w.ledger_state(), root_of(&landed));

        // Advance the ledger state over two more blocks, then publish again:
        // the key that publication rotates in only becomes spendable from
        // the block it lands in.
        archive.ingest_block(3, [bundle(&[sigil(3)])]);
        archive.ingest_block(4, [bundle(&[sigil(4)])]);
        let root4 = archive.ledger().root();
        // Catching up is an Exclude step: it moves the anchor over the
        // blocks it proves free of the key. Finalising moves nothing; the
        // key the sigil commits to becomes the account's at the ratchet,
        // anchored at the block the sigil landed in.
        catch_up(&mut w, &archive, root4).unwrap();
        assert_eq!(w.anchor(), root4);
        let (_, tx) = pay_on(&mut w, &archive, wallet(2).address(), Value(1));
        assert_eq!(w.anchor(), root4);
        let landed_again = land(&mut w, &mut archive, 5, &tx);
        assert_eq!(w.anchor(), root_of(&landed_again));
        assert_ne!(root_of(&landed_again), root4);

        // The anchor is committed state, so it persists.
        assert_eq!(
            Wallet::from_keyfile(&w.to_keyfile()).unwrap().anchor(),
            root_of(&landed_again)
        );
    }

    /// The keyfile of a wallet holding both a finalisation and a pending
    /// sigil, pinned by length and digest: it persists a prepare proof, the
    /// sent coins and finalisations behind the trees, and an account proof.
    #[test]
    fn a_keyfile_with_a_pending_and_a_finalisation_is_pinned() {
        let mut archive = test_archive();
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        land(&mut w, &mut archive, 1, &tx);
        pay_on(&mut w, &archive, wallet(2).address(), Value(2));
        assert!(w.pending.is_some() && !w.state.finalisations().is_empty());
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
                4244,
                "85f40cc9862efa435ae803f931cb392ee15493e8b24b6e3186438bcde1458bc1".to_string()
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
        let mut w =
            Wallet::generate_at_with_window(&mut rng, ledger_of(archive.ledger(), &anchor), B);
        w.mint(Value(10)).unwrap();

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
        // check once the PCD exists — see `coin_seed`).
        let doctored = CoinCode {
            recipient: mallory.address().to_bytes(),
            ..code
        };
        assert_ne!(
            doctored.identifier,
            glass_core::claim::coin::coin_seed(
                alice.state.record().hash(),
                3983,
                mallory.address(),
                Value(3)
            )
        );
    }

    #[test]
    fn coin_seeds_bind_the_recipient_and_amount() {
        // Two sends that differ *only* in payee, from the same account state.
        let mut to_bob = wallet(1);
        let mut to_mallory = wallet(1);
        to_bob.mint(Value(10)).unwrap();
        to_mallory.mint(Value(10)).unwrap();
        let bob = to_bob.send(wallet(2).address(), Value(3)).unwrap();
        let mallory = to_mallory.send(wallet(3).address(), Value(3)).unwrap();
        assert_ne!(bob.seed, mallory.seed);

        // ...and two that differ only in amount.
        let mut three = wallet(1);
        let mut four = wallet(1);
        three.mint(Value(10)).unwrap();
        four.mint(Value(10)).unwrap();
        let a = three.send(wallet(2).address(), Value(3)).unwrap();
        let b = four.send(wallet(2).address(), Value(4)).unwrap();
        assert_ne!(a.seed, b.seed);
    }

    #[test]
    fn delivery_reuses_only_the_same_finalisation_and_reopens_each_coin() {
        let mut archive = test_archive();
        let (mut alice, mut bob, mut carol) = (wallet(1), wallet(2), wallet(3));
        alice.mint(Value(10)).unwrap();
        let first = alice.send(bob.address(), Value(2)).unwrap();
        let second = alice.send(carol.address(), Value(3)).unwrap();
        let tx = alice.sign().unwrap();
        land(&mut alice, &mut archive, 0, &tx);

        let one = alice.coin_proof(&CoinCode::new(&first)).unwrap();
        let code = CoinCode::new(&second);
        let two = alice
            .coin_proof_reusing(&code, Some(&one.prepared))
            .unwrap();
        assert_eq!(one.prepared, two.prepared);
        assert_ne!(one.coin, two.coin);
        assert_ne!(one.opening, two.opening);
        let mut swapped = two.clone();
        swapped.opening = one.opening.clone();
        assert!(swapped.check(&alice.prover).is_err());
        credit(&mut bob, &archive, &one).unwrap();
        credit(&mut carol, &archive, &two).unwrap();
        assert_eq!(bob.balance(), Value(2));
        assert_eq!(carol.balance(), Value(3));

        // A fresh pass after a restart needs no cached material. A proof
        // under a different consensus window cannot supply this handoff.
        let mut alice = Wallet::from_keyfile(&alice.to_keyfile()).unwrap();
        assert_eq!(alice.coin_proof(&code).unwrap(), two);
        let mut wrong = one.prepared.clone();
        wrong.uniqueness_window += 1;
        assert_eq!(alice.coin_proof_reusing(&code, Some(&wrong)).unwrap(), two);

        let (later, tx) = pay_on(&mut alice, &archive, bob.address(), Value(1));
        let later = CoinCode::new(&later);
        assert_eq!(
            alice.coin_proof_reusing(&later, Some(&one.prepared)),
            Err(WalletError::NotFinalised)
        );
        land(&mut alice, &mut archive, 1, &tx);
        let another = alice
            .coin_proof_reusing(&later, Some(&one.prepared))
            .unwrap();
        assert_ne!(another.prepared.statement, one.prepared.statement);
        assert!(another.check(&alice.prover).is_ok());
        let earlier = alice
            .coin_proof_reusing(&code, Some(&another.prepared))
            .unwrap();
        assert_eq!(earlier, two);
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

        let landing = landing(&alice, &archive);
        let finalised = alice.ratchet(&landing, &attest(root_of(&landing))).unwrap();
        let proof = alice.coin_proof(&code).unwrap();

        // The coin's time is the ledger its sigil landed in, which its
        // finalisation records; the coin it hands over, timed, is the
        // finalised one.
        let published = landing.inclusion.block.ledger();
        assert_eq!(proof.time(), Some(published));
        assert_eq!(published, landing.published_at);
        assert!(!proof.coin.is_finalised());
        assert_eq!(proof.landing, None);
        // The statement is the finalisation of the pending tree the sigil
        // committed to: the one Send, finalised.
        assert_eq!(
            proof.prepared.statement,
            glass_core::relations::prepare::PrepareStatement::Finalised(
                alice.state.finalisations()[0]
            )
        );
        assert_eq!(proof.prepared.statement.pending().n, SEND_SLOTS as u64);
        assert_eq!(proof.coin.anchored(root_of(&landing)), finalised[0]);

        // The receiver checks the handoff string, checks the time against
        // the validator's signed root, then credits the coin.
        let wire: SentCoin = proof.to_string().parse().unwrap();
        assert_eq!(wire, proof);
        assert_eq!(wire.check(&alice.prover), Ok(published));
        // The time over itself, from the landing block.
        use glass_core::ledger::accumulator::{AppendOnlyAccumulator, History};
        let block = &landing.inclusion.block;
        let itself = History::reflexive_extension(&block.history_proof, &block.leaf()).unwrap();
        assert!(wire.anchor_is_attested(&attest(root_of(&landing)), &itself));
        assert!(!wire.anchor_is_attested(&attest(StateRoot::genesis()), &itself));
        credit(&mut bob, &archive, &wire).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.received_coins(), &[Received::Sent(finalised[0])]);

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
            "not hex".parse::<SentCoin>().err(),
            Some(glass_core::claim::coin::ParseCoinProofError)
        );
    }

    /// Ratcheting anchors at the sigil's own block, however many blocks
    /// landed before the landing was fetched: the landing is the ledger that
    /// block is the newest of, so a later consistency proof starts from that
    /// root.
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
        // Two more blocks before the landing is fetched.
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        archive.ingest_block(3, [bundle(&[sigil(3)])]);

        let landing = landing(&alice, &archive);
        assert_eq!(landing.inclusion.block.ordinal, 1);
        alice.ratchet(&landing, &attest(root_of(&landing))).unwrap();
        assert_eq!(alice.ledger_state(), root_of(&landing));
        assert_eq!(alice.anchor(), root_of(&landing));

        // The next catch-up chains from that root.
        archive.ingest_block(4, [bundle(&[sigil(4)])]);
        let tip = archive.ledger().root();
        catch_up(&mut alice, &archive, tip).unwrap();
        assert_eq!(alice.ledger_state(), tip);
        // The coin is still provable from the root it was finalised at.
        alice.coin_proof(&CoinCode::new(&_coin)).unwrap();
    }

    /// A coin finalised by an earlier ratchet keeps that ratchet's ledger as
    /// its time: the account, finalised again since, re-delivers it under a
    /// prepare proof of that earlier finalisation, which any past one
    /// serves.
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
        let landing1 = landing(&alice, &archive);
        alice
            .ratchet(&landing1, &attest(root_of(&landing1)))
            .unwrap();
        let old_code = CoinCode::new(&old_coin);
        let root1 = root_of(&landing1);

        // Second payment, confirmed at root 2: the account's anchor moves on.
        let (new_coin, tx2) = pay_on(&mut alice, &archive, bob.address(), Value(2));
        archive.ingest_block(2, [bundle(&[tx2.sigil])]);
        let landing2 = landing(&alice, &archive);
        alice
            .ratchet(&landing2, &attest(root_of(&landing2)))
            .unwrap();
        let root2 = root_of(&landing2);
        assert_ne!(root1, root2);
        assert_eq!(alice.anchor(), root2);
        assert_eq!(
            alice.finalised_coin(&old_code),
            Some(old_coin.anchored(root1))
        );
        assert!(
            alice
                .finalised_coins()
                .eq([old_coin.anchored(root1), new_coin.anchored(root2)])
        );

        // The old coin is timed at its own finalisation, root 1, and its
        // prepare proof states that finalisation, the account's first.
        let proof = alice.coin_proof(&old_code).unwrap();
        assert_eq!(proof.time().map(|time| StateRoot::of(&time)), Some(root1));
        assert_eq!(
            proof.prepared.statement,
            glass_core::relations::prepare::PrepareStatement::Finalised(
                alice.state.finalisations()[0]
            )
        );
        assert_eq!(
            proof.check(&alice.prover).map(|time| StateRoot::of(&time)),
            Ok(root1)
        );
        credit(&mut bob, &archive, &proof).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(
            bob.received_coins(),
            &[Received::Sent(old_coin.anchored(root1))]
        );
    }

    /// A ratchet takes up the pending sigil itself: the landing of another
    /// transition under the same key — a different core — is refused, as
    /// `next` refuses it.
    #[test]
    fn a_landing_of_another_sigil_under_the_same_key_is_refused() {
        use glass_core::testing::{bundle, sigil_committing_to_key};

        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));

        // Another transition signed by the same key over a different state:
        // the same nullifier, a different commitment.
        let other = sigil_committing_to_key(
            &IDSeed(w.seed).ephemeral_privkey(&w.id_accumulator(), 0),
            AccountStateCommitment([0xee; 32]),
        );
        assert_eq!(other.nullifier(), tx.sigil.nullifier());
        assert_ne!(other.msg, tx.sigil.msg);
        let mut archive = test_archive();
        archive.ingest_block(1, [bundle(&[other])]);
        let theirs = landing_at(
            archive.ledger(),
            other.nullifier(),
            &w.state.record().anchor,
            |e| e.t == other.t,
        )
        .unwrap();
        let before = w.clone();
        assert_eq!(
            w.ratchet(&theirs, &attest(root_of(&theirs))),
            refused("landing's list head is not the sigil's segment over the excluded head")
        );
        assert!(w.ratchet_pending());
        assert!(w == before);
    }

    /// A landing is taken under the root the validator attested: one in
    /// another ledger is refused before anything is read off it, and one of
    /// another nullifier's sigil by `next`.
    #[test]
    fn a_landing_is_verified_under_the_attested_root() {
        use glass_core::testing::{bundle, sigil};

        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(3));
        let mut archive = test_archive();
        archive.ingest_block(1, [bundle(&[tx.sigil, sigil(1)])]);
        let landing = landing(&w, &archive);

        assert_eq!(
            w.ratchet(&landing, &attest(StateRoot::genesis())),
            Err(WalletError::PublicationRejected)
        );
        let someone_elses = landing_at(
            archive.ledger(),
            sigil(1).nullifier(),
            &w.state.record().anchor,
            |_| true,
        )
        .unwrap();
        assert_eq!(
            w.ratchet(&someone_elses, &attest(root_of(&someone_elses))),
            refused("landing's list head is not the sigil's segment over the excluded head")
        );
        // A block of a later ledger, its root attested, is not the newest
        // of the ledger the landing names.
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        let later = landing_at(
            archive.ledger(),
            sigil(2).nullifier(),
            &w.state.record().anchor,
            |_| true,
        )
        .unwrap();
        let wrong_block = Landing {
            inclusion: glass_core::ledger::SigilInclusion {
                block: later.inclusion.block,
                ..landing.inclusion.clone()
            },
            ..landing.clone()
        };
        assert_eq!(
            w.ratchet(&wrong_block, &attest(root_of(&landing))),
            refused("landing block is not the newest of its ledger")
        );
        assert!(w.ratchet_pending());
        w.ratchet(&landing, &attest(root_of(&landing))).unwrap();
    }

    /// `next` bounds the landing at `B` blocks after the excluded anchor
    /// (`docs/shielded-csv-sigil-mac.md` §8): a sigil that lands later is
    /// refused to the ratchet and to the payee's completion. Consensus admits
    /// a sigil only `A ≤ B` blocks after its anchor, so here the prover's
    /// window is below the ledger's.
    #[test]
    fn a_landing_more_than_b_blocks_after_the_excluded_anchor_is_refused() {
        use glass_core::testing::{bundle, sigil};

        let (mut alice, bob) = (wallet_with_window(1, 2), wallet_with_window(2, 2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        alice.set_receipt(Receipt::L1(
            glass_core::testing::test_publisher().receipt(&tx.sigil),
        ));
        let pending = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();
        let mut archive = test_archive();
        archive.ingest_block(1, [bundle(&[sigil(1)])]);
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        archive.ingest_block(3, [bundle(&[tx.sigil])]);
        let late = landing(&alice, &archive);
        let why = "landing block is more than B blocks after the excluded point's anchor";
        assert_eq!(
            pending.complete(late.clone(), alice.prover()),
            Err(RelationError::Violated(why))
        );
        assert_eq!(alice.ratchet(&late, &attest(root_of(&late))), refused(why));
        assert!(alice.ratchet_pending());
    }

    /// A sigil ratchets the account once: ratcheting on the same landing
    /// again is refused — with nothing pending, and under the next pending
    /// sigil by `next` — and the finalisation list, and with it the relation
    /// a coin proof names, is unchanged.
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
        let landing = landing(&alice, &archive);
        alice.ratchet(&landing, &attest(root_of(&landing))).unwrap();
        assert_eq!(alice.ratcheted().len(), 1);
        assert_eq!(alice.ratcheted()[0], tx.sigil.nullifier());

        // The ledger moves on; the same landing is refused.
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        assert_eq!(
            alice.ratchet(&landing, &attest(root_of(&landing))),
            Err(WalletError::NothingToRatchet)
        );
        // Under the next pending sigil it lands nothing of the account's.
        let (_, next) = pay_on(&mut alice, &archive, bob.address(), Value(1));
        assert_ne!(next.sigil.nullifier(), tx.sigil.nullifier());
        assert!(alice.ratchet(&landing, &attest(root_of(&landing))).is_err());
        assert!(alice.ratchet_pending());
        assert_eq!(alice.ratcheted().len(), 1);
        let code = CoinCode::new(&coin);
        let time = alice.coin_proof(&code).unwrap().time();
        assert_eq!(
            time.map(|time| StateRoot::of(&time)),
            Some(root_of(&landing))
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

    #[test]
    fn reopening_rejects_a_transfer_id_that_disagrees_with_its_position() {
        let mut w = wallet(1);
        w.mint(Value(10)).unwrap();
        w.send(wallet(2).address(), Value(1)).unwrap();
        assert_eq!(w.history[0].id, 0);
        assert!(Wallet::from_keyfile(&w.to_keyfile()).is_ok());
        w.history[0].id = 1;
        assert_eq!(
            Wallet::from_keyfile(&w.to_keyfile()).err(),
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

    /// The demo's mint is proved, with the prover's mock-only Mint: the
    /// account proof moves with the balance, and the next transition proves
    /// from it, the keyfile reopened or not.
    #[test]
    fn demo_mint_is_proved() {
        let mut w = wallet(1);
        let proof = w.proof.clone();
        w.mint(Value(10)).unwrap();
        assert_eq!(w.balance(), Value(10));
        assert_ne!(w.proof, proof);
        assert_eq!(w.proof.commitment, w.commitment());

        let mut reopened = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reopened.balance(), Value(10));
        reopened.send(wallet(2).address(), Value(4)).unwrap();
        assert_eq!(reopened.balance(), Value(6));
        assert_eq!(reopened.proof.commitment, reopened.commitment());
    }

    /// A keyfile's fields have to agree with each other beyond the seed
    /// derivations: the account proof opens to the state the ID derives, a
    /// pending sigil is signed over the stored state, and the finalisations
    /// are the record's.
    #[test]
    fn a_keyfile_whose_anchor_or_pending_sigil_disagrees_with_its_state_is_refused() {
        fn tampered(persisted: &Persisted<Mock>) -> Option<WalletError> {
            let bytes = bincode::serde::encode_to_vec(persisted, bincode::config::standard())
                .expect("serialises");
            Wallet::from_keyfile(&bytes).err()
        }

        // An ID bound to another ledger derives another identity and keys,
        // which the account proof does not open to.
        let w = wallet(1);
        let mut persisted: Persisted<Mock> =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        assert_eq!(tampered(&persisted), None);
        persisted.account.id_ledger = fake_ledger(7);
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

        // A pending sigil anchored elsewhere than its prepare proof states.
        let mut persisted: Persisted<Mock> =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        persisted.account.pending.as_mut().unwrap().sigil.anchor = 7;
        assert_eq!(tampered(&persisted), Some(WalletError::BadKeyfile));

        // A finalisation the record's finalisations tree does not hold.
        let mut w = wallet(1);
        let mut archive = test_archive();
        let tx = w.sign().unwrap();
        land(&mut w, &mut archive, 1, &tx);
        let mut persisted: Persisted<Mock> =
            glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
        assert_eq!(tampered(&persisted), None);
        persisted.account.finalisations[0].published.n += 1;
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
        assert_eq!(
            Wallet::from_keyfile(&bytes)
                .unwrap()
                .state
                .finalised_sent()
                .len(),
            SEND_SLOTS
        );
        for count in [Some(0), Some(2 * SEND_SLOTS as u64), None] {
            let mut saved: Persisted<Mock> = glass_core::wire::decode_exact(&bytes).unwrap();
            match count {
                Some(count) => saved.account.finalisations[0].pending.n = count,
                None => saved.account.finalisations.clear(),
            }
            let tampered = bincode::serde::encode_to_vec(&saved, bincode::config::standard())
                .expect("serialises");
            assert_eq!(
                Wallet::from_keyfile(&tampered).err(),
                Some(WalletError::BadKeyfile)
            );
        }
        let mut saved: Persisted<Mock> = glass_core::wire::decode_exact(&bytes).unwrap();
        saved.account.sent_coins[0].amount = Value(2);
        let tampered =
            bincode::serde::encode_to_vec(&saved, bincode::config::standard()).expect("serialises");
        assert_eq!(
            Wallet::from_keyfile(&tampered).err(),
            Some(WalletError::BadKeyfile)
        );

        let mut saved: Persisted<Mock> = glass_core::wire::decode_exact(&bytes).unwrap();
        let full_pending = 1 << (2 * glass_core::parameters::PENDING_DEPTH);
        saved
            .account
            .sent_coins
            .resize(SEND_SLOTS + full_pending, Coin::filler());
        let oversized =
            bincode::serde::encode_to_vec(&saved, bincode::config::standard()).expect("serialises");
        assert_eq!(
            Wallet::from_keyfile(&oversized).err(),
            Some(WalletError::BadKeyfile)
        );
    }

    /// A wallet whose pending tree is full reopens from its keyfile and its
    /// backup, before the ratchet that finalises the full batch and after
    /// it, and so does the next Send's state.
    #[test]
    fn a_full_pending_tree_reopens_before_and_after_its_ratchet() {
        fn reopened(w: &Wallet) {
            let loaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
            assert_eq!(loaded.to_keyfile(), w.to_keyfile());
            let backup = w.seal_backup(&mut rand::make_rng::<StdRng>());
            assert_eq!(w.open_backup(&backup).unwrap().sent_coins(), w.sent_coins());
        }

        let full = 1usize << (2 * glass_core::parameters::PENDING_DEPTH);
        let mut w = wallet(1);
        let mut archive = test_archive();
        w.mint(Value(full as u64 + 1)).unwrap();
        let to = wallet(2).address();
        w.send_all(&vec![(to, Value(1)); full]).unwrap();
        assert_eq!(w.state.record().pending_root().n, full as u64);
        reopened(&w);
        assert!(matches!(
            w.send(to, Value(1)),
            Err(WalletError::Balance(BalanceError::PendingFull))
        ));

        let tx = w.sign().unwrap();
        land(&mut w, &mut archive, 1, &tx);
        assert_eq!(w.state.finalisations()[0].pending.n, full as u64);
        reopened(&w);
        pay_on(&mut w, &archive, to, Value(1));
        reopened(&w);
    }

    /// A keyfile and a backup keep a Send's fillers as their seeds: the sent
    /// coins read back are the ones written, pending or finalised, and a
    /// standalone payment adds far less than sixteen whole coins.
    #[test]
    fn sent_fillers_are_saved_as_seeds_and_read_back_whole() {
        fn reopened(w: &Wallet) {
            let loaded = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
            assert_eq!(loaded.sent_coins(), w.sent_coins());
            assert_eq!(loaded.to_keyfile(), w.to_keyfile());
            let backup = w.seal_backup(&mut rand::make_rng::<StdRng>());
            assert_eq!(w.open_backup(&backup).unwrap().sent_coins(), w.sent_coins());
        }

        let mut w = wallet(1);
        let mut archive = test_archive();
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay(&mut w, wallet(2).address(), Value(1));
        land(&mut w, &mut archive, 1, &tx);
        let before = w.to_keyfile().len();

        let (_, tx) = pay_on(&mut w, &archive, wallet(3).address(), Value(1));
        assert_eq!(w.sent_coins().len(), 2 * SEND_SLOTS);
        assert_eq!(
            w.sent_coins().iter().filter(|c| c.is_filler()).count(),
            2 * (SEND_SLOTS - 1)
        );
        reopened(&w);
        land(&mut w, &mut archive, 2, &tx);
        assert_eq!(w.state.finalised_sent().len(), 2 * SEND_SLOTS);
        reopened(&w);

        let whole = bincode::serde::encode_to_vec(Coin::filler(), bincode::config::standard())
            .unwrap()
            .len();
        let growth = w.to_keyfile().len() - before;
        // About 840 bytes, where its sixteen whole coins alone would take
        // 1,552.
        assert!(
            growth < 1024,
            "a standalone payment adds {growth} bytes; a whole coin is {whole}"
        );

        // Only a coin equal to a filler but for its seed is saved as one.
        #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
        struct Sent(#[serde(with = "saved_sent")] Vec<Coin>);
        let filler = Coin {
            seed: [4; 32],
            ..Coin::filler()
        };
        let lookalikes = [
            filler,
            Coin::filler(),
            Coin {
                amount: Value(1),
                ..filler
            },
            filler.anchored(StateRoot([5; 32])),
            Coin {
                recipient: Address([6; 32]),
                ..filler
            },
        ];
        let encode = |coins: &[Coin]| {
            bincode::serde::encode_to_vec(Sent(coins.to_vec()), bincode::config::standard())
                .unwrap()
        };
        assert_eq!(
            glass_core::wire::decode_exact::<Sent>(&encode(&lookalikes)),
            Some(Sent(lookalikes.to_vec()))
        );
        assert!(encode(&lookalikes[..1]).len() < whole);
        for coin in &lookalikes[2..] {
            assert!(encode(&[*coin]).len() > whole, "{coin:?} is saved whole");
        }
        // No sent coins encode as an empty list.
        assert_eq!(encode(&[]), vec![0]);
    }

    /// A landing with nothing pending is a bare ratchet: legal, finalises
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
        let landing = land(&mut w, &mut archive, 1, &tx);
        assert!(!w.ratchet_pending());
        assert_eq!(w.anchor(), root_of(&landing));
        assert!(w.sent_coins().is_empty());
        assert_eq!(w.state.finalised_sent().len(), 0);
        assert_eq!(w.ratcheted().len(), 1);
        // And the account can go on to pay.
        w.mint(Value(5)).unwrap();
        pay_on(&mut w, &archive, wallet(2).address(), Value(1));
    }

    /// A ratchet must chain: a landing whose prefix does not extend the
    /// excluded anchor to its ledger is refused by `next`, so a node serving
    /// a genuine landing under an unrelated history cannot re-anchor the
    /// account.
    #[test]
    fn ratcheting_requires_the_landing_to_extend_the_excluded_anchor() {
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
        let mut w = Wallet::generate_at(&mut rng, at_one.inclusion.block.ledger());
        w.mint(Value(10)).unwrap();
        let (_, tx) = pay_on(&mut w, &archive, wallet(2).address(), Value(3));
        archive.ingest_block(2, [glass_core::testing::bundle(&[tx.sigil])]);
        let landing = landing(&w, &archive);

        let root1 = at_one.root;
        // Without the chain from 1 to 2, or with an unrelated one, refused.
        let unrelated = archive
            .root_consistency_between(&StateRoot::genesis(), &root1)
            .unwrap();
        for prefix in [unchained(), unrelated.proof] {
            let unchained = Landing {
                prefix,
                ..landing.clone()
            };
            assert_eq!(
                w.ratchet(&unchained, &attest(root_of(&landing))),
                refused("landing ledger does not extend the excluded point's anchor")
            );
        }
        assert!(w.ratchet_pending());
        // With it, finalised.
        w.ratchet(&landing, &attest(root_of(&landing))).unwrap();
        assert_eq!(w.anchor(), root_of(&landing));
    }

    /// Between `finalise` and the ratchet the account is frozen: the sigil
    /// commits to the state as it stands, so receiving a coin, an Exclude
    /// step, and minting are all refused, and the state is unchanged until
    /// the ratchet lets them through again.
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
        alice.set_ledger_state(ledger_of(archive.ledger(), &root1));
        bob.mint(Value(5)).unwrap();
        bob.set_ledger_state(ledger_of(archive.ledger(), &root1));

        // Alice pays Bob and Bob finalises a payment of his own, so Bob has
        // a publication pending when Alice's coin proof reaches him.
        let (coin, tx_a) = pay_on(&mut alice, &archive, bob.address(), Value(3));
        let (_, tx_b) = pay_on(&mut bob, &archive, alice.address(), Value(1));
        let frozen = bob.state.record().clone();
        assert!(bob.ratchet_pending());
        assert_eq!(*bob.state.record(), frozen);

        let payload = glass_core::testing::bundle_on(&[tx_a.sigil, tx_b.sigil], archive.ledger());
        archive.ingest_block(2, [payload]);
        let landing_a = landing(&alice, &archive);
        alice
            .ratchet(&landing_a, &attest(root_of(&landing_a)))
            .unwrap();
        let proof = alice.coin_proof(&CoinCode::new(&coin)).unwrap();
        let advance = archive
            .root_consistency_between(&root1, &archive.ledger().root())
            .unwrap();

        let extends = relations::Chain::Extends(advance.proof.clone());
        assert_eq!(
            bob.receive_proof(&proof, &extends),
            Err(WalletError::PublicationPending)
        );
        assert_eq!(
            bob.receive(&proof.coin),
            Err(WalletError::PublicationPending)
        );
        let range = archive.range_to(
            bob.next_nullifier(),
            &bob.anchor(),
            &archive.ledger().root(),
        );
        let tip = range.range.tiles.last().unwrap().block.ledger();
        assert_eq!(
            bob.exclude(tip, &range.range.tiles, extends.clone()),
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
        // block, which is the coin's time, so the coin chains it over itself.
        let landing_b = landing(&bob, &archive);
        bob.ratchet(&landing_b, &attest(root_of(&landing_b)))
            .unwrap();
        assert_eq!(bob.anchor(), root_of(&landing_b));
        assert_eq!(Some(bob.state.record().anchor), proof.time());
        let time = StateRoot::of(&proof.time().unwrap());
        bob.receive_proof(
            &proof,
            &relations::Chain::Extends(archive.chain(&time, &time)),
        )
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
        let landed = landing(&alice, &archive);
        alice.ratchet(&landed, &attest(root_of(&landed))).unwrap();
        let root2 = root_of(&landed);
        let proof = alice.coin_proof(&CoinCode::new(&coin)).unwrap();

        // Bob holds root 1, before the coin's time: root 1 over itself
        // chains nothing, and the forward proof moves him onto the coin's
        // time.
        bob.set_ledger_state(ledger_of(archive.ledger(), &root1));
        assert_eq!(
            bob.receive_proof(
                &proof,
                &relations::Chain::Extends(archive.chain(&root1, &root1))
            ),
            Err(WalletError::UnchainableRoot)
        );
        let forward = archive.root_consistency_between(&root1, &root2).unwrap();
        bob.receive_proof(&proof, &relations::Chain::Extends(forward.proof))
            .unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.ledger_state(), root2);

        // Carol is cold: the coin's time is her first root, taken on trust.
        let (coin_c, tx_c) = pay_on(&mut alice, &archive, carol.address(), Value(2));
        archive.ingest_block(3, [bundle(&[tx_c.sigil])]);
        let landing_c = landing(&alice, &archive);
        alice
            .ratchet(&landing_c, &attest(root_of(&landing_c)))
            .unwrap();
        let proof_c = alice.coin_proof(&CoinCode::new(&coin_c)).unwrap();
        assert_eq!(carol.ledger_state(), StateRoot::genesis());
        let from_genesis = archive
            .root_consistency_between(&StateRoot::genesis(), &root_of(&landing_c))
            .unwrap();
        carol
            .receive_proof(&proof_c, &relations::Chain::Extends(from_genesis.proof))
            .unwrap();
        assert_eq!(carol.balance(), Value(2));
        assert_eq!(carol.ledger_state(), root_of(&landing_c));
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
        let landed = landing(&alice, &archive);
        alice.ratchet(&landed, &attest(root_of(&landed))).unwrap();
        let root1 = root_of(&landed);
        let proof = alice.coin_proof(&CoinCode::new(&coin)).unwrap();

        // Bob is ahead of the coin's time.
        archive.ingest_block(2, [bundle(&[sigil(2)])]);
        let root2 = archive.ledger().root();
        bob.set_ledger_state(ledger_of(archive.ledger(), &root2));
        assert_eq!(
            bob.receive_proof(
                &proof,
                &relations::Chain::Within(archive.chain(&root2, &root2))
            ),
            Err(WalletError::UnchainableRoot)
        );
        // With the wrong chain (root 1 is not extended by root 1's own
        // predecessor) still refused; with the right one, credited.
        let wrong = archive
            .root_consistency_between(&StateRoot::genesis(), &root1)
            .unwrap();
        assert_eq!(
            bob.receive_proof(&proof, &relations::Chain::Within(wrong.proof)),
            Err(WalletError::UnchainableRoot)
        );
        let right = relations::Chain::Within(
            archive
                .root_consistency_between(&root1, &root2)
                .unwrap()
                .proof,
        );
        let mut wrong_window = proof.clone();
        wrong_window.prepared.uniqueness_window += 1;
        assert_eq!(
            bob.receive_proof(&wrong_window, &right),
            Err(WalletError::CoinProofRejected)
        );
        assert_eq!(bob.balance(), Value(0));
        assert_eq!(bob.ledger_state(), root2);
        bob.receive_proof(&proof, &right).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.ledger_state(), root2);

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

        // A wallet exactly at the coin's time chains it over itself.
        let mut carol = wallet_with_window(3, archive.window());
        let (coin_c, tx_c) = pay_on(&mut alice, &archive, carol.address(), Value(2));
        archive.ingest_block(3, [bundle(&[tx_c.sigil])]);
        let landing_c = landing(&alice, &archive);
        alice
            .ratchet(&landing_c, &attest(root_of(&landing_c)))
            .unwrap();
        let proof_c = alice.coin_proof(&CoinCode::new(&coin_c)).unwrap();
        carol.set_ledger_state(landing_c.published_at);
        let time = StateRoot::of(&proof_c.time().unwrap());
        carol
            .receive_proof(
                &proof_c,
                &relations::Chain::Extends(archive.chain(&time, &time)),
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
        let receipt = Receipt::L1(glass_core::testing::test_publisher().receipt(&tx.sigil));
        alice.set_receipt(receipt.clone());
        let pending = alice
            .pending_coin(&code)
            .unwrap()
            .expect("under the pending sigil");
        assert_eq!(pending.coin.prepared, *alice.pending_prepared().unwrap());
        assert_eq!(pending.coin.coin, coin);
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

        // The sigil lands. Bob completes the coin from the landing and
        // the chain from the sigil's anchor — Alice has not ratcheted.
        archive.ingest_block(1, [glass_core::testing::bundle(&[tx.sigil])]);
        let landing = landing_in(archive.ledger(), &pending.coin.prepared).unwrap();
        let proof = pending.clone().complete(landing.clone(), &MOCK).unwrap();
        assert!(alice.ratchet_pending());
        credit(&mut bob, &archive, &proof).unwrap();
        assert_eq!(bob.balance(), Value(3));
        assert!(
            bob.incoming().is_empty(),
            "the proof settles the pending coin"
        );

        // After Alice's ratchet she hands the same coin over at the same
        // time, under a prepare proof of her finalisation.
        alice.ratchet(&landing, &attest(root_of(&landing))).unwrap();
        let finalised = alice.coin_proof(&code).unwrap();
        assert_eq!(
            (finalised.coin, finalised.time()),
            (proof.coin, proof.time())
        );
        assert!(matches!(
            alice.handoff(&code, B),
            Ok(CoinHandoff::Coin(ref p)) if **p == finalised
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
        alice.set_receipt(Receipt::L1(
            glass_core::testing::test_publisher().receipt(&tx.sigil),
        ));
        let pending = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();

        // Someone else's coin, a tampered coin, a coin already received.
        assert_eq!(
            carol.clone().receive_pending(pending.clone(), None),
            Err(WalletError::Balance(BalanceError::WrongRecipient))
        );
        let mut inflated = pending.clone();
        inflated.coin.coin.amount = Value(99);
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
        let dropped = bob.drop_incoming(&pending.sigil);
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
        persisted.account.incoming[0].pending.coin.coin.recipient = carol.address();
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
        alice.set_receipt(Receipt::L1(
            glass_core::testing::test_publisher().receipt(&tx.sigil),
        ));
        let old = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();
        // Candidate isolation is independent of the recursive stub: two
        // sigils under one key may hand over the same immutable coin.
        let replacement = replaced(&alice, &old, 99);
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
        assert_eq!(bob.note(&coin.seed), Some(b"first".as_slice()));
        bob.drop_incoming_coin(&old);
        assert_eq!(bob.note(&coin.seed), Some(b"replacement".as_slice()));
        assert_eq!(bob.incoming()[0].pending, replacement);
        bob.receive_pending(old.clone(), None).unwrap();
        assert_eq!(bob.drop_incoming(&old.sigil).len(), 1);
        assert_eq!(bob.incoming()[0].pending, replacement);
        // Successful credit, unlike refusal, consumes every candidate of a coin.
        let mut archive = test_archive();
        archive.ingest_block(1, [glass_core::testing::bundle(&[tx.sigil])]);
        let landing = landing_in(archive.ledger(), &old.coin.prepared).unwrap();
        let proof = old.complete(landing.clone(), &MOCK).unwrap();
        credit(&mut bob, &archive, &proof).unwrap();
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
        alice.set_receipt(Receipt::L1(
            glass_core::testing::test_publisher().receipt(&tx.sigil),
        ));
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
        assert_eq!(bob.note(&coin.seed), Some(note.as_slice()));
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
        let landing = landing_in(archive.ledger(), &pending.coin.prepared).unwrap();
        let proof = pending.complete(landing.clone(), &MOCK).unwrap();
        let chain =
            glass_core::testing::chain_between(&archive, &bob.ledger(), &proof.time().unwrap());
        // A note that does not open it is not its note: the kept one is.
        let mut wrong = note.clone();
        wrong[1] ^= 1;
        bob.receive_proof_with_note(&proof, &chain, Some(wrong), Some(1))
            .unwrap();
        assert!(bob.incoming().is_empty());
        assert_eq!(bob.balance(), Value(3));
        assert_eq!(bob.history()[0].counterparty, derived);
        let bob = Wallet::from_keyfile(&bob.to_keyfile()).unwrap();
        assert_eq!(bob.note(&coin.seed), Some(note.as_slice()));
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
        alice.set_receipt(Receipt::L1(
            glass_core::testing::test_publisher().receipt(&tx.sigil),
        ));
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
        assert_eq!(bob.note(&plain.seed), Some(note.as_slice()));
        let derived_from_note = |bob: &Wallet| {
            bob.incoming()
                .iter()
                .map(|i| {
                    let note = bob.note(&i.pending.coin.coin.seed).unwrap();
                    (
                        i.pending.coin.coin.seed,
                        bob.derived_from_note(i.pending.coin.coin.recipient, note),
                    )
                })
                .collect::<Vec<_>>()
        };
        let expected = vec![(derived.seed, true), (plain.seed, false)];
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
        alice.set_receipt(Receipt::L1(
            glass_core::testing::test_publisher().receipt(&tx.sigil),
        ));
        let pending = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();
        let mut archive = test_archive();
        archive.ingest_block(1, [glass_core::testing::bundle(&[tx.sigil])]);
        let landing = landing_in(archive.ledger(), &pending.coin.prepared).unwrap();
        let proof = pending.complete(landing.clone(), &MOCK).unwrap();
        let tie =
            glass_core::testing::chain_between(&archive, &bob.ledger(), &proof.time().unwrap());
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
        assert_eq!(bob.note(&coin.seed), Some(note.as_slice()));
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
                3983,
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
        alice.set_receipt(Receipt::L1(
            glass_core::testing::test_publisher().receipt(&tx.sigil),
        ));
        let pending = alice
            .pending_coin(&CoinCode::new(coins.last().unwrap()))
            .unwrap()
            .unwrap();
        land(&mut alice, &mut archive, 1, &tx);
        let proofs: Vec<SentCoin> = coins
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
        other_window.prepared.uniqueness_window += 1;
        assert!(!bob.keep_proof(other_window));
        // A takeover never evicts: the set is full.
        let mut taken = bob.clone();
        assert!(!taken.take_over_proof(others[0].clone()));
        assert!(taken.drop_kept_proof(&others[1].coin.seed));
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
        bob.drop_kept_proof(&others[1].coin.seed);
        assert!(bob.keep_proof(own.clone()));
        assert_eq!(bob.kept_proof_for(&pending).as_ref(), Some(own));
        // A candidate of a coin with a kept proof is held through a drop,
        // and goes with the next one once the proof is gone.
        assert!(bob.receive_pending(pending.clone(), None).unwrap());
        assert!(bob.drop_incoming(&pending.sigil).is_empty());
        assert!(!bob.drop_incoming_coin(&pending));
        assert_eq!(bob.incoming().len(), 1);
        assert!(bob.drop_kept_proof(&own.coin.seed));
        assert_eq!(bob.drop_incoming(&pending.sigil).len(), 1);
        assert!(bob.keep_proof(own.clone()));
        credit(&mut bob, &archive, own).unwrap();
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
        unverified.account.kept_proofs[0].prepared.uniqueness_window += 1;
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

    /// A coin that comes with no note takes the note every pending
    /// candidate of it agrees on, whichever prepared sigil of the sender
    /// each is of: one of another sigil, under a longer pending tree (a
    /// replacement with more coins), counts too. Candidates that disagree
    /// (another note, or none) give it no note.
    #[test]
    fn a_proof_takes_the_note_its_candidates_agree_on_across_sigils() {
        let mut archive = test_archive();
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        alice.set_receipt(Receipt::L1(
            glass_core::testing::test_publisher().receipt(&tx.sigil),
        ));
        let pending = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();
        land(&mut alice, &mut archive, 1, &tx);
        // The coin's finalisation holds the pending tree its sigil states.
        let proof = alice.coin_proof(&CoinCode::new(&coin)).unwrap();
        assert_eq!(
            proof.prepared.statement.pending(),
            pending.coin.prepared.statement.pending()
        );
        let note = b"the refund request".to_vec();
        let own = |note: Option<&[u8]>| IncomingCoin {
            pending: pending.clone(),
            note: note.map(<[u8]>::to_vec),
            noted_at: None,
            posted_at: None,
        };
        let other = |note: Option<&[u8]>| {
            let mut other = own(note);
            let PrepareStatement::Sigil { pending, .. } =
                &mut other.pending.coin.prepared.statement
            else {
                unreachable!("a pending coin is of a prepared sigil")
            };
            pending.n += SEND_SLOTS as u64;
            other
        };
        bob.incoming = vec![other(Some(&note))];
        assert_eq!(bob.candidate_note(&proof), Some(note.clone()));
        bob.incoming = vec![other(Some(&note)), other(Some(&note))];
        assert_eq!(bob.candidate_note(&proof), Some(note.clone()));
        bob.incoming = vec![other(Some(&note)), other(Some(b"another"))];
        assert_eq!(bob.candidate_note(&proof), None);
        bob.incoming = vec![other(Some(&note)), other(None)];
        assert_eq!(bob.candidate_note(&proof), None);
        // A candidate at the coin's own pending tree decides before any at
        // another: its note, or its lack of one, is the coin's.
        bob.incoming = vec![other(None), own(Some(&note))];
        assert_eq!(bob.candidate_note(&proof), Some(note.clone()));
        bob.incoming = vec![other(Some(&note)), own(None)];
        assert_eq!(bob.candidate_note(&proof), None);
        // The same coin elsewhere in the sender's pending tree is another coin.
        let mut elsewhere = proof.clone();
        elsewhere.opening.path.index += 1;
        bob.incoming = vec![own(Some(&note))];
        assert_eq!(bob.candidate_note(&elsewhere), None);
    }

    /// The same candidate held with no note takes the note a duplicate of it
    /// brings, and keeps its own against another; nothing else changes.
    #[test]
    fn a_duplicate_handoff_gives_its_note_to_the_same_candidate_held_without_one() {
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value(10)).unwrap();
        let (coin, tx) = pay(&mut alice, bob.address(), Value(3));
        alice.set_receipt(Receipt::L1(
            glass_core::testing::test_publisher().receipt(&tx.sigil),
        ));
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
        assert_eq!(bob.note(&coin.seed), Some(&b"first"[..]));
    }

    #[test]
    fn incoming_limits_survive_reload_and_bound_backup_inputs() {
        let (mut alice, mut bob) = (wallet(1), wallet(2));
        alice.mint(Value((INCOMING_KEPT + 1) as u64)).unwrap();
        let coins: Vec<_> = (0..=INCOMING_KEPT)
            .map(|_| alice.send(bob.address(), Value(1)).unwrap())
            .collect();
        let tx = alice.sign().unwrap();
        alice.set_receipt(Receipt::L1(
            glass_core::testing::test_publisher().receipt(&tx.sigil),
        ));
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
        alice.set_receipt(Receipt::L1(
            glass_core::testing::test_publisher().receipt(&tx.sigil),
        ));
        let pending = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();
        for index in 0..=INCOMING_PER_COIN {
            let candidate = replaced(&alice, &pending, index as u128);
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

        let mut w = wallet(1);
        // First catch-up: from the genesis root the wallet holds from birth.
        catch_up(&mut w, &ledger, root1).unwrap();
        assert_eq!(w.ledger_state(), root1);

        // Ledger advances two blocks.
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        ledger.ingest_block(3, [bundle(&[sigil(3)])]);
        let root3 = ledger.root();
        let range = ledger.range_to(w.next_nullifier(), &w.anchor(), &root3);
        let to = range.range.tiles.last().unwrap().block.ledger();
        let proof = relations::Chain::Extends(ledger.chain(&root1, &root3));

        // Without the proof (or with a wrong one), the new ledger is refused.
        assert_eq!(
            w.clone().exclude(
                to,
                &range.range.tiles,
                relations::Chain::Extends(unchained())
            ),
            Err(WalletError::UnchainableRoot)
        );
        // A forged ledger that the proof does not attest is refused.
        let forged = fake_ledger(9);
        assert_eq!(
            w.clone().exclude(forged, &range.range.tiles, proof.clone()),
            Err(WalletError::UnchainableRoot)
        );
        // The genuine successor, with its proof, moves the anchor and the
        // ledger state.
        w.exclude(to, &range.range.tiles, proof).unwrap();
        assert_eq!((w.anchor(), w.ledger_state()), (root3, root3));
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
        receipt.set_receipt(Receipt::L1(
            glass_core::testing::test_publisher().receipt(&signed.sigil),
        ));
        assert!(!receipt.same_backup_state(&original));
        let mut linked = metadata.clone();
        linked.link_publication(&signed.sigil.nullifier(), &"ab".repeat(32));
        assert!(!linked.same_backup_state(&metadata));
        let other = wallet(3);
        assert!(!other.same_backup_state(&original));
    }

    #[test]
    fn publication_retry_metadata_round_trips_without_changing_pending_signed_state() {
        let mut wallet = build_at([3; 32], 1, LedgerRef::genesis());
        wallet.mint(Value(5)).unwrap();
        wallet
            .send(super::tests::wallet(2).address(), Value(2))
            .unwrap();
        let signed = wallet.sign().unwrap();
        let d = sigil_digest(
            &signed.sigil.nullifier().0,
            &signed.sigil.msg,
            &LedgerRef::genesis(),
        );
        wallet.set_receipt(Receipt::Validator(
            glass_core::testing::validator_key(4)
                .receipt(&d, &signed.sigil.t)
                .unwrap(),
        ));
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
        let key = hex::encode(IDSeed([4; 32]).name_key("4").derive_pubkey().to_bytes());
        let payee_wallet = wallet(2);
        let request = |index: u32| {
            payee_wallet
                .request_at(crate::request::Chain::Local, index, None, None, None)
                .unwrap()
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
            let mut persisted: Persisted<Mock> =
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
        w.tip_transfer(w.last_transfer().unwrap().id, "dave", None);
        let reopened = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(
            reopened.last_transfer().unwrap().tip.as_deref(),
            Some("dave")
        );
        let refused = |change: fn(&mut Transfer)| {
            let mut persisted: Persisted<Mock> =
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

    /// The longest names origin a wallet saves with an escrow and a pending
    /// upload is kept through a keyfile and a backup alike, and one byte
    /// more is refused on load: the bound the service checks before it
    /// saves either ([`NAMES_ORIGIN_CHARS`]).
    #[test]
    fn the_longest_names_origin_kept_round_trips() {
        let host = |len: usize| {
            let mut host = vec!["a".repeat(60); (len - 8) / 61].join(".");
            host.push('.');
            host.push_str(&"b".repeat(len - 8 - host.len()));
            format!("https://{host}")
        };
        let longest = host(NAMES_ORIGIN_CHARS);
        assert_eq!(longest.len(), NAMES_ORIGIN_CHARS);
        let mut rng: StdRng = rand::make_rng();
        let mut w = Wallet::generate(&mut rng);
        w.issue_through(3);
        w.set_upload_pending(Some(PendingUpload {
            account: "7".into(),
            names: longest.clone(),
            indexes: vec![1, 2],
            previous: None,
        }));
        let mut record = escrow("erin", 0, wallet(2).address(), EscrowState::Open);
        record.names = longest.clone();
        assert!(w.add_escrow(record));
        assert_eq!(Wallet::from_keyfile(&w.to_keyfile()).unwrap(), w);
        let words = w.mnemonic().unwrap();
        let backup = w.seal_backup(&mut rng);
        // A restore collects two addresses beyond the backup's.
        let mut restored = w.clone();
        restored.addresses_issued += RESTORE_LOOKAHEAD;
        restored.contacts.set_all_due();
        let from_backup = Wallet::from_backup(&words, &backup).unwrap();
        // A copy of its own: the instance is the keyfile's, never the backup's.
        restored.instance = from_backup.instance();
        assert_eq!(from_backup, restored);
        assert_eq!(w.open_backup(&backup).unwrap(), w);
        let longer = host(NAMES_ORIGIN_CHARS + 1);
        let mut over = w.clone();
        over.escrows_mut()[0].names = longer;
        assert_eq!(
            Wallet::from_keyfile(&over.to_keyfile()).err(),
            Some(WalletError::BadKeyfile)
        );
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
            account: "7".into(),
            names: "https://names.test".into(),
            indexes: vec![3, 4, 9],
            previous: Some("ab".repeat(32)),
        }));
        let mut record = escrow("erin", 0, wallet(2).address(), EscrowState::Open);
        record.refund = Some(5);
        assert!(w.add_escrow(record));
        let reopened = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reopened, w);
        assert_eq!(reopened.upload_pending().unwrap().indexes, [3, 4, 9]);
        let refused = |change: &dyn Fn(&mut SavedAccount<Mock>)| {
            let mut persisted: Persisted<Mock> =
                glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
            change(&mut persisted.account);
            let bytes = bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
                .expect("serialises");
            Wallet::from_keyfile(&bytes).err() == Some(WalletError::BadKeyfile)
        };
        let batch = |indexes: Vec<u32>| {
            move |a: &mut SavedAccount<Mock>| {
                a.upload_pending = Some(PendingUpload {
                    account: "7".into(),
                    names: "https://names.test".into(),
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
                account: "7".into(),
                names: "https://names.test".into(),
                indexes: (0..crate::names::MAX_TOP_UP as u32 + 2).collect(),
                previous: None,
            });
        }));
        assert!(
            refused(&|a| a.upload_pending.as_mut().unwrap().account = "x7".into()),
            "not an X id"
        );
        assert!(refused(&|a| {
            a.upload_pending.as_mut().unwrap().previous =
                Some("a".repeat(PENDING_PREVIOUS_CHARS + 1))
        }));
        // The names origin each is kept with is an origin, as the wallet
        // reads one, and nothing more.
        for origin in [
            "https://names.test/names",
            "HTTPS://names.test",
            "names.test",
            "",
        ] {
            assert!(
                refused(&|a| a.upload_pending.as_mut().unwrap().names = origin.into()),
                "{origin}"
            );
            assert!(refused(&|a| a.escrows[0].names = origin.into()), "{origin}");
        }
        assert!(refused(&|a| a.escrows[0].refund = Some(10)), "not issued");
    }

    /// The addresses handed a names service are kept by account and role,
    /// in runs, through a reload and a backup; one recorded once is never
    /// labelled for another account; they stay bounded; and a keyfile whose
    /// ranges overlap, run past the addresses issued or name no X id is
    /// refused.
    #[test]
    fn named_addresses_are_kept_by_account_bounded_and_checked_on_load() {
        let mut w = wallet(1);
        w.issue_through(20);
        w.record_named("11", NamedUse::Bundle, &[3, 4, 5]);
        w.record_named("22", NamedUse::Bundle, &[6, 7]);
        w.record_named("11", NamedUse::Claim, &[8]);
        w.record_named("11", NamedUse::Bundle, &[2, 5, 6]);
        w.record_named("22", NamedUse::Claim, &[30]);
        let runs: Vec<_> = w
            .named()
            .iter()
            .map(|r| (r.account.as_str(), r.used, r.start, r.end))
            .collect();
        assert_eq!(
            runs,
            [
                ("11", NamedUse::Bundle, 2, 6),
                ("22", NamedUse::Bundle, 6, 8),
                ("11", NamedUse::Claim, 8, 9)
            ]
        );
        let reopened = Wallet::from_keyfile(&w.to_keyfile()).unwrap();
        assert_eq!(reopened.named(), w.named());
        let restored = w
            .open_backup(&w.seal_backup(&mut rand::make_rng()))
            .unwrap();
        assert_eq!(restored.named(), w.named());
        assert_eq!(restored.named_accounts(), ["11", "22"]);
        assert!(wallet(2).named_accounts().is_empty());
        let asked = [
            w.address_at(4),
            w.address_at(7),
            w.address_at(8),
            w.address_at(9),
        ];
        assert_eq!(
            w.named_use(&asked),
            [
                Some(("11", NamedUse::Bundle)),
                Some(("22", NamedUse::Bundle)),
                Some(("11", NamedUse::Claim)),
                None
            ]
        );

        let mut big = wallet(2);
        big.issue_through(NAMED_KEPT + 10);
        let all: Vec<u32> = (0..NAMED_KEPT + 10).collect();
        big.record_named("1", NamedUse::Bundle, &all);
        assert_eq!(big.named().len(), 1);
        assert_eq!(big.named()[0].start, 10);
        let scattered: Vec<u32> = (0..NAMED_RANGES_KEPT as u32 + 5).map(|i| i * 2).collect();
        let mut many = wallet(3);
        many.issue_through(2 * NAMED_RANGES_KEPT as u32 + 10);
        many.record_named("1", NamedUse::Claim, &scattered);
        assert_eq!(many.named().len(), NAMED_RANGES_KEPT);
        assert_eq!(many.named()[0].start, 10);
        assert!(Wallet::from_keyfile(&many.to_keyfile()).is_ok());

        let refused = |change: &dyn Fn(&mut SavedAccount<Mock>)| {
            let mut persisted: Persisted<Mock> =
                glass_core::wire::decode_exact(&w.to_keyfile()).expect("a wallet round-trips");
            change(&mut persisted.account);
            let bytes = bincode::serde::encode_to_vec(&persisted, bincode::config::standard())
                .expect("serialises");
            Wallet::from_keyfile(&bytes).err() == Some(WalletError::BadKeyfile)
        };
        assert!(!refused(&|a| a.named.clear()));
        assert!(refused(&|a| a.named[1].start = 5), "overlapping");
        assert!(refused(&|a| a.named[2].end = 22), "not issued");
        assert!(refused(&|a| a.named[2].end = 8), "empty");
        assert!(
            refused(&|a| a.named[0].account = "@alice".into()),
            "not an X id"
        );
    }

    fn escrow(handle: &str, epoch: u32, address: Address, state: EscrowState) -> Escrow {
        Escrow {
            handle: handle.into(),
            epoch,
            address,
            courier: "http://courier.test".into(),
            names: "https://names.test".into(),
            tipped_at: None,
            expires_at: None,
            uploaded: false,
            state,
            proof: None,
            sweep: None,
            refund: None,
        }
    }

    /// A tip into escrow unmade as interrupted takes its escrow record with
    /// it, and puts back a closed record the tip dropped to make room; the
    /// count of escrow accounts opened stays, so no epoch is used twice.
    #[test]
    fn an_unmade_tip_takes_its_escrow_record_with_it() {
        let mut w = wallet(1);
        w.mint(Value(ESCROWS_KEPT as u64 + 1)).unwrap();
        let closed = EscrowState::TakenBack {
            at: Some(1),
            expired: false,
        };
        for i in 0..ESCROWS_KEPT {
            let epoch = w.next_escrow_epoch();
            assert!(w.add_escrow(escrow(&format!("h{i}"), epoch, wallet(2).address(), closed)));
        }
        let before = w.clone();
        let address = wallet(3).address();
        w.send(address, Value(1)).unwrap();
        let epoch = w.next_escrow_epoch();
        assert!(w.add_escrow(escrow("alice", epoch, address, EscrowState::Open)));
        assert!(
            w.escrows().iter().all(|e| e.handle != "h0"),
            "room was made"
        );
        w.begin_payment(&before);
        assert_eq!(w.unmake_payment(), Some(vec![0]));
        assert_eq!(w.escrows(), before.escrows());
        assert_eq!(w.next_escrow_epoch(), epoch + 1);

        // A payment that opens no escrow records none to put back.
        let before = w.clone();
        w.send(address, Value(1)).unwrap();
        w.begin_payment(&before);
        assert_eq!(w.attempt.as_ref().unwrap().escrows, None);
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
            LedgerRef::genesis(),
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
            LedgerRef::genesis(),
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
        // Read back as the owner's copy holds it, under the owner's instance.
        let account = Wallet {
            instance: signed.instance(),
            ..account
        };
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
            .coin_id();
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
            .coin_id();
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
        // Read back as the owner's copy holds it, under the owner's instance.
        let account = Wallet {
            instance: parent.instance(),
            ..account
        };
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
        let mut persisted: Persisted<Mock> =
            glass_core::wire::decode_exact(&w.to_keyfile()).unwrap();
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

/// The payment flows of a MAC-authenticated sigil under [`Mock`], against an
/// in-memory vRPC (`docs/shielded-csv-sigil-mac.md` §7).
#[cfg(test)]
mod contest_tests {
    use super::*;
    use glass_core::testing::{bundle, chain_between, range_vrpc, test_publisher};
    use glass_core::vrpc::FullVrpc;
    use rand::SeedableRng;

    /// The vRPC's current root.
    fn root(vrpc: &FullVrpc) -> StateRoot {
        vrpc.ledger().lock().unwrap().root()
    }

    /// The vRPC's current ledger.
    fn tip(vrpc: &FullVrpc) -> LedgerRef {
        vrpc.ledger().lock().unwrap().tip()
    }

    /// Where the sigil `prepared` states landed on `vrpc`
    /// ([`super::tests::landing_in`]).
    fn landing_on(vrpc: &FullVrpc, prepared: &Prepared) -> Option<Landing> {
        super::tests::landing_in(&vrpc.ledger().lock().unwrap(), prepared)
    }

    /// What the watcher ran, step by step.
    #[derive(Debug, PartialEq, Eq)]
    enum Ran {
        Exclude,
        Disprove,
        Prepare,
    }

    /// The service's watcher over `vrpc` (`WalletService::watch`): the
    /// steps [`Wallet::contest_step`] gives, run until it is idle.
    fn watch(w: &mut Wallet, vrpc: &FullVrpc) -> Vec<Ran> {
        std::iter::from_fn(|| step(w, vrpc)).collect()
    }

    /// Run one Exclude toward the block at `through`: its tiles at most `B`
    /// apart and at most three, the last at `through` if in reach.
    fn exclude(w: &mut Wallet, vrpc: &FullVrpc, through: u64) -> Result<(), WalletError> {
        let nf = w.next_nullifier();
        let b = u64::from(w.uniqueness_window());
        let (mut at, mut ordinals) = (w.ledger().n - 1, Vec::new());
        while at < through && ordinals.len() < 3 {
            at = (at + b).min(through);
            ordinals.push(at);
        }
        let last = *ordinals.last().unwrap();
        let to = vrpc
            .window_sighting(nf, last, root(vrpc))
            .unwrap()
            .proof
            .block
            .ledger();
        let tiles: Vec<_> = (ordinals.iter())
            .map(|&o| {
                vrpc.window_sighting(nf, o, StateRoot::of(&to))
                    .unwrap()
                    .proof
            })
            .collect();
        let chain = chain_between(vrpc, &w.ledger(), &to);
        w.contest(Contest::Exclude {
            to,
            tiles: &tiles,
            chain,
        })
    }

    /// The pending sigil's list on `vrpc` from its excluded anchor, as the
    /// watcher reads it.
    fn list_of(w: &Wallet, vrpc: &FullVrpc) -> ListResponse {
        let (_, _, excluded, _) = w.pending_entry().expect("a pending sigil");
        vrpc.list(w.next_nullifier(), excluded.anchor.n)
            .expect("retained")
    }

    /// One step of [`watch`]: the step [`Wallet::contest_step`] gives, run,
    /// with the Exclude tiles at most `B` apart and at most three a step, as
    /// `Proofs::exclusion_tiles` gives them; `None` when it is idle.
    fn step(w: &mut Wallet, vrpc: &FullVrpc) -> Option<Ran> {
        Some(match w.contest_step(&list_of(w, vrpc)).unwrap() {
            ContestStep::Idle => return None,
            ContestStep::Exclude { through } => {
                exclude(w, vrpc, through).unwrap();
                Ran::Exclude
            }
            ContestStep::Disprove(step) => {
                w.contest(Contest::Disprove(&step)).unwrap();
                Ran::Disprove
            }
            ContestStep::Prepare => {
                w.contest(Contest::Prepare).unwrap();
                Ran::Prepare
            }
        })
    }

    /// Alice, minted 10, pays Bob 3 and signs; the receipt is held. Bob holds
    /// the pending coin as handed over.
    fn paid() -> (Wallet, Wallet, Sigil, PendingCoin) {
        paid_under(UNIQUENESS_WINDOW)
    }

    /// [`paid`] with both wallets proving under the window `b`.
    fn paid_under(b: u32) -> (Wallet, Wallet, Sigil, PendingCoin) {
        let mut rng = StdRng::seed_from_u64(51);
        let mut alice = Wallet::generate_at_with_window(&mut rng, LedgerRef::genesis(), b);
        let mut bob = Wallet::generate_at_with_window(&mut rng, LedgerRef::genesis(), b);
        alice.mint(Value(10)).unwrap();
        let coin = alice.send(bob.address(), Value(3)).unwrap();
        let tx = alice.finalise().unwrap();
        alice.set_receipt(Receipt::L1(test_publisher().receipt(&tx.sigil)));
        let pending = alice.pending_coin(&CoinCode::new(&coin)).unwrap().unwrap();
        assert!(bob.receive_pending(pending.clone(), None).unwrap());
        (alice, bob, tx.sigil, pending)
    }

    /// Bob completes `pending` from the chain alone and credits it.
    fn complete(bob: &mut Wallet, vrpc: &FullVrpc, pending: &PendingCoin) -> SentCoin {
        let landing = landing_on(vrpc, &pending.coin.prepared).expect("landed");
        let coin = pending
            .clone()
            .complete(landing, bob.prover())
            .expect("the landing completes the coin");
        let time = coin.time().unwrap();
        let chain = chain_between(vrpc, &bob.ledger(), &time);
        bob.receive_proof(&coin, &chain).unwrap();
        assert_eq!(bob.balance(), Value(3));
        coin
    }

    /// Alice ratchets on her sigil's landing.
    fn ratchet(alice: &mut Wallet, vrpc: &FullVrpc) {
        let landing = landing_on(vrpc, alice.pending_prepared().unwrap()).unwrap();
        let attested = glass_core::testing::attested(
            &glass_core::testing::validator_key(5),
            StateRoot::of(&landing.published_at),
        );
        alice.ratchet(&landing, &attested).unwrap();
        assert!(!alice.ratchet_pending());
    }

    /// T1: an uncontested payment. Alice prepares once and signs; her
    /// watcher runs no Disprove, Exclude or Prepare after signing; Bob
    /// completes from the proof first handed over and the chain alone.
    #[test]
    fn an_uncontested_payment_completes_from_the_first_prepare_proof() {
        let (mut alice, mut bob, sigil, pending) = paid();
        let signed = alice.clone();
        let mut vrpc = range_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil])]);
        assert_eq!(watch(&mut alice, &vrpc), []);
        // Nothing moved after signing: the one prepare proof, the record and
        // its validity proof are the ones `finalise` left.
        assert!(alice == signed);
        let original = glass_core::wire::encode(&pending.coin.prepared);
        let coin = complete(&mut bob, &vrpc, &pending);
        assert_eq!(glass_core::wire::encode(&coin.prepared), original);
        assert!(alice == signed, "Bob asked Alice for nothing");
        ratchet(&mut alice, &vrpc);
    }

    /// T2: the watcher is idle when the sigil is first on its excluded head,
    /// also with spam after it in its block (hidden in `rest`).
    #[test]
    fn the_watcher_is_idle_when_the_sigil_is_first_on_its_head() {
        let (mut alice, mut bob, sigil, pending) = paid();
        let mut vrpc = range_vrpc();
        let after = alice.spam(0xff, 1);
        vrpc.ingest_block(1, [bundle(&[sigil, after])]);
        let list = vrpc
            .list(sigil.nullifier(), LedgerRef::genesis().n)
            .unwrap();
        assert_eq!(list.blocks[0].entries.len(), 2);
        assert_eq!(list.blocks[0].entries[0].t, sigil.t, "first in its block");
        assert_eq!(alice.contest_step(&list), Ok(ContestStep::Idle));
        assert_eq!(watch(&mut alice, &vrpc), []);
        complete(&mut bob, &vrpc, &pending);
        ratchet(&mut alice, &vrpc);
    }

    /// The entry and the sigil anchor a prepare proof states.
    fn stated(prepared: &Prepared) -> (Entry, LedgerRef) {
        let PrepareStatement::Sigil {
            entry,
            sigil_anchor,
            ..
        } = prepared.statement
        else {
            unreachable!()
        };
        (entry, sigil_anchor)
    }

    /// T3: spam under Alice's nullifier in earlier blocks. Bob cannot
    /// complete from the first proof; Alice's watcher disproves the spam,
    /// excludes over it and prepares the same sigil again (the same `d` and
    /// `t`), and Bob completes from the newer proof.
    #[test]
    fn spam_in_earlier_blocks_is_disproved_and_the_same_sigil_prepared_again() {
        let (mut alice, mut bob, sigil, pending) = paid();
        let mut vrpc = range_vrpc();
        vrpc.ingest_block(1, [bundle(&[alice.spam(1, 1), alice.spam(2, 2)])]);
        vrpc.ingest_block(2, [bundle(&[alice.spam(3, 3)])]);
        vrpc.ingest_block(3, [bundle(&[sigil])]);
        let landing = landing_on(&vrpc, &pending.coin.prepared).unwrap();
        assert!(pending.clone().complete(landing, bob.prover()).is_err());
        // The payment fails at Bob, who keeps its coin's code alone.
        assert!(bob.fail_incoming_coin(&pending));
        assert!(bob.incoming().is_empty());
        let code = CoinCode::new(&pending.coin.coin);
        let reloaded = Wallet::from_keyfile(&bob.to_keyfile()).unwrap();
        assert_eq!(reloaded.failed_incoming(), [code]);
        assert_eq!(
            watch(&mut alice, &vrpc),
            [
                Ran::Disprove,
                Ran::Exclude,
                Ran::Disprove,
                Ran::Exclude,
                Ran::Prepare
            ]
        );
        let newer = alice
            .pending_coin(&CoinCode::new(&pending.coin.coin))
            .unwrap()
            .unwrap();
        assert_eq!(stated(&newer.coin.prepared), stated(&pending.coin.prepared));
        assert_ne!(newer.coin.prepared, pending.coin.prepared);
        assert_eq!(newer.sigil, sigil);
        assert_eq!(watch(&mut alice, &vrpc), [], "idle once prepared again");
        assert!(bob.receive_pending(newer.clone(), None).unwrap());
        complete(&mut bob, &vrpc, &newer);
        assert!(bob.failed_incoming().is_empty());
        ratchet(&mut alice, &vrpc);
    }

    /// T4: spam ahead of Alice's sigil in its own block. Disprove starts
    /// from her sigil and takes the entry ahead of it; the prepare proof
    /// is at form `within`; Bob completes from it and Alice ratchets.
    #[test]
    fn spam_ahead_in_its_own_block_gives_the_within_form() {
        let (mut alice, mut bob, sigil, pending) = paid();
        let mut vrpc = range_vrpc();
        let ahead = alice.spam(0, 1);
        vrpc.ingest_block(1, [bundle(&[sigil, ahead])]);
        let list = vrpc
            .list(sigil.nullifier(), LedgerRef::genesis().n)
            .unwrap();
        assert_eq!(list.blocks[0].entries[1].t, sigil.t, "behind the spam");
        assert_eq!(watch(&mut alice, &vrpc), [Ran::Disprove, Ran::Prepare]);
        let newer = alice
            .pending_coin(&CoinCode::new(&pending.coin.coin))
            .unwrap()
            .unwrap();
        assert!(matches!(
            newer.coin.prepared.statement,
            PrepareStatement::Sigil {
                form: Form::Within,
                ..
            }
        ));
        assert_eq!(stated(&newer.coin.prepared), stated(&pending.coin.prepared));
        complete(&mut bob, &vrpc, &newer);
        ratchet(&mut alice, &vrpc);
    }

    /// Two copies of one account sign different sigils under its nullifier.
    /// The one behind finds the other's entry ahead of its own, or in place
    /// of it: a tag that verifies under its own MAC key, so a sigil of this
    /// account it did not sign. It is told the account was spent by another
    /// copy, and is given no Disprove, which that entry's valid tag would
    /// fail. The copy ahead is idle: the other's entry after its own is no
    /// matter to it.
    #[test]
    fn a_copy_behind_another_copys_sigil_is_told_it_was_spent_and_disproves_nothing() {
        let mut rng = StdRng::seed_from_u64(52);
        let mut first = Wallet::generate_at(&mut rng, LedgerRef::genesis());
        let payee = Wallet::generate_at(&mut rng, LedgerRef::genesis());
        first.mint(Value(10)).unwrap();
        let mut second = first.clone();
        first.send(payee.address(), Value(3)).unwrap();
        let ahead = first.finalise().unwrap().sigil;
        second.send(payee.address(), Value(4)).unwrap();
        let behind = second.finalise().unwrap().sigil;
        assert_eq!(ahead.nullifier(), behind.nullifier());
        assert_ne!(ahead, behind);
        let landed = |blocks: &[&[Sigil]]| {
            let mut vrpc = range_vrpc();
            for (height, sigils) in (1..).zip(blocks) {
                vrpc.ingest_block(height, sigils.iter().map(|s| bundle(&[*s])));
            }
            vrpc
        };
        for vrpc in [
            landed(&[&[ahead, behind]]),
            landed(&[&[ahead], &[behind]]),
            landed(&[&[ahead]]),
        ] {
            let list = list_of(&second, &vrpc);
            assert_eq!(
                second.contest_step(&list),
                Err(WalletError::NotOurPublication)
            );
            assert_eq!(first.contest_step(&list), Ok(ContestStep::Idle));
            assert_eq!(watch(&mut first.clone(), &vrpc), []);
        }
    }

    /// A vRPC whose window `B` is 8, below its anchor age `A`, as no
    /// network may configure (`Consensus::check_bounds`), and which retains
    /// every block a test here ingests.
    fn short_window_vrpc() -> FullVrpc {
        FullVrpc::new_for_testing(glass_core::vrpc::VrpcConfig {
            uniqueness_window: 8,
            max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
            retention: 64,
        })
    }

    /// Blocks `from..=to` of `vrpc`, each holding one sigil of another key
    /// anchored at the root before it.
    fn fill(vrpc: &mut FullVrpc, from: u32, to: u32) {
        for height in from..=to {
            let filler = glass_core::testing::sigil_anchored(height.into(), tip(vrpc));
            assert_eq!(vrpc.ingest_block(height, [bundle(&[filler])]).accepted, 1);
        }
    }

    /// A block of more than [`DISPROVE_ENTRIES`] spam entries takes two
    /// Disprove steps. The first leaves the block half folded (mode
    /// `Partial`); a wallet reopened from its keyfile resumes it from the
    /// entries still unfolded, then excludes and prepares again, and Bob
    /// completes from the newer proof.
    #[test]
    fn a_block_of_more_entries_than_a_step_is_disproved_in_two_resumed_after_a_reload() {
        let (mut alice, mut bob, sigil, pending) = paid();
        let mut vrpc = range_vrpc();
        let flood: Vec<Sigil> = (1..=DISPROVE_ENTRIES as u8 + 4)
            .map(|i| alice.spam(i, i))
            .collect();
        vrpc.ingest_block(1, [bundle(&flood)]);
        vrpc.ingest_block(2, [bundle(&[sigil])]);
        assert_eq!(list_of(&alice, &vrpc).blocks[0].entries.len(), flood.len());
        assert_eq!(step(&mut alice, &vrpc), Some(Ran::Disprove));
        assert_eq!(alice.state.record().mode, Mode::Partial);
        let mut alice = Wallet::from_keyfile(&alice.to_keyfile()).unwrap();
        assert_eq!(alice.state.record().mode, Mode::Partial);
        assert_eq!(
            watch(&mut alice, &vrpc),
            [Ran::Disprove, Ran::Exclude, Ran::Prepare]
        );
        let newer = alice
            .pending_coin(&CoinCode::new(&pending.coin.coin))
            .unwrap()
            .unwrap();
        assert_eq!(stated(&newer.coin.prepared), stated(&pending.coin.prepared));
        complete(&mut bob, &vrpc, &newer);
        ratchet(&mut alice, &vrpc);
    }

    /// Outside valid parameters: this vRPC's `A` exceeds its `B`, which
    /// `Consensus::check_bounds` refuses (`docs/shielded-csv-sigil-mac.md`
    /// §10 item 13). It shows the watcher's split of an Exclude spanning
    /// more than three tiles `B` apart into two steps, which no network can
    /// ask for: consensus bounds a sigil's landing at `A ≤ B` blocks after
    /// its anchor.
    #[test]
    fn an_exclude_of_more_than_three_tiles_is_run_in_two_steps_when_a_exceeds_b() {
        let mut vrpc = short_window_vrpc();
        let b = vrpc.uniqueness_window();
        let (mut alice, mut bob, sigil, pending) = paid_under(b);
        let spam_at = 3 * b + 6;
        fill(&mut vrpc, 1, spam_at - 1);
        vrpc.ingest_block(spam_at, [bundle(&[alice.spam(1, 1)])]);
        vrpc.ingest_block(spam_at + 1, [bundle(&[sigil])]);
        assert_eq!(
            alice.contest_step(&list_of(&alice, &vrpc)),
            Ok(ContestStep::Exclude {
                through: u64::from(spam_at) - 1
            })
        );
        assert_eq!(
            watch(&mut alice, &vrpc),
            [
                Ran::Exclude,
                Ran::Exclude,
                Ran::Disprove,
                Ran::Exclude,
                Ran::Prepare
            ]
        );
        let newer = alice
            .pending_coin(&CoinCode::new(&pending.coin.coin))
            .unwrap()
            .unwrap();
        complete(&mut bob, &vrpc, &newer);
        ratchet(&mut alice, &vrpc);
    }

    /// Outside valid parameters: this vRPC's `A` exceeds its `B`, which
    /// `Consensus::check_bounds` refuses (`docs/shielded-csv-sigil-mac.md`
    /// §10 item 13). It shows what the wallet's list search does at such
    /// parameters, where it is not made restart-aware.
    ///
    /// A list that restarted from the empty head after the nullifier left
    /// the window (`docs/shielded-csv-sigil-mac.md` §4) is not handled: the
    /// watcher takes the restarted part as the part already linked over the
    /// account's empty head, skips the spam block before it undisproved and
    /// asks for an Exclude over it, which the relation refuses; the account
    /// is left as it was. Bob cannot complete either, the sigil having landed
    /// more than `B` blocks after the excluded anchor, so the account is
    /// stuck with a sigil that landed and cannot be ratcheted on or
    /// abandoned. Consensus admits a sigil `A ≤ B` blocks after its anchor,
    /// so the list cannot restart between it and the sigil at any network's
    /// parameters; this vRPC's `A` exceeds its `B`.
    #[test]
    fn a_list_restarted_after_the_nullifier_left_the_window_leaves_the_account_stuck_when_a_exceeds_b()
     {
        use glass_core::claim::sigil::list::EMPTY;
        let mut vrpc = short_window_vrpc();
        let b = vrpc.uniqueness_window();
        let (mut alice, bob, sigil, pending) = paid_under(b);
        vrpc.ingest_block(1, [bundle(&[alice.spam(1, 1)])]);
        fill(&mut vrpc, 2, b + 3);
        vrpc.ingest_block(b + 4, [bundle(&[sigil])]);
        let list = list_of(&alice, &vrpc);
        assert_eq!(
            list.blocks.iter().map(|b| b.ordinal).collect::<Vec<_>>(),
            [1, u64::from(b) + 4]
        );
        assert!(!list.verify(&sigil.nullifier(), &EMPTY), "it restarted");
        let through = u64::from(b) + 3;
        assert_eq!(
            alice.contest_step(&list),
            Ok(ContestStep::Exclude { through })
        );
        let before = alice.clone();
        assert_eq!(
            exclude(&mut alice, &vrpc, through),
            Err(WalletError::Relation(RelationError::Violated(
                "exclusion tile's list holds an entry not disproved"
            )))
        );
        assert!(alice == before);
        assert_eq!(
            alice.contest_step(&list_of(&alice, &vrpc)),
            Ok(ContestStep::Exclude { through })
        );
        let landing = landing_on(&vrpc, &pending.coin.prepared).unwrap();
        assert_eq!(
            pending.complete(landing, bob.prover()),
            Err(RelationError::Violated(
                "landing block is more than B blocks after the excluded point's anchor"
            ))
        );
    }

    /// A sigil that never lands, with spam under its nullifier in its
    /// admissible range, is shown dead: its expiry evidence
    /// (`docs/shielded-csv-sigil-mac.md` §10 item 12) lists the nullifier's
    /// entries through the sigil's last admissible block, none of them the
    /// sigil's. Without the spam the window leaf there is a gap.
    #[test]
    fn an_unlanded_sigil_with_spam_under_its_nullifier_is_shown_dead() {
        let a = glass_core::parameters::MAX_ANCHOR_AGE;
        let (alice, _, sigil, pending) = paid();
        let (entry, sigil_anchor) = stated(&pending.coin.prepared);
        let anchor = StateRoot::of(&sigil_anchor);
        let expired = |spam: &[Sigil]| {
            let mut vrpc = range_vrpc();
            let filler = glass_core::testing::sigil_anchored(0, tip(&vrpc));
            vrpc.ingest_block(1, [bundle(&[&[filler], spam].concat())]);
            fill(&mut vrpc, 2, a + 1);
            glass_core::vrpc::candidate_expiry(vrpc.ledger(), sigil.nullifier(), &anchor)
                .is_some_and(|expiry| {
                    expiry.verify(&sigil.nullifier(), &entry, &anchor, &Consensus::DEFAULT)
                })
        };
        assert!(expired(&[]));
        assert!(expired(&[alice.spam(1, 1)]));
    }
}
