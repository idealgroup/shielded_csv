//! [`WalletService`]: a [`Wallet`] plus the network it talks to, driving the
//! payment flows — create, create a coin, publish, ratchet, update the
//! ledger state, prove a coin, receive —
//! and persisting the wallet through a platform-supplied [`Storage`].
//!
//! The functions follow the spec's payment flow, one relation each:
//! [`WalletService::create_outgoing_coin`] debits the balance offline (Send);
//! [`WalletService::publish`] proves the next key unspent, signs the one
//! sigil over every payment since the last ratchet and submits it (resending
//! a pending one, re-signing a dead one); [`WalletService::ratchet`] takes up
//! its publication (Ratchet); [`WalletService::deliver`] hands a payment's
//! coin proof to a courier, a file or the platform's download; and
//! [`WalletService::receive`] credits proofs pulled from this wallet's
//! courier or handed over by hand (Receive).
//! [`WalletService::update_ledger_state`] moves the trusted ledger state up
//! to the attested tip (Update ledger state). [`WalletService::pay`] runs the
//! whole sender side for any number of recipients on one sigil.
//! [`WalletService::back_up`] keeps the account's encrypted backup at a
//! courier current, and [`WalletService::restore`] brings it back from the
//! 12 words alone.
//!
//! Each transition runs the spec relation that checks it, and the wallet
//! keeps the account validity proof the relation returns; the recursive
//! proofs themselves are stubs. A frontend polling on a timer calls
//! `ratchet` while a finalisation is pending, then `update_ledger_state`,
//! `deliver` for confirmed payments, and `receive` from its courier,
//! serialised with its other wallet calls.
//!
//! Every method returns what happened as a value; the frontends (CLI, web,
//! iOS) render it. Nothing here prints.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::Duration;

use secp256k1::XOnlyPublicKey;

use crate::archive::ArchiveClient;
use crate::courier::{self, Announcement, CourierClient, Mail};
use crate::publisher::{self, PublisherClient, PublisherStatus};
use crate::request::{Chain, PaymentRequest, RequestError};
use crate::rpc;
use crate::storage::{Storage, StorageError};
use crate::transport::SharedTransport;
use crate::validator::{AttestError, ValidatorClient};
use crate::vrpc::VrpcClient;
use crate::wallet::PublicationKey;
use crate::{CoinCode, CoinProof, Direction, Status, Transfer, Wallet, WalletError};
use glass_core::account::BalanceError;
use glass_core::claim::sigil::{Nullifier, verify_receipt};
use glass_core::hash::{Digest, ZERO_DIGEST, hash_bytes};
use glass_core::ledger::{StateRoot, mmr::MmrConsistencyProof};
use glass_core::parameters::{Consensus, ConsensusMismatch, InvalidWindowBounds, Sequencing};
use glass_core::relations::exclusion::ExclusionEvidence;
use glass_core::resource::{
    id::{Address, PublicKey},
    value::Value,
};
use glass_core::validator::AttestedResponse;
use glass_core::vrpc::{InclusionResponse, RangeNonInclusionResponse};

/// Progress for a delivery pass. Successful transfers are removed; prepared
/// proofs survive failures so subsequent account changes cannot change retries.
#[derive(Clone, Default)]
pub struct DeliveryBatch {
    pending: HashMap<u64, Option<(CoinProof, String)>>,
}

impl DeliveryBatch {
    pub fn new(payments: impl IntoIterator<Item = u64>) -> Self {
        Self {
            pending: payments.into_iter().map(|id| (id, None)).collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// The services a wallet talks to. `vrpc`, `validator` and `validator_url`
/// go together: a proof is fetched from the vRPC, or the archive behind it,
/// and the root it verifies under is attested by the pinned `validator`:
/// from the signature the serving node relayed with the proof when it has
/// one, else at `validator_url`. Without all three, `publish`, `ratchet`,
/// `pay` and `update_ledger_state` refuse, and `receive` and `coin_proof`
/// work only when no root has to be fetched.
#[derive(Debug, Clone)]
pub struct Network {
    /// Publisher REST endpoint.
    pub publisher: String,
    /// vRPC REST endpoint.
    pub vrpc: Option<String>,
    /// Archive REST endpoint: the full-history fallback once a vRPC has
    /// pruned what a proof needs.
    pub archive: Option<String>,
    /// This wallet's courier: what its payment requests name and where
    /// [`WalletService::receive`] pulls from. Payments are delivered to the
    /// courier of the request they paid, not this one.
    pub courier: Option<String>,
    /// The courier the account's encrypted backup is kept at
    /// ([`WalletService::back_up`]), and restored from by the words alone
    /// ([`WalletService::restore`]): the network's own, which unlike
    /// `courier` the user does not choose. `None` keeps no backup.
    pub backup: Option<String>,
    /// The network payment requests are written for and checked against.
    pub chain: Chain,
    /// The validator whose signed roots proofs are pinned to; under
    /// validator sequencing also the key receipts are checked against
    /// ([`Self::receipt_key`]).
    pub validator: Option<XOnlyPublicKey>,
    /// The permissioned publisher, whose receipts are checked under L1
    /// sequencing ([`Self::receipt_key`]), where it is required to publish.
    pub publisher_key: Option<XOnlyPublicKey>,
    /// Validator REST endpoint: the only service that has to hold that
    /// validator's key.
    pub validator_url: Option<String>,
    /// The consensus the wallet runs: always this build's
    /// [`CONSENSUS_VERSION`](glass_core::parameters::CONSENSUS_VERSION), with
    /// the network's maximum anchor age `A` and uniqueness window `B`
    /// ([`Consensus::new`]). The publisher and validator must run the same.
    pub consensus: Consensus,
    /// The block explorer of the DA chain, e.g. [`MUTINYNET_EXPLORER`], for
    /// [`WalletService::explorer_url`]; `None` links nothing.
    pub explorer: Option<String>,
}

impl Network {
    /// The key receipts are signed under: whoever orders sigils signs them,
    /// the publisher under L1 sequencing and the validator under validator
    /// sequencing. `publish` checks its own receipt against it, and a courier
    /// pull an announcement's.
    pub fn receipt_key(&self) -> Option<XOnlyPublicKey> {
        match self.consensus.sequencing {
            Sequencing::L1 => self.publisher_key,
            Sequencing::Validator => self.validator,
        }
    }
}

/// The Mutinynet block explorer, for [`Network::explorer`].
pub const MUTINYNET_EXPLORER: &str = "https://mutinynet.com";

/// Which service served a proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Vrpc,
    Archive,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Source::Vrpc => "vRPC",
            Source::Archive => "archive",
        })
    }
}

/// How a freshly created wallet bound its ID to the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Binding {
    /// Bound to a verified vRPC root — the ledger's genesis root when the
    /// ledger is empty.
    Root { root: StateRoot },
    /// Bound to the genesis root without asking a node. `reason` says why a
    /// configured vRPC was not used; `None` when none was configured.
    Offline { reason: Option<String> },
}

/// A wallet just created.
#[derive(Debug, Clone)]
pub struct Created {
    pub address: Address,
    pub identity: Digest,
    pub binding: Binding,
    /// The 12 backup words.
    pub mnemonic: Option<bip39::Mnemonic>,
}

/// How the trusted ledger state moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerStateAdvance {
    /// The root was already the one held.
    Unchanged,
    /// Moved onto `to`, proven an append-only extension of the held root by
    /// a consistency proof `via` served.
    Advanced { to: StateRoot, via: Source },
}

/// The uniqueness evidence gathered before signing a finalisation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checks {
    /// The wallet moved onto the root the range reaches, so the sigil
    /// anchors where its exclusion evidence was checked.
    pub ledger_state: LedgerStateAdvance,
    /// The serving node's last ingested height.
    pub tip_height: Option<u32>,
    /// Blocks tiled from the account's anchor to the signed root: the next
    /// nullifier was absent from every one.
    pub tiles: usize,
    pub via: Source,
}

/// A payment sent: the coin is in `sentCoins`, awaiting finalisation.
#[derive(Debug, Clone)]
pub struct Sent {
    /// The sender's handle on the coin, for [`WalletService::coin_proof`]
    /// once the payment is ratcheted on. Not a handoff: a receiver credits
    /// nothing from it.
    pub code: CoinCode,
    /// The key the finalising sigil will expose.
    pub nullifier: Nullifier,
    pub balance: Value,
}

/// The account finalised: one sigil over every pending payment, held by the
/// publisher.
#[derive(Debug, Clone)]
pub struct Finalised {
    pub nullifier: Nullifier,
    pub balance: Value,
    /// `None` when no vRPC was configured and the sigil went out unchecked,
    /// or when a sigil signed earlier was resent.
    pub checks: Option<Checks>,
    /// A sigil signed by an earlier attempt was resent unchanged.
    pub resubmitted: bool,
    /// The publisher answered `409 in-ledger` and the publication proof
    /// shows this very sigil: a prior attempt whose response was lost has
    /// landed.
    pub already_published: bool,
    /// An earlier sigil had gone stale and was proven dead and replaced.
    pub resigned: bool,
}

/// Where [`WalletService::deliver`] hands a payment's coin proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// Post it to this courier: the mailbox the payee pulls from.
    Courier(String),
    /// Write it to this file, for a manual handoff.
    #[cfg(not(target_arch = "wasm32"))]
    File(std::path::PathBuf),
    /// Hand it back for the platform to download or share — a browser or
    /// phone app with no file of its own to write.
    FileDownload,
}

/// A coin proof handed over.
#[derive(Debug, Clone)]
pub enum Delivered {
    /// The courier holds it; `new` is false when it already did.
    Courier { new: bool },
    /// Written to this file.
    #[cfg(not(target_arch = "wasm32"))]
    File(std::path::PathBuf),
    /// The proof, for the platform to download or share.
    Download(Box<CoinProof>),
}

/// Where [`WalletService::receive`] takes coin proofs from.
#[derive(Debug, Clone)]
pub enum Origin {
    /// Every issued address's mailbox on this wallet's own courier.
    Courier,
    /// A handoff the sender gave by hand.
    Handoff(Handoff),
    /// A file holding the handoff.
    #[cfg(not(target_arch = "wasm32"))]
    File(std::path::PathBuf),
}

/// What a [`WalletService::receive`] credited.
#[derive(Debug, Default, Clone)]
pub struct Receipts {
    pub received: Vec<Received>,
    /// Courier entries that failed for a reason of their own; not fetched
    /// again this session.
    pub rejected: usize,
    /// Courier entries whose anchor or coin time no configured proof service
    /// can chain yet; tried again on the next pull.
    pub deferred: usize,
}

/// One payee of [`WalletService::pay`].
#[derive(Debug, Clone)]
pub struct Recipient {
    /// The payment request, or a bare address as
    /// [`PaymentRequest::new`].
    pub to: PaymentRequest,
    /// Required when `to` names no amount; must equal it when it does
    /// ([`PaymentRequest::amount_to_pay`]).
    pub amount: Option<Value>,
    /// Where the proof goes. `None` is the courier `to` names; a different
    /// courier is refused, since the payee pulls only from its own.
    pub destination: Option<Destination>,
}

/// What a [`WalletService::pay`] did.
#[derive(Debug)]
pub struct Paid {
    /// The new payments' history ids, in recipient order.
    pub ids: Vec<u64>,
    pub published: Finalised,
    /// `None` when the sigil had not landed by the timeout (always, for a
    /// zero timeout): the payments are published and saved, and
    /// [`WalletService::ratchet`] and [`WalletService::deliver`] finish them.
    pub ratcheted: Option<Ratcheted>,
    /// Every delivery tried, by payment id: the new payments', and those of
    /// an earlier finalisation this call ratcheted on first.
    pub deliveries: Vec<(u64, Result<Delivered, Error>)>,
}

/// Where a publication proof came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Publication {
    pub via: Source,
    /// The block the sigil landed in.
    pub height: u32,
    /// The serving node's last ingested height.
    pub tip_height: Option<u32>,
}

impl std::fmt::Display for Publication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tip = self.tip_height.map_or("none".into(), |h| h.to_string());
        match self.via {
            Source::Vrpc => write!(f, "vRPC retained block {}, tip {tip}", self.height),
            Source::Archive => write!(f, "archive full history, tip {tip}"),
        }
    }
}

/// What a [`WalletService::ratchet`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RatchetOutcome {
    /// The sigil landed and the account ratcheted on it.
    Landed(Ratcheted),
    /// The sigil is not on the ledger yet. It can still land in this many
    /// more blocks; at zero its anchor has gone stale and the next
    /// [`WalletService::publish`] proves it dead and signs again.
    NotLanded { blocks_until_stale: u64 },
}

/// The account ratcheted on its last publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ratcheted {
    pub nullifier: Nullifier,
    pub publication: Publication,
    /// The root the account is now anchored at: the coins' time.
    pub anchored_at: StateRoot,
    /// The payments the publication finalised: their proofs are ready for
    /// [`WalletService::deliver`].
    pub confirmed: Vec<Transfer>,
}

/// A coin proof assembled.
#[derive(Debug, Clone)]
pub struct Proven {
    pub proof: CoinProof,
}

