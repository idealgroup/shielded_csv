//! [`WalletService`]: a [`Wallet`] plus the network it talks to, driving the
//! payment flows — create, create a coin, publish, ratchet, update the
//! ledger state, prove a coin, receive —
//! and persisting the wallet through a platform-supplied [`Storage`].
//!
//! The flows follow the protocol's transitions one at a time, as the CLI
//! does: [`WalletService::create_outgoing_coin`] debits the balance offline;
//! [`WalletService::publish`] proves the next key unspent, signs the one
//! sigil over every payment since the last ratchet and submits it (resending
//! a pending one, re-signing a dead one); [`WalletService::ratchet`] takes up
//! its publication, after
//! which [`WalletService::coin_proof`] yields the handoff and
//! [`WalletService::receive`] credits one. [`WalletService::pay`] chains
//! create_outgoing_coin and publish for a one-payment frontend,
//! [`WalletService::pay_and_prove`] goes on to wait for the landing,
//! ratchet and hand back the coin proof, and [`WalletService::sync`] —
//! what a frontend runs on a timer — ratchets on whatever landed and
//! updates the ledger state ([`WalletService::update_ledger_state`]).
//!
//! Each transition runs the spec relation that checks it, and the wallet
//! keeps the account validity proof the relation returns; the recursive
//! proofs themselves are stubs.
//!
//! [`WalletService::exchange`] separately delivers each confirmed payment's
//! proof to the courier its request named and pulls proofs for every issued
//! address from this wallet's own courier through verified receive.
//! Frontends call it on their own timer, serialised with their other wallet calls.
//!
//! Every method returns what happened as a value; the frontends (CLI, web,
//! iOS) render it. Nothing here prints.

use std::collections::{HashMap, HashSet};
use std::future::Future;

use secp256k1::XOnlyPublicKey;

use crate::archive::ArchiveClient;
use crate::courier::{self, CourierClient};
use crate::publisher::{self, PublisherClient, PublisherStatus};
use crate::request::{Chain, PaymentRequest, RequestError};
use crate::rpc;
use crate::storage::{Storage, StorageError};
use crate::transport::SharedTransport;
use crate::validator::{AttestError, ValidatorClient};
use crate::vrpc::VrpcClient;
use crate::{CoinCode, CoinProof, Direction, Transfer, Wallet, WalletError};
use glass_core::account::BalanceError;
use glass_core::claim::sigil::Nullifier;
use glass_core::hash::Digest;
use glass_core::ledger::{StateRoot, mmr::MmrConsistencyProof};
use glass_core::parameters::{WindowTooSmall, check_window};
use glass_core::relations::exclusion::ExclusionEvidence;
use glass_core::resource::{id::Address, value::Value};
use glass_core::vrpc::{InclusionResponse, RangeNonInclusionResponse};

/// The services a wallet talks to. `vrpc`, `validator` and `validator_url`
/// go together: a proof is fetched from the vRPC, or the archive behind it,
/// and the root it verifies under is attested at `validator_url` by the
/// pinned `validator`. Without all three, `publish`, `ratchet`, `sync` and
/// `update_ledger_state` refuse, and `receive` and `coin_proof` work only
/// when no root has to be fetched.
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
    /// [`WalletService::exchange`] pulls from. Payments are delivered to the
    /// courier of the request they paid, not this one.
    pub courier: Option<String>,
    /// The network payment requests are written for and checked against.
    pub chain: Chain,
    /// The validator whose signed roots proofs are pinned to.
    pub validator: Option<XOnlyPublicKey>,
    /// Validator REST endpoint: the only service that has to hold that
    /// validator's key.
    pub validator_url: Option<String>,
    /// The consensus uniqueness window `B`.
    pub window_blocks: u32,
    /// The block explorer of the DA chain, e.g. [`MUTINYNET_EXPLORER`], for
    /// [`WalletService::explorer_url`]; `None` links nothing.
    pub explorer: Option<String>,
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
    /// The publisher had already accepted this exact sigil (a prior attempt
    /// whose response was lost).
    pub already_published: bool,
    /// An earlier sigil had gone stale and was proven dead and replaced.
    pub resigned: bool,
}

