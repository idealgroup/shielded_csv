//! `glass lightning`: Lightning paid for Glass coins.
//!
//! The Lightning payout service runs a Glass wallet of its own and an LND
//! node, and publishes one standing payment request, naming no amount, on
//! an address of that wallet. A wallet that wants sats paid over Lightning
//! pays that request as it pays anyone, through the service's courier, and
//! sends its payout instructions sealed with the coin as the coin's note
//! ([`Instructions`]): a withdrawal id of its own choosing, the Lightning
//! address or BOLT11 invoice, the amount, the Lightning network it took the
//! service to pay on, a signed request through the service's courier to
//! return the coin to, for an address the SHA-256 of the LNURL-pay
//! metadata it took, and a random salt. The standing request carries the
//! wallet's identity, so the coin pays the address those exact instructions
//! derive under it, which only they open: only such a coin is a payout
//! (checked against the wallet at startup, [`check_standing_request`]).
//! Before a coin arrives a wallet only reads the service's terms, an
//! address's terms and a routing fee quote, and nothing is kept by the
//! service. The wallet need not stay online after paying.
//!
//! Every coin is a record of its own, decided once on receipt:
//!
//! ```text
//! received ──(pays its withdrawal)──► paying ──► paid
//!     │                                  │
//!     └──(any other coin)────────────────┴──(window over)──► returning ──► refunded
//! ```
//!
//! A coin pays its withdrawal if it pays the address its instructions derive
//! and they are well formed and match it (the amount, within the service's
//! bounds; the service's Lightning network; an invoice of that network,
//! unexpired, naming that amount or none, and not already being paid; a
//! refund request through the service's courier, which is the only place a
//! refund is sent), it is the
//! first coin under its withdrawal id that stands, it fits under the
//! day's cap, of the coins that stand, and it was received within the
//! withdrawal window (`[bridge] opens` and `closes`, the bridge's own,
//! which `GET /status` reports), judged at the time the service's wallet
//! first verified it, logged before the wallet saves the coin and kept
//! across a restart. Any other coin is returned, with the
//! reason; a coin with no usable refund request is kept, for the operator.
//! A coin whose sigil the wallet drops as never to land is lost: it is not
//! paid or returned, an attempt already under way is still followed, it
//! counts toward no cap, and a later coin under the same withdrawal pays in
//! its place. Should the lost coin be found again after all, it is returned
//! once the other is paid or being paid: before any attempt is recorded,
//! under the same lock, the service checks that no other coin of the
//! withdrawal is paid or being paid.
//!
//! A coin that pays is paid over Lightning once the service holds it
//! preconfirmed (its handoff verified, with the receipt of the network's
//! publisher, which this demo's operator also runs): a pasted invoice as it
//! is, a Lightning address by asking its LNURL-pay service for a fresh
//! invoice of the amount on every attempt, only under metadata of the hash
//! the instructions name. Every attempt is logged before it is sent, with the
//! LND node and fee limit it is sent under; after a lost answer the payment
//! is looked up by its hash, on that node and under that limit, rather than
//! sent again, and a new invoice is fetched only once LND has said the last
//! one failed. An invoice LND already holds a payment of is never taken for
//! a new attempt. The payer's coin funds the recipient amount plus the
//! routing fee cap it approved ([`Instructions::fee_cap_sats`], quoted by
//! `POST /fee-quote`), and each attempt is sent under a fee limit of that
//! cap, at most the service's own: the service pays no routing fee of its
//! own, and unused whole sats of the cap go back after settlement. A coin
//! whose instructions carry no cap is sent with no routing fee allowance,
//! so it is paid only over a route that charges none. A
//! payment that keeps failing is tried again with growing gaps for the
//! policy's retry window, counted from when the coin was received, or until
//! a pasted invoice expires if that is sooner; then, once nothing is under
//! way or unknown, the coin is returned.
//!
//! A coin is returned only once it is credited (its sigil landed): never
//! from other coins, for one that may yet fail to land. The refunds due are
//! made together as one payment of the service's wallet, through the
//! courier, and a refund counts as made once its coin is handed over.
//!
//! What happened is appended to `wallet/payouts.jsonl` under the data
//! directory, and synced, before it takes effect; the log is replayed on
//! start, and a torn last record (a crash mid-append, with no newline) is
//! cut off before anything is appended. Its first line names its format
//! ([`LOG_FORMAT`]); a log of another, or a whole record that does not
//! parse, is refused and left for an operator. Before anything is sent or
//! refunded, the wallet is saved with the log's end ([`Checkpoint`]), and a
//! log that does not reach the point its wallet was last saved at is refused
//! too: an older copy would pay again what it no longer records. A restore is
//! the operator's to settle, not the service's to recover from: when its
//! files are behind what LND or the ledger shows happened (the wallet is an
//! older copy of its account, or LND holds a payout carrying this service's
//! tag, [`PAYOUT_RECORD`], that the log does not record), payouts and
//! refunds pause ([`Payouts::paused`]). The log is bound to the LND node it
//! pays through and to the Glass wallet whose coins it records (its account
//! identity), and refused with any other. The data directory stays locked while the service runs.
//!
//! ```text
//! GET /health                200, or 503 with the reason while payouts and refunds are held
//! GET /status                { network, min_sats, max_sats, fee_limit_sats, retry_secs, courier, request, opens?, closes?, paused? }
//! GET /address/{address}     { address, min_msat, max_msat, metadata }: a Lightning address's terms
//! POST /fee-quote            { to, sats } → { fee_cap_sats }: the routing fee cap to fund
//! GET /payouts/{withdrawal}  { id, state, amount, destination, invoice?, preimage?, fee_msat?, reason? }
//! ```
//!
//! The trust is the operator's: between the payment and the Lightning
//! payout or refund, the service holds the coins.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use async_trait::async_trait;
use axum::extract::{Path as RoutePath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use clap::Args;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore};

use glass_core::claim::withdrawal::{L1Network as LightningNetwork, WithdrawalWindow};
use glass_core::hash::{Digest, Untagged, hash};
use glass_core::lightning::parse_lightning_invoice;
use glass_core::parameters::{NetworkId, ProofSystem};
use glass_core::resource::id::Address;
use glass_core::resource::value::Value;
use glass_morps::network::NetworkProver;
use glass_node::config::{Config, LIGHTNING_ADDR, LightningSection};
use glass_node::lightning::{Listing, Lnd, LndConfig, Payment, base64_std};
use glass_node::lnurl::{self, AddressInvoice, Lnurl};
use glass_wallet::lightning::Instructions;
use glass_wallet::request::{Chain, PaymentRequest};
use glass_wallet::service::{Error, Origin, RatchetOutcome, Recipient};
use glass_wallet::{Direction, Network, Status, WalletService};

use crate::wallet::NetworkArgs;

mod book;
mod http;
mod pay;
mod quote;
mod receive;
mod refund;
#[cfg(test)]
mod tests;

pub use http::{router, run, serve};

#[derive(Args, Debug)]
pub struct LightningArgs {
    /// The shared `glass_coins.toml` config file: the service reads
    /// `[lightning]`, and its wallet the same as `glass wallet` does.
    #[arg(long)]
    config: Option<PathBuf>,
    #[command(flatten)]
    network: NetworkArgs,
    /// Go on with a payout log's look through LND's payments from LND's
    /// latest payment: the operator's word, when starting a fresh wallet and
    /// log over an LND that paid an earlier one's payouts, that those
    /// payouts are settled (API.md, Lightning payout service: Restores).
    /// Refused over a log that holds a coin.
    #[arg(long)]
    skip_lnd_history: bool,
}

/// The most payout attempts under way at once ([`Payouts::pay_out`]). Each
/// asks an address's service for an invoice and LND about its hashes, then
/// sends, so a backlog started all together (after a restart or a routing
/// outage, a day's coins can be thousands) would use up the outbound
/// connections and time out payouts that could have been made.
pub const PAYOUTS_AT_ONCE: usize = 16;