/// A coin credited.
#[derive(Debug, Clone)]
pub struct Received {
    pub amount: Value,
    pub balance: Value,
    /// How this wallet's ledger state moved to attest the sender's anchor.
    pub ledger_state: LedgerStateAdvance,
    pub transfer: Transfer,
}

/// What changed, for a frontend to react to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    BalanceUpdate(Value),
    /// A payment's finalisation is ratcheted on: its proof is ready for
    /// [`WalletService::deliver`].
    PaymentConfirmed(Transfer),
    CoinReceived(Transfer),
    PaymentDelivered(Transfer),
    LedgerStateUpdated(LedgerStateAdvance),
}

/// A subscriber to [`Event`]s.
#[cfg(not(target_arch = "wasm32"))]
pub type Listener = Box<dyn Fn(&Event) + Send + Sync>;
#[cfg(target_arch = "wasm32")]
pub type Listener = Box<dyn Fn(&Event)>;

/// Unix seconds now, from the platform.
#[cfg(not(target_arch = "wasm32"))]
pub type Clock = Box<dyn Fn() -> u64 + Send + Sync>;
#[cfg(target_arch = "wasm32")]
pub type Clock = Box<dyn Fn() -> u64>;

/// What a sender handed a recipient.
#[derive(Debug, Clone)]
pub enum Handoff {
    /// The whole coin proof, verifiable offline. Boxed: a proof carries whole
    /// Merkle paths and dwarfs a bare code.
    Proof(Box<CoinProof>),
    /// Just the coin. Not enough to credit: only the sender's account can
    /// prove it.
    Code(CoinCode),
}

impl std::str::FromStr for Handoff {
    type Err = WalletError;

    /// The two encodings are disjoint: a proof carries the code plus the
    /// evidence, so a code always runs out of bytes as a proof, and a proof
    /// always leaves trailing bytes as a code.
    fn from_str(s: &str) -> Result<Self, WalletError> {
        let s = s.trim();
        if let Ok(proof) = s.parse::<CoinProof>() {
            return Ok(Handoff::Proof(Box::new(proof)));
        }
        s.parse::<CoinCode>().map(Handoff::Code)
    }
}

/// Errors from the wallet service.
#[derive(Debug)]
pub enum Error {
    Storage(StorageError),
    Rpc(rpc::ClientError),
    Publisher(publisher::ClientError),
    Courier(courier::ClientError),
    Request(RequestError),
    Wallet(WalletError),
    Balance(BalanceError),
    /// The network's maximum anchor age and uniqueness window are not
    /// `1 <= A <= B`.
    WindowBounds(InvalidWindowBounds),
    /// No keyfile in storage.
    NoWallet(String),
    /// The backup courier holds no backup for these words.
    NoBackup,
    /// The backup the courier holds is not an older state of this account:
    /// another copy of the wallet has moved on, or it is another account of
    /// the same words. It is left in place.
    BackupConflict,
    /// The backup is larger than the courier keeps (`413`).
    BackupTooLarge,
    /// A keyfile is already in storage.
    WalletExists(String),
    AddressNotIssued {
        index: u32,
        issued: u32,
    },
    /// The operation needs services the [`Network`] does not configure.
    MissingConfig(&'static str),
    /// The validator's answer is not the pinned key's signature over the
    /// root asked about.
    UntrustedRoot,
    /// `validator_url` does not serve the validator API.
    NotAValidator,
    /// `validator_url` is a validator, but not the pinned one.
    WrongValidator {
        served: String,
    },
    /// The validator has not had the root a proof verifies under: it is
    /// behind the node that served the proof, or that node's root is not
    /// the ledger's. Nothing was relied on; the operation can be retried.
    Unattested,
    /// A proof failed verification.
    InvalidProof(&'static str),
    /// The vRPC has pruned what the operation needs and no archive is
    /// configured, or the archive could not serve it either.
    Pruned(&'static str),
    /// The publisher has not yet scanned the block the sigil's anchor
    /// names; the finalisation stays pending and is resent later.
    PublisherBehind,
    /// The publisher has too many bundles queued for the sigil's anchor to
    /// stay admissible; the finalisation stays pending and is resent later.
    PublisherBacklogged,
    /// The publisher holds a different sigil under this account's key.
    PublisherConflict,
    /// The ledger holds a different sigil under this account's key: another
    /// copy of the wallet published first. The pending sigil can never land.
    SpentByAnotherCopy,
    /// The publisher, validator, vRPC or archive runs another consensus than
    /// the [`Network`]'s.
    OtherConsensus(ConsensusMismatch),
    /// The finalisation's sigil is not on the ledger (yet).
    NotOnLedger,
    /// No finalisation awaits its ratchet.
    NothingPending,
    /// No sent payment with this id.
    NoSuchPayment(u64),
    /// A bare coin code was handed over where only a coin proof credits.
    NeedsProof,
    /// The handoff is neither a coin code nor a coin proof.
    BadHandoff,
    /// A payee has no courier and no destination was given for its proof.
    NoDestination,
    /// A contact's request names no courier to send a request through.
    NoCourier,
    /// A courier other than the one the payee's request names.
    CourierMismatch {
        requested: String,
        given: String,
    },
    /// A handoff file could not be read or written.
    Io(std::io::Error),
    /// A gift secret that is not 32 hex digits.
    BadGift,
    /// The gift account holds no coin and has paid nothing out.
    NothingToSweep,
    /// Another copy swept the gift, on validator-attested inclusion evidence:
    /// either this copy never signed, or a different sigil spent its key.
    AlreadySwept,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Storage(e) => write!(f, "keyfile storage: {e}"),
            Error::Rpc(e) => e.fmt(f),
            Error::Publisher(e) => e.fmt(f),
            Error::Courier(e) => e.fmt(f),
            Error::Request(e) => e.fmt(f),
            Error::Wallet(e) => e.fmt(f),
            Error::Balance(e) => e.fmt(f),
            Error::WindowBounds(e) => e.fmt(f),
            Error::NoWallet(at) => write!(f, "no wallet at {at} (run `init` first)"),
            Error::NoBackup => write!(f, "no backup of a wallet with these words"),
            Error::BackupConflict => write!(
                f,
                "the backup at the courier is not an older state of this wallet — another copy \
                 of it has moved on — so it was left in place"
            ),
            Error::BackupTooLarge => write!(
                f,
                "the wallet's backup is larger than the courier keeps; its keyfile still holds it all"
            ),
            Error::WalletExists(at) => write!(f, "a wallet already exists at {at}"),
            Error::AddressNotIssued { index, issued } => write!(
                f,
                "index {index} has not been issued (issued: 0..{issued}); use `address --new`"
            ),
            Error::MissingConfig(what) => write!(f, "{what}"),
            Error::UntrustedRoot => AttestError::Untrusted.fmt(f),
            Error::Unattested => AttestError::Unknown.fmt(f),
            Error::NotAValidator => AttestError::NotAValidator.fmt(f),
            Error::WrongValidator { served } => AttestError::WrongValidator {
                served: served.clone(),
            }
            .fmt(f),
            Error::InvalidProof(what) => f.write_str(what),
            Error::Pruned(what) => f.write_str(what),
            Error::PublisherBehind => write!(
                f,
                "the publisher has not yet scanned the block the sigil's anchor names; the \
                 finalisation stays pending — `publish` again once it has caught up"
            ),
            Error::PublisherConflict => write!(
                f,
                "the publisher holds a different sigil under this account's key — probably \
                 signed by an older copy of this wallet; the account is stuck until the \
                 publisher's operator intervenes"
            ),
            Error::SpentByAnotherCopy => write!(
                f,
                "the ledger holds a different sigil under this account's key — another copy of \
                 this wallet published first, so this copy's pending sigil can never land; \
                 continue from that copy (its keyfile, or its backup)"
            ),
            Error::OtherConsensus(e) => AttestError::OtherConsensus(*e).fmt(f),
            Error::PublisherBacklogged => write!(
                f,
                "the publisher is backlogged; the finalisation stays pending — publish again later"
            ),
            Error::NotOnLedger => write!(
                f,
                "not (yet) on the ledger — the publisher may still be flushing, the block may \
                 not be scanned yet, or the nullifier expired from the vRPC window (configure an \
                 archive)"
            ),
            Error::NothingPending => {
                write!(f, "nothing to ratchet on: no finalisation is pending")
            }
            Error::NoSuchPayment(id) => write!(f, "no sent payment with id {id}"),
            Error::NeedsProof => write!(
                f,
                "a coin code is not enough to credit a coin — ask the sender for their coin \
                 proof (`deliver`, once their payment is ratcheted on)"
            ),
            Error::NoDestination => write!(
                f,
                "the payee names no courier: give a courier or a file for its proof"
            ),
            Error::NoCourier => write!(
                f,
                "the contact's request names no courier to send a request through"
            ),
            Error::CourierMismatch { requested, given } => write!(
                f,
                "the payee pulls from {requested}, not {given}; a proof posted there never \
                 reaches it"
            ),
            Error::Io(e) => write!(f, "handoff file: {e}"),
            Error::BadGift => write!(f, "a gift secret is 32 hex digits"),
            Error::NothingToSweep => write!(
                f,
                "the gift account holds no coin: its proof has not reached the courier yet"
            ),
            Error::AlreadySwept => write!(f, "this gift was already received"),
            Error::BadHandoff => write!(
                f,
                "the handoff is neither a coin code (from the sender's `create-coin`) nor a coin \
                 proof (from their `deliver`)"
            ),
        }
    }
}

impl std::error::Error for Error {}

impl From<StorageError> for Error {
    fn from(e: StorageError) -> Self {
        Error::Storage(e)
    }
}
impl From<rpc::ClientError> for Error {
    fn from(e: rpc::ClientError) -> Self {
        match e {
            rpc::ClientError::OtherConsensus(e) => Error::OtherConsensus(e),
            e => Error::Rpc(e),
        }
    }
}
impl From<AttestError> for Error {
    fn from(e: AttestError) -> Self {
        match e {
            AttestError::Client(e) => Error::Rpc(e),
            AttestError::Unknown => Error::Unattested,
            AttestError::Untrusted => Error::UntrustedRoot,
            AttestError::NotAValidator => Error::NotAValidator,
            AttestError::WrongValidator { served } => Error::WrongValidator { served },
            AttestError::OtherConsensus(e) => Error::OtherConsensus(e),
        }
    }
}
impl From<publisher::ClientError> for Error {
    fn from(e: publisher::ClientError) -> Self {
        Error::Publisher(e)
    }
}
impl From<courier::ClientError> for Error {
    fn from(e: courier::ClientError) -> Self {
        Error::Courier(e)
    }
}
impl From<RequestError> for Error {
    fn from(e: RequestError) -> Self {
        Error::Request(e)
    }
}
impl From<WalletError> for Error {
    fn from(e: WalletError) -> Self {
        Error::Wallet(e)
    }
}
impl From<BalanceError> for Error {
    fn from(e: BalanceError) -> Self {
        Error::Balance(e)
    }
}
impl From<InvalidWindowBounds> for Error {
    fn from(e: InvalidWindowBounds) -> Self {
        Error::WindowBounds(e)
    }
}

/// The proof services, and the validator that attests the roots their
/// proofs verify under.
struct Proofs {
    vrpc: VrpcClient,
    archive: Option<ArchiveClient>,
    validator: ValidatorClient,
}

/// Whether publication maintenance changed only retry metadata or a visible link.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PublicationRefresh {
    Unchanged,
    Attempted,
    Linked,
}

/// A wallet and the network it operates on.
pub struct WalletService {
    wallet: Wallet,
    network: Network,
    transport: SharedTransport,
    storage: Box<dyn Storage>,
    clock: Option<Clock>,
    listeners: Vec<Listener>,
    seen: HashSet<Digest>,
    /// Payments announced in this wallet's mailboxes, not yet received.
    incoming: Vec<Incoming>,
    /// Payment requests posted to this wallet's mailboxes.
    requests: Vec<Requested>,
    /// Coins this session has announced to their payees.
    announced: HashSet<[u8; 32]>,
    /// Whether the publisher's consensus has matched the [`Network`]'s,
    /// which [`Self::publish`] checks once.
    consensus_checked: bool,
    /// The hash of the backup the backup courier is known to hold, once
    /// known this session.
    backed_up: Option<Digest>,
    /// Whether the wallet may have changed since its backup was uploaded, or
    /// this session has not uploaded it yet.
    backup_due: bool,
    /// Whether the courier refused the backup as too large since the wallet
    /// last changed: it is not sealed and sent again until it changes.
    backup_too_large: bool,
}

/// A payment its payer announced once its sigil was preconfirmed: the coin
/// code of an [`Announcement`] found in one of this wallet's courier
/// mailboxes, whose receipt verified under [`Network::receipt_key`]. The
/// receipt does not show the coin is in the sigil, and covers only the signer
/// and the sigil, so one receipt can be replayed under any coin: this is the
/// payer's word, listed at most once per sigil, never credited, until its
/// coin proof arrives and [`WalletService::receive`] credits the coin, which
/// drops every announcement of that sigil.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incoming {
    pub code: CoinCode,
    /// The nullifier of the sigil the announcement's receipt covers.
    pub nullifier: Nullifier,
    /// When the courier took the announcement, in Unix seconds.
    pub posted_at: u64,
}