/// A payment sent and finalised in one go ([`WalletService::pay`]).
#[derive(Debug, Clone)]
pub struct Payment {
    pub code: CoinCode,
    pub nullifier: Nullifier,
    pub balance: Value,
    pub checks: Option<Checks>,
    pub already_published: bool,
}

/// A payment sent, finalised, ratcheted on and proven in one go
/// ([`WalletService::pay_and_prove`]): the whole sender side of a payment.
#[derive(Debug, Clone)]
pub struct Paid {
    pub payment: Payment,
    /// The payment's position in the history.
    pub id: u64,
    pub ratcheted: Ratcheted,
    /// The handoff for the recipient.
    pub proof: CoinProof,
    /// How many times the ledger was asked before the sigil showed up.
    pub polls: u32,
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

/// A payment confirmed: its finalisation is ratcheted on, and here is the
/// coin proof to hand its payee — built at the ratchet, when the coin's
/// time is the account's anchor and no chaining is needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmation {
    pub transfer: Transfer,
    pub proof: CoinProof,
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
    /// The payments the publication finalised, each with its proof.
    pub confirmed: Vec<Confirmation>,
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
}

/// What changed, for a frontend to react to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    BalanceUpdate(Value),
    /// A payment's finalisation is ratcheted on: the proof is ready to
    /// hand over. Boxed: a proof carries whole Merkle paths.
    PaymentConfirmed(Box<Confirmation>),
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

/// What a `sync` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncReport {
    pub ledger_state: LedgerStateAdvance,
    /// The publication ratcheted on, if one had landed.
    pub ratcheted: Option<Ratcheted>,
    /// Payments confirmed by that ratchet, with their proofs.
    pub confirmed: Vec<Confirmation>,
    /// Payments still awaiting their finalisation's publication or ratchet.
    pub unconfirmed: Vec<Transfer>,
}