/// How often the service pulls its mailboxes and tries due payments.
pub const POLL: Duration = Duration::from_secs(2);
/// The first-hop custom record each payout carries: an odd type above 65535
/// (so a peer that does not know it ignores it), its value the coin's tag
/// (`pay::tag`). LND keeps it with the payment and lists it, which is how a
/// payout the log no longer records is noticed ([`Payouts::paused`]). It goes to
/// LND's peer on the first hop, which on a direct channel is the payee.
pub const PAYOUT_RECORD: u64 = 0x676c_6173;
/// Coins due back LND is asked about in one refund pass ([`Payouts::refund`]).
const REFUND_LOOKUPS: usize = 16;
/// Pages of LND's payment listing read per pass ([`Payouts::reconcile`]).
const RECONCILE_PAGES: usize = 20;
/// Most Lightning address lookups for `GET /address` at once: a public
/// route, kept apart from the payments the service is making.
pub const ADDRESS_LOOKUPS: usize = 8;
/// Least lifetime an invoice fetched for an attempt must have left.
const MIN_FETCHED_LIFETIME_SECS: u64 = 60;
/// How long a payment LND says it never saw is waited on before it counts
/// as failed: an answer lost on the way may still be arriving.
const MISSING_GRACE_SECS: u64 = 60;
/// The longest gap between two attempts at one payment.
const MAX_BACKOFF_SECS: u64 = 120;
/// Basename of the payout log, in the wallet's directory.
pub const LOG_FILE: &str = "payouts.jsonl";
/// The memo of the service's standing request.
const REQUEST_MEMO: &str = "Lightning payouts";
/// The issued index of the address the standing request is on.
const REQUEST_INDEX: u32 = 0;

/// What the service pays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub min_sats: u64,
    pub max_sats: u64,
    /// Most the coins received in one UTC day are paid out for in all.
    pub daily_sats: u64,
    /// How long a failing payment is retried before the coin goes back.
    pub retry_secs: u64,
    /// The days a coin received is paid out on: the bridge's withdrawal
    /// window (`[bridge] opens` and `closes`). A coin received outside it
    /// goes back; one received within it is paid, or goes back, as ever,
    /// however long that takes.
    pub window: WithdrawalWindow,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            min_sats: 100,
            max_sats: 20_000,
            daily_sats: 500_000,
            retry_secs: 600,
            window: WithdrawalWindow::default(),
        }
    }
}

/// The Lightning node that pays: LND, or a stand-in in tests.
#[async_trait]
pub trait Payments: Send + Sync {
    fn network(&self) -> LightningNetwork;
    /// The fee limit a new attempt is sent under.
    fn fee_limit_sats(&self) -> u64;
    /// The node's read-only graph estimate of the routing fee, in
    /// millisatoshis, for `amount` sats to arrive at the node `dest`; an
    /// error if it knows no route. Never sends a payment or a probe: the
    /// public `POST /fee-quote` asks it.
    async fn estimate_fee_msat(&self, _dest: &[u8; 33], _amount: u64) -> anyhow::Result<u64> {
        anyhow::bail!("Lightning route estimation unavailable")
    }
    /// The node's identity: an attempt is looked up only on the node it was
    /// sent from.
    fn node_id(&self) -> &str;
    /// Send `invoice` for `amount` sats. An error is an unknown outcome,
    /// never a failure: the payment is looked up by `hash` after it.
    async fn send(
        &self,
        invoice: &str,
        hash: &Digest,
        amount: u64,
        fee_limit_sats: u64,
        tag: &[u8],
    ) -> anyhow::Result<Payment>;
    /// The payment of `hash` this service sent, checked against its amount
    /// and fee limit. A failed payment of the hash for another amount (an
    /// earlier attempt at an invoice naming none) is not this one:
    /// [`Payment::Missing`], as LND has not seen this one yet.
    async fn lookup(
        &self,
        hash: &Digest,
        amount: u64,
        fee_limit_sats: u64,
    ) -> anyhow::Result<Payment>;
    /// Whether the node holds a payment of `hash`, paid or under way, of
    /// whatever amount: such an invoice is not free for a new payment.
    async fn holds(&self, hash: &Digest) -> anyhow::Result<bool>;
    /// The node's payments after `index`, up to `pages` pages, with the
    /// value of each one's [`PAYOUT_RECORD`].
    async fn payments_after(&self, index: u64, pages: usize) -> anyhow::Result<Listing>;
    /// The index of the node's latest payment.
    async fn last_payment_index(&self) -> anyhow::Result<u64>;
    /// The [`PAYOUT_RECORD`] of the node's payment of `hash`, if it holds one
    /// paid or under way carrying one.
    async fn record_of(&self, hash: &Digest) -> anyhow::Result<Option<String>>;
}

#[async_trait]
impl Payments for Lnd {
    fn network(&self) -> LightningNetwork {
        self.capability().network
    }
    fn fee_limit_sats(&self) -> u64 {
        self.capability().fee_limit_sats
    }
    async fn estimate_fee_msat(&self, dest: &[u8; 33], amount: u64) -> anyhow::Result<u64> {
        Lnd::estimate_fee_msat(self, dest, amount).await
    }
    fn node_id(&self) -> &str {
        Lnd::node_id(self)
    }
    async fn send(
        &self,
        invoice: &str,
        hash: &Digest,
        amount: u64,
        fee_limit_sats: u64,
        tag: &[u8],
    ) -> anyhow::Result<Payment> {
        Lnd::send_tagged(
            self,
            invoice,
            hash,
            amount,
            fee_limit_sats,
            Some((PAYOUT_RECORD, tag)),
        )
        .await
    }
    async fn lookup(
        &self,
        hash: &Digest,
        amount: u64,
        fee_limit_sats: u64,
    ) -> anyhow::Result<Payment> {
        Lnd::lookup(self, hash, amount, fee_limit_sats).await
    }
    async fn holds(&self, hash: &Digest) -> anyhow::Result<bool> {
        Lnd::holds(self, hash).await
    }
    async fn payments_after(&self, index: u64, pages: usize) -> anyhow::Result<Listing> {
        Lnd::payments_after(self, index, pages, PAYOUT_RECORD).await
    }
    async fn last_payment_index(&self) -> anyhow::Result<u64> {
        Lnd::last_payment_index(self).await
    }
    async fn record_of(&self, hash: &Digest) -> anyhow::Result<Option<String>> {
        Lnd::record_of(self, hash, PAYOUT_RECORD).await
    }
}

/// What a Lightning address's LNURL-pay service takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AddressTerms {
    /// The address, lower-cased.
    pub address: String,
    pub min_msat: u64,
    pub max_msat: u64,
    /// The service's metadata, verbatim.
    pub metadata: String,
}

/// Lightning addresses' services: LNURL-pay, or a stand-in in tests.
#[async_trait]
pub trait Addresses: Send + Sync {
    async fn terms(&self, address: &str) -> Result<AddressTerms, String>;
    /// A checked invoice of exactly `sats` from the address's service, with
    /// the metadata it was made under.
    async fn invoice(
        &self,
        address: &str,
        sats: u64,
        network: LightningNetwork,
        now: u64,
    ) -> Result<AddressInvoice, String>;
}

#[async_trait]
impl Addresses for Lnurl {
    async fn terms(&self, address: &str) -> Result<AddressTerms, String> {
        let pay = self.pay_request(address).await?;
        Ok(AddressTerms {
            address: pay.address,
            min_msat: pay.min_msat,
            max_msat: pay.max_msat,
            metadata: pay.metadata,
        })
    }
    async fn invoice(
        &self,
        address: &str,
        sats: u64,
        network: LightningNetwork,
        now: u64,
    ) -> Result<AddressInvoice, String> {
        self.invoice(address, sats, network, now, MIN_FETCHED_LIFETIME_SECS)
            .await
    }
}