/// A payment request someone posted to one of this wallet's courier
/// mailboxes, asking it to pay: a request for this wallet's network, found
/// by a courier pull and kept for the session, listed once however often it
/// was posted. Anyone who has an address of this wallet can post one, and
/// the courier holds it in plaintext; it names a sender only by its
/// [`PaymentRequest::signer`], which is a contact's only if it is the key on
/// that contact's card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requested {
    pub request: PaymentRequest,
    /// The request's [`PaymentRequest::signer`], checked once when pulled.
    pub signer: Option<PublicKey>,
    /// When the courier took the request, in Unix seconds.
    pub posted_at: u64,
}

/// How many payment requests [`WalletService::requests`] keeps, the newest,
/// so that requests posted to a mailbox cannot grow the list without end.
pub const REQUESTS_KEPT: usize = 50;

/// How many announced payments [`WalletService::incoming`] keeps, the
/// newest, so that announcements posted to a mailbox cannot grow the list
/// without end.
pub const ANNOUNCEMENTS_KEPT: usize = 50;

/// How long [`WalletService::pay`] waits between asks for its sigil under L1
/// sequencing, where a block takes a DA block.
const POLL: Duration = Duration::from_secs(5);

/// [`POLL`] under validator sequencing, where a block takes seconds.
const POLL_VALIDATOR_SEQUENCED: Duration = Duration::from_secs(1);

/// How many settled publication keys one
/// [`WalletService::update_ledger_state`] looks up under validator
/// sequencing, rotating fairly through distinct publication keys.
const LINKS_PER_UPDATE: usize = 4;

/// A gift account: a throwaway account whose 16-byte secret travels to the
/// recipient in a link. The account is the one the secret's 12 BIP39 words
/// derive, bound to the genesis root so that nothing but the secret is needed
/// to derive it again; its first address is where the gift is paid.
///
/// Whoever holds the secret holds the gift: the giver keeps it until the
/// recipient sweeps, so the giver can spend the gift again, and anyone who
/// reads the secret on the way can sweep first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gift {
    /// The secret as 32 hex digits.
    pub secret: String,
    /// The account's first address.
    pub address: Address,
}

impl Gift {
    /// A fresh gift account.
    pub fn generate() -> Self {
        let mut rng: rand::rngs::StdRng = rand::make_rng();
        let entropy: [u8; 16] = rand::RngExt::random(&mut rng);
        Self::from_secret(&hex::encode(entropy)).expect("32 hex digits")
    }

    /// The gift account `secret` names.
    pub fn from_secret(secret: &str) -> Result<Self, Error> {
        let secret = secret.to_ascii_lowercase();
        let address = Self::wallet(&secret)?.address();
        Ok(Self { secret, address })
    }

    fn wallet(secret: &str) -> Result<Wallet, Error> {
        let entropy = hex::decode(secret)
            .ok()
            .filter(|e| e.len() == 16)
            .ok_or(Error::BadGift)?;
        let mnemonic = bip39::Mnemonic::from_entropy(&entropy).map_err(|_| Error::BadGift)?;
        let mut rng: rand::rngs::StdRng = rand::make_rng();
        Ok(Wallet::from_mnemonic(
            &mut rng,
            &mnemonic,
            StateRoot::genesis(),
        ))
    }

    /// The request that pays the gift account, naming `courier` for its proof.
    pub fn request(&self, chain: Chain, courier: Option<String>) -> PaymentRequest {
        PaymentRequest {
            courier,
            ..PaymentRequest::new(chain, self.address)
        }
    }
}

/// Where a gift stands ([`WalletService::gift_status`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GiftStatus {
    /// Swept: the gift account's first nullifier is in the ledger.
    Claimed,
    /// Not swept, and its coin proof waits at the courier, for `amount` as
    /// the proof states.
    Ready { amount: Value },
    /// Not swept, and no coin proof at the courier yet.
    NotReady,
}

/// What a [`WalletService::sweep`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Swept {
    /// Whether the gift account's payment has landed and its proof is in the
    /// courier; if not, sweeping again finishes it.
    pub delivered: bool,
}

impl WalletService {
    /// How long [`Self::pay`] waits between asks for its sigil on this
    /// network.
    fn poll(&self) -> Duration {
        match self.network.consensus.sequencing {
            Sequencing::L1 => POLL,
            Sequencing::Validator => POLL_VALIDATOR_SEQUENCED,
        }
    }

    /// Create a new wallet in `storage`, which must be empty.
    ///
    /// The ID binds the best root the device can get: a vRPC root the
    /// validator attests, else the ledger's genesis root. A vRPC that is
    /// unreachable or whose root the pinned validator does not attest is
    /// not an error — binding a later
    /// root only shortens the lifetime-uniqueness range a first spend has
    /// to prove. A vRPC, validator and validator URL configured only in part
    /// is an error.
    pub async fn create(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
    ) -> Result<(Self, Created), Error> {
        network.consensus.check_bounds()?;
        if storage.load().await?.is_some() {
            return Err(Error::WalletExists(storage.describe()));
        }
        let bound = match Self::proofs_for(&network, &transport)? {
            Some(proofs) => {
                // The probe's attested root becomes the account's bound
                // accumulator and genesis anchor, where every later lifetime
                // range starts.
                match proofs.vrpc.non_inclusion(&Nullifier::RESERVED).await {
                    Ok(probe) => match proofs
                        .validator
                        .attest_relayed(&probe.response.root, probe.attestation.as_ref())
                        .await
                    {
                        Ok(attested) => Ok(attested.root()),
                        Err(AttestError::Client(e)) => Err(Some(format!(
                            "could not reach the validator ({e}); creating the account offline"
                        ))),
                        Err(AttestError::OtherConsensus(e)) => {
                            return Err(Error::OtherConsensus(e));
                        }
                        Err(_) => Err(Some(
                            "the pinned validator did not attest the vRPC's root; ignoring it"
                                .to_string(),
                        )),
                    },
                    Err(rpc::ClientError::OtherConsensus(e)) => {
                        return Err(Error::OtherConsensus(e));
                    }
                    Err(e) => Err(Some(format!(
                        "could not reach the vRPC ({e}); creating the account offline"
                    ))),
                }
            }
            None => Err(None),
        };
        let mut rng: rand::rngs::StdRng = rand::make_rng();
        let (wallet, binding) = match bound {
            Ok(root) => (Wallet::generate_at(&mut rng, root), Binding::Root { root }),
            Err(reason) => (Wallet::generate(&mut rng), Binding::Offline { reason }),
        };
        let mut service = Self::new(wallet, network, transport, storage);
        // A fresh seed has no backup yet.
        service.backed_up = Some(ZERO_DIGEST);
        service.persist().await?;
        let created = Created {
            address: service.wallet.address(),
            identity: service.wallet.identity(),
            binding,
            mnemonic: service.wallet.mnemonic(),
        };
        Ok((service, created))
    }

    /// Open the wallet in `storage`.
    pub async fn open(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
    ) -> Result<Self, Error> {
        network.consensus.check_bounds()?;
        let bytes = storage
            .load()
            .await?
            .ok_or_else(|| Error::NoWallet(storage.describe()))?;
        let wallet = Wallet::from_keyfile(&bytes)?;
        Ok(Self::new(wallet, network, transport, storage))
    }

    /// Reopen a newer shared keyfile as part of this live session.
    /// Unlike a fresh [`Self::open`], a metadata-only reload retains whether
    /// the session already uploaded (or still owes) a backup. Real wallet
    /// changes keep the new service's backup due. Callers must serialize the
    /// read with shared storage writes, just as when opening a wallet.
    pub async fn reopen(&self, storage: Box<dyn Storage>) -> Result<Self, Error> {
        let mut reopened =
            Self::open(self.network.clone(), self.transport.clone(), storage).await?;
        if reopened.wallet.same_backup_state(&self.wallet) {
            reopened.backed_up = self.backed_up;
            reopened.backup_due = self.backup_due;
            reopened.backup_too_large = self.backup_too_large;
        }
        Ok(reopened)
    }

    /// Restore into `storage`, which must be empty, the wallet the 12 backup
    /// `words` derive from its backup at the network's backup courier: the account
    /// as last backed up, checked as a keyfile is, with identity, keys and
    /// addresses derived from the words and the root the backup holds.
    pub async fn restore(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
        words: &str,
    ) -> Result<Self, Error> {
        network.consensus.check_bounds()?;
        let mnemonic = &bip39::Mnemonic::parse_in(bip39::Language::English, words.trim())
            .map_err(|_| WalletError::BadMnemonic)?;
        if storage.load().await?.is_some() {
            return Err(Error::WalletExists(storage.describe()));
        }
        let url = network.backup.clone().ok_or(Error::MissingConfig(
            "a backup courier is required to restore a wallet from its words",
        ))?;
        let backup = CourierClient::with_transport(&url, transport.clone())
            .backup(&Wallet::backup_key_for(mnemonic)?)
            .await?
            .ok_or(Error::NoBackup)?;
        let wallet = Wallet::from_backup(mnemonic, &backup)?;
        let mut service = Self::new(wallet, network, transport, storage);
        service.storage.save(&service.wallet.to_keyfile()).await?;
        service.backed_up = Some(hash_bytes(&backup));
        service.backup_due = false;
        Ok(service)
    }

    fn new(
        wallet: Wallet,
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
    ) -> Self {
        Self {
            wallet,
            network,
            transport,
            storage,
            clock: default_clock(),
            listeners: Vec::new(),
            seen: HashSet::new(),
            incoming: Vec::new(),
            requests: Vec::new(),
            announced: HashSet::new(),
            consensus_checked: false,
            backed_up: None,
            // A change saved by an earlier session may not have reached the
            // courier, and each session uploads the backup once to keep it.
            backup_due: true,
            backup_too_large: false,
        }
    }

    /// Supply the clock transfers are timestamped with (unix seconds).
    /// Native builds default to the system clock; wasm has none.
    pub fn set_clock(&mut self, clock: Clock) {
        self.clock = Some(clock);
    }

    /// Be told what changes: balance, confirmations, received coins, anchor
    /// moves. Listeners run synchronously, after the wallet is persisted.
    pub fn subscribe(&mut self, listener: Listener) {
        self.listeners.push(listener);
    }

    fn emit(&self, event: Event) {
        for listener in &self.listeners {
            listener(&event);
        }
    }

    fn emit_ledger_state(&self, advance: LedgerStateAdvance) {
        if let LedgerStateAdvance::Advanced { .. } = advance {
            self.emit(Event::LedgerStateUpdated(advance));
        }
    }

    fn now(&self) -> Option<u64> {
        self.clock.as_ref().map(|clock| clock())
    }

    /// The transfer history, oldest first.
    pub fn history(&self) -> &[Transfer] {
        self.wallet.history()
    }

    /// Payments announced in this wallet's mailboxes and not yet received,
    /// oldest first: what the last courier pulls found, the newest
    /// [`ANNOUNCEMENTS_KEPT`] kept for the session, never credited (see
    /// [`Incoming`]).
    pub fn incoming(&self) -> impl Iterator<Item = &Incoming> {
        let mut listed = Vec::new();
        self.incoming
            .iter()
            .filter(|i| !self.wallet.has_received(&i.code.identifier))
            // One per sigil: a receipt replayed under other codes is still
            // the one payment. Each is kept, though, so that the coin a
            // proof credits settles its sigil's.
            .filter(move |i| {
                let first = !listed.contains(&i.nullifier);
                listed.push(i.nullifier);
                first
            })
    }

    /// Payment requests posted to this wallet's mailboxes, oldest first:
    /// what the last courier pulls found, the newest [`REQUESTS_KEPT`] kept
    /// for the session (see [`Requested`]).
    pub fn requests(&self) -> &[Requested] {
        &self.requests
    }

    /// Whether this wallet has sent a payment to `address`: a request on an
    /// address of its own is paid once it has.
    pub fn has_paid(&self, address: &Address) -> bool {
        self.wallet
            .history()
            .iter()
            .any(|t| t.direction == Direction::Sent && t.counterparty == *address)
    }

    /// Whether the receipt for the pending sigil is held: every
    /// `Published` transfer belongs to that sigil, so they are preconfirmed
    /// exactly when it is. A sigil found already in the ledger has none.
    pub fn holds_receipt(&self) -> bool {
        self.wallet.pending_receipt().is_some()
    }

    /// The block-explorer page of the DA transaction carrying a transfer's
    /// sigil: `None` until a node has located it
    /// ([`Transfer::txid`]) or without a configured explorer.
    pub fn explorer_url(&self, transfer: &Transfer) -> Option<String> {
        transfer.explorer_url(self.network.explorer.as_deref()?)
    }

    fn transfer(&self, id: u64) -> Option<Transfer> {
        self.wallet.history().get(id as usize).cloned()
    }