/// What an [`WalletService::exchange`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Exchange {
    /// Payments whose proof the courier now holds.
    pub delivered: Vec<u64>,
    /// Payments whose delivery failed; retried on a later exchange.
    pub failed: Vec<u64>,
    /// Coins credited from the courier.
    pub received: Vec<Transfer>,
    /// Entries that can never be credited; not fetched again this session.
    pub rejected: usize,
    /// Entries whose anchor or coin time no configured proof service can
    /// chain yet; retried next exchange.
    pub deferred: usize,
}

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
    /// The network's consensus window is not above `A`.
    Window(WindowTooSmall),
    /// No keyfile in storage.
    NoWallet(String),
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
    /// The finalisation's sigil is not on the ledger (yet).
    NotOnLedger,
    /// The finalisation was published but had not landed after this many
    /// checks; it stays pending and `sync` ratchets on it once it does.
    StillPending(u32),
    /// No finalisation awaits its ratchet.
    NothingPending,
    /// No sent payment with this id.
    NoSuchPayment(u64),
    /// A bare coin code was handed over where only a coin proof credits.
    NeedsProof,
    /// The handoff is neither a coin code nor a coin proof.
    BadHandoff,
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
            Error::Window(e) => e.fmt(f),
            Error::NoWallet(at) => write!(f, "no wallet at {at} (run `init` first)"),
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
                 finalisation stays pending — finalise again once it has caught up"
            ),
            Error::NotOnLedger => write!(
                f,
                "not (yet) on the ledger — the publisher may still be flushing, the block may \
                 not be scanned yet, or the nullifier expired from the vRPC window (configure an \
                 archive)"
            ),
            Error::StillPending(polls) => write!(
                f,
                "the payment is published but not on the ledger after {polls} checks; it stays \
                 pending and is confirmed by a later sync"
            ),
            Error::NothingPending => {
                write!(f, "nothing to ratchet on: no finalisation is pending")
            }
            Error::NoSuchPayment(id) => write!(f, "no sent payment with id {id}"),
            Error::NeedsProof => write!(
                f,
                "a coin code is not enough to credit a coin — ask the sender for their coin \
                 proof (`coin-proof`, once their payment is ratcheted on)"
            ),
            Error::BadHandoff => write!(
                f,
                "the handoff is neither a coin code (from the sender's `send`) nor a coin proof \
                 (from their `coin-proof`)"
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
        Error::Rpc(e)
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
impl From<WindowTooSmall> for Error {
    fn from(e: WindowTooSmall) -> Self {
        Error::Window(e)
    }
}

/// The proof services, and the validator that attests the roots their
/// proofs verify under.
struct Proofs {
    vrpc: VrpcClient,
    archive: Option<ArchiveClient>,
    validator: ValidatorClient,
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
    /// Payment id → failed deliveries in a row, and the exchanges to wait
    /// before the next attempt.
    delivery_backoff: HashMap<u64, (u32, u32)>,
}

/// Most exchanges a failing delivery waits between attempts.
const MAX_DELIVERY_WAIT: u32 = 64;

impl WalletService {
    /// Create a new wallet in `storage`, which must be empty.
    ///
    /// The ID binds the best root the device can get: a vRPC root the
    /// validator attests, else the ledger's genesis root. A vRPC that is
    /// unreachable or whose root the pinned validator does not attest is
    /// not an error — binding a later
    /// root only shortens the lifetime-uniqueness range a first spend has
    /// to prove.
    pub async fn create(
        network: Network,
        transport: SharedTransport,
        storage: Box<dyn Storage>,
    ) -> Result<(Self, Created), Error> {
        check_window(network.window_blocks)?;
        if storage.load().await?.is_some() {
            return Err(Error::WalletExists(storage.describe()));
        }
        let bound = match Self::proofs_for(&network, &transport) {
            Ok(Some(proofs)) => {
                // The probe's attested root becomes the account's bound
                // accumulator and genesis anchor, where every later lifetime
                // range starts.
                match proofs.vrpc.non_inclusion(&Nullifier::RESERVED).await {
                    Ok(probe) => match proofs.validator.attest(&probe.root).await {
                        Ok(attested) => Ok(attested.root()),
                        Err(AttestError::Client(e)) => Err(Some(format!(
                            "could not reach the validator ({e}); creating the account offline"
                        ))),
                        Err(_) => Err(Some(
                            "the pinned validator did not attest the vRPC's root; ignoring it"
                                .to_string(),
                        )),
                    },
                    Err(e) => Err(Some(format!(
                        "could not reach the vRPC ({e}); creating the account offline"
                    ))),
                }
            }
            _ => Err(None),
        };
        let mut rng: rand::rngs::StdRng = rand::make_rng();
        let (wallet, binding) = match bound {
            Ok(root) => (Wallet::generate_at(&mut rng, root), Binding::Root { root }),
            Err(reason) => (Wallet::generate(&mut rng), Binding::Offline { reason }),
        };
        let service = Self {
            wallet,
            network,
            transport,
            storage,
            clock: default_clock(),
            listeners: Vec::new(),
            seen: HashSet::new(),
            delivery_backoff: HashMap::new(),
        };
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
        check_window(network.window_blocks)?;
        let bytes = storage
            .load()
            .await?
            .ok_or_else(|| Error::NoWallet(storage.describe()))?;
        let wallet = Wallet::from_keyfile(&bytes)?;
        Ok(Self {
            wallet,
            network,
            transport,
            storage,
            clock: default_clock(),
            listeners: Vec::new(),
            seen: HashSet::new(),
            delivery_backoff: HashMap::new(),
        })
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
        let coin = self.wallet.send(to.address, amount)?;
        let now = self.now();
        self.wallet.stamp_last_transfer(now);
        self.wallet.route_last_transfer(to.courier.clone());
        self.persist().await?;
        self.emit(Event::BalanceUpdate(self.wallet.balance()));
        Ok(Sent {
            code: CoinCode::new(&coin),
            nullifier: self.wallet.next_nullifier(),
            balance: self.wallet.balance(),
        })
    }

    /// [`Self::create_outgoing_coin`] then [`Self::publish`]: one payment on its own sigil.
    /// If the finalisation fails after the send, the payment stays sent and
    /// pending — [`Self::publish`] retries it.
    pub async fn pay(&mut self, to: &PaymentRequest, amount: Value) -> Result<Payment, Error> {
        let sent = self.create_outgoing_coin(to, amount).await?;
        let finalised = self.publish().await?;
        Ok(Payment {
            code: sent.code,
            nullifier: finalised.nullifier,
            balance: finalised.balance,
            checks: finalised.checks,
            already_published: finalised.already_published,
        })
    }

    /// The whole sender side of one payment: [`Self::pay`], then
    /// [`Self::ratchet`] once the sigil lands — asking the ledger up to
    /// `attempts` times, `wait`ing between asks — then the coin proof to
    /// hand over. A finalisation still pending from an earlier call is
    /// ratcheted on first, the same way, so the payment can be sent at
    /// all. The sigil not landing in time is [`Error::StillPending`]: the
    /// payment is sent and published, and [`Self::sync`] confirms it later
    /// ([`Self::coin_proof_for`] then yields the proof).
    pub async fn pay_and_prove<W, F>(
        &mut self,
        to: &PaymentRequest,
        amount: Value,
        attempts: u32,
        mut wait: W,
    ) -> Result<Paid, Error>
    where
        W: FnMut() -> F,
        F: Future<Output = ()>,
    {
        if self.wallet.ratchet_pending() {
            self.ratchet_when_landed(attempts, &mut wait).await?;
        }
        let payment = self.pay(to, amount).await?;
        let id = self
            .wallet
            .history()
            .iter()
            .rev()
            .find(|t| t.direction == Direction::Sent && t.coin == payment.code.identifier)
            .map(|t| t.id)
            .expect("the payment was just recorded");
        let (ratcheted, polls) = self.ratchet_when_landed(attempts, &mut wait).await?;
        let proof = ratcheted
            .confirmed
            .iter()
            .find(|c| c.transfer.id == id)
            .map(|c| c.proof.clone())
            .expect("the ratchet confirmed the payment just finalised");
        Ok(Paid {
            payment,
            id,
            ratcheted,
            proof,
            polls,
        })
    }

    /// [`Self::ratchet`], asked up to `attempts` times with `wait` between
    /// asks while the sigil is not on the ledger, or is on the proof
    /// service's but not yet on the validator's; with the count of asks.
    async fn ratchet_when_landed<W, F>(
        &mut self,
        attempts: u32,
        wait: &mut W,
    ) -> Result<(Ratcheted, u32), Error>
    where
        W: FnMut() -> F,
        F: Future<Output = ()>,
    {
        let mut polls = 0;
        loop {
            polls += 1;
            let proofs = self.proofs()?.ok_or(Error::MissingConfig(
                "vrpc, validator and validator_url are required to ratchet",
            ))?;
            match self.ratchet_with(&proofs).await {
                Ok(ratcheted) => return Ok((ratcheted, polls)),
                Err(Error::NotOnLedger | Error::Unattested) if polls < attempts => wait().await,
                Err(Error::NotOnLedger | Error::Unattested) => {
                    return Err(Error::StillPending(polls));
                }
                Err(e) => return Err(e),
            }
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
    /// same sigil; any other submit failure leaves it pending.
    ///
    /// A fresh signing first proves the next nullifier unspent over the
    /// key's lifetime and moves the wallet onto the root that range reaches,
    /// so the sigil anchors where its exclusion evidence was checked; the
    /// range is kept with the sigil for the ratchet relation. The spec's
    /// payment-flow steps 2 and 3.
    pub async fn publish(&mut self) -> Result<Finalised, Error> {
        let publisher =
            PublisherClient::with_transport(&self.network.publisher, self.transport.clone());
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
                    let tx = self.wallet.finalise(range)?;
                    self.persist().await?;
                    tx
                }
            };
            match publisher.submit(&tx).await {
                Ok(()) => break (tx, false),
                // The publisher already holds a sigil under this nullifier —
                // the wallet's is the only one it ever signed, so that is
                // this sigil, taken on an earlier attempt whose answer was
                // lost.
                Err(e) if e.is_already_submitted() => break (tx, true),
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
        let attested = proofs.validator.attest(&range.root).await?;
        self.wallet
            .verify_lifetime_uniqueness(&range, &attested, self.network.window_blocks)?;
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
        let attested = proofs.validator.attest(&range.root).await?;
        self.wallet
            .abandon_dead_finalisation(&attested, &range, self.network.window_blocks)?;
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
                let since_anchor = tip.proof.block.ordinal.saturating_sub(anchor_block);
                Ok(RatchetOutcome::NotLanded {
                    blocks_until_stale: u64::from(glass_core::parameters::A)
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
        let tip = proofs.validator.attest(&probe.root).await?;
        let advance = self.advance_ledger_state(proofs, tip.root()).await?;
        self.persist().await?;
        Ok(advance)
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
        let attested = proofs.validator.attest(&publication.root).await?;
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
            &publication,
            &attested,
            &consistency,
            exclusion,
            self.network.window_blocks,
        )?;
        if let Some(txid) = Self::locate_publication(proofs, &nullifier).await {
            self.wallet.link_publication(&nullifier, &txid);
        }
        self.persist().await?;
        // Every coin the sigil finalised is timed at the root the account
        // now anchors at.
        let confirmed: Vec<Confirmation> = self
            .payments_under(nullifier)
            .into_iter()
            .map(|transfer| {
                let proof = self.wallet.coin_proof(&transfer.coin_code())?;
                Ok(Confirmation { transfer, proof })
            })
            .collect::<Result<_, WalletError>>()?;
        for confirmation in &confirmed {
            self.emit(Event::PaymentConfirmed(Box::new(confirmation.clone())));
        }
        Ok(Ratcheted {
            nullifier,
            publication: provenance,
            anchored_at: published_at,
            confirmed,
        })
    }

    /// Ratchet on the pending finalisation if it has landed, then advance
    /// the trusted ledger state to the vRPC's current root. What a frontend
    /// runs on a timer. A finalisation the publisher never took is not
    /// resent here — that is [`Self::publish`].
    pub async fn sync(&mut self) -> Result<SyncReport, Error> {
        let proofs = self.proofs()?.ok_or(Error::MissingConfig(
            "vrpc, validator and validator_url are required to sync",
        ))?;
        let ratcheted = if self.wallet.ratchet_pending() {
            match self.ratchet_with(&proofs).await {
                Ok(ratcheted) => Some(ratcheted),
                Err(Error::NotOnLedger | Error::Unattested) => None,
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        let confirmed = ratcheted
            .as_ref()
            .map(|r| r.confirmed.clone())
            .unwrap_or_default();
        // Probed after the ratchet: a root served before it could precede the
        // publication's, and the advance only goes forward.
        let ledger_state = if self.wallet.ratchet_pending() {
            LedgerStateAdvance::Unchanged
        } else {
            self.update_ledger_state_with(&proofs).await?
        };
        self.emit_ledger_state(ledger_state);
        Ok(SyncReport {
            ledger_state,
            ratcheted,
            confirmed,
            unconfirmed: self.wallet.unconfirmed_payments().cloned().collect(),
        })
    }

    /// Deliver every confirmed, undelivered payment's proof to the courier
    /// its request named, then pull the mailboxes of every issued address
    /// from this wallet's courier and credit what verifies. A request's
    /// courier is the payee's choice and may never answer, so a delivery that
    /// fails waits twice as many exchanges before each further attempt (up to
    /// [`MAX_DELIVERY_WAIT`]) and ends this exchange's deliveries: one
    /// exchange spends at most one request timeout on failing couriers. The
    /// wait is not persisted. No address is
    /// dropped by age: a request encodes no expiry, so a payment can be
    /// delivered long after the address was issued. A payment whose request
    /// named no courier is left for its sender to hand over; without a
    /// courier of its own, the wallet pulls nothing.
    pub async fn exchange(&mut self) -> Result<Exchange, Error> {
        let mut exchange = Exchange::default();
        for (_, wait) in self.delivery_backoff.values_mut() {
            *wait = wait.saturating_sub(1);
        }
        let failures = |backoff: &HashMap<u64, (u32, u32)>, id| backoff.get(&id).map_or(0, |b| b.0);
        let mut pending: Vec<_> = self
            .wallet
            .undelivered_payments()
            .filter(|t| t.courier.is_some())
            .filter(|t| self.delivery_backoff.get(&t.id).is_none_or(|b| b.1 == 0))
            .cloned()
            .collect();
        // Payments that have not failed go first, ahead of the one failure
        // that ends the round.
        pending.sort_by_key(|t| failures(&self.delivery_backoff, t.id));
        for transfer in pending {
            let delivery = async {
                let proof = self.wallet.coin_proof(&transfer.coin_code())?;
                let courier = transfer.courier.as_deref().expect("filtered on a courier");
                CourierClient::with_transport(courier, self.transport.clone())
                    .deliver(&proof)
                    .await?;
                Ok::<_, Error>(())
            }
            .await;
            if delivery.is_err() {
                let failed = failures(&self.delivery_backoff, transfer.id) + 1;
                let wait = 1u32
                    .checked_shl(failed - 1)
                    .map_or(MAX_DELIVERY_WAIT, |w| w.min(MAX_DELIVERY_WAIT));
                self.delivery_backoff.insert(transfer.id, (failed, wait));
                exchange.failed.push(transfer.id);
                break;
            }
            self.delivery_backoff.remove(&transfer.id);
            self.wallet.mark_delivered(transfer.id);
            self.persist().await?;
            self.emit(Event::PaymentDelivered(
                self.transfer(transfer.id).expect("existing payment"),
            ));
            exchange.delivered.push(transfer.id);
        }
        let Some(url) = &self.network.courier else {
            return Ok(exchange);
        };
        if self.ratchet_pending() {
            return Ok(exchange);
        }
        let client = CourierClient::with_transport(url, self.transport.clone());
        for index in 0..self.wallet.addresses_issued() {
            let address = self.wallet.address_at(index);
            for entry in client.list(&address).await? {
                if self.seen.contains(&entry.id) {
                    continue;
                }
                let outcome = match client.fetch(&address, &entry.id).await {
                    Ok(None) => continue,
                    Ok(Some(proof)) if self.wallet.has_received(&proof.coin.identifier) => {
                        self.seen.insert(entry.id);
                        continue;
                    }
                    Ok(Some(proof)) => self
                        .receive(Handoff::Proof(Box::new(proof)))
                        .await
                        .map(|_| ()),
                    Err(e) => Err(Error::Courier(e)),
                };
                match outcome {
                    Ok(()) => {
                        exchange.received.push(
                            self.wallet
                                .last_transfer()
                                .expect("received transfer")
                                .clone(),
                        );
                        self.seen.insert(entry.id);
                    }
                    Err(
                        Error::Courier(courier::ClientError::Malformed)
                        | Error::InvalidProof(_)
                        | Error::Wallet(
                            WalletError::BadCoinProof
                            | WalletError::CoinProofRejected
                            | WalletError::Balance(BalanceError::WrongRecipient),
                        )
                        | Error::Balance(BalanceError::WrongRecipient),
                    ) => {
                        self.seen.insert(entry.id);
                        exchange.rejected += 1;
                    }
                    Err(Error::Pruned(_) | Error::Unattested) => exchange.deferred += 1,
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(exchange)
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

    /// A verified publication proof for `nullifier`: the vRPC's window
    /// first, then the archive's full history. `None` if neither holds it.
    async fn verified_inclusion(
        proofs: &Proofs,
        nullifier: &Nullifier,
    ) -> Result<Option<(InclusionResponse, Publication)>, Error> {
        if let Some(proof) = proofs.vrpc.inclusion(nullifier).await? {
            if !proof.verify(nullifier) {
                return Err(Error::InvalidProof(
                    "vRPC returned an invalid inclusion proof",
                ));
            }
            let publication = Publication {
                via: Source::Vrpc,
                height: proof.block.height,
                tip_height: proof.tip_height,
            };
            return Ok(Some((proof, publication)));
        }
        let Some(archive) = &proofs.archive else {
            return Ok(None);
        };
        let Some(proof) = archive.inclusion(nullifier).await? else {
            return Ok(None);
        };
        if !proof.verify(nullifier) {
            return Err(Error::InvalidProof(
                "archive returned an invalid inclusion proof",
            ));
        }
        let publication = Publication {
            via: Source::Archive,
            height: proof.block.height,
            tip_height: proof.tip_height,
        };
        Ok(Some((proof, publication)))
    }

    /// The DA transaction carrying the sigil with `nullifier`, from the
    /// vRPC's index or the archive's. A link is a convenience, so a node
    /// that cannot answer — offline, or on a DA layer without
    /// transactions — leaves it unset rather than failing the flow.
    async fn locate_publication(proofs: &Proofs, nullifier: &Nullifier) -> Option<String> {
        if let Ok(Some(location)) = proofs.vrpc.publication(nullifier).await {
            return Some(location.txid);
        }
        let location = proofs.archive.as_ref()?.publication(nullifier).await;
        location.ok().flatten().map(|l| l.txid)
    }

    /// The DA transaction carrying the sender's sigil at `anchor`: the
    /// block that root came out of, when it carries exactly one
    /// publication. Best-effort like [`Self::locate_publication`].
    async fn locate_sender_publication(&self, anchor: &StateRoot) -> Option<String> {
        let proofs = self.proofs().ok()??;
        let block = match proofs.vrpc.publications_at(anchor).await {
            Ok(Some(block)) => Some(block),
            _ => proofs
                .archive
                .as_ref()?
                .publications_at(anchor)
                .await
                .ok()
                .flatten(),
        }?;
        match block.txids.as_slice() {
            [txid] => Some(txid.clone()),
            _ => None,
        }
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
    /// sender's account can prove its coin.
    pub async fn receive(&mut self, handoff: Handoff) -> Result<Received, Error> {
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
            return Err(Error::InvalidProof(
                "the sender's coin proof failed verification — not crediting",
            ));
        }
        let ledger_state = self.attest_anchor(&proof).await?;
        let tie = self.place_coin_time(&proof).await?;
        let amount = proof.coin.amount;
        self.wallet.receive_proof(&proof, &tie)?;
        let now = self.now();
        self.wallet.stamp_last_transfer(now);
        if let Some(txid) = self.locate_sender_publication(&proof.time()).await {
            self.wallet.link_last_transfer(txid);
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
        let tip = proofs.validator.attest(&probe.root).await?;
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
                vrpc: VrpcClient::with_transport(vrpc, transport.clone()),
                archive: network
                    .archive
                    .as_ref()
                    .map(|url| ArchiveClient::with_transport(url, transport.clone())),
                validator: ValidatorClient::with_transport(
                    validator_url,
                    validator,
                    transport.clone(),
                ),
            })),
            (None, None, None) => Ok(None),
            _ => Err(Error::MissingConfig(
                "vrpc, validator and validator_url must be configured together",
            )),
        }
    }

    async fn persist(&self) -> Result<(), Error> {
        Ok(self.storage.save(&self.wallet.to_keyfile()).await?)
    }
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