/// Where a withdrawal pays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Destination {
    /// A Lightning address, asked for a fresh invoice on every attempt,
    /// paid only under the LNURL-pay metadata whose SHA-256 is
    /// `metadata_hash` (hex).
    Address {
        address: String,
        metadata_hash: String,
    },
    /// A pasted invoice, canonical, paid as it is.
    Invoice {
        invoice: String,
        payment_hash: String,
        expires_at: u64,
    },
}

/// The payout log's format, named by its first line ([`Entry::Format`]). A
/// log of any other is refused, and neither replayed nor set aside: it
/// records payouts, and one forgotten could be paid again, so an operator
/// settles it.
const LOG_FORMAT: u32 = 3;

/// One line of the payout log: its format, first, then each about one coin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Entry {
    /// The log's format, [`LOG_FORMAT`], the LND node it pays through
    /// (another node's history says nothing of its payouts, so the log is
    /// refused over one) and the account identity, in hex, of the Glass
    /// wallet whose coins it records (another wallet holds none of them, so
    /// the log is refused with one too, and with a header naming none): its
    /// first line, and only there.
    Format {
        version: u32,
        node: String,
        wallet: Option<String>,
    },
    /// LND's payments up to index `to` are looked through for payouts
    /// ([`Payouts::reconcile`]).
    Scanned { to: u64 },
    /// LND's payments up to index `to` are an earlier wallet's, settled: the
    /// look through LND goes on after them, and no payout seen up to there
    /// pauses the service. Logged on the operator's word
    /// ([`Payouts::skip_lnd_history`]), or when the service starts over a
    /// wallet made in place of one set aside, which took its log with it.
    Settled { to: u64 },
    /// Payouts and refunds paused, for `reason` ([`Payouts::paused`]): kept
    /// in the log, so a restart does not go on before the operator has
    /// settled it, and the evidence that paused it (a sigil a vRPC no longer
    /// serves, a payment LND was asked about once) need not be found again.
    Paused { at: u64, reason: String },
    /// A payment LND holds, paid or under way, carrying a payout tag
    /// ([`PAYOUT_RECORD`]): its tag, hash and invoice. One the log records as
    /// no attempt pauses the service ([`Payouts::paused`]).
    Seen {
        record: String,
        hash: String,
        invoice: String,
    },
    /// A coin first taken in, at `at`: when the service's wallet verified
    /// it, and the time the withdrawal window judges it at, however much
    /// later it is decided ([`Payouts::receive`]). Logged once per coin,
    /// before the wallet first saves it and so before its `received`; a
    /// coin whose save then failed may have this line alone.
    Arrived { coin: String, at: u64 },
    /// A coin received, held preconfirmed, with what its instructions say:
    /// its withdrawal, where it pays and where it goes back (none if they
    /// could not be read). With `returned`, it is paid back, for that
    /// reason, without any Lightning payment (kept, with no refund request).
    /// One per coin: a coin is decided once, when first seen.
    // Old binaries must refuse the new gross-amount records on replay.
    #[serde(rename = "received_with_fee_cap", alias = "received")]
    Received {
        #[serde(default)]
        fee_cap_sats: u64,
        coin: String,
        at: u64,
        amount: u64,
        network: LightningNetwork,
        withdrawal: Option<String>,
        destination: Option<Destination>,
        refund: Option<String>,
        returned: Option<String>,
    },
    /// A payment about to be sent: written before it is, with the node it
    /// is sent from and the fee limit it is sent under.
    Sending {
        coin: String,
        at: u64,
        invoice: String,
        hash: String,
        node: String,
        fee_limit_sats: u64,
    },
    /// The last attempt failed, by LND's word or its address service's.
    Failed {
        coin: String,
        at: u64,
        reason: String,
    },
    Paid {
        coin: String,
        at: u64,
        preimage: String,
        fee_msat: u64,
    },
    /// The coin's refund is about to be made as the wallet's payment
    /// `payment`.
    Refunding { coin: String, at: u64, payment: u64 },
    /// The refund named in the coin's last `refunding` was not made.
    Unrefunded { coin: String },
    /// The coin, which was to pay its withdrawal, is returned instead, for
    /// `reason`: another coin of the withdrawal was paid or is being paid.
    Returned {
        coin: String,
        at: u64,
        reason: String,
    },
}

#[derive(Debug, Clone)]
struct Attempt {
    /// The latest moment LND may have been handed it, which the grace for
    /// a lookup that finds no payment of it, or a failed one, runs from
    /// ([`MISSING_GRACE_SECS`]); not logged. Set just before this run sends
    /// it, past every check ([`Payouts::authorise`]); for an attempt this run
    /// did not send (logged before a restart, or stopped before its send),
    /// set when this run first looks it up, which is no earlier than
    /// anything an earlier run handed LND.
    submitted: Option<u64>,
    invoice: String,
    hash: Digest,
    node: String,
    fee_limit_sats: u64,
}

/// What [`Payouts::authorise`] judges: an act about to be handed over.
#[derive(Debug, Clone, Copy)]
enum Act<'a> {
    /// Coin `coin`'s payout of the invoice of payment hash `hash`, which
    /// runs out at `expires_at`; `held` if LND already holds a payment of
    /// it.
    Send {
        coin: &'a Digest,
        hash: &'a Digest,
        expires_at: u64,
        held: bool,
    },
    /// Coin `coin`'s refund, as the wallet's payment `payment` (judged only
    /// once logged); `credited` if the wallet's history holds the coin
    /// credited, and `asked` the number of its hashes LND was asked about
    /// before the refund and found none of its own, if it was.
    Refund {
        coin: &'a Digest,
        payment: u64,
        credited: bool,
        asked: Option<usize>,
    },
}

/// Why [`Payouts::authorise`] refused an act. Before the act is logged,
/// each says what to log, if anything; after, the act was never handed
/// over, and is undone whatever the refusal (a payout's attempt failed, a
/// refund recorded as not made), to be judged afresh next time.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Refusal {
    /// Not now, for this reason; nothing to log.
    Wait(String),
    /// The attempt fails, for this reason.
    Fail(String),
    /// The coin goes back without a Lightning payment, for this reason.
    Return(String),
}

impl Refusal {
    fn reason(self) -> String {
        match self {
            Self::Wait(reason) | Self::Fail(reason) | Self::Return(reason) => reason,
        }
    }
}

#[derive(Debug, Clone)]
struct Settled {
    hash: Digest,
    invoice: String,
    preimage: String,
    fee_msat: u64,
}

/// A coin received, and what became of it.
#[derive(Debug, Clone)]
struct Coin {
    fee_cap_sats: u64,
    coin: Digest,
    at: u64,
    amount: u64,
    network: LightningNetwork,
    /// The withdrawal its instructions name, if they could be read.
    withdrawal: Option<String>,
    destination: Option<Destination>,
    /// Where it goes back; `None` keeps it, for the operator.
    refund: Option<PaymentRequest>,
    /// Why it is returned without a Lightning payment; `None` while it pays
    /// its withdrawal.
    returned: Option<String>,
    /// The attempt sent, or about to be, whose outcome is not known.
    sending: Option<Attempt>,
    failures: u32,
    last_failure: Option<(u64, String)>,
    paid: Option<Settled>,
    /// The wallet's payment the refund is being made, or was made, as.
    refund_payment: Option<u64>,
    /// The refund's coin is handed to the courier (not logged: read off the
    /// wallet's history).
    refunded: bool,
    /// An attempt is running (not logged).
    busy: bool,
}