    /// The sent payments the sigil `nullifier` exposes finalises.
    fn payments_under(&self, nullifier: Nullifier) -> Vec<Transfer> {
        self.wallet
            .history()
            .iter()
            .filter(|t| t.direction == Direction::Sent && t.nullifier == Some(nullifier))
            .cloned()
            .collect()
    }

    pub fn wallet(&self) -> &Wallet {
        &self.wallet
    }

    pub fn network(&self) -> &Network {
        &self.network
    }

    /// The first receiving address.
    pub fn address(&self) -> Address {
        self.wallet.address()
    }

    /// The address at an already-issued blind index.
    pub fn address_at(&self, index: u32) -> Result<Address, Error> {
        let issued = self.wallet.addresses_issued();
        if index >= issued {
            return Err(Error::AddressNotIssued { index, issued });
        }
        Ok(self.wallet.address_at(index))
    }

    /// Issue a fresh diversified address. The issued counter is what makes
    /// it recoverable from the seed, so it is persisted before being handed
    /// out.
    pub async fn new_address(&mut self) -> Result<Address, Error> {
        let address = self.wallet.new_address();
        self.persist().await?;
        Ok(address)
    }

    /// A payment request on a fresh address, naming this wallet's courier.
    pub async fn new_request(
        &mut self,
        amount: Option<Value>,
        memo: Option<String>,
    ) -> Result<PaymentRequest, Error> {
        let address = self.new_address().await?;
        Ok(PaymentRequest {
            courier: self.network.courier.clone(),
            amount,
            memo,
            ..PaymentRequest::new(self.network.chain, address)
        })
    }

    /// Name another courier as this wallet's, or none: new payment requests
    /// name it, and [`Self::receive`] from [`Origin::Courier`] pulls from it.
    /// A request issued before keeps the courier it named, so a payment to
    /// it is delivered there. With none, a request names no courier and its
    /// payer hands the proof over itself.
    pub fn set_courier(&mut self, courier: Option<String>) {
        self.network.courier = courier;
    }

    /// `card`, a request for any amount this wallet hands out as its contact
    /// card, carrying the public key of [`Wallet::contact_key`], which signs
    /// the requests [`Self::send_request`] sends.
    pub fn contact_card(&self, card: PaymentRequest) -> PaymentRequest {
        PaymentRequest {
            key: Some(self.wallet.contact_key().derive_pubkey()),
            ..card
        }
    }

    /// Read what a payer was given to pay: a request for this wallet's
    /// network, or a bare address.
    pub fn parse_request(&self, s: &str) -> Result<PaymentRequest, Error> {
        Ok(PaymentRequest::parse(s, self.network.chain)?)
    }

    pub fn balance(&self) -> Value {
        self.wallet.balance()
    }

    /// Whether a finalisation awaits its ratchet — every transition on the
    /// account is refused meanwhile.
    pub fn ratchet_pending(&self) -> bool {
        self.wallet.ratchet_pending()
    }

    /// The public nullifier of the saved pending sigil, including a
    /// publication that finalises no outgoing transfers.
    pub fn pending_nullifier(&self) -> Option<Nullifier> {
        self.wallet.pending_sigil().map(|sigil| sigil.nullifier())
    }