/// Every coin, and the log they are kept in.
struct Book {
    coins: Vec<Coin>,
    by_coin: HashMap<Digest, usize>,
    /// Each withdrawal's coins, in the order received.
    by_withdrawal: HashMap<String, Vec<usize>>,
    file: Option<File>,
    write_failed: bool,
    chain: Chain,
    network: NetworkId,
    /// How far the log goes: its lines, and the hash chain over them.
    at: Checkpoint,
    /// How far LND's payments are looked through: `None` until a pass has
    /// read some ([`Payouts::reconcile`]), when it starts at the first.
    scanned: Option<u64>,
    /// Whether this run's last pass read LND's listing to its end (not
    /// logged): no attempt or refund is made otherwise, as a payout the log
    /// does not record may be in the part not read.
    caught_up: bool,
    /// The payout-tagged payments LND holds, paid or under way, by tag: hash
    /// and invoice.
    seen: HashMap<String, Vec<(Digest, String)>>,
    /// Every hash a coin was attempted at, whatever became of the attempt,
    /// by the coin's tag: kept as attempts are applied, so a check is no
    /// pass over the log ([`Book::attempted`]).
    attempts: HashMap<String, Vec<Digest>>,
    /// The payments `seen` holds that no attempt of the coin their tag
    /// names accounts for, by tag and hash: kept as payments are seen and
    /// attempts made ([`Book::unaccounted`]).
    unaccounted: BTreeSet<(String, Digest)>,
    /// The coin each payment hash is spoken for by: the one with an attempt
    /// at it under way, or paid on it. Kept as attempts are applied (a
    /// failed one frees its hash), so no new attempt reads the invoices of
    /// the payouts before it ([`Book::payer`]).
    payers: HashMap<Digest, Digest>,
    /// Why the service is paused, as the log first recorded it.
    paused: Option<String>,
    /// When each coin was first taken in ([`Entry::Arrived`]).
    arrived: HashMap<Digest, u64>,
}

/// A point in the payout log: how many lines it has, and the hash chained
/// over them, each line's bytes hashed onto the hash before it. The wallet
/// keeps the last one it was saved at ([`Payouts::checkpoint`]), before
/// anything is paid on what the log records: a log that does not reach it
/// (an older copy restored, another service's) would pay again what it no
/// longer records, so it is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Checkpoint {
    lines: u64,
    head: Digest,
}

/// What the service keeps in its wallet's application data: the payout
/// log's checkpoint, `{ "payout_log": { "lines", "head" } }`.
#[derive(Serialize, Deserialize)]
struct WalletMark {
    payout_log: MarkedCheckpoint,
}

#[derive(Serialize, Deserialize)]
struct MarkedCheckpoint {
    lines: u64,
    head: String,
}

fn digest(text: &str) -> anyhow::Result<Digest> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(text, &mut bytes).context("not 32 hex bytes")?;
    Ok(bytes)
}

/// Where a withdrawal stands, as `GET /payouts/{withdrawal}` tells it: by
/// the coin that pays it, or else its first coin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PayoutStatus {
    /// The withdrawal.
    pub id: String,
    /// `sending`, `paid`, `refunding` (once its coin can go back: credited
    /// and due back, or its refund being made; one due back still pending
    /// stays `sending`), `refunded`, `lost` (its coin never landed) or
    /// `kept` (it cannot be returned: the operator's).
    pub state: &'static str,
    pub amount: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<Destination>,
    /// When paid: the invoice paid, its preimage and the routing fee.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invoice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preimage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_msat: Option<u64>,
    /// Why the coin is being returned without a Lightning payment, or why
    /// the last attempt failed, while it is not paid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What `GET /status` tells.
#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opens_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_sats: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_sats: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_id: Option<String>,
    /// The Bitcoin network Lightning is paid on.
    pub network: LightningNetwork,
    pub min_sats: u64,
    pub max_sats: u64,
    pub fee_limit_sats: u64,
    pub retry_secs: u64,
    /// The courier the standing request names, which refund requests must
    /// name too.
    pub courier: String,
    /// The standing payment request every Lightning payment pays.
    pub request: String,
    /// The first day a coin received is paid out (`YYYY-MM-DD`, UTC), when
    /// there is one: one received before goes back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opens: Option<String>,
    /// The last day a coin received is paid out (`YYYY-MM-DD`, UTC,
    /// inclusive), when there is one: one received after goes back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closes: Option<String>,
    /// Why payouts and refunds are paused, if they are
    /// ([`Payouts::paused`]): a wallet pays no new Lightning payment through
    /// a paused service.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<String>,
}

/// Why a lookup was not answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The address's own answer, for the user.
    Terms(String),
    /// Too many lookups at once; try later.
    Busy,
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// The Lightning payout service.
pub struct Payouts {
    provider: Option<glass_node::provider::Provider>,
    wallet: Mutex<WalletService<NetworkProver>>,
    /// Shared with the wallet's receipt hook, which logs each coin's
    /// arrival before the wallet saves it ([`Entry::Arrived`]).
    book: Arc<std::sync::Mutex<Book>>,
    payments: Arc<dyn Payments>,
    addresses: Arc<dyn Addresses>,
    policy: Policy,
    courier: String,
    /// The standing request, encoded.
    request: String,
    chain: Chain,
    network_id: NetworkId,
    /// Shared with the wallet's receipt hook, which reads it as each coin
    /// is verified ([`Self::with_clock`] sets it for both).
    clock: Arc<std::sync::RwLock<Clock>>,
    /// The coins the wallet holds, pending or credited, as of the last pull:
    /// one it dropped (its sigil can no longer land) is lost.
    present: std::sync::Mutex<HashSet<Digest>>,
    /// The coins of `present` that are credited (their sigils landed), as of
    /// the same pull: only these can go back ([`Self::refund`]), so only
    /// these are reported `refunding` before a refund is made of them.
    credited: std::sync::Mutex<HashSet<Digest>>,
    /// Lookups of `GET /address` under way.
    lookups: Semaphore,
    /// Whether the wallet is an older copy of its account, as the last pass
    /// that could tell asked ([`Payouts::reconcile`]); `None` while it cannot
    /// be told (not asked yet, the ledger out of reach, or the wallet's own
    /// sigil pending since it started).
    stale: std::sync::Mutex<Option<bool>>,
    /// Where the next refund pass's LND lookups start among the coins due
    /// back, so a coin LND cannot be asked about does not keep later ones
    /// waiting.
    refund_from: std::sync::Mutex<usize>,
    /// Where the next pass starts among the coins an attempt is due for
    /// ([`Self::pay_out`]), so the ones a pass had no room for come first
    /// in the next.
    pay_from: std::sync::Mutex<usize>,
    /// The pause last reported, so it is printed once.
    reported: std::sync::Mutex<Option<String>>,
    /// The data directory's lock, held while the service runs, so that no
    /// other start can set its wallet aside under it.
    _dir_lock: Option<File>,
}

impl Payouts {
    /// The service over `wallet`, logging to `log` (in memory if `None`).
    /// Its standing request is on the wallet's first address, through the
    /// wallet's courier, and carries the wallet's identity: that address's
    /// mailbox takes note-derived coins (a wallet whose first address does
    /// not yet is opted in, saved before the request is signed), so a coin
    /// paid to it with payout instructions pays the address they derive.
    /// The request is checked against the wallet before the service starts
    /// ([`check_standing_request`]).
    pub async fn new(
        wallet: WalletService<NetworkProver>,
        log: Option<&Path>,
        payments: Arc<dyn Payments>,
        addresses: Arc<dyn Addresses>,
        policy: Policy,
    ) -> anyhow::Result<Self> {
        Self::build(wallet, log, payments, addresses, policy, None).await
    }

    /// [`Self::new`], over the wallet in `data_dir` ([`crate::own_wallet`]),
    /// made if need be, with its payout log beside its keyfile, the data
    /// directory locked while the service runs. A wallet set aside there
    /// (an older keyfile format, or another network) takes its log with it,
    /// and the wallet made in its place starts a new log at LND's latest
    /// payment: the payouts LND made before are the earlier wallet's, whose
    /// coins' refunds are the operator's to make. The setting aside is
    /// recorded in the data directory until the new log's cursor is written
    /// ([`crate::own_wallet::open_recording_set_aside`]), so a start stopped
    /// in between (LND unreachable, say) leaves the next start to write it.
    pub async fn open_in(
        network: Network,
        prover: NetworkProver,
        data_dir: &Path,
        payments: Arc<dyn Payments>,
        addresses: Arc<dyn Addresses>,
        policy: Policy,
    ) -> anyhow::Result<Self> {
        let own =
            crate::own_wallet::open_recording_set_aside(network, prover, data_dir, "lightning")
                .await?;
        let set_aside = own
            .set_aside
            .as_deref()
            .zip(own.set_aside_record.as_deref());
        let mut payouts = Self::build(
            own.wallet,
            Some(&own.dir.join(LOG_FILE)),
            payments,
            addresses,
            policy,
            set_aside,
        )
        .await?;
        payouts._dir_lock = Some(own.dir_lock);
        Ok(payouts)
    }

    /// [`Self::new`]; with `set_aside`, where the wallet before this one was
    /// set aside, with its log, and the record of that setting aside, so the
    /// new log starts at LND's latest payment ([`Entry::Settled`]) and the
    /// record is then removed.
    async fn build(
        mut wallet: WalletService<NetworkProver>,
        log: Option<&Path>,
        payments: Arc<dyn Payments>,
        addresses: Arc<dyn Addresses>,
        policy: Policy,
        set_aside: Option<(&Path, &Path)>,
    ) -> anyhow::Result<Self> {
        let network = wallet.network();
        let courier = network
            .courier
            .clone()
            .context("the Lightning payout service takes payments through a courier: set [lightning] courier")?;
        let chain = network.chain;
        let network_id = network.id();
        anyhow::ensure!(
            policy.min_sats >= 1 && policy.min_sats <= policy.max_sats,
            "[lightning] min_sats must be at least 1 and at most max_sats"
        );
        // A wallet that has been paid, over a log with nothing in it, is a
        // wallet restored without its log, or a log lost: the coins it holds
        // would be taken for new ones, and one already paid out paid again.
        if let Some(path) = log
            && std::fs::metadata(path).map_or(true, |m| m.len() == 0)
            && !held(&wallet).is_empty()
        {
            anyhow::bail!(
                "the Lightning payout service's wallet holds coins it was paid, but {} is \
                 missing or empty: restore the payout log, which records what was paid, or \
                 settle those coins with LND by hand before starting over with a new wallet",
                path.display()
            );
        }
        let expected = match wallet.app_data() {
            [] => None,
            data => Some(
                serde_json::from_slice::<WalletMark>(data)
                    .ok()
                    .and_then(|mark| mark.checkpoint().ok())
                    .context(
                        "the service wallet's application data is not the payout log's checkpoint",
                    )?,
            ),
        };
        // Opened, and refused if it is another wallet's or node's, before
        // the standing request is signed: nothing is advertised over a log
        // the service does not go on with.
        let mut book = Book::open(
            log,
            chain,
            network_id,
            expected,
            payments.node_id(),
            &wallet.wallet().identity(),
        )?;
        // The wallet set aside took its log with it, and the payouts LND made
        // before are its own: the new log, which holds no attempt of them,
        // would pause on them for good. The record of the setting aside is
        // removed only once the cursor is in the log, so a start stopped
        // before (LND unreachable, say) leaves the next start to write it. A
        // log with a cursor already took it (a start stopped before the
        // record was removed); one that holds a coin is no log just begun.
        if let Some((aside, record)) = set_aside {
            if book.scanned.is_none() {
                anyhow::ensure!(
                    book.coins.is_empty(),
                    "a payout log beside a wallet just made already records payouts"
                );
                let to = payments.last_payment_index().await.context(
                    "asking LND's latest payment, where the log of a wallet made in place of one \
                     set aside starts",
                )?;
                book.record(Entry::Settled { to })?;
                println!(
                    "lightning: the payout wallet and its log were set aside in {}: LND's \
                     payments up to {to} are that wallet's, and the new log looks through LND's \
                     payments after them",
                    aside.display()
                );
            }
            // Left behind, it is removed by the next start, which finds the
            // cursor written.
            if let Err(e) = crate::own_wallet::set_aside_settled(record) {
                eprintln!("lightning: {e:#}");
            }
        }
        wallet
            .accept_noted_at(REQUEST_INDEX)
            .await
            .context("letting the standing request's address take note-derived coins")?;
        let request = wallet
            .noted_request_at(REQUEST_INDEX, None, Some(REQUEST_MEMO.into()))
            .context("signing the standing request")?
            .encode()
            .context("encoding the standing request")?;
        check_standing_request(wallet.wallet(), &request, chain, network_id)?;
        let present = held(&wallet);
        let landed = credited(&wallet);
        // Each coin timed once verified, and its time logged before the
        // wallet first saves it: a pending coin kept, or one handed over
        // whole credited. A coin whose time cannot be logged is not taken.
        let clock: Arc<std::sync::RwLock<Clock>> = Arc::new(std::sync::RwLock::new(Arc::new(now)));
        let book = Arc::new(std::sync::Mutex::new(book));
        {
            let (clock, book) = (clock.clone(), book.clone());
            wallet.before_receipt_saved(Box::new(move |coin| {
                let at = (clock.read().unwrap())();
                receive::arrive(&mut book.lock().unwrap(), *coin, at).map_err(Into::into)
            }));
        }
        Ok(Self {
            provider: None,
            wallet: Mutex::new(wallet),
            book,
            payments,
            addresses,
            policy,
            courier,
            request,
            chain,
            network_id,
            clock,
            present: std::sync::Mutex::new(present),
            credited: std::sync::Mutex::new(landed),
            lookups: Semaphore::new(ADDRESS_LOOKUPS),
            stale: std::sync::Mutex::new(None),
            refund_from: std::sync::Mutex::new(0),
            pay_from: std::sync::Mutex::new(0),
            reported: std::sync::Mutex::new(None),
            _dir_lock: None,
        })
    }

    /// Use `clock` for Unix seconds instead of the system's.
    pub fn with_clock(self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        *self.clock.write().unwrap() = Arc::new(clock);
        self
    }