    /// Pay `amount` to the [`Gift`] account as an ordinary payment, its proof
    /// going to `courier`, where the gift account pulls it from (the courier
    /// the recipient's app opens the gift at, which may not be this
    /// wallet's own); as [`Self::pay`] does for `timeout`: with a zero timeout the payment
    /// is published and left to this wallet's ratchet and delivery. The
    /// caller makes the gift ([`Gift::generate`]) and keeps it first: a
    /// payment that fails after it was made still belongs to that account.
    pub async fn give<S, F>(
        &mut self,
        gift: &Gift,
        courier: String,
        amount: Value,
        timeout: Duration,
        sleep: S,
    ) -> Result<Paid, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        let recipient = Recipient {
            to: gift.request(self.network.chain, Some(courier)),
            amount: Some(amount),
            destination: None,
        };
        self.pay(vec![recipient], timeout, sleep).await
    }

    /// The service for the account `gift` names, kept in `storage`: the
    /// account saved there when there is one, else a new one. Keep `storage`
    /// until [`Self::sweep`] reports the gift delivered, so a sweep cut
    /// short is finished by the same signed state and never signed twice.
    pub async fn open_gift(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
        gift: &Gift,
    ) -> Result<Self, Error> {
        network.consensus.check_bounds()?;
        if let Some(bytes) = storage.load().await? {
            let wallet = Wallet::from_keyfile(&bytes)?;
            if wallet.address() == gift.address {
                return Ok(Self::new(wallet, network, transport, storage));
            }
            return Err(Error::WalletExists(storage.describe()));
        }
        let mut service = Self::new(Gift::wallet(&gift.secret)?, network, transport, storage);
        service.persist().await?;
        Ok(service)
    }

    /// Sweep this gift account (from [`Self::open_gift`]) into the wallet
    /// `to` names: pull the gift's proof from the courier, then pay the whole
    /// balance to `to` as an ordinary payment, which needs the publisher and
    /// lands as a sigil. `to` must name a courier, which the receiving wallet
    /// then pulls from. Called again after an interrupted sweep, it finishes
    /// the payment already made, whatever stage it stopped at, instead of
    /// paying again. An account that never signed but whose first nullifier is
    /// in the ledger, as an inclusion proof the pinned validator attests
    /// shows, was swept by another copy of it: [`Error::AlreadySwept`]. Any
    /// proof that is missing, invalid or unattested is an ordinary error, to
    /// try again: the account's state is kept. A copy that already signed also
    /// reports `AlreadySwept` once publication verifies that another sigil
    /// spent its key. An unconfirmed publisher conflict is not that evidence.
    pub async fn sweep<S, F>(
        &mut self,
        to: &PaymentRequest,
        timeout: Duration,
        mut sleep: S,
    ) -> Result<Swept, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        // Both publication paths authenticate inclusion under the pinned
        // validator before reporting a different sigil under this key.
        // Generic proof failures and unconfirmed conflicts are not final.
        let sweep_error = |e| match e {
            Error::SpentByAnotherCopy | Error::Wallet(WalletError::NotOurPublication) => {
                Error::AlreadySwept
            }
            e => e,
        };
        let sent = |s: &Self| {
            s.wallet
                .history()
                .iter()
                .any(|t| t.direction == Direction::Sent)
        };
        if !sent(self) {
            // The account's first nullifier in the ledger means another copy
            // of the account swept the gift: nothing this copy signs can
            // publish.
            if let Some(proofs) = self.proofs()?
                && Self::attested_inclusion(&proofs, &self.wallet.next_nullifier()).await?
            {
                return Err(Error::AlreadySwept);
            }
            self.receive(Origin::Courier).await?;
            let amount = self.wallet.balance();
            if amount == Value::default() {
                return Err(Error::NothingToSweep);
            }
            let recipient = Recipient {
                to: to.clone(),
                amount: Some(amount),
                destination: None,
            };
            let paid = self
                .pay(vec![recipient], timeout, sleep)
                .await
                .map_err(sweep_error)?;
            return Ok(Swept {
                delivered: !paid.deliveries.is_empty()
                    && paid.deliveries.iter().all(|(_, d)| d.is_ok()),
            });
        }
        let mut waited = Duration::ZERO;
        if self.wallet.ratchet_pending() {
            // A landed sigil remains ratchetable after its signing anchor
            // expires. Resubmitting first would get StaleAnchor, then fail
            // to prove that this already-published sigil can be abandoned.
            if let RatchetOutcome::NotLanded { .. } = self.ratchet().await.map_err(sweep_error)? {
                // A previous submit may have failed after signing. Resend
                // the identical saved state only when it has not landed.
                self.publish().await.map_err(sweep_error)?;
            }
        } else if self.wallet.unconfirmed_payments().next().is_some() {
            // pay may have saved the outgoing coin but failed before signing.
            // Another copy could have spent the key in the meantime, so do
            // not infer terminality from a failed lifetime-exclusion proof.
            if let Some(proofs) = self.proofs()?
                && Self::attested_inclusion(&proofs, &self.wallet.next_nullifier()).await?
            {
                return Err(Error::AlreadySwept);
            }
            self.publish().await.map_err(sweep_error)?;
        }
        if self.wallet.ratchet_pending() {
            self.ratchet_until(timeout, &mut waited, &mut sleep)
                .await
                .map_err(sweep_error)?;
        }
        let retry: Vec<(u64, String)> = self
            .wallet
            .history()
            .iter()
            .filter(|t| {
                t.direction == Direction::Sent
                    && matches!(t.status, Status::Confirmed | Status::DeliveryFailed)
            })
            .filter_map(|t| Some((t.id, t.courier.clone()?)))
            .collect();
        for (id, courier) in retry {
            self.deliver(id, Destination::Courier(courier)).await?;
        }
        Ok(Swept {
            delivered: self
                .wallet
                .history()
                .iter()
                .filter(|t| t.direction == Direction::Sent)
                .all(|t| t.status == Status::Delivered),
        })
    }

    /// Where `gift` stands, from the ledger and the courier alone: no account
    /// is made and nothing is stored. [`GiftStatus::Claimed`] when the
    /// account's first nullifier is in the ledger, as the pinned validator
    /// attests; else [`GiftStatus::Ready`] when the gift's coin proof is in
    /// the courier's mailbox at its address, else [`GiftStatus::NotReady`].
    /// The amount is what that proof states: it is verified only by the
    /// sweep, and anyone who can post to the mailbox can name another.
    /// Unrecognizable mailbox entries are skipped, as in a courier pull;
    /// HTTP, transport and proof-service failures remain errors to ask again.
    pub async fn gift_status(
        network: &Network,
        transport: SharedTransport,
        gift: &Gift,
    ) -> Result<GiftStatus, Error> {
        if let Some(proofs) = Self::proofs_for(network, &transport)? {
            let first = Gift::wallet(&gift.secret)?.next_nullifier();
            if Self::attested_inclusion(&proofs, &first).await? {
                return Ok(GiftStatus::Claimed);
            }
        }
        let url = network.courier.clone().ok_or(Error::MissingConfig(
            "courier is required to look for a gift's coin proof",
        ))?;
        let client = CourierClient::with_transport(&url, transport);
        for entry in client.list(&gift.address).await? {
            // Courier mailboxes accept opaque posts. One malformed entry
            // must not hide a readable gift proof later in the mailbox.
            let mail = match client.fetch(&gift.address, &entry.id).await {
                Ok(mail) => mail,
                Err(courier::ClientError::Malformed) => continue,
                Err(e) => return Err(e.into()),
            };
            if let Some(Mail::Proof(proof)) = mail
                && proof.coin.recipient == gift.address
            {
                return Ok(GiftStatus::Ready {
                    amount: proof.coin.amount,
                });
            }
        }
        Ok(GiftStatus::NotReady)
    }

    /// Credit the balance out of thin air (bootstrap — no bridge yet).
    /// Returns the new balance.
    pub async fn mint(&mut self, amount: Value) -> Result<Value, Error> {
        self.wallet.mint(amount)?;
        self.persist().await?;
        self.emit(Event::BalanceUpdate(self.wallet.balance()));
        Ok(self.wallet.balance())
    }

    /// Pay `amount` to the request `to`: the outgoing-coin transition alone,
    /// offline. The payment remembers the request's courier, where
    /// [`Self::exchange`] delivers its proof. The coin is not transferable until the state carrying it is
    /// finalised ([`Self::publish`]) and ratcheted on ([`Self::ratchet`]);
    /// any number of payments can be sent first and finalised together.
    /// Refused while a finalisation awaits its ratchet.
    pub async fn create_outgoing_coin(
        &mut self,
        to: &PaymentRequest,
        amount: Value,
    ) -> Result<Sent, Error> {
        let code = self.create_coin(to.address, amount, to.courier.clone(), to.courier.clone())?;
        self.persist().await?;
        self.emit(Event::BalanceUpdate(self.wallet.balance()));
        Ok(Sent {
            code,
            nullifier: self.wallet.next_nullifier(),
            balance: self.wallet.balance(),
        })
    }

    /// The coin, in memory only, its proof routed to `courier`; `requested`
    /// is the courier its payment request named.
    fn create_coin(
        &mut self,
        to: Address,
        amount: Value,
        courier: Option<String>,
        requested: Option<String>,
    ) -> Result<CoinCode, Error> {
        let coin = self.wallet.send(to, amount)?;
        let now = self.now();
        self.wallet.stamp_last_transfer(now);
        self.wallet.route_last_transfer(courier, requested);
        Ok(CoinCode::new(&coin))
    }

    /// Pay every recipient on one sigil: the spec's payment flow end to end.
    /// An earlier finalisation still pending is ratcheted on first, and its
    /// payments delivered to their couriers, including with a zero timeout.
    /// Every recipient's amount and destination, and the total against the
    /// balance, are checked before any coin is made. Then one coin per recipient
    /// ([`Self::create_outgoing_coin`]), one [`Self::publish`], and — once the
    /// sigil lands — one [`Self::ratchet`] and a [`Self::deliver`] per
    /// recipient.
    ///
    /// The ledger is asked at most until `timeout`, `sleep`ing between asks;
    /// the caller supplies `sleep`, since the SDK has no timer of its own on
    /// every platform. A ratchet already under way finishes even past the
    /// timeout. A zero timeout publishes the new payments and returns, but
    /// still delivers earlier payments ratcheted on by this call. Background
    /// callers that must defer all uploads can use [`Self::pay_deferred`].
    pub async fn pay<S, F>(
        &mut self,
        recipients: Vec<Recipient>,
        timeout: Duration,
        sleep: S,
    ) -> Result<Paid, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        self.pay_inner(recipients, timeout, sleep, true).await
    }

    /// Publish new payments with no wait and no proof uploads, including for
    /// earlier payments ratcheted on by this call. The caller must arrange
    /// background delivery with [`Self::deliver_shared`] after releasing its
    /// wallet lock. Announcements remain the caller's responsibility too.
    pub async fn pay_deferred(&mut self, recipients: Vec<Recipient>) -> Result<Paid, Error> {
        self.pay_inner(recipients, Duration::ZERO, |_| async {}, false)
            .await
    }

    async fn pay_inner<S, F>(
        &mut self,
        recipients: Vec<Recipient>,
        timeout: Duration,
        mut sleep: S,
        deliver_earlier: bool,
    ) -> Result<Paid, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        let mut waited = Duration::ZERO;
        let mut deliveries = Vec::new();
        if self.wallet.ratchet_pending() {
            let Some(earlier) = self.ratchet_until(timeout, &mut waited, &mut sleep).await? else {
                return Err(WalletError::PublicationPending.into());
            };
            if deliver_earlier {
                for transfer in &earlier.confirmed {
                    if let Some(courier) = transfer.courier.clone() {
                        let delivered = self
                            .deliver(transfer.id, Destination::Courier(courier))
                            .await;
                        deliveries.push((transfer.id, delivered));
                    }
                }
            }
        }

        let mut planned = Vec::with_capacity(recipients.len());
        let mut total = Value::default();
        for recipient in &recipients {
            let amount = recipient.to.amount_to_pay(recipient.amount)?;
            let destination = match (&recipient.destination, &recipient.to.courier) {
                (Some(Destination::Courier(given)), Some(requested)) if given != requested => {
                    return Err(Error::CourierMismatch {
                        requested: requested.clone(),
                        given: given.clone(),
                    });
                }
                (Some(destination), _) => destination.clone(),
                (None, Some(courier)) => Destination::Courier(courier.clone()),
                (None, None) => return Err(Error::NoDestination),
            };
            total = total
                .checked_add(amount)
                .ok_or(Error::Balance(BalanceError::Overflow))?;
            planned.push((amount, destination));
        }
        if total > self.wallet.balance() {
            return Err(Error::Balance(BalanceError::InsufficientBalance));
        }

        let snapshot = self.wallet.clone();
        let mut ids = Vec::with_capacity(planned.len());
        for (recipient, (amount, destination)) in recipients.iter().zip(&planned) {
            let courier = match destination {
                Destination::Courier(url) => Some(url.clone()),
                _ => None,
            };
            if let Err(e) = self.create_coin(
                recipient.to.address,
                *amount,
                courier,
                recipient.to.courier.clone(),
            ) {
                self.wallet = snapshot;
                return Err(e);
            }
            ids.push(self.wallet.last_transfer().expect("just recorded").id);
        }
        self.persist().await?;
        self.emit(Event::BalanceUpdate(self.wallet.balance()));
        let published = loop {
            match self.publish().await {
                // Backlogged, or the key landed and the vRPC does not serve
                // its publication yet: the sigil stays pending, and is sent
                // again after a pause.
                Err(Error::PublisherBacklogged | Error::NotOnLedger) if waited < timeout => {
                    let step = self.poll().min(timeout - waited);
                    sleep(step).await;
                    waited += step;
                }
                result => break result?,
            }
        };

        // A caller that does not wait announces from its own background
        // work (the web wallet's cycle), so the payment returns at once.
        let ratcheted = if timeout.is_zero() {
            None
        } else {
            self.announce().await;
            self.ratchet_until(timeout, &mut waited, &mut sleep).await?
        };
        if ratcheted.is_some() {
            for (id, (_, destination)) in ids.iter().zip(planned) {
                let delivered = self.deliver(*id, destination).await;
                deliveries.push((*id, delivered));
            }
        }
        Ok(Paid {
            ids,
            published,
            ratcheted,
            deliveries,
        })
    }

    /// [`Self::ratchet`] until the sigil lands or `timeout` has been waited,
    /// counting into `waited`; `None` if it had not landed by then. A
    /// validator still behind the proof service counts as not landed yet.
    async fn ratchet_until<S, F>(
        &mut self,
        timeout: Duration,
        waited: &mut Duration,
        sleep: &mut S,
    ) -> Result<Option<Ratcheted>, Error>
    where
        S: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        loop {
            match self.ratchet().await {
                Ok(RatchetOutcome::Landed(ratcheted)) => return Ok(Some(ratcheted)),
                Ok(RatchetOutcome::NotLanded { .. }) | Err(Error::Unattested) => {}
                Err(e) => return Err(e),
            }
            if *waited >= timeout {
                return Ok(None);
            }
            let step = self.poll().min(timeout - *waited);
            sleep(step).await;
            *waited += step;
        }
    }

    /// Finalise the account state: one sigil over it, every pending payment
    /// included, submitted to the publisher.
    ///
    /// A state is signed once. A sigil still pending from an earlier attempt
    /// is resent unchanged; only if the publisher answers that its anchor
    /// has gone stale — no block will ever accept it — does the wallet prove
    /// it dead against the validator's root, drop it, and sign afresh, once. A sigil is persisted before it is
    /// submitted, so whatever the publisher answers a retry resends that
    /// same sigil; any other submit failure leaves it pending. Before its
    /// first submission the wallet checks the publisher runs its consensus:
    /// the same version, `A` and `B`.
    ///
    /// A fresh signing first proves the next nullifier unspent over the
    /// key's lifetime and moves the wallet onto the root that range reaches,
    /// so the sigil anchors where its exclusion evidence was checked; the
    /// range is kept with the sigil for the ratchet relation. The spec's
    /// payment-flow steps 2 and 3.
    pub async fn publish(&mut self) -> Result<Finalised, Error> {
        let publisher =
            PublisherClient::with_transport(&self.network.publisher, self.transport.clone());
        // Whoever orders the sigil signs its receipt: the publisher under L1
        // sequencing, the validator under validator sequencing.
        let receipt_key = self.network.receipt_key().ok_or(Error::MissingConfig(
            match self.network.consensus.sequencing {
                Sequencing::L1 => {
                    "publisher_key is required to publish: the publisher's receipt is \
                     checked against it"
                }
                Sequencing::Validator => {
                    "validator is required to publish: under validator sequencing the \
                     validator's receipt is checked against it"
                }
            },
        ))?;
        let mut resigned = false;
        let mut resubmitted = false;
        let mut checks = None;
        let (tx, already_published) = loop {
            let tx = match self.wallet.pending_transaction() {
                // An earlier attempt signed this sigil and could not confirm
                // the publisher took it: send exactly that sigil again.
                Some(tx) => {
                    resubmitted = true;
                    tx
                }
                None => {
                    let proofs = self.proofs()?.ok_or(Error::MissingConfig(
                        "vrpc, validator and validator_url are required to publish: the next \
                         nullifier has to be proven unspent before it is signed",
                    ))?;
                    let (fresh, range) = self.check_lifetime_uniqueness(&proofs).await?;
                    checks = Some(fresh);
                    self.wallet.finalise(range)?
                }
            };
            // A failed save may leave a signed pending sigil in memory but
            // not in storage. Every attempt must establish its durability
            // before the publisher can receive it, including retries.
            self.persist().await?;
            if !self.consensus_checked {
                let status = publisher.status().await?;
                self.network
                    .consensus
                    .same_as(&Consensus {
                        version: status.consensus_version,
                        max_anchor_age: status.max_anchor_age,
                        uniqueness_window: status.uniqueness_window,
                        sequencing: status.sequencing,
                    })
                    .map_err(Error::OtherConsensus)?;
                self.consensus_checked = true;
            }
            match publisher.submit(&tx).await {
                // The receipt: the promise that consensus will accept this
                // sigil, which preconfirms it.
                Ok(receipt) => {
                    if !verify_receipt(&PublicKey(receipt_key), &tx.sigil, &receipt) {
                        return Err(Error::InvalidProof(
                            "the receipt does not verify for this sigil under the pinned key \
                             that signs receipts",
                        ));
                    }
                    self.wallet.set_receipt(receipt);
                    break (tx, false);
                }
                // The nullifier is already spent: this sigil landed after
                // an earlier attempt whose answer was lost — unless another
                // copy of the wallet signed and published its own under the
                // key. The publication proof says which, under a root the
                // validator attests.
                Err(e) if e.is_in_ledger() => {
                    let proofs = self.proofs()?.ok_or(Error::MissingConfig(
                        "vrpc, validator and validator_url are required to confirm which sigil \
                         landed under the account's key",
                    ))?;
                    let (publication, _) = Self::verified_inclusion(&proofs, &tx.sigil.nullifier())
                        .await?
                        .ok_or(Error::NotOnLedger)?;
                    proofs
                        .validator
                        .attest_relayed(
                            &publication.response.root,
                            publication.attestation.as_ref(),
                        )
                        .await?;
                    if publication.response.commitment != tx.sigil.msg
                        || publication.response.signature != tx.sigil.sig
                    {
                        return Err(Error::SpentByAnotherCopy);
                    }
                    break (tx, true);
                }
                Err(e) if e.is_backlogged() => return Err(Error::PublisherBacklogged),
                Err(e) if e.is_conflict() => return Err(Error::PublisherConflict),
                // The publisher is behind the vRPC that signed the anchor.
                // Nothing is wrong with the sigil; it stays pending.
                Err(e) if e.is_unknown_anchor() => return Err(Error::PublisherBehind),
                // The sigil's anchor is older than the ledger's last `A`
                // roots: no block will take it. Prove that, drop it, and
                // sign the same state afresh — once.
                Err(e) if e.is_stale_anchor() && !resigned => {
                    self.abandon_dead_finalisation().await?;
                    self.persist().await?;
                    resigned = true;
                }
                Err(e) => return Err(e.into()),
            }
        };
        let nullifier = tx.sigil.nullifier();
        self.wallet.mark_published(&nullifier);
        self.persist().await?;
        if let Some(checks) = &checks {
            self.emit_ledger_state(checks.ledger_state);
        }
        Ok(Finalised {
            nullifier,
            balance: self.wallet.balance(),
            checks,
            resubmitted,
            already_published,
            resigned,
        })
    }

    /// Tell each payee of the pending sigil, through its courier, that a
    /// payment is on its way: an [`Announcement`] with the publisher's
    /// receipt, so only once the publisher has accepted the sigil. Best
    /// effort — the proof follows to the same mailbox once the sigil lands —
    /// and kept out of [`Self::publish`], so a slow courier never holds up a
    /// payment; each coin is announced once a session, and one that failed
    /// is tried again on the next call.
    pub async fn announce(&mut self) {
        let (Some(sigil), Some(receipt)) = (
            self.wallet.pending_sigil().copied(),
            self.wallet.pending_receipt().copied(),
        ) else {
            return;
        };
        let due: Vec<_> = self
            .wallet
            .unconfirmed_payments()
            .filter_map(|t| Some((t.courier.clone()?, t.coin_code())))
            .filter(|(_, code)| !self.announced.contains(&code.identifier))
            .collect();
        for (courier, code) in due {
            let announcement = Announcement {
                code,
                sigil,
                receipt,
            };
            if CourierClient::with_transport(&courier, self.transport.clone())
                .announce(&announcement)
                .await
                .is_ok()
            {
                self.announced.insert(code.identifier);
            }
        }
    }

    /// Ask whoever `to` belongs to — a contact's payment request — to pay
    /// `request`, signed by [`Wallet::contact_key`] so that a contact who
    /// saved this wallet's [card](Self::contact_card) knows it is from it:
    /// post it to the courier `to` names, in the mailbox of `to`'s address,
    /// which that wallet pulls with the rest of its own.
    pub async fn send_request(
        &self,
        to: &PaymentRequest,
        request: &PaymentRequest,
    ) -> Result<(), Error> {
        let courier = to.courier.as_ref().ok_or(Error::NoCourier)?;
        let request = request.signed(&self.wallet.contact_key())?;
        CourierClient::with_transport(courier, self.transport.clone())
            .ask(&to.address, &request.encode()?)
            .await?;
        Ok(())
    }

    /// Upload the account's backup to the network's backup courier once a
    /// session, and again whenever the wallet has changed since the last
    /// upload: everything the keyfile holds but the seed, encrypted under a
    /// key the seed derives ([`Wallet::seal_backup`]), signed by the seed's
    /// backup key, and replacing the backup held there. A courier keeps a
    /// backup for a year (by default) after its last upload, so the upload a
    /// session starts with keeps an unchanged wallet's backup too. Best
    /// effort and kept out of the payment flows, so a slow courier never
    /// holds a payment up: a frontend calls it after a change and from its
    /// background work, and a failed upload is tried again on the next call.
    ///
    /// The courier replaces only the backup an upload names by hash. Should
    /// it hold another, the wallet reads it and replaces it, once, only if it
    /// is this wallet, an earlier state of it ([`Wallet::precedes`]), or a
    /// backup of this seed in an older format
    /// ([`WalletError::OlderBackup`]); anything else is
    /// [`Error::BackupConflict`].
    pub async fn back_up(&mut self) -> Result<(), Error> {
        let Some(url) = self.network.backup.clone() else {
            return Ok(());
        };
        if self.backup_too_large {
            return Err(Error::BackupTooLarge);
        }
        if !self.backup_due {
            return Ok(());
        }
        let client = CourierClient::with_transport(&url, self.transport.clone());
        let key = self.wallet.backup_key();
        let backup = self.wallet.seal_backup(&mut rand::make_rng());
        let mut known = self.backed_up;
        for _ in 0..2 {
            let previous = match known {
                Some(previous) => previous,
                None => match client.backup(&key).await? {
                    None => ZERO_DIGEST,
                    Some(held) => match self.wallet.open_backup(&held) {
                        Ok(theirs) if theirs == self.wallet || theirs.precedes(&self.wallet) => {
                            hash_bytes(&held)
                        }
                        Err(WalletError::OlderBackup) => hash_bytes(&held),
                        _ => return Err(Error::BackupConflict),
                    },
                },
            };
            let signature = self.wallet.sign_backup(&previous, &backup);
            match client
                .put_backup(&key, &previous, &signature, &backup)
                .await
            {
                Ok(()) => {
                    self.backed_up = Some(hash_bytes(&backup));
                    self.backup_due = false;
                    return Ok(());
                }
                Err(courier::ClientError::Rejected { status: 409, .. }) => known = None,
                Err(courier::ClientError::Rejected { status: 413, .. }) => {
                    self.backup_too_large = true;
                    return Err(Error::BackupTooLarge);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(Error::BackupConflict)
    }

    /// Prove the next nullifier unspent over the whole lifetime of the
    /// wallet's current key — from the account's anchor to the tip — and
    /// move the wallet onto the attested root the range reaches. The range's
    /// last tile is the current window's own non-inclusion, so this is also
    /// the window check. Tiles come from the vRPC within its retention,
    /// else from the archive.
    async fn check_lifetime_uniqueness(
        &mut self,
        proofs: &Proofs,
    ) -> Result<(Checks, RangeNonInclusionResponse), Error> {
        let nullifier = self.wallet.next_nullifier();
        let anchor = self.wallet.anchor();
        let (range, via) = match proofs.vrpc.range_non_inclusion(&nullifier, &anchor).await? {
            Some(range) => (range, Source::Vrpc),
            None => {
                let archive = proofs.archive.as_ref().ok_or(Error::Pruned(
                    "the vRPC has pruned the range needed to prove lifetime uniqueness; configure \
                     an archive for the full-history fallback",
                ))?;
                let range = archive
                    .range_non_inclusion(&nullifier, &anchor)
                    .await?
                    .ok_or(Error::Pruned(
                        "the archive could not tile the lifetime range for this nullifier",
                    ))?;
                (range, Source::Archive)
            }
        };
        let attested = proofs
            .validator
            .attest_relayed(&range.response.root, range.attestation.as_ref())
            .await?;
        let range = range.response;
        self.wallet.verify_lifetime_uniqueness(
            &range,
            &attested,
            self.network.consensus.uniqueness_window,
        )?;
        // The range ends at the root the validator attested; the sigil anchors there.
        let advance = self.advance_ledger_state(proofs, attested.root()).await?;
        let checks = Checks {
            ledger_state: advance,
            tip_height: range.tip_height,
            tiles: range.range.tiles.len(),
            via,
        };
        Ok((checks, range))
    }

    /// Prove the pending sigil can never land and drop it
    /// ([`Wallet::abandon_dead_finalisation`]): a lifetime range for its
    /// nullifier from the sigil's own anchor to a root the validator attests
    /// shows both that it has not landed and how far the anchor has fallen
    /// behind.
    async fn abandon_dead_finalisation(&mut self) -> Result<(), Error> {
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "the pending finalisation's anchor has gone stale; vrpc, validator and \
             validator_url are required to prove it can no longer land before re-signing",
        ))?;
        let sigil = *self.wallet.pending_sigil().ok_or(Error::NothingPending)?;
        let (nullifier, anchor) = (sigil.nullifier(), StateRoot(sigil.anchor));
        let range = match proofs.vrpc.range_non_inclusion(&nullifier, &anchor).await? {
            Some(range) => range,
            None => {
                let archive = proofs.archive.as_ref().ok_or(Error::Pruned(
                    "the vRPC cannot range from the pending sigil's anchor; configure an archive",
                ))?;
                archive
                    .range_non_inclusion(&nullifier, &anchor)
                    .await?
                    .ok_or(Error::Pruned(
                        "the archive could not range from the pending sigil's anchor",
                    ))?
            }
        };
        let attested = proofs
            .validator
            .attest_relayed(&range.response.root, range.attestation.as_ref())
            .await?;
        self.wallet.abandon_dead_finalisation(
            &attested,
            &range.response,
            self.network.consensus.uniqueness_window,
            self.network.consensus.max_anchor_age,
        )?;
        Ok(())
    }

    /// Ratchet on the pending finalisation's publication: a verified
    /// inclusion proof for its nullifier, from the vRPC's window or the
    /// archive's full history, the validator's attestation of the root it
    /// verifies under, and a consistency proof from the wallet's
    /// ledger state to the publication root. The account anchors there and
    /// the coins it sent take that root as their time, so the wallet is
    /// persisted; the payments are confirmed.
    ///
    /// A sigil not on the ledger yet is no error: the result says how many
    /// more blocks it can still land in before its anchor falls out of the
    /// ledger's last `A` roots and [`Self::publish`] has to prove it dead and
    /// sign again.
    pub async fn ratchet(&mut self) -> Result<RatchetOutcome, Error> {
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "vrpc, validator and validator_url are required to ratchet",
        ))?;
        match self.ratchet_with(&proofs).await {
            Ok(ratcheted) => Ok(RatchetOutcome::Landed(ratcheted)),
            Err(Error::NotOnLedger) => {
                let anchor_block = self
                    .wallet
                    .pending_exclusion()
                    .and_then(|range| range.range.tip_ordinal())
                    .expect("a pending sigil keeps a verified range");
                let tip = proofs.vrpc.non_inclusion(&Nullifier::RESERVED).await?;
                let since_anchor = tip
                    .response
                    .proof
                    .block
                    .ordinal
                    .saturating_sub(anchor_block);
                Ok(RatchetOutcome::NotLanded {
                    blocks_until_stale: u64::from(self.network.consensus.max_anchor_age)
                        .saturating_sub(since_anchor),
                })
            }
            Err(e) => Err(e),
        }
    }

    /// Bring the trusted ledger state up to the vRPC's current root, attested
    /// by the validator: the spec's *Update ledger state*. Refused while a
    /// finalisation awaits its ratchet, which moves the ledger state itself.
    pub async fn update_ledger_state(&mut self) -> Result<LedgerStateAdvance, Error> {
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "vrpc, validator and validator_url are required to update the ledger state",
        ))?;
        if self.wallet.ratchet_pending() {
            return Err(WalletError::PublicationPending.into());
        }
        let advance = self.update_ledger_state_with(&proofs).await?;
        self.emit_ledger_state(advance);
        Ok(advance)
    }

    async fn update_ledger_state_with(
        &mut self,
        proofs: &Proofs,
    ) -> Result<LedgerStateAdvance, Error> {
        let probe = proofs.vrpc.non_inclusion(&Nullifier::RESERVED).await?;
        let tip = proofs
            .validator
            .attest_relayed(&probe.response.root, probe.attestation.as_ref())
            .await?;
        let advance = self.advance_ledger_state(proofs, tip.root()).await?;
        let refreshed = self.link_landed_publications(proofs).await;
        if advance != LedgerStateAdvance::Unchanged || refreshed == PublicationRefresh::Linked {
            self.persist().await?;
        } else if refreshed == PublicationRefresh::Attempted {
            self.persist_metadata().await?;
        }
        Ok(advance)
    }

    /// Under validator sequencing a payment is ratcheted on before its
    /// block reaches the DA layer, so the ratchet finds no transaction to
    /// link it to ([`Transfer::txid`]), and a coin is usually received
    /// before its sender's block does, so the receipt finds none either.
    /// Each ledger-state update refreshes a bounded rotating set of settled
    /// transfers, sent payments by their sigil's nullifier and received coins by
    /// their time ([`Transfer::anchor`]), and links them once the batch
    /// carrying the block has landed and the node indexed it. Best effort,
    /// like the lookups at the ratchet and at receipt. Retry-only progress is
    /// saved locally without scheduling a backup. Only unlinked transfers
    /// whose backoff permits another attempt are queried. An index miss is not
    /// evidence of orphaning; the archive is also tried and saved links survive.
    /// The node already learnt the nullifiers at the ratchet.
    async fn link_landed_publications(&mut self, proofs: &Proofs) -> PublicationRefresh {
        if self.network.consensus.sequencing != Sequencing::Validator {
            return PublicationRefresh::Unchanged;
        }
        let candidates: Vec<PublicationKey> = {
            let mut seen = HashSet::new();
            self.wallet
                .history()
                .iter()
                .filter(|t| t.txid.is_none())
                .filter_map(|t| match t.direction {
                    Direction::Sent
                        if matches!(
                            t.status,
                            Status::Confirmed | Status::Delivered | Status::DeliveryFailed
                        ) =>
                    {
                        t.nullifier.map(PublicationKey::Sent)
                    }
                    Direction::Sent => None,
                    Direction::Received => t.anchor.map(|a| PublicationKey::Received(a.0)),
                })
                .filter(|key| seen.insert(*key))
                .collect()
        };
        let count = candidates.len();
        let start = self
            .wallet
            .publication_cursor()
            .checked_rem(count as u64)
            .unwrap_or(0) as usize;
        let now = self.now();
        let mut attempted = 0;
        let mut refreshed = PublicationRefresh::Unchanged;
        for offset in 0..count {
            let index = (start + offset) % count;
            let key = candidates[index];
            if !self.wallet.publication_lookup_due(key, now) {
                continue;
            }
            // Keep failed attempts too: index misses and ambiguous carriers
            // must not produce indefinite per-second requests, including
            // after another tab saves a newer ledger root and we reopen.
            self.wallet.record_publication_lookup(key, now);
            if refreshed == PublicationRefresh::Unchanged {
                refreshed = PublicationRefresh::Attempted;
            }
            self.wallet
                .set_publication_cursor(((index + 1) % count) as u64);
            match key {
                PublicationKey::Sent(nullifier) => {
                    if let Some(txid) = Self::locate_publication(proofs, &nullifier).await {
                        self.wallet.link_publication(&nullifier, &txid);
                        refreshed = PublicationRefresh::Linked;
                    }
                }
                PublicationKey::Received(anchor) => {
                    if let Some(txid) =
                        Self::sender_publication_link(proofs, &StateRoot(anchor)).await
                    {
                        self.wallet.link_received(&StateRoot(anchor), &txid);
                        refreshed = PublicationRefresh::Linked;
                    }
                }
            }
            attempted += 1;
            if attempted == LINKS_PER_UPDATE {
                break;
            }
        }
        refreshed
    }

    async fn ratchet_with(&mut self, proofs: &Proofs) -> Result<Ratcheted, Error> {
        let sigil = self.wallet.pending_sigil().ok_or(Error::NothingPending)?;
        let nullifier = sigil.nullifier();
        let (publication, provenance) = Self::verified_inclusion(proofs, &nullifier)
            .await?
            .ok_or(Error::NotOnLedger)?;
        // The wallet holds the root its sigil was signed against, which is
        // before the sigil's block, so the advance onto the block's root is a
        // real gap and its consistency proof is fetched.
        let attested = proofs
            .validator
            .attest_relayed(&publication.response.root, publication.attestation.as_ref())
            .await?;
        // An inclusion under this key may belong to another wallet copy's
        // state. Authenticate that it is our pending sigil before recording
        // confirmation, even when the later ratchet cannot yet finish.
        if publication.response.commitment != sigil.msg
            || publication.response.signature != sigil.sig
        {
            return Err(WalletError::NotOurPublication.into());
        }
        // The sigil is under a root the pinned validator attested: its
        // payments are L2-confirmed. Kept even if the ratchet below fails.
        if self.network.consensus.sequencing == Sequencing::Validator
            && self.wallet.mark_l2_confirmed(&nullifier)
        {
            self.persist().await?;
        }
        let published_at = attested.root();
        let consistency = self.consistency_to(proofs, published_at).await?;
        // The pending range ends at the ledger state held, so the proof that
        // advances it onto the publication root also chains the range there.
        let exclusion = ExclusionEvidence {
            range: self
                .wallet
                .pending_exclusion()
                .expect("a pending sigil keeps its range")
                .clone(),
            chain: consistency.clone(),
        };
        self.wallet.ratchet(
            &publication.response,
            &attested,
            &consistency,
            exclusion,
            self.network.consensus.uniqueness_window,
        )?;
        if let Some(txid) = Self::locate_publication(proofs, &nullifier).await {
            self.wallet.link_publication(&nullifier, &txid);
        }
        self.persist().await?;
        // Every coin the sigil finalised is timed at the root the account
        // now anchors at.
        let confirmed = self.payments_under(nullifier);
        for transfer in &confirmed {
            self.emit(Event::PaymentConfirmed(transfer.clone()));
        }
        Ok(Ratcheted {
            nullifier,
            publication: provenance,
            anchored_at: published_at,
            confirmed,
        })
    }

    /// Hand sent payment `payment`'s coin proof over: the spec's payment-flow
    /// steps 5 and 6. The proof is built from the keyfile once the payment is
    /// ratcheted on, and the payment is marked delivered — or, when a courier
    /// does not take it, `DeliveryFailed`, which the service does not retry
    /// on its own: the caller delivers again.
    /// A delivered payment can be delivered again.
    pub async fn deliver(
        &mut self,
        payment: u64,
        destination: Destination,
    ) -> Result<Delivered, Error> {
        let proof = self.delivery_proof(payment)?;
        let delivered = match destination {
            Destination::Courier(url) => {
                let posted = CourierClient::with_transport(&url, self.transport.clone())
                    .deliver(&proof)
                    .await;
                match posted {
                    Ok(posted) => Delivered::Courier { new: posted.new },
                    Err(e) => {
                        self.record_delivery(payment, false).await?;
                        return Err(e.into());
                    }
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            Destination::File(path) => {
                std::fs::write(&path, proof.to_string()).map_err(Error::Io)?;
                Delivered::File(path)
            }
            Destination::FileDownload => Delivered::Download(Box::new(proof)),
        };
        self.record_delivery(payment, true).await?;
        Ok(delivered)
    }

    /// Prepare an existing transfer's proof without network I/O. A caller
    /// may release its wallet lock while uploading this immutable proof.
    pub fn delivery_proof(&self, payment: u64) -> Result<CoinProof, Error> {
        let transfer = self
            .transfer(payment)
            .filter(|t| t.direction == Direction::Sent)
            .ok_or(Error::NoSuchPayment(payment))?;
        Ok(self.wallet.coin_proof(&transfer.coin_code())?)
    }

    /// Persist the result of uploading a prepared proof. Transfer IDs are
    /// stable while other wallet operations run between preparation and upload.
    pub async fn record_delivery(&mut self, payment: u64, delivered: bool) -> Result<(), Error> {
        let transfer = self
            .transfer(payment)
            .filter(|t| t.direction == Direction::Sent)
            .ok_or(Error::NoSuchPayment(payment))?;
        // Only a successfully persisted transition leaves this status in
        // memory. Recovery acknowledges no new state and needs no keyfile write.
        if transfer.status == Status::Delivered {
            return Ok(());
        }
        let marked = if delivered {
            self.wallet.mark_delivered(payment)
        } else {
            self.wallet.mark_delivery_failed(payment)
        };
        if !marked {
            return Err(WalletError::NotFinalised.into());
        }
        // Serialize the new status, then restore the old one while saving.
        // A failed or cancelled save leaves the transition (and event) retryable.
        self.wallet.count_revision();
        let snapshot = self.wallet.to_keyfile();
        self.wallet.set_delivery(payment, transfer.status);
        self.save_snapshot(&snapshot).await?;
        if delivered {
            self.wallet.mark_delivered(payment);
        } else {
            self.wallet.mark_delivery_failed(payment);
        }
        if delivered {
            self.emit(Event::PaymentDelivered(
                self.transfer(payment).expect("existing payment"),
            ));
        }
        Ok(())
    }

    /// Deliver a batch through short caller-supplied wallet locks. Uploads
    /// use this service's configured transport with no wallet guard held.
    /// The caller serializes passes over a batch and retains it for retries.
    pub async fn deliver_shared<L, F, G>(lock: L, batch: &mut DeliveryBatch) -> Vec<(u64, Error)>
    where
        L: Fn() -> F,
        F: Future<Output = G>,
        G: std::ops::DerefMut<Target = Self>,
    {
        Self::deliver_shared_while(lock, batch, || true).await
    }

    /// Like [`Self::deliver_shared`], but consult `may_upload` before each
    /// transfer and again after acquiring the wallet. Once an upload starts,
    /// its result is recorded even if the caller's deadline passes meanwhile.
    /// Unattempted transfers remain in the batch for the caller to discard or retry.
    pub async fn deliver_shared_while<L, F, G, C>(
        lock: L,
        batch: &mut DeliveryBatch,
        may_upload: C,
    ) -> Vec<(u64, Error)>
    where
        L: Fn() -> F,
        F: Future<Output = G>,
        G: std::ops::DerefMut<Target = Self>,
        C: Fn() -> bool,
    {
        Self::deliver_shared_observed(lock, batch, may_upload, || {}).await
    }

    /// Deliver with a hook immediately before each courier HTTP upload.
    /// Preparation failures or a caller stopping after wallet-lock acquisition
    /// never invoke the hook, so callers can account for actual uploads only.
    pub async fn deliver_shared_observed<L, F, G, C, U>(
        lock: L,
        batch: &mut DeliveryBatch,
        may_upload: C,
        mut on_upload: U,
    ) -> Vec<(u64, Error)>
    where
        L: Fn() -> F,
        F: Future<Output = G>,
        G: std::ops::DerefMut<Target = Self>,
        C: Fn() -> bool,
        U: FnMut(),
    {
        let mut failures = Vec::new();
        let mut transport = None;
        let ids: Vec<_> = batch.pending.keys().copied().collect();
        for id in ids {
            if !may_upload() {
                break;
            }
            if transport.is_none() || batch.pending[&id].is_none() {
                let wallet = lock().await;
                transport = Some(wallet.transport.clone());
                if batch.pending[&id].is_none() {
                    let prepared = (|| {
                        let courier = wallet
                            .transfer(id)
                            .and_then(|t| t.courier)
                            .ok_or(Error::NoCourier)?;
                        Ok::<_, Error>((wallet.delivery_proof(id)?, courier))
                    })();
                    match prepared {
                        Ok(proof) => {
                            batch.pending.insert(id, Some(proof));
                        }
                        Err(e) => {
                            failures.push((id, e));
                            continue;
                        }
                    }
                }
            }
            if !may_upload() {
                break;
            }
            let (proof, courier) = batch.pending[&id].as_ref().expect("prepared");
            on_upload();
            let result = CourierClient::with_transport(
                courier,
                transport.as_ref().expect("prepared transport").clone(),
            )
            .deliver(proof)
            .await;
            let recorded = lock().await.record_delivery(id, result.is_ok()).await;
            match (result, recorded) {
                (_, Err(e)) => failures.push((id, e)),
                (Err(e), _) => failures.push((id, e.into())),
                (Ok(_), Ok(())) => {
                    batch.pending.remove(&id);
                }
            }
        }
        failures
    }

    /// Pull every issued address's mailbox from this wallet's courier and
    /// credit what verifies; announcements and payment requests found there
    /// are listed ([`Self::incoming`], [`Self::requests`]). An entry that
    /// fails for a reason of its own is counted rejected and not fetched
    /// again this session; one whose anchor or time no proof service can
    /// chain yet is counted deferred. A courier that cannot list a mailbox,
    /// or a failure of the wallet's own services or storage, ends the pull.
    async fn pull(&mut self) -> Result<Receipts, Error> {
        let url = self.network.courier.clone().ok_or(Error::MissingConfig(
            "courier is required to pull coin proofs",
        ))?;
        if self.wallet.ratchet_pending() {
            return Err(WalletError::PublicationPending.into());
        }
        let mut receipts = Receipts::default();
        let client = CourierClient::with_transport(&url, self.transport.clone());
        for index in 0..self.wallet.addresses_issued() {
            let address = self.wallet.address_at(index);
            for entry in client.list(&address).await? {
                if self.seen.contains(&entry.id) {
                    continue;
                }
                let outcome = match client.fetch(&address, &entry.id).await {
                    Ok(None) => continue,
                    Ok(Some(Mail::Announcement(announcement))) => {
                        self.seen.insert(entry.id);
                        let Announcement {
                            code,
                            sigil,
                            receipt,
                        } = *announcement;
                        let nullifier = sigil.nullifier();
                        let receipted = self
                            .network
                            .receipt_key()
                            .is_some_and(|key| verify_receipt(&PublicKey(key), &sigil, &receipt));
                        if receipted
                            && code.recipient == address.0
                            && !self.incoming.iter().any(|i| i.code == code)
                        {
                            self.incoming.push(Incoming {
                                code,
                                nullifier,
                                posted_at: entry.posted_at,
                            });
                            if self.incoming.len() > ANNOUNCEMENTS_KEPT {
                                self.incoming.remove(0);
                            }
                        }
                        continue;
                    }
                    Ok(Some(Mail::Request(request))) => {
                        self.seen.insert(entry.id);
                        if request.chain == self.network.chain
                            && !self.requests.iter().any(|r| r.request == *request)
                        {
                            self.requests.push(Requested {
                                signer: request.signer(),
                                request: *request,
                                posted_at: entry.posted_at,
                            });
                            if self.requests.len() > REQUESTS_KEPT {
                                self.requests.remove(0);
                            }
                        }
                        continue;
                    }
                    Ok(Some(Mail::Proof(proof)))
                        if self.wallet.has_received(&proof.coin.identifier) =>
                    {
                        self.seen.insert(entry.id);
                        continue;
                    }
                    Ok(Some(Mail::Proof(proof))) => {
                        self.receive_handoff(Handoff::Proof(proof)).await
                    }
                    Err(e) => Err(Error::Courier(e)),
                };
                match outcome {
                    Ok(received) => {
                        receipts.received.push(received);
                        self.seen.insert(entry.id);
                    }
                    Err(Error::Pruned(_) | Error::Unattested) => receipts.deferred += 1,
                    // Only failures intrinsic to the entry consume it. In
                    // particular, a failed node-supplied history proof must
                    // remain retryable even though it is a WalletError.
                    Err(
                        Error::Courier(courier::ClientError::Malformed)
                        | Error::Wallet(
                            WalletError::BadCoinProof
                            | WalletError::CoinProofRejected
                            | WalletError::Unfinalised
                            | WalletError::Balance(
                                BalanceError::WrongRecipient
                                | BalanceError::AlreadyReceived
                                | BalanceError::Overflow,
                            ),
                        )
                        | Error::Balance(
                            BalanceError::WrongRecipient
                            | BalanceError::AlreadyReceived
                            | BalanceError::Overflow,
                        ),
                    ) => {
                        self.seen.insert(entry.id);
                        receipts.rejected += 1;
                    }
                    // Service, storage and proof-verification failures say
                    // nothing about this entry. Keep it for a later pull.
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(receipts)
    }

    /// Advance the wallet's trusted ledger state to `new_root`, verifying it
    /// is an append-only successor of the one held: an unchanged root needs
    /// no proof; otherwise a root-consistency proof is fetched — from the
    /// vRPC within its retention, else from the archive. Persistence is the
    /// caller's.
    async fn advance_ledger_state(
        &mut self,
        proofs: &Proofs,
        new_root: StateRoot,
    ) -> Result<LedgerStateAdvance, Error> {
        if self.wallet.ledger_state() == new_root {
            return Ok(LedgerStateAdvance::Unchanged);
        }
        let (consistency, via) =
            Self::fetch_consistency(proofs, &self.wallet.ledger_state(), &new_root).await?;
        self.wallet.update_ledger_state(new_root, &consistency)?;
        Ok(LedgerStateAdvance::Advanced { to: new_root, via })
    }

    /// The consistency proof from the wallet's ledger state to `root`: the
    /// identity when they are one root.
    async fn consistency_to(
        &self,
        proofs: &Proofs,
        root: StateRoot,
    ) -> Result<MmrConsistencyProof, Error> {
        let held = self.wallet.ledger_state();
        if held == root {
            return Ok(MmrConsistencyProof::identity());
        }
        Ok(Self::fetch_consistency(proofs, &held, &root).await?.0)
    }

    /// A root-consistency proof from root `from` to root `to`, addressed by
    /// the roots themselves: from the vRPC while both are within its
    /// retention, else from the archive, which retains everything.
    async fn fetch_consistency(
        proofs: &Proofs,
        from: &StateRoot,
        to: &StateRoot,
    ) -> Result<(MmrConsistencyProof, Source), Error> {
        if let Some(response) = proofs.vrpc.root_consistency_between(from, to).await? {
            return Ok((response.proof, Source::Vrpc));
        }
        let archive = proofs.archive.as_ref().ok_or(Error::Pruned(
            "the vRPC does not have both roots in its history; configure an archive for the \
             full-history fallback",
        ))?;
        let response = archive
            .root_consistency_between(from, to)
            .await?
            .ok_or(Error::Pruned(
                "the archive could not chain the two roots: one is not in its history, or they \
                 are not in order",
            ))?;
        Ok((response.proof, Source::Archive))
    }

    /// Whether the ledger holds `nullifier`, on a verified inclusion proof
    /// whose root the pinned validator attests. No proof is `false`; one that
    /// is invalid or unattested is an error, since it shows nothing.
    async fn attested_inclusion(proofs: &Proofs, nullifier: &Nullifier) -> Result<bool, Error> {
        let Some((proof, _)) = Self::verified_inclusion(proofs, nullifier).await? else {
            return Ok(false);
        };
        proofs
            .validator
            .attest_relayed(&proof.response.root, proof.attestation.as_ref())
            .await?;
        Ok(true)
    }

    /// A verified publication proof for `nullifier`: the vRPC's window
    /// first, then the archive's full history. `None` if neither holds it.
    async fn verified_inclusion(
        proofs: &Proofs,
        nullifier: &Nullifier,
    ) -> Result<Option<(AttestedResponse<InclusionResponse>, Publication)>, Error> {
        if let Some(proof) = proofs.vrpc.inclusion(nullifier).await? {
            if !proof.response.verify(nullifier) {
                return Err(Error::InvalidProof(
                    "vRPC returned an invalid inclusion proof",
                ));
            }
            let publication = Publication {
                via: Source::Vrpc,
                height: proof.response.block.height,
                tip_height: proof.response.tip_height,
            };
            return Ok(Some((proof, publication)));
        }
        let Some(archive) = &proofs.archive else {
            return Ok(None);
        };
        let Some(proof) = archive.inclusion(nullifier).await? else {
            return Ok(None);
        };
        if !proof.response.verify(nullifier) {
            return Err(Error::InvalidProof(
                "archive returned an invalid inclusion proof",
            ));
        }
        let publication = Publication {
            via: Source::Archive,
            height: proof.response.block.height,
            tip_height: proof.response.tip_height,
        };
        Ok(Some((proof, publication)))
    }

    /// The DA transaction carrying the sigil with `nullifier`, from the
    /// vRPC's index, falling back to the archive on a miss or failure.
    /// A link is a convenience: inability to answer never fails the flow.
    async fn locate_publication(proofs: &Proofs, nullifier: &Nullifier) -> Option<String> {
        let usable = |location: Option<rpc::PublicationLocation>| {
            location
                .filter(|location| is_txid(&location.txid))
                .map(|location| location.txid)
        };
        if let Some(txid) = proofs
            .vrpc
            .publication(nullifier)
            .await
            .ok()
            .and_then(usable)
        {
            return Some(txid);
        }
        proofs
            .archive
            .as_ref()?
            .publication(nullifier)
            .await
            .ok()
            .and_then(usable)
    }

    /// The DA transaction carrying the sender's block, when unambiguous.
    async fn locate_sender_publication(&self, anchor: &StateRoot) -> Option<String> {
        let proofs = self.proofs().ok()??;
        Self::sender_publication_link(&proofs, anchor).await
    }

    async fn sender_publication_link(proofs: &Proofs, anchor: &StateRoot) -> Option<String> {
        let usable = |block: Option<rpc::BlockPublications>| {
            let block = block?;
            match block.txids.as_slice() {
                [txid] if is_txid(txid) => Some(txid.clone()),
                _ => None,
            }
        };
        if let Some(txid) = proofs
            .vrpc
            .publications_at(anchor)
            .await
            .ok()
            .and_then(usable)
        {
            return Some(txid);
        }
        proofs
            .archive
            .as_ref()?
            .publications_at(anchor)
            .await
            .ok()
            .and_then(usable)
    }

    /// The spec's coin proof for a sent payment: the coin, its opening in
    /// the account's sent coins, and the account's validity proof at its
    /// current anchor, sent root and finalised index. The anchor is the
    /// coin's time, so the proof is built from the keyfile alone once the
    /// payment's publication has been ratcheted on; a coin still pending sits
    /// at or beyond the finalised index and cannot be proven.
    pub async fn coin_proof(&self, code: CoinCode) -> Result<Proven, Error> {
        Ok(Proven {
            proof: self.wallet.coin_proof(&code)?,
        })
    }

    /// [`Self::coin_proof`] for a payment in the history, by its id.
    pub async fn coin_proof_for(&self, payment: u64) -> Result<Proven, Error> {
        let transfer = self
            .transfer(payment)
            .filter(|t| t.direction == Direction::Sent)
            .ok_or(Error::NoSuchPayment(payment))?;
        self.coin_proof(transfer.coin_code()).await
    }

    /// Credit a coin someone sent to this account. Only a coin proof
    /// credits: it verifies offline, its anchor — the sender's — is checked
    /// to be a root the validator attested or one such a root extends
    /// (this wallet moving up to that root), the coin's time is placed in
    /// this wallet's history, and the coin is credited. The coin's payee is
    /// the sender's statement, checked against this wallet's addresses; one
    /// addressed elsewhere is refused. A bare code is refused: only the
    /// sender's account can prove its coin. The spec's payment-flow step 7.
    ///
    /// From [`Origin::Courier`] every new proof in this wallet's mailboxes is
    /// pulled and credited ([`Receipts`] counts the rest); a handoff given by
    /// hand, or a file holding one, is credited or refused as one.
    pub async fn receive(&mut self, origin: Origin) -> Result<Receipts, Error> {
        let handoff = match origin {
            Origin::Courier => return self.pull().await,
            Origin::Handoff(handoff) => handoff,
            #[cfg(not(target_arch = "wasm32"))]
            Origin::File(path) => std::fs::read_to_string(&path)
                .map_err(Error::Io)?
                .parse()
                .map_err(|_| Error::BadHandoff)?,
        };
        let received = self.receive_handoff(handoff).await?;
        Ok(Receipts {
            received: vec![received],
            ..Receipts::default()
        })
    }

    async fn receive_handoff(&mut self, handoff: Handoff) -> Result<Received, Error> {
        let proof = match handoff {
            Handoff::Proof(proof) => *proof,
            Handoff::Code(_) => return Err(Error::NeedsProof),
        };
        let snapshot = self.wallet.clone();
        let result = self.receive_proof(proof).await;
        if result.is_err() {
            self.wallet = snapshot;
        }
        result
    }

    async fn receive_proof(&mut self, proof: CoinProof) -> Result<Received, Error> {
        if self.network.validator.is_none() {
            return Err(Error::MissingConfig(
                "validator is required: a coin is credited only against a proof",
            ));
        }
        if self.wallet.ratchet_pending() {
            return Err(WalletError::PublicationPending.into());
        }
        if !proof.verify() {
            return Err(WalletError::CoinProofRejected.into());
        }
        let ledger_state = self.attest_anchor(&proof).await?;
        let tie = self.place_coin_time(&proof).await?;
        let amount = proof.coin.amount;
        self.wallet.receive_proof(&proof, &tie)?;
        // The coin settles every announcement of its sigil: a receipt does not
        // bind the coin, so it may have been replayed under made-up codes that
        // no proof will ever clear.
        let settled: Vec<Nullifier> = self
            .incoming
            .iter()
            .filter(|i| i.code.identifier == proof.coin.identifier)
            .map(|i| i.nullifier)
            .collect();
        self.incoming.retain(|i| !settled.contains(&i.nullifier));
        let now = self.now();
        self.wallet.stamp_last_transfer(now);
        if let Some(txid) = self.locate_sender_publication(&proof.time()).await {
            self.wallet.link_received(&proof.time(), &txid);
        }
        self.persist().await?;
        self.emit_ledger_state(ledger_state);
        if let Some(transfer) = self.wallet.last_transfer() {
            self.emit(Event::CoinReceived(transfer.clone()));
        }
        self.emit(Event::BalanceUpdate(self.wallet.balance()));
        Ok(Received {
            amount,
            balance: self.wallet.balance(),
            ledger_state,
            transfer: self.wallet.last_transfer().expect("just received").clone(),
        })
    }

    /// Check the coin's anchor is a root the validator stands behind, and
    /// bring the wallet's ledger state up to a root that contains it.
    /// Nothing to do when the anchor is the very root this wallet already
    /// trusts; otherwise the vRPC's current root, attested by the validator,
    /// must be the anchor or provably extend it, and the wallet advances
    /// onto that same root.
    async fn attest_anchor(&mut self, proof: &CoinProof) -> Result<LedgerStateAdvance, Error> {
        let anchor = proof.account.anchor;
        if self.wallet.ledger_state() == anchor {
            return Ok(LedgerStateAdvance::Unchanged);
        }
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "vrpc and validator_url are required: the coin's anchor is not the root this wallet \
             trusts, so it has to be checked against a validator-signed root that extends it",
        ))?;
        let probe = proofs.vrpc.non_inclusion(&Nullifier::RESERVED).await?;
        let tip = proofs
            .validator
            .attest_relayed(&probe.response.root, probe.attestation.as_ref())
            .await?;
        let tip_root = tip.root();
        let consistency = if tip_root == anchor {
            MmrConsistencyProof::identity()
        } else {
            Self::fetch_consistency(&proofs, &anchor, &tip_root)
                .await?
                .0
        };
        if !proof.account.anchor_is_attested(&tip, &consistency) {
            return Err(Error::InvalidProof(
                "the sender's anchor is neither a root the validator attested nor one it \
                 extends — not crediting",
            ));
        }
        self.advance_ledger_state(&proofs, tip_root).await
    }

    /// The consistency proof [`Wallet::receive_proof`] needs to place the
    /// coin's time in this wallet's history: from the coin's time up to the
    /// wallet's own ledger state, or the identity when the wallet already
    /// sits at the coin's time. [`attest_anchor`](Self::attest_anchor) has
    /// just moved this wallet to a root that extends the sender's anchor,
    /// which extends the coin's, so this is the only direction the tie can
    /// need.
    async fn place_coin_time(&self, proof: &CoinProof) -> Result<MmrConsistencyProof, Error> {
        let held = self.wallet.ledger_state();
        if held == proof.time() {
            return Ok(MmrConsistencyProof::identity());
        }
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "vrpc, validator and validator_url are required: the coin's time is not the root \
             this wallet trusts, so it has to be placed in this wallet's history by a \
             consistency proof",
        ))?;
        Ok(Self::fetch_consistency(&proofs, &proof.time(), &held)
            .await?
            .0)
    }

    /// The publisher's status.
    pub async fn status(&self) -> Result<PublisherStatus, Error> {
        Self::publisher_status(&self.network, self.transport.clone()).await
    }

    /// The publisher's status, without a wallet.
    pub async fn publisher_status(
        network: &Network,
        transport: SharedTransport,
    ) -> Result<PublisherStatus, Error> {
        Ok(
            PublisherClient::with_transport(&network.publisher, transport)
                .status()
                .await?,
        )
    }

    /// The proof services, if a vRPC and a validator (its key and its
    /// endpoint) are all configured. Only some of the three is a
    /// configuration error.
    fn proofs(&self) -> Result<Option<Proofs>, Error> {
        Self::proofs_for(&self.network, &self.transport)
    }

    fn proofs_for(network: &Network, transport: &SharedTransport) -> Result<Option<Proofs>, Error> {
        match (&network.vrpc, network.validator, &network.validator_url) {
            (Some(vrpc), Some(validator), Some(validator_url)) => Ok(Some(Proofs {
                vrpc: VrpcClient::with_transport(vrpc, network.consensus, transport.clone()),
                archive: network.archive.as_ref().map(|url| {
                    ArchiveClient::with_transport(url, network.consensus, transport.clone())
                }),
                validator: ValidatorClient::with_transport(
                    validator_url,
                    validator,
                    network.consensus,
                    transport.clone(),
                ),
            })),
            (None, None, None) => Ok(None),
            _ => Err(Error::MissingConfig(
                "vrpc, validator and validator_url must be configured together",
            )),
        }
    }

    /// Save the wallet, as its next revision, and mark its backup due.
    async fn persist(&mut self) -> Result<(), Error> {
        self.wallet.count_revision();
        self.save_snapshot(&self.wallet.to_keyfile()).await
    }

    async fn save_snapshot(&mut self, snapshot: &[u8]) -> Result<(), Error> {
        self.storage.save(snapshot).await?;
        self.backup_due = true;
        self.backup_too_large = false;
        Ok(())
    }

    /// Save local display metadata without scheduling a backup upload.
    /// Revision still advances so the next real change can replace an older backup.
    async fn persist_metadata(&mut self) -> Result<(), Error> {
        self.wallet.count_revision();
        self.storage.save(&self.wallet.to_keyfile()).await?;
        Ok(())
    }
}

/// A DA transaction id as a node serves it: 32 bytes of hex. What a node
/// serves is stored in the keyfile and its backup, so nothing else is kept.
fn is_txid(txid: &str) -> bool {
    txid.len() == 64 && txid.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(not(target_arch = "wasm32"))]
fn default_clock() -> Option<Clock> {
    Some(Box::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }))
}

#[cfg(target_arch = "wasm32")]
fn default_clock() -> Option<Clock> {
    None
}