    /// Open `[lightning]`: its wallet in `data_dir`, made if need be, and its
    /// LND node. `[lightning] courier`, when set, is the wallet's courier:
    /// the one its standing request names, its refunds are delivered
    /// through and its mailboxes are pulled at.
    pub async fn open(mut network: Network, file: &Config) -> anyhow::Result<Self> {
        let section = &file.lightning;
        let lightning = lightning_network(section)?;
        if section.provider.is_some() {
            anyhow::ensure!(
                matches!(network.consensus.proof_system, ProofSystem::Morps(_)),
                "mainnet Lightning payouts require MORPS (set the top-level morps_key)"
            );
        }
        let prover = NetworkProver::new(&network.consensus, file.morps_keys()?.as_deref())
            .context("loading the Lightning wallet's proof backend")?;
        let lnd = lnd_config(section)?;
        let window = file.bridge.window()?;
        if let Some(provider) = &section.provider {
            let courier = section
                .courier
                .as_ref()
                .or(network.courier.as_ref())
                .context("provider needs a courier")?;
            let origin = courier
                .strip_suffix("/courier")
                .context("provider needs the wallet courier")?;
            provider.validate(
                &network.id().to_string(),
                window,
                110,
                origin,
                &network.consensus,
                &prover,
            )?;
            anyhow::ensure!(
                lightning == LightningNetwork::Bitcoin
                    && network.chain == Chain::Main
                    && network.validator.is_some()
                    && !network.unbound_for_testing
                    && network.consensus.sequencing
                        == glass_core::parameters::Sequencing::Validator
                    && network.withdraw.as_deref() == Some(&format!("{origin}/bridge"))
                    && section
                        .addr
                        .as_deref()
                        .and_then(|s| s.parse::<std::net::SocketAddr>().ok())
                        .is_some_and(|a| a.ip().is_loopback())
                    && section.data_dir.is_some()
                    && lnd.tls_cert.is_some()
                    && lnd.endpoint == "https://127.0.0.1:8080"
                    && lnd.fee_limit_sats == 10
                    && section.min_sats.unwrap_or(100) == 100
                    && section.max_sats.unwrap_or(20000) == 20000
                    && section.daily_sats.unwrap_or(500000) == 500000
                    && section.retry_secs.unwrap_or(600) == 600,
                "invalid mainnet Lightning endpoints, network or limits"
            );
            if let Some(target) = &provider.rehearsal_target {
                anyhow::ensure!(
                    target.len() == 64
                        && target
                            .bytes()
                            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                    "expected BOLT11 payment hash"
                );
            }
        }
        // On Mutinynet the BOLT11 prefix is Signet's, so LND's tip is also
        // checked against the DA backend's chain.
        let chain = match (file.da.as_deref(), lightning) {
            (Some("mutinynet"), LightningNetwork::Signet) => {
                Some(glass_node::da::network::BitcoinNetwork::mutinynet_esplora()?)
            }
            _ => None,
        };
        let lnd = Lnd::connect(&lnd, lightning, chain.as_ref())
            .await
            .context("connecting the Lightning payout service's Lightning node")?;
        // The wallet is told current only on a proof that its next key is
        // unspent since its anchor, which a vRPC can tile for its retention
        // alone: an archive tiles the rest, so a wallet whose last payment is
        // older is proven current rather than held for good.
        anyhow::ensure!(
            network.archive.is_some(),
            "the Lightning payout service needs an archive ([archive], or [wallet] archive), to \
             prove its wallet current whatever the age of its last payment"
        );
        // Each payout is tagged with a first-hop custom record, which is how
        // one is found again after the log lost its record of it.
        anyhow::ensure!(
            lnd.carries_payment_records(),
            "the Lightning payout service needs LND 0.18.4 or later, which keeps a payment's \
             first-hop custom records"
        );
        let data_dir = section
            .data_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(".data/lightning"));
        if let Some(courier) = &section.courier {
            network.courier = Some(courier.clone());
        }
        let defaults = Policy::default();
        let policy = Policy {
            min_sats: section.min_sats.unwrap_or(defaults.min_sats),
            max_sats: section.max_sats.unwrap_or(defaults.max_sats),
            daily_sats: section.daily_sats.unwrap_or(defaults.daily_sats),
            retry_secs: section.retry_secs.unwrap_or(defaults.retry_secs),
            // The bridge's window: the two ways to withdraw open and close
            // together.
            window,
        };
        if let Some(provider) = &section.provider {
            anyhow::ensure!(
                !data_dir.join("lightning.set-aside").try_exists()?,
                "reconcile prior Lightning wallet state before starting"
            );
            provider.bind(
                &data_dir,
                &format!("lightning:{}:{:?}", lnd.node_id(), policy.window.closes()),
                &["wallet/wallet.bin", "wallet/payouts.jsonl"],
            )?;
        }
        let mut instance = Self::open_in(
            network,
            prover,
            &data_dir,
            Arc::new(lnd),
            Arc::new(Lnurl::new()),
            policy,
        )
        .await?;
        instance.provider = section.provider.clone();
        if let Some(provider) = &instance.provider {
            let book = instance.book.lock().unwrap();
            anyhow::ensure!(
                book.reserved() <= u128::from(provider.budget_sats)
                    && book
                        .coins
                        .iter()
                        .filter(|c| c.pays())
                        .all(|c| provider_destination(provider, c.destination.as_ref())),
                "payout log exceeds provider authority"
            );
        }
        Ok(instance)
    }

    fn now(&self) -> u64 {
        (self.clock.read().unwrap())()
    }

    pub fn status(&self) -> ServiceStatus {
        let p = self.provider.as_ref();
        let exhausted = p.is_some_and(|p| {
            self.book.lock().unwrap().reserved() + u128::from(self.policy.min_sats)
                > u128::from(p.budget_sats)
        });
        ServiceStatus {
            opens_at: p.map(|p| p.opens_at.clone()),
            budget_sats: p.map(|p| p.budget_sats),
            network_id: p.map(|p| p.network_id.clone()),
            daily_sats: p.map(|_| self.policy.daily_sats),
            network: self.payments.network(),
            min_sats: self.policy.min_sats,
            max_sats: self.policy.max_sats,
            fee_limit_sats: self.payments.fee_limit_sats(),
            retry_secs: self.policy.retry_secs,
            courier: self.courier.clone(),
            request: self.request.clone(),
            opens: self.policy.window.opens(),
            closes: self.policy.window.closes(),
            paused: self
                .discovery_hold()
                .or_else(|| exhausted.then(|| "lifetime budget reserved".into())),
        }
    }

    pub fn healthy(&self) -> bool {
        !self.book.lock().unwrap().write_failed
    }

    /// Why payouts and refunds are paused, if they are: the service's files
    /// are older than what LND or the ledger shows happened. Restoring the
    /// service's state is an operator's event, not one the service recovers
    /// from by itself (API.md, Lightning payout service: Restores): it pays
    /// and returns nothing until the operator has settled it.
    ///
    /// - The wallet is an older copy of its account: the ledger holds a sigil
    ///   under its next key (a refund made after the copy was taken).
    /// - LND holds a payout carrying this service's tag, paid or under way,
    ///   that the log records as no attempt (one made after the copy of the
    ///   log was taken).
    pub fn paused(&self) -> Option<String> {
        self.paused_locked(&self.book.lock().unwrap())
    }

    fn paused_locked(&self, book: &Book) -> Option<String> {
        if *self.stale.lock().unwrap() == Some(true) {
            return Some(
                "the service's wallet is an older copy of its account: the ledger holds a sigil \
                 under its next key"
                    .into(),
            );
        }
        if let Some(paused) = &book.paused {
            return Some(paused.clone());
        }
        book.unaccounted().map(|hash| {
            format!(
                "LND holds payout {} carrying this service's tag, which the payout log does not \
                 record as an attempt of the coin the tag names",
                hex::encode(hash)
            )
        })
    }

    /// Why no new attempt or refund may be made now, if not: a pause
    /// ([`Self::paused`]), or what is not known yet: whether the wallet is
    /// current (asked each pass that can tell),
    /// and whether the last pass read LND's payments to their end. `/status`
    /// and `/health` say it, so a wallet pays nothing new meanwhile.
    pub fn hold(&self) -> Option<String> {
        self.hold_locked(&self.book.lock().unwrap())
    }

    // An empty, scheduled provider can report its standing request before
    // genesis. This affects discovery only. The send and refund paths always
    // require the full wallet freshness proof, even before opening.
    fn discovery_hold(&self) -> Option<String> {
        let book = self.book.lock().unwrap();
        let unknown = self.stale.lock().unwrap().is_none();
        if let Some(provider) = &self.provider
            && matches!(
                provider.check(self.policy.window, self.now()),
                Err(glass_core::claim::withdrawal::WindowShut::NotYetOpen { .. })
            )
            && book.coins.is_empty()
            && book.arrived.is_empty()
            && book.caught_up
            && !book.write_failed
            && unknown
        {
            return self.paused_locked(&book);
        }
        self.hold_locked(&book)
    }

    /// [`Self::hold`], with the book held: asked again under the lock a new
    /// attempt or refund is recorded under, so a pause found meanwhile
    /// stops it.
    fn hold_locked(&self, book: &Book) -> Option<String> {
        if let Some(paused) = self.paused_locked(book) {
            return Some(paused);
        }
        if book.write_failed {
            return Some("the payout log could not be written".into());
        }
        if self.stale.lock().unwrap().is_none() {
            return Some("not yet known whether the service's wallet is current".into());
        }
        if !book.caught_up {
            return Some("LND's payments are not yet looked through".into());
        }
        None
    }

    pub(super) fn may_act(&self) -> bool {
        self.hold().is_none()
    }

    /// Whether `act` may go ahead now, judged on the book and `present` (the
    /// coins the wallet holds), under the locks they are held by: the one
    /// judgement of what the log lets a payout send or a refund do, made
    /// when the coins are chosen, again under the lock their entry is
    /// recorded under, and last at the submission boundary, `logged` (its
    /// `sending` or `refunding` entry recorded), after the wallet was saved
    /// at the log's new end ([`Self::checkpoint`]) and just before the call
    /// that hands it over: LND's send, or the wallet's refund payment. That
    /// save waits for the wallet, which other loops hold across their own
    /// network calls, so anything may have changed meanwhile; every
    /// condition lives here, so none can be asked before the save and
    /// forgotten after it. What LND said before the first judgement (that
    /// it holds a payment of the invoice, `held`; how many of a coin's
    /// hashes it was asked about before its refund, `asked`) comes in with
    /// `act`; those answers are not asked again, as a payment LND holds
    /// stays held, and one found carrying a coin's tag paused the service.
    ///
    /// What remains after the last judgement is the window between it and
    /// LND, or the wallet, taking the call: no lock spans it, as both calls
    /// are awaited. The book's lock is let go at the judgement; the wallet's
    /// is held through a refund payment, and through a payout's judgement up
    /// to its send, then let go so that sends, which LND may take half a
    /// minute to answer, hold up no other loop. In that window a pass
    /// through LND's payments, or another coin's attempt looking up its own
    /// hashes, can record a pause, or a pull drop a coin about to be paid
    /// (whether the wallet is current is told only with the wallet held,
    /// [`Self::reconcile`]). Neither is undone by the call going ahead, and
    /// neither makes it pay twice: the act was logged, and the wallet saved,
    /// before the judgement, so a payout sent is one of the log's attempts,
    /// looked up by its hash and tag and never sent again, its coin never
    /// refunded while it is under way, whatever became of the coin; and a
    /// refund made is the wallet's payment the log names, checked against
    /// the wallet's history ([`Self::check_refunds`]). A pause stands, and
    /// stops every act after it, for the operator to settle with a log that
    /// records the one made. A payout sent for a coin dropped meanwhile is
    /// the loss a payout on preconfirmation always risks: the coin could as
    /// well be dropped just after LND took the payment.
    fn authorise(
        &self,
        book: &Book,
        present: &HashSet<Digest>,
        act: &Act,
        logged: bool,
        now: u64,
    ) -> Result<(), Refusal> {
        let retry = self.policy.retry_secs;
        match *act {
            Act::Send {
                coin,
                hash,
                expires_at,
                held,
            } => {
                let wait = |why: &str| Err(Refusal::Wait(why.to_owned()));
                let Some(record) = book.coin(coin) else {
                    return wait("the coin is not in the payout log");
                };
                let ours = record.sending.as_ref().map(|attempt| attempt.hash);
                if !record.pays() || record.paid.is_some() || ours != logged.then_some(*hash) {
                    return wait("the coin is no longer paid by this attempt");
                }
                if !present.contains(coin) {
                    return wait("the coin's sigil can no longer land, so it pays nothing");
                }
                if now >= record.deadline(retry) {
                    return wait("the payout retry window closed before the service could send it");
                }
                // One coin pays a withdrawal: a coin of it lost and found
                // again (its sigil landed after all) may have been replaced
                // by one that paid, or is paying, since this coin was
                // received.
                let replaced = record.withdrawal.as_deref().is_some_and(|withdrawal| {
                    book.withdrawal(withdrawal).any(|other| {
                        other.coin != *coin
                            && other.pays()
                            && (other.paid.is_some() || other.sending.is_some())
                    })
                });
                if replaced {
                    return Err(Refusal::Return(
                        "another coin was paid for this withdrawal".into(),
                    ));
                }
                if let Some(p) = &self.provider {
                    if p.rehearsal_target
                        .as_ref()
                        .is_some_and(|target| *target != hex::encode(hash))
                        || book.reserved() > u128::from(p.budget_sats)
                        || !provider_destination(p, record.destination.as_ref())
                    {
                        return wait("outside mainnet payout authority");
                    }
                    // Do not pay a mainnet invoice on a pending handoff.
                    if !self.credited.lock().unwrap().contains(coin) {
                        return wait("waiting for a credited mainnet coin");
                    }
                }
                if book.paid_on(record.at, present) > u128::from(self.policy.daily_sats) {
                    return Err(Refusal::Return(
                        "the Lightning payout service had paid all it pays that day".into(),
                    ));
                }
                if let Some(reason) = self.hold_locked(book) {
                    return Err(Refusal::Wait(format!(
                        "payouts were held before the service could send it: {reason}"
                    )));
                }
                // Sent as it is, an expired invoice could only fail, and a
                // refusal before LND makes it a payment is an unknown
                // outcome, found missing only after the grace; failed here,
                // never sent, the next attempt fetches a fresh one.
                if now >= expires_at {
                    return Err(Refusal::Fail(
                        "the Lightning invoice expired before the service could send it".into(),
                    ));
                }
                // One payment per hash, whichever coin it is for: paid by
                // another coin's attempt, which the log records, or held by
                // LND outside the service (a payment of the invoice made
                // otherwise, or an address handing an invoice out twice;
                // one of this service's the log does not record has paused
                // it).
                let reused = book.payer(hash).is_some_and(|other| other != *coin);
                if held || reused {
                    return Err(Refusal::Fail(
                        "the Lightning invoice was already paid".into(),
                    ));
                }
                Ok(())
            }
            Act::Refund {
                coin,
                payment,
                credited,
                asked,
            } => {
                let wait = |why: String| Err(Refusal::Wait(why));
                let Some(record) = book.coin(coin) else {
                    return wait("the coin is not in the payout log".into());
                };
                // Only a coin credited (its sigil landed) goes back: one
                // held pending may yet never land, and its refund must not
                // be paid from other coins.
                if !credited {
                    return wait("the coin is not credited".into());
                }
                if !record.refund_due_as(now, retry, logged.then_some(payment)) {
                    return wait("the coin is no longer due back".into());
                }
                // Cleared on the hashes it holds now: one attempted since
                // was not asked about.
                if asked != Some(book.refund_lookups(record).len()) {
                    return wait(
                        "LND was not asked about every hash the coin was attempted at".into(),
                    );
                }
                // A refund on top of a payout the log no longer records
                // would pay twice.
                if let Some(reason) = self.hold_locked(book) {
                    return wait(format!(
                        "refunds were held before the service could make them: {reason}"
                    ));
                }
                Ok(())
            }
        }
    }

    /// Pause payouts and refunds for `reason`, in the log, unless already
    /// paused: from then on only the operator settles it.
    pub(super) fn pause(&self, reason: String) {
        let mut book = self.book.lock().unwrap();
        if book.paused.is_none() {
            let at = self.now();
            if let Err(e) = book.record(Entry::Paused { at, reason }) {
                eprintln!("lightning: could not log a pause: {e}");
            }
        }
    }

    /// Pause because LND holds a payment of `hash` carrying coin `coin`'s
    /// tag, where the log records the coin's attempt at it as failed.
    pub(super) fn contradict(&self, coin: &str, hash: &Digest) {
        self.pause(format!(
            "LND holds payout {} of coin {coin}, which the payout log records as failed",
            hex::encode(hash)
        ));
    }

    /// Go on with the log's look through LND's payments from LND's latest
    /// payment (`--skip-lnd-history`): the operator's word that the payouts
    /// LND made before are settled, an earlier wallet's, so that none of
    /// them pauses the service ([`Entry::Settled`]). Only a log that holds
    /// no coin: it may have looked already, and be paused on those payouts
    /// alone, which no attempt of it can account for. A log that holds a
    /// coin may have paid one of them, and a pause it logged (the wallet
    /// an older copy of its account) stands either way.
    pub async fn skip_lnd_history(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.book.lock().unwrap().coins.is_empty(),
            "--skip-lnd-history goes on with a payout log only while it holds no coin: this one \
             holds coins, and may have paid the payouts LND holds"
        );
        let to = self.payments.last_payment_index().await?;
        let mut book = self.book.lock().unwrap();
        // Checked again under the lock it is recorded under.
        anyhow::ensure!(
            book.coins.is_empty(),
            "--skip-lnd-history goes on with a payout log only while it holds no coin"
        );
        book.record(Entry::Settled { to })?;
        println!("lightning: LND's payments up to {to} taken as settled by the operator");
        Ok(())
    }

    /// A Lightning address's terms, for a wallet to check before it pays:
    /// at most [`ADDRESS_LOOKUPS`] at once, so a flood of them holds up no
    /// payment.
    pub async fn address_terms(&self, address: &str) -> Result<AddressTerms, Refused> {
        let _lookup = self.lookups.try_acquire().map_err(|_| Refused::Busy)?;
        self.addresses.terms(address).await.map_err(Refused::Terms)
    }

    /// Where withdrawal `id` stands: as the coin that pays it does, or else
    /// its first coin.
    pub fn payout(&self, id: &str) -> Option<PayoutStatus> {
        let now = self.now();
        let book = self.book.lock().unwrap();
        let present = self.present.lock().unwrap();
        let credited = self.credited.lock().unwrap();
        let coins: Vec<&Coin> = book.withdrawal(id).collect();
        let coin = coins
            .iter()
            .find(|coin| coin.paid.is_some())
            .or_else(|| coins.iter().find(|coin| coin.sending.is_some()))
            .or_else(|| coins.iter().rev().find(|coin| coin.pays()))
            .or(coins.first())?;
        let paid = coin.paid.as_ref();
        let held = present.contains(&coin.coin);
        let landed = credited.contains(&coin.coin);
        let retry = self.policy.retry_secs;
        Some(PayoutStatus {
            // In lower case, as the wallet names it, whatever case it was
            // asked in.
            id: id.to_ascii_lowercase(),
            state: coin.state(now, retry, held, landed),
            amount: coin.recipient_amount(),
            destination: coin.destination.clone(),
            invoice: paid.map(|p| p.invoice.clone()),
            preimage: paid.map(|p| p.preimage.clone()),
            fee_msat: paid.map(|p| p.fee_msat),
            reason: match paid {
                Some(_) => None,
                None if !held && coin.sending.is_none() => {
                    Some("the payment to the service did not land".into())
                }
                // Due back, but not yet able to go: only a credited coin is
                // returned, and this one may yet never land.
                None if !landed && coin.refund_due(now, retry) => Some(format!(
                    "{}; the coin goes back once the payment to the service lands",
                    coin.returned
                        .clone()
                        .or_else(|| coin.last_failure.as_ref().map(|(_, r)| r.clone()))
                        .unwrap_or_else(|| "it is no longer paid over Lightning".into())
                )),
                None => coin
                    .returned
                    .clone()
                    .or_else(|| coin.last_failure.as_ref().map(|(_, r)| r.clone())),
            },
        })
    }
}

/// Check the standing request the service advertises, `encoded`, against
/// `wallet`, the one that receives what is paid to it: a coin a payer pays
/// it with payout instructions must be one this wallet takes, or it could be
/// neither paid out nor returned. Read as a payer reads it (its signature
/// verified), it must carry this wallet's identity at the mailbox of an
/// issued address that takes note-derived coins, and the coin it makes a
/// payer pay for a note, derived from the request alone
/// ([`PaymentRequest::address_for`]), must be taken at that mailbox by the
/// wallet's own rule ([`glass_wallet::Wallet::takes_noted`]).
fn check_standing_request(
    wallet: &glass_wallet::Wallet<impl glass_core::relations::AccountProver>,
    encoded: &str,
    chain: Chain,
    network: NetworkId,
) -> anyhow::Result<()> {
    let refused = |why: &str| {
        anyhow::anyhow!(
            "the standing request {why}: a coin paid to it with payout instructions would be \
             one the service's wallet cannot take, never paid out or returned; the service \
             does not start"
        )
    };
    let request = PaymentRequest::parse(encoded, chain, network)
        .map_err(|e| refused(&format!("does not read back ({e})")))?;
    if request.identity != Some(wallet.identity()) {
        return Err(refused("does not carry the service wallet's identity"));
    }
    let index = wallet
        .index_of_mailbox(request.mailbox())
        .ok_or_else(|| refused("is not on an address the service's wallet issued"))?;
    if !wallet.accepts_noted_at(index) {
        return Err(refused(
            "is on an address whose mailbox does not take note-derived coins",
        ));
    }
    const PROBE: &[u8] = b"glass lightning: standing request check";
    if !wallet.takes_noted(request.mailbox(), request.address_for(Some(PROBE)), PROBE) {
        return Err(refused(
            "derives addresses for notes that the service's wallet does not take",
        ));
    }
    Ok(())
}

/// Every coin `wallet` holds, pending or credited.
fn held(wallet: &WalletService<NetworkProver>) -> HashSet<Digest> {
    wallet
        .history()
        .iter()
        .filter(|t| t.direction == Direction::Received)
        .map(|t| t.coin)
        .chain(wallet.incoming().map(|i| i.code.identifier))
        .collect()
}

/// Every coin `wallet` holds credited: its sigil landed.
fn credited(wallet: &WalletService<NetworkProver>) -> HashSet<Digest> {
    wallet
        .history()
        .iter()
        .filter(|t| t.direction == Direction::Received)
        .map(|t| t.coin)
        .collect()
}

fn provider_destination(
    provider: &glass_node::provider::Provider,
    destination: Option<&Destination>,
) -> bool {
    match (&provider.rehearsal_target, destination) {
        (None, Some(_)) => true,
        (Some(target), Some(Destination::Invoice { payment_hash, .. })) => target == payment_hash,
        _ => false,
    }
}

/// The network LND pays on. Ordinary configurations still refuse Bitcoin.
fn lightning_network(section: &LightningSection) -> anyhow::Result<LightningNetwork> {
    match section.network.as_deref() {
        Some("bitcoin") if section.provider.is_some() => Ok(LightningNetwork::Bitcoin),
        Some("bitcoin" | "mainnet") => anyhow::bail!(
            "[lightning] network: Bitcoin mainnet payouts are disabled until launch; use signet or regtest"
        ),
        Some("signet") => Ok(LightningNetwork::Signet),
        Some("regtest") => Ok(LightningNetwork::Regtest),
        Some(other) => anyhow::bail!(
            "[lightning] network {other:?} is not one Lightning is paid on: signet or regtest"
        ),
        None => anyhow::bail!("[lightning] network is required: signet or regtest"),
    }
}

fn lnd_config(section: &LightningSection) -> anyhow::Result<LndConfig> {
    let lightning = &section.lnd;
    Ok(LndConfig {
        endpoint: lightning
            .endpoint
            .clone()
            .context("[lightning.lnd] endpoint is required: the LND node that pays")?,
        macaroon_file: lightning
            .macaroon_file
            .clone()
            .context("[lightning.lnd] endpoint needs macaroon_file")?,
        tls_cert: lightning.tls_cert.clone(),
        fee_limit_sats: lightning.fee_limit_sats.unwrap_or(10),
    })
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
