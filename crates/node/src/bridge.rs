//! The bridge: the party that would hold the deposited BTC and pays
//! withdrawals (the spec's withdrawal flow). This demo has no deposits and
//! no BTC behind the ledger's value, so by default the bridge **records**
//! each payout it would make instead of broadcasting an L1 transaction.
//! Given a funded L1 key ([`Bridge::with_payer`]) it also makes the payout:
//! one Bitcoin transaction per withdrawal, from that key's own balance
//! ([`crate::payout`]). That balance is whatever was sent to the key, not
//! deposits the ledger accounts for.
//! Claim validity still rests on stub PCD proofs. In particular, completed
//! claims have no receipt: the stub accepts a self-consistent opening under
//! a sent root without establishing that an account ever committed that root.
//!
//! A sender withdraws by paying a coin to a withdrawal commitment and
//! handing the bridge a [`WithdrawalClaim`]: the coin's ordinary handoff
//! plus the opening of its recipient field to an L1 script. The bridge:
//!
//! - checks the claim as a payee checks a handoff, plus the opening and its
//!   script policy ([`WithdrawalClaim::verify`]), and the receipt against
//!   the key its network pins; a pending coin's exclusion root must be at
//!   its stated ordinal in this node's own ledger, which is what orders
//!   replacements and expires a claim that never lands; a completed proof's
//!   anchor must be a root
//!   this node's own ledger has had — never a validator's signature alone,
//!   since a validator that signed a root with an invalid sigil could
//!   otherwise have coins under it paid out;
//! - acknowledges it ([`BridgeKey::acknowledge`]), a signed record of what
//!   was claimed, and keeps the claim durably;
//! - once the sigil is in its ledger, completes the coin proof itself from
//!   its own publication proof ([`PendingCoin::complete`]), as a payee would;
//! - once the DA block carrying the sigil's block has [`BridgeConfig::depth`]
//!   confirmations, records the withdrawal key and the payout it
//!   would make, writing the key before anything else;
//! - with a payer, signs the payout transaction, logs it, and only then
//!   broadcasts it ([`Bridge::pay`]). A logged payout the chain does not
//!   have is broadcast again unchanged, never rebuilt, so a withdrawal has
//!   at most one transaction whatever fails in between.
//!
//! The paid set is keyed by the withdrawal key, a hash of the coin's whole
//! leaf ([`glass_core::claim::withdrawal::withdrawal_key`]), so one coin is
//! paid once however it is proved, and no other sender's coin can occupy its
//! key. Every record is appended to `withdrawals.jsonl` under the data dir
//! before it takes effect, and reloaded on start; a node without a data dir
//! keeps the set in memory only.
//!
//! Routes:
//! - `GET /health` — `200` while the claim log is writable; `503` after a
//!   write failure until restart.
//! - `GET /status` — the bridge key, depth and policy (JSON).
//! - `POST /claims` — a [`WithdrawalClaim`] as bincode bytes (its hex form
//!   decoded); `201` acknowledged, `200` already held, JSON
//!   `{ key, acknowledgement, new, state }`; `400` undecodable; `422`
//!   refused, with the reason as text.
//! - `POST /gated-claims` — a withdrawal token and then the claim: how a
//!   coin the bridge holds no claim for is admitted when it has a post gate
//!   ([`crate::gate`]). There and on `POST /claims`, `403` is a claim
//!   refused for its token: missing, not this epoch's, or spent.
//! - `POST /tokens` — the withdrawal tokens a post on X earns (JSON
//!   `{ post, secret, requests }` to `{ responses }`); `404` without a gate.
//! - `POST /tokens/check` — whether a withdrawal token would admit a new
//!   coin now: `204`, or `403` with the reason.
//! - `GET /claims/{key}` — the claim's record: its state, script, value and
//!   payout if any, and the payout transaction's `txid`, `fee` and `paid`
//!   once it is signed (JSON); `404` unknown. An acknowledged completed
//!   proof whose anchor has no complete publication indexed says so in
//!   `reason` ([`Record::waiting`]).
//! - `GET /payouts` — every payout recorded, oldest first: its key, script,
//!   value and time, and its transaction once signed (JSON).
//!
//! No route says where on the ledger a paid coin was finalised: the anchor
//! and DA height stay in the bridge's own record and log ([`Payout`]).

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path as RoutePath, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::gate::{Gate, IssueError, TOKEN_LEN};
use crate::lightning::{LightningCapability, Lnd, Payment};
use crate::payout::{Payer, PayoutError, SignedPayout};
use crate::publications::{BlockPublications, PublicationIndex};
use crate::rpc::{Caller, parse_hex32};
use ::bitcoin::Txid;
use ::bitcoin::consensus::encode::{deserialize_hex, serialize_hex};
use glass_core::claim::coin::{CoinHandoff, PendingCoin};
use glass_core::claim::sigil::{Signature, verify_receipt};
use glass_core::claim::withdrawal::{
    BridgeKey, ClaimError, ScriptType, WithdrawalClaim, WithdrawalPolicy, parse_lightning_invoice,
};
use glass_core::hash::Digest;
use glass_core::ledger::serving::{WithLedger, consistency_between_roots};
use glass_core::ledger::{Cursor, Ledger, SigilStore, StateRoot};
use glass_core::relations::coin::CoinProof;
use glass_core::relations::{AccountProver, Mock};
use glass_core::resource::id::PublicKey;
use glass_core::vrpc::{self, InclusionStart, VrpcService};
use std::collections::HashSet;

/// Basename of the JSON-lines log the bridge persists to.
pub const LOG_FILE: &str = "withdrawals.jsonl";
/// Stable lock file, held for the lifetime of a persistent bridge store.
const LOCK_FILE: &str = "withdrawals.lock";
/// How long an opener waits for a busy lock before reporting another bridge.
/// The lock belongs to the open file, not the descriptor: a child process
/// created by another thread holds a copy of the descriptor until its exec
/// closes it, so a directory whose store was just closed can look busy for a
/// moment. A real second bridge still fails, after this wait.
const LOCK_WAIT: Duration = Duration::from_secs(1);
/// Interval between attempts while waiting for the lock.
const LOCK_POLL: Duration = Duration::from_millis(2);
/// Version 1 introduces typed withdrawal destinations and durable LN intent.
/// Version 2 records the proof's consensus uniqueness window in each claim.
/// Version 3 keeps the coin proof a pending coin's settlement completed, so
/// its payout is re-decided with the verifier that holds the log.
const STORE_FORMAT: u32 = 3;
const FORMAT_FILE: &str = "withdrawals.format";
/// Largest claim body accepted: a handoff with its Merkle paths, and room
/// for a PCD-sized proof.
pub const MAX_CLAIM_BYTES: usize = 512 * 1024;
/// Seconds between settlement passes on a running node.
pub const SETTLE_SECS: u64 = 5;
/// Most acknowledged claims settlement weighs under one hold of the ledger
/// lock, which ingest and proof serving share: a pass over many claims
/// releases it between batches instead of holding it throughout.
const SETTLE_BATCH: usize = 16;
/// Why a completed proof stays acknowledged when confirmations are not what
/// it waits for.
const NO_PUBLICATION_EVIDENCE: &str = "no complete publication of the ledger block at this proof's anchor is indexed here, so its confirmations cannot be counted; the claim settles once one is indexed, and a completed proof at an indexed anchor replaces it";

/// How the bridge runs.
#[derive(Clone)]
pub struct BridgeConfig {
    /// The key acknowledgements are signed with; wallets pin its public
    /// half.
    pub key: BridgeKey,
    /// The key receipts are signed with on this network: the publisher's
    /// under L1 sequencing, the validator's under validator sequencing. A
    /// pending coin's receipt is checked against it, as a payee checks it.
    pub receipt_key: PublicKey,
    /// `D`: how many confirmations the DA block carrying a sigil's block
    /// needs before the sigil's withdrawals are paid. At least 1.
    pub depth: u32,
    pub policy: WithdrawalPolicy,
}

/// A payout the bridge recorded: what its L1 transaction carries, whether
/// or not this bridge makes one, and where its coin was finalised. The
/// bridge's own record and log line; the API tells less of it
/// (`PublicPayout`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Payout {
    /// The withdrawal key, hex: what the payout's `OP_RETURN` would carry.
    pub key: String,
    /// The `scriptPubKey` paid, hex.
    pub script: String,
    /// The coin's value in satoshis: what the payout takes from the bridge.
    /// A payout transaction pays the script this less its fee.
    pub value: u64,
    /// The ledger root the sigil's publication verified under, hex: the
    /// coin's time.
    pub anchor: String,
    /// The DA block that carried the sigil's block, and how many
    /// confirmations it had when the payout was recorded.
    pub height: u32,
    pub confirmations: u32,
    /// Unix seconds.
    pub recorded_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lightning: Option<LightningPayout>,
}

/// Evidence of a completed Lightning payout; fees are bridge-funded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LightningPayout {
    pub invoice: String,
    pub payment_hash: String,
    pub preimage: String,
    pub fee_msat: u64,
}

/// Where a claim stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ClaimState {
    /// Verified and acknowledged; its sigil has not landed with depth yet.
    Acknowledged,
    /// Finalised on Glass; awaiting an actual Lightning payment.
    LightningPending {
        payout: Payout,
        reason: Option<String>,
    },
    /// An on-chain payout record or a completed Lightning payout.
    // Keep the original withdrawal log tag so replay retains signed payouts.
    #[serde(rename = "paid")]
    Recorded { payout: Payout },
    /// No retained inclusion was found and the anchor is too old to land.
    /// This does not prove it never landed on a pruned node; a completed
    /// proof can replace this unpaid attempt.
    Expired,
    /// The sigil landed, but the coin proof could not be completed from it.
    Rejected { reason: String },
}

/// A claim the bridge holds, its handoff proved by `P`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record<P: AccountProver = Mock> {
    pub key: Digest,
    pub claim: WithdrawalClaim<P>,
    pub acknowledgement: Signature,
    /// Unix seconds when the claim was acknowledged.
    pub received_at: u64,
    pub state: ClaimState,
    /// The signed Bitcoin payout transaction, once the payer has logged it.
    /// It is the only transaction this withdrawal ever has.
    pub transaction: Option<SignedPayout>,
    /// Node identity written before the first outbound payment.
    pub lightning_node: Option<String>,
    pub lightning_fee_limit_sats: Option<u64>,
    /// The coin proof settlement completed from a pending handoff: the
    /// evidence that authorised its payout, decided again by the bridge's
    /// prover on every reopen and before any payment. `None` for a
    /// completed-proof handoff, whose own proof is that evidence.
    pub completed: Option<CoinProof<P>>,
    /// Why an acknowledged claim is not settled, when it waits for something
    /// other than its sigil landing with depth. Not logged: each settlement
    /// pass says it anew.
    pub waiting: Option<String>,
}

impl<P: AccountProver> Record<P> {
    /// Whether `prover` decides this record under the ledger's consensus
    /// window `uniqueness_window`: its claim's handoff and, once a pending
    /// coin's settlement authorised a payout, the coin proof it completed.
    fn decided(&self, prover: &P, uniqueness_window: u32) -> bool {
        if !decides(&self.claim, prover, uniqueness_window) {
            return false;
        }
        let payout = match &self.state {
            ClaimState::Recorded { payout } | ClaimState::LightningPending { payout, .. } => payout,
            _ => return true,
        };
        let CoinHandoff::Pending(pending) = &self.claim.handoff else {
            return true;
        };
        self.completed.as_ref().is_some_and(|proof| {
            proof.uniqueness_window == uniqueness_window
                && proof.coin == pending.coin
                && hex::encode(proof.anchor.digest()) == payout.anchor
                && prover.verify_coin(proof)
        })
    }
}

/// A current-format claim log holding a record this bridge's prover cannot
/// decode, or does not decide under its consensus window. Either the log was
/// written under another verifier (proof system, encoding or window) or its
/// bytes were corrupted under this one; the node cannot tell which, and one
/// such record prevents startup. No rebuild of the ledger changes that, so a
/// node reports it apart from a stale data directory; the operator restores
/// the log or the verifier it was written under, or moves the log aside
/// knowing it records payouts.
#[derive(Debug)]
pub struct ClaimLogOfAnotherVerifier;

impl std::fmt::Display for ClaimLogOfAnotherVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "a stored claim or its completed coin proof does not decode or verify under this bridge's prover and consensus window",
        )
    }
}

impl std::error::Error for ClaimLogOfAnotherVerifier {}

/// One line of the log.
#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum LogEntry {
    Claimed {
        key: String,
        /// The claim's hex form.
        claim: String,
        acknowledgement: String,
        received_at: u64,
        /// The nonce of the withdrawal token this claim was admitted with,
        /// hex: spent from this record on. Absent on an ungated bridge and
        /// on a replacement of a held claim.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    Settled {
        key: String,
        #[serde(flatten)]
        state: ClaimState,
        /// The coin proof settlement completed from a pending handoff, in
        /// its hex form; written with the settlement that authorises the
        /// payout and kept by later settlements.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        completed: Option<String>,
    },
    LightningAttempt {
        key: String,
        node_id: String,
        fee_limit_sats: u64,
    },
    /// The signed Bitcoin payout transaction, written before its first broadcast.
    Signed {
        key: String,
        /// The transaction, consensus-encoded, hex.
        transaction: String,
        fee: u64,
    },
}

struct Store<P: AccountProver = Mock> {
    records: Vec<Record<P>>,
    file: Option<File>,
    write_failed: bool,
    signing_order: Vec<Digest>,
    /// The nonces of the withdrawal tokens claims were admitted with.
    spent: HashSet<String>,
    /// Payment hashes stay reserved even if their claim expires or fails.
    lightning_hashes: std::collections::HashMap<Digest, Digest>,
    // Drop after the log handle; never unlink a lock file another opener can use.
    _lock: Option<File>,
}

impl<P: AccountProver> Default for Store<P> {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            file: None,
            write_failed: false,
            signing_order: Vec::new(),
            spent: HashSet::new(),
            lightning_hashes: Default::default(),
            _lock: None,
        }
    }
}

/// Takes the exclusive store lock, waiting up to [`LOCK_WAIT`] for a release.
fn lock_exclusive(lock: &File, dir: &Path) -> io::Result<()> {
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if start.elapsed() < LOCK_WAIT => {
                std::thread::sleep(LOCK_POLL);
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("another bridge is using {}", dir.display()),
                ));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
}

impl<P: AccountProver> Store<P> {
    /// Open the log under `dir`, refusing it unless `prover` decides every
    /// stored claim's handoff under `uniqueness_window`: a log is bound to the
    /// verifier that admitted its claims. A record is never dropped, since
    /// it carries payout recovery and duplicate-payment protection.
    fn open(dir: Option<&Path>, prover: &P, uniqueness_window: u32) -> io::Result<Self> {
        let Some(dir) = dir else {
            return Ok(Self::default());
        };
        let path: PathBuf = dir.join(LOG_FILE);
        std::fs::create_dir_all(dir)?;
        // Lock before reading, creating or repairing the log. Each store's
        // in-memory paid set must have exactly one writer across processes.
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options.open(dir.join(LOCK_FILE))?;
        lock_exclusive(&lock, dir)?;
        let format_path = dir.join(FORMAT_FILE);
        match std::fs::read_to_string(&format_path) {
            Ok(format) if format.trim() == STORE_FORMAT.to_string() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "incompatible bridge store format; use a fresh data directory",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if path.metadata().is_ok_and(|metadata| metadata.len() != 0) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "older bridge store format; use a fresh data directory",
                    ));
                }
                let mut format = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&format_path)?;
                writeln!(format, "{STORE_FORMAT}")?;
                format.sync_all()?;
                #[cfg(unix)]
                File::open(dir)?.sync_all()?;
            }
            Err(error) => return Err(error),
        }
        let mut store = Self {
            _lock: Some(lock),
            ..Self::default()
        };
        let existed = path.exists();
        let existing = match File::open(&path) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let mut complete = 0u64;
        let mut torn = false;
        if let Some(file) = existing {
            let mut reader = BufReader::new(file);
            loop {
                let mut line = Vec::new();
                let read = reader.read_until(b'\n', &mut line)?;
                if read == 0 {
                    break;
                }
                if line.last() != Some(&b'\n') {
                    torn = true;
                    break;
                }
                let entry = serde_json::from_slice(&line)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                store.replay(entry)?;
                complete += read as u64;
            }
        }
        if store
            .records
            .iter()
            .any(|record| !record.decided(prover, uniqueness_window))
        {
            return Err(io::Error::other(ClaimLogOfAnotherVerifier));
        }
        let file = OpenOptions::new().append(true).create(true).open(&path)?;
        if torn {
            file.set_len(complete)?;
        }
        file.sync_data()?;
        #[cfg(unix)]
        if !existed {
            File::open(dir)?.sync_all()?;
        }
        #[cfg(not(unix))]
        let _ = existed;
        store.file = Some(file);
        Ok(store)
    }

    fn replay(&mut self, entry: LogEntry) -> io::Result<()> {
        let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_string());
        match entry {
            LogEntry::Claimed {
                key,
                claim,
                acknowledgement,
                received_at,
                token,
            } => {
                let key = parse_digest(&key).ok_or_else(|| invalid("bad key"))?;
                // The store format matched, so a claim that does not decode
                // was written under another prover's proof encoding or its
                // bytes are corrupt; the two look the same here.
                let claim: WithdrawalClaim<P> = claim
                    .parse()
                    .map_err(|_| io::Error::other(ClaimLogOfAnotherVerifier))?;
                if claim.opening.lightning_invoice().is_some() {
                    let hash =
                        lightning_hash(&claim).ok_or_else(|| invalid("bad Lightning invoice"))?;
                    if self
                        .lightning_hashes
                        .get(&hash)
                        .is_some_and(|owner| *owner != key)
                    {
                        return Err(invalid("Lightning payment hash belongs to two claims"));
                    }
                }
                let acknowledgement = hex::decode(acknowledgement)
                    .ok()
                    .and_then(|bytes| secp256k1::schnorr::Signature::from_slice(&bytes).ok())
                    .map(Signature)
                    .ok_or_else(|| invalid("bad acknowledgement"))?;
                if self
                    .find(&key)
                    .is_some_and(|r| matches!(r.state, ClaimState::Recorded { .. }))
                {
                    return Err(invalid("replacement of a recorded payout"));
                }
                if let Some(nonce) = token {
                    self.spent.insert(nonce);
                }
                self.put(Record {
                    key,
                    claim,
                    acknowledgement,
                    received_at,
                    state: ClaimState::Acknowledged,
                    transaction: None,
                    lightning_node: None,
                    lightning_fee_limit_sats: None,
                    completed: None,
                    waiting: None,
                });
            }
            LogEntry::LightningAttempt {
                key,
                node_id,
                fee_limit_sats,
            } => {
                let key = parse_digest(&key).ok_or_else(|| invalid("bad lightning key"))?;
                let record = self
                    .records
                    .iter_mut()
                    .find(|r| r.key == key)
                    .ok_or_else(|| invalid("lightning attempt of an unknown claim"))?;
                if !matches!(record.state, ClaimState::LightningPending { .. })
                    || record.lightning_node.is_some()
                {
                    return Err(invalid("invalid lightning attempt"));
                }
                if fee_limit_sats > i64::MAX as u64 / 1000 {
                    return Err(invalid("invalid Lightning fee limit"));
                }
                record.lightning_node = Some(node_id);
                record.lightning_fee_limit_sats = Some(fee_limit_sats);
            }
            LogEntry::Signed {
                key,
                transaction,
                fee,
            } => {
                let key = parse_digest(&key).ok_or_else(|| invalid("bad key"))?;
                let tx = deserialize_hex(&transaction).map_err(|_| invalid("bad transaction"))?;
                let record = self
                    .records
                    .iter_mut()
                    .find(|r| r.key == key)
                    .ok_or_else(|| invalid("payout of an unknown claim"))?;
                if !matches!(record.state, ClaimState::Recorded { .. }) {
                    return Err(invalid("signed payout without a payout record"));
                }
                if record.transaction.is_some() {
                    return Err(invalid("a second payout of one claim"));
                }
                record.transaction = Some(SignedPayout { tx, fee });
                self.signing_order.push(key);
            }
            LogEntry::Settled {
                key,
                state,
                completed,
            } => {
                let key = parse_digest(&key).ok_or_else(|| invalid("bad key"))?;
                let completed = completed
                    .map(|text| text.parse::<CoinProof<P>>())
                    .transpose()
                    .map_err(|_| io::Error::other(ClaimLogOfAnotherVerifier))?;
                let record = self
                    .records
                    .iter_mut()
                    .find(|r| r.key == key)
                    .ok_or_else(|| invalid("settlement of an unknown claim"))?;
                record.state = state;
                if completed.is_some() {
                    record.completed = completed;
                }
            }
        }
        Ok(())
    }

    /// Append `entry` to the log, syncing before it takes effect.
    fn append(&mut self, entry: &LogEntry) -> io::Result<()> {
        if self.write_failed {
            return Err(io::Error::other(
                "claim log needs reopening after a write failure",
            ));
        }
        if let Some(file) = &mut self.file {
            let mut line = serde_json::to_string(entry)?;
            line.push('\n');
            if let Err(error) = file
                .write_all(line.as_bytes())
                .and_then(|()| file.sync_data())
            {
                // Do not append behind a potentially torn event in this process.
                self.write_failed = true;
                return Err(error);
            }
        }
        Ok(())
    }

    fn put(&mut self, record: Record<P>) {
        if let Some(hash) = lightning_hash(&record.claim) {
            self.lightning_hashes.insert(hash, record.key);
        }
        if let Some(held) = self.records.iter_mut().find(|r| r.key == record.key) {
            *held = record;
        } else {
            self.records.push(record);
        }
    }

    fn find(&self, key: &Digest) -> Option<&Record<P>> {
        self.records.iter().find(|r| r.key == *key)
    }
}

/// The consensus uniqueness window a claim's handoff states.
fn handoff_window<P: AccountProver>(handoff: &CoinHandoff<P>) -> u32 {
    match handoff {
        CoinHandoff::Proof(proof) => proof.uniqueness_window,
        CoinHandoff::Pending(pending) => pending.prepared.uniqueness_window,
    }
}

/// Whether `prover` decides `claim`'s handoff, stated under the ledger's
/// consensus window `uniqueness_window`.
fn decides<P: AccountProver>(
    claim: &WithdrawalClaim<P>,
    prover: &P,
    uniqueness_window: u32,
) -> bool {
    handoff_window(&claim.handoff) == uniqueness_window
        && match &claim.handoff {
            CoinHandoff::Proof(proof) => prover.verify_coin(proof),
            CoinHandoff::Pending(pending) => pending.verify(prover),
        }
}

fn lightning_hash<P: AccountProver>(claim: &WithdrawalClaim<P>) -> Option<Digest> {
    claim
        .opening
        .lightning_invoice()
        .and_then(|invoice| parse_lightning_invoice(invoice, None, 0).ok())
        .map(|invoice| invoice.payment_hash)
}

fn parse_digest(hex: &str) -> Option<Digest> {
    hex::decode(hex).ok()?.try_into().ok()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Why a claim is refused on submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitError {
    Claim(ClaimError),
    /// The claim could not be durably recorded.
    Storage,
    /// A pending coin whose receipt is not the network's receipt key's
    /// signature over its sigil.
    BadReceipt,
    /// A completed proof whose anchor this node's ledger has never had.
    UnknownAnchor,
    /// The held unpaid attempt cannot be replaced by this claim.
    Settled(Box<ClaimState>),
    /// This bridge admits a new coin only with a withdrawal token
    /// ([`crate::gate`]), and the claim came without one.
    TokenRequired,
    /// Not a withdrawal token of this bridge's epoch.
    BadToken,
    /// The withdrawal token was spent on another coin.
    TokenSpent,
    /// A pending coin whose exclusion root (`prepared.end`) this node's
    /// ledger has not had, so its ordinal cannot be told. A ledger that is
    /// behind the wallet's has it later.
    UnknownEnd,
    /// A pending coin whose stated `prepared.end_ordinal` is not where this
    /// node's ledger has its exclusion root.
    WrongOrdinal,
    /// The coin is worth less than `min` satoshis: a payout's own fee plus
    /// the script's dust limit ([`Payer::minimum_value`]), so no transaction
    /// could pay it.
    Unpayable {
        min: u64,
    },
    Lightning(String),
}

impl std::fmt::Display for SubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Claim(e) => e.fmt(f),
            Self::Storage => f.write_str("cannot durably record the claim"),
            Self::BadReceipt => f.write_str("the receipt is not the network's over this sigil"),
            Self::UnknownAnchor => {
                f.write_str("the proof's anchor is not a root this ledger has had")
            }
            Self::Settled(state) => match state.as_ref() {
                ClaimState::Recorded { payout } if payout.lightning.is_some() => {
                    f.write_str("this Lightning payment has settled")
                }
                ClaimState::Recorded { .. } => f.write_str("this Bitcoin payout has been recorded"),
                ClaimState::Expired => f.write_str("this coin's sigil can no longer land"),
                ClaimState::Rejected { reason } => {
                    write!(f, "this coin's proof was rejected: {reason}")
                }
                ClaimState::LightningPending { .. } => {
                    f.write_str("this withdrawal is awaiting Lightning settlement")
                }
                ClaimState::Acknowledged => f.write_str("already acknowledged"),
            },
            Self::Lightning(reason) => f.write_str(reason),
            Self::TokenRequired => f.write_str("a withdrawal token is required"),
            Self::BadToken => f.write_str("not a withdrawal token of this bridge"),
            Self::TokenSpent => f.write_str("this withdrawal token has been spent"),
            Self::UnknownEnd => {
                f.write_str("the sigil's exclusion root is not a root this ledger has had")
            }
            Self::WrongOrdinal => f.write_str(
                "the sigil's exclusion root is not at its stated ordinal in this ledger",
            ),
            Self::Unpayable { min } => write!(
                f,
                "below the {min} sats a payout to this script needs: its fee plus the script's dust limit"
            ),
        }
    }
}

impl std::error::Error for SubmitError {}

/// A claim acknowledged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acknowledged {
    pub key: Digest,
    pub acknowledgement: Signature,
    /// False when the bridge already held the claim: the same
    /// acknowledgement is returned.
    pub new: bool,
    pub state: ClaimState,
    /// [`Record::waiting`] of a claim already held.
    pub waiting: Option<String>,
}

/// What a settlement pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settled {
    /// The keys of on-chain payouts recorded this pass.
    pub recorded: Vec<Digest>,
    pub expired: Vec<Digest>,
    pub rejected: Vec<Digest>,
    /// Claims whose sigil has not landed, or landed without depth yet.
    pub waiting: usize,
}

/// A prover a served bridge can hold: an [`AccountProver`] whose proofs can
/// cross the bridge's tasks.
pub trait BridgeProver:
    AccountProver<AccountProof: Send + Sync, SigilProof: Send + Sync, CoinProof: Send + Sync>
    + Send
    + Sync
    + 'static
{
}

impl<P> BridgeProver for P where
    P: AccountProver<AccountProof: Send + Sync, SigilProof: Send + Sync, CoinProof: Send + Sync>
        + Send
        + Sync
        + 'static
{
}

/// The bridge over this node's own ledger view and publication index,
/// deciding every handoff it is given with the prover `P` it holds.
pub struct Bridge<S: SigilStore, P: AccountProver = Mock> {
    config: BridgeConfig,
    /// Decides claims on submission and completes and decides pending
    /// coins on settlement; built once, for the network's consensus window.
    prover: P,
    /// The ledger's consensus uniqueness window, read when the bridge opens.
    /// Every handoff must state it, whatever window `prover` holds.
    uniqueness_window: u32,
    ledger: Arc<Mutex<VrpcService<S>>>,
    index: PublicationIndex,
    store: std::sync::Mutex<Store<P>>,
    /// The L1 key payouts are made from; without one they are recorded only.
    payer: Option<Payer>,
    lightning: Option<Lnd>,
    /// Resolves Lightning addresses for wallets, while Lightning is enabled.
    lnurl: Option<crate::lnurl::Lnurl>,
    /// The post gate; without one any verified claim is admitted.
    gate: Option<Gate>,
    /// One payout pass at a time: two would spend the same outputs.
    paying: Mutex<()>,
    /// The held completed proofs that verified, so one waiting for
    /// publication evidence is verified once, not every pass. A replacement
    /// is verified anew.
    verified_proofs: std::sync::Mutex<HashSet<Digest>>,
    // Rebuilt on restart. Deep reorgs beyond six confirmations need an operator.
    final_payouts: std::sync::Mutex<HashSet<Digest>>,
    build_reported: std::sync::Mutex<HashSet<Digest>>,
    deferred_inputs:
        std::sync::Mutex<std::collections::HashMap<Digest, Vec<(::bitcoin::OutPoint, u64)>>>,
    dust_impossible: std::sync::Mutex<HashSet<Digest>>,
    retry_failures: std::sync::Mutex<std::collections::HashMap<Digest, String>>,
}

/// A shared bridge handle.
pub type SharedBridge<S, P = Mock> = Arc<Bridge<S, P>>;

impl<S: SigilStore> Bridge<S> {
    /// A bridge whose log lives under `dir`, reloading what it holds; in
    /// memory only without one. It holds the mock prover for `ledger`'s
    /// consensus window. A node that knows its consensus passes its prover
    /// itself ([`Bridge::open_with_prover`]).
    pub async fn open(
        config: BridgeConfig,
        ledger: Arc<Mutex<VrpcService<S>>>,
        index: PublicationIndex,
        dir: Option<&Path>,
    ) -> io::Result<Self> {
        let uniqueness_window = ledger_window(&ledger).await;
        Self::open_with_prover(config, Mock { uniqueness_window }, ledger, index, dir).await
    }
}

/// `ledger`'s consensus uniqueness window, read once its lock is free: a
/// node's scanner may hold it while the bridge opens.
async fn ledger_window<S: SigilStore>(ledger: &Mutex<VrpcService<S>>) -> u32 {
    ledger
        .lock()
        .await
        .ledger()
        .lock()
        .unwrap()
        .config()
        .consensus
        .uniqueness_window
}

impl<S: SigilStore, P: AccountProver> Bridge<S, P> {
    /// [`Bridge::open`], deciding handoffs with `prover`, the prover for
    /// `ledger`'s consensus. The uniqueness window is read from `ledger`
    /// itself, waiting for its lock, so it cannot differ from the ledger the
    /// bridge settles against. Whatever window `prover` holds, a handoff
    /// stating another window is refused at admission and rejected at
    /// settlement. A log holding a claim `prover` cannot decode, or does not
    /// decide under that window, is refused with a
    /// [`ClaimLogOfAnotherVerifier`] error; a log of another store format
    /// with an [`io::ErrorKind::InvalidData`] one.
    pub async fn open_with_prover(
        config: BridgeConfig,
        prover: P,
        ledger: Arc<Mutex<VrpcService<S>>>,
        index: PublicationIndex,
        dir: Option<&Path>,
    ) -> io::Result<Self> {
        let uniqueness_window = ledger_window(&ledger).await;
        let store = Store::open(dir, &prover, uniqueness_window)?;
        Ok(Self {
            config,
            prover,
            uniqueness_window,
            ledger,
            index,
            store: std::sync::Mutex::new(store),
            payer: None,
            lightning: None,
            lnurl: None,
            gate: None,
            paying: Mutex::new(()),
            verified_proofs: Default::default(),
            final_payouts: Default::default(),
            build_reported: Default::default(),
            deferred_inputs: Default::default(),
            dust_impossible: Default::default(),
            retry_failures: Default::default(),
        })
    }

    /// Enable signing and broadcasting from `payer`'s address ([`Bridge::pay`]).
    /// A durable claim log prevents a restart from paying a withdrawal twice.
    pub fn with_payer(mut self, payer: Payer) -> io::Result<Self> {
        if self.store.lock().unwrap().file.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "broadcast payouts require a persistent bridge data_dir",
            ));
        }
        self.payer = Some(payer);
        Ok(self)
    }

    /// Enable real Lightning payouts. The node identity is pinned by each
    /// durable intent so recovery cannot silently switch payment databases.
    pub fn with_lightning(mut self, lightning: Lnd) -> io::Result<Self> {
        if self.store.lock().unwrap().file.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Lightning payouts require a persistent bridge data_dir",
            ));
        }
        if self.store.lock().unwrap().records.iter().any(|r| {
            r.lightning_node
                .as_deref()
                .is_some_and(|id| id != lightning.node_id())
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Lightning node identity changed; retain the original payment database for recovery",
            ));
        }
        self.lightning = Some(lightning);
        self.lnurl.get_or_insert_with(crate::lnurl::Lnurl::new);
        Ok(self)
    }

    /// Resolve Lightning addresses with `lnurl` instead of the public client.
    #[cfg(test)]
    pub(crate) fn with_lnurl(mut self, lnurl: crate::lnurl::Lnurl) -> Self {
        self.lnurl = Some(lnurl);
        self
    }

    /// What a Lightning address's LNURL-pay service takes, for a wallet
    /// that cannot ask it itself ([`crate::lnurl`]). Nothing is reserved or
    /// recorded, and nothing is logged.
    pub async fn lightning_address(
        &self,
        address: &str,
    ) -> Result<crate::lnurl::PayRequest, SubmitError> {
        let lnurl = self
            .lnurl
            .as_ref()
            .filter(|_| self.lightning.is_some())
            .ok_or_else(|| SubmitError::Lightning("Lightning withdrawals are disabled".into()))?;
        lnurl
            .pay_request(address)
            .await
            .map_err(SubmitError::Lightning)
    }

    /// An invoice of exactly `sats` from a Lightning address's service,
    /// checked as [`crate::lnurl::Lnurl::invoice`] does and then as
    /// [`Bridge::check_lightning`] does: what a wallet withdraws to next.
    /// A preflight like that check, it reserves nothing.
    pub async fn lightning_address_invoice(
        &self,
        address: &str,
        sats: u64,
    ) -> Result<crate::lnurl::AddressInvoice, SubmitError> {
        let (Some(lnd), Some(lnurl)) = (&self.lightning, &self.lnurl) else {
            return Err(SubmitError::Lightning(
                "Lightning withdrawals are disabled".into(),
            ));
        };
        self.config
            .policy
            .check_value(glass_core::resource::value::Value(sats))
            .map_err(|error| SubmitError::Claim(ClaimError::Policy(error)))?;
        let invoice = lnurl
            .invoice(address, sats, lnd.capability().network, now())
            .await
            .map_err(SubmitError::Lightning)?;
        self.check_lightning(&invoice.invoice, sats).await?;
        Ok(invoice)
    }

    /// Admit a coin the bridge holds no claim for only with a withdrawal
    /// token of `gate`. Requires a durable claim log: the log is where spent
    /// tokens are kept, and without it a restart would let each be spent
    /// again.
    pub fn with_gate(mut self, gate: Gate) -> io::Result<Self> {
        if self.store.lock().unwrap().file.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a gated bridge requires a persistent bridge data_dir",
            ));
        }
        self.gate = Some(gate);
        Ok(self)
    }

    /// The post gate, if this bridge has one.
    pub fn gate(&self) -> Option<&Gate> {
        self.gate.as_ref()
    }

    /// Whether `token` would admit a coin this bridge holds no claim for,
    /// as things stand: a token of this gate's epoch that no claim has been
    /// admitted with. A wallet asks before it makes a coin, since a coin
    /// made with a token the bridge will not take is spent all the same.
    /// Nothing is reserved: of two wallets told yes for one token, the
    /// second to claim is refused. Always `Ok` without a gate.
    pub async fn check_token(&self, token: &[u8]) -> Result<(), SubmitError> {
        let Some(gate) = &self.gate else {
            return Ok(());
        };
        let nonce = gate
            .verify(token)
            .await
            .map(hex::encode)
            .ok_or(SubmitError::BadToken)?;
        if self.store.lock().unwrap().spent.contains(&nonce) {
            return Err(SubmitError::TokenSpent);
        }
        Ok(())
    }

    /// The L1 key payouts are made from, if this bridge makes them.
    pub fn payer(&self) -> Option<&Payer> {
        self.payer.as_ref()
    }

    pub fn config(&self) -> &BridgeConfig {
        &self.config
    }

    /// Check a Lightning destination before a wallet spends its coin.
    /// This is a preflight, not a reservation; submit checks the hash again.
    pub async fn check_lightning(&self, invoice: &str, amount: u64) -> Result<(), SubmitError> {
        let lnd = self
            .lightning
            .as_ref()
            .ok_or_else(|| SubmitError::Lightning("Lightning withdrawals are disabled".into()))?;
        let invoice = parse_lightning_invoice(invoice, Some(lnd.capability().network), now())
            .map_err(|error| SubmitError::Lightning(error.to_string()))?;
        invoice
            .check_lifetime(now())
            .map_err(|error| SubmitError::Lightning(error.to_string()))?;
        invoice
            .check_amount(glass_core::resource::value::Value(amount))
            .map_err(|error| SubmitError::Lightning(error.to_string()))?;
        self.config
            .policy
            .check_value(glass_core::resource::value::Value(amount))
            .map_err(|error| SubmitError::Claim(ClaimError::Policy(error)))?;
        if self
            .store
            .lock()
            .unwrap()
            .lightning_hashes
            .contains_key(&invoice.payment_hash)
        {
            return Err(SubmitError::Lightning(
                "this Lightning payment hash already belongs to a withdrawal".into(),
            ));
        }
        match lnd
            .lookup(
                &invoice.payment_hash,
                amount,
                lnd.capability().fee_limit_sats,
            )
            .await
        {
            Ok(Payment::Missing | Payment::Failed(_)) => Ok(()),
            Ok(Payment::InFlight | Payment::Succeeded { .. }) => Err(SubmitError::Lightning(
                "this Lightning invoice is already paid or being paid".into(),
            )),
            Err(_) => Err(SubmitError::Lightning(
                "Lightning node lookup unavailable; try again before withdrawing".into(),
            )),
        }
    }

    /// The claims held, oldest first: a copy of every record with its
    /// claim, so not for a path that runs per request or per pass.
    pub fn records(&self) -> Vec<Record<P>> {
        self.store.lock().unwrap().records.clone()
    }

    pub fn record(&self, key: &Digest) -> Option<Record<P>> {
        self.store.lock().unwrap().find(key).cloned()
    }

    /// Every payout recorded, oldest first.
    pub fn payouts(&self) -> Vec<Payout> {
        self.store
            .lock()
            .unwrap()
            .records
            .iter()
            .filter_map(|r| match &r.state {
                ClaimState::Recorded { payout } => Some(payout.clone()),
                _ => None,
            })
            .collect()
    }

    /// Take a claim: verify it, acknowledge it and keep it. Idempotent for
    /// an identical acknowledged claim and for any verified claim of a recorded
    /// coin: return its stored acknowledgement and outcome without writing
    /// or paying again. Any unpaid attempt may be replaced
    /// by a later prepared sigil or a completed proof. Replacing a completed
    /// proof must repair missing complete publication evidence;
    /// the immutable coin key still prevents paying it twice.
    ///
    /// The script policy is an admission check: it applies to a coin the
    /// bridge holds no claim for. A held key was admitted under the policy
    /// in force when its coin was spent, so its retries and replacements
    /// are not refused under a later, tighter one. The policy includes the
    /// payer's own floor: a coin worth less than a payout's fee plus the
    /// script's dust limit ([`Payer::minimum_value`]) is refused
    /// ([`SubmitError::Unpayable`]), since it would be recorded and
    /// no transaction could ever pay it.
    pub async fn submit(&self, claim: WithdrawalClaim<P>) -> Result<Acknowledged, SubmitError> {
        self.submit_with(claim, None).await
    }

    /// [`Self::submit`], with the withdrawal token a gated bridge needs to
    /// admit a coin it holds no claim for. Like the script policy, the gate
    /// is an admission check: a held key's retries and replacements need no
    /// token, and one sent with them is not spent. A token is spent in the
    /// same log record that admits the claim, so no failure in between can
    /// spend a token without a claim or admit a claim without one.
    pub async fn submit_with(
        &self,
        claim: WithdrawalClaim<P>,
        token: Option<&[u8]>,
    ) -> Result<Acknowledged, SubmitError> {
        let nonce = match (&self.gate, token) {
            (Some(gate), Some(token)) => Some(gate.verify(token).await.map(hex::encode)),
            _ => None,
        };
        // Admission policy can change across restarts. Keep all handoff,
        // opening and receipt checks, but defer a policy refusal until we
        // know whether the bridge already holds a claim for this coin: one
        // it admitted earlier stays payable and recoverable.
        // The ledger's consensus, not the prover's configuration, says which
        // window a handoff must be stated under.
        if handoff_window(&claim.handoff) != self.uniqueness_window {
            return Err(SubmitError::Claim(ClaimError::HandoffRejected));
        }
        let policy_error = match claim.verify(&self.config.policy, &self.prover) {
            Ok(()) => {
                // Part of the admission policy, whatever `min_value` says
                // and whether or not this bridge has a payer: a recorded
                // payout is one a payer could make, and a bridge given a
                // payer later pays what it recorded before.
                claim.opening.onchain_script().and_then(|script| {
                    let min = Payer::minimum_value(script);
                    (claim.coin().amount.0 < min).then_some(SubmitError::Unpayable { min })
                })
            }
            Err(error @ ClaimError::Policy(_)) => Some(SubmitError::Claim(error)),
            Err(error) => return Err(SubmitError::Claim(error)),
        };
        match &claim.handoff {
            CoinHandoff::Pending(pending) => {
                if !verify_receipt(
                    &self.config.receipt_key,
                    &pending.prepared.sigil,
                    &pending.receipt,
                ) {
                    return Err(SubmitError::BadReceipt);
                }
                // The handoff binds the sigil's anchor to `end`'s digest but
                // nothing binds `end_ordinal` (the recursive proof that
                // would is a stub), and both replacement and expiry turn on
                // it. So it is this ledger's to say, not the claim's.
                match self.end_ordinal(&pending.prepared.end).await {
                    None => return Err(SubmitError::UnknownEnd),
                    Some(ordinal) if ordinal != pending.prepared.end_ordinal => {
                        return Err(SubmitError::WrongOrdinal);
                    }
                    Some(_) => {}
                }
            }
            CoinHandoff::Proof(proof) => {
                if !self.ledger_had(&proof.anchor).await {
                    return Err(SubmitError::UnknownAnchor);
                }
            }
        }
        let lightning_error = claim.opening.lightning_invoice().and_then(|invoice| {
            let Some(lnd) = &self.lightning else {
                return Some("Lightning withdrawals are disabled".to_string());
            };
            parse_lightning_invoice(invoice, Some(lnd.capability().network), now())
                .err()
                .map(|e| e.to_string())
        });
        let key = claim.key();
        let mut store = self.store.lock().unwrap();
        if store.write_failed {
            return Err(SubmitError::Storage);
        }
        if let Some(error) = policy_error
            && store.find(&key).is_none()
        {
            return Err(error);
        }
        if store.find(&key).is_none() {
            if let Some(error) = lightning_error {
                return Err(SubmitError::Lightning(error));
            }
            if let Some(invoice) = claim.opening.lightning_invoice() {
                let invoice = parse_lightning_invoice(invoice, None, 0)
                    .map_err(|e| SubmitError::Lightning(e.to_string()))?;
                if store
                    .lightning_hashes
                    .get(&invoice.payment_hash)
                    .is_some_and(|owner| *owner != key)
                {
                    return Err(SubmitError::Lightning(
                        "this Lightning payment hash belongs to another withdrawal".into(),
                    ));
                }
            }
        }
        let spend = if self.gate.is_some() && store.find(&key).is_none() {
            let nonce = nonce
                .ok_or(SubmitError::TokenRequired)?
                .ok_or(SubmitError::BadToken)?;
            if store.spent.contains(&nonce) {
                return Err(SubmitError::TokenSpent);
            }
            Some(nonce)
        } else {
            None
        };
        if let Some(held) = store.find(&key) {
            match &held.state {
                ClaimState::Recorded { .. } | ClaimState::LightningPending { .. } => {
                    return Ok(Acknowledged {
                        key,
                        acknowledgement: held.acknowledgement,
                        new: false,
                        state: held.state.clone(),
                        waiting: held.waiting.clone(),
                    });
                }
                ClaimState::Acknowledged if held.claim == claim => {
                    return Ok(Acknowledged {
                        key,
                        acknowledgement: held.acknowledgement,
                        new: false,
                        state: held.state.clone(),
                        waiting: held.waiting.clone(),
                    });
                }
                ClaimState::Acknowledged | ClaimState::Expired | ClaimState::Rejected { .. }
                    if match (&held.claim.handoff, &claim.handoff) {
                        (CoinHandoff::Pending(old), CoinHandoff::Pending(new)) => {
                            // `new`'s ordinal is the ledger's, checked above,
                            // and its receipt is over a sigil anchored at
                            // that root: a later handoff takes another
                            // receipt, not another number.
                            new.prepared.end_ordinal > old.prepared.end_ordinal
                        }
                        (CoinHandoff::Proof(old), CoinHandoff::Proof(new)) => {
                            // Different bytes alone do not advance settlement.
                            // Repair missing evidence once; alternating proofs
                            // cannot force durable full-claim writes.
                            self.index.publications_at(&old.anchor).is_none()
                                && self.index.publications_at(&new.anchor).is_some()
                        }
                        (CoinHandoff::Pending(_), CoinHandoff::Proof(_)) => true,
                        _ => false,
                    } => {}
                settled => return Err(SubmitError::Settled(Box::new(settled.clone()))),
            }
        }
        let acknowledgement = self.config.key.acknowledge(&key);
        let received_at = now();
        store
            .append(&LogEntry::Claimed {
                key: hex::encode(key),
                claim: claim.to_string(),
                acknowledgement: hex::encode(acknowledgement.0.serialize()),
                received_at,
                token: spend.clone(),
            })
            .map_err(|e| {
                eprintln!("bridge: cannot log a claim: {e}");
                SubmitError::Storage
            })?;
        if let Some(nonce) = spend {
            store.spent.insert(nonce);
        }
        store.put(Record {
            key,
            claim,
            acknowledgement,
            received_at,
            state: ClaimState::Acknowledged,
            transaction: None,
            lightning_node: None,
            lightning_fee_limit_sats: None,
            completed: None,
            waiting: None,
        });
        // What was verified was the claim this one replaced.
        self.verified_proofs.lock().unwrap().remove(&key);
        Ok(Acknowledged {
            key,
            acknowledgement,
            new: true,
            state: ClaimState::Acknowledged,
            waiting: None,
        })
    }

    /// Whether this node's ledger has had `root`: it is a prefix of the
    /// current root.
    async fn ledger_had(&self, root: &StateRoot) -> bool {
        let ledger = self.ledger.lock().await;
        let tip = ledger.ledger().lock().unwrap().root();
        *root == tip || ledger.root_consistency_between(root, &tip).is_some()
    }

    /// The ordinal of `end`'s newest block in this node's ledger: one less
    /// than the leaf count its history had at that root, the genesis leaf
    /// being ordinal 0. `None` for a root the ledger has not had.
    async fn end_ordinal(&self, end: &StateRoot) -> Option<u64> {
        let ledger = self.ledger.lock().await;
        ordinal_of(&ledger, end)
    }

    /// One settlement pass over every acknowledged claim: complete the coin
    /// proof of each whose sigil has landed, and pay those whose block has
    /// depth. Each outcome is logged before it is applied.
    ///
    /// The vRPC lock is held [`SETTLE_BATCH`] claims at a time, to weigh
    /// pending handoffs against the ledger, and never across a log write:
    /// ingest and proof serving wait behind one batch at most. Each proven
    /// claim's depth is read, and its payout logged, while the scan's
    /// rewinds are held off ([`Self::apply_outcome`]); the shared ledger's
    /// own lock is taken only to read the scan trail. A completed proof is
    /// verified once and then costs an index lookup a pass, however long its
    /// evidence takes.
    pub async fn settle(&self) -> io::Result<Settled> {
        let mut settled = Settled::default();
        // Only these are copied: a pass costs what is unsettled, not what
        // the log has ever held. Each with its slot: records are never
        // removed or moved, so the slot finds it again without a search.
        let pending: Vec<(usize, Record<P>)> = self
            .store
            .lock()
            .unwrap()
            .records
            .iter()
            .enumerate()
            .filter(|(_, r)| r.state == ClaimState::Acknowledged)
            .map(|(slot, r)| (slot, r.clone()))
            .collect();
        {
            let held: HashSet<Digest> = pending.iter().map(|(_, r)| r.key).collect();
            self.verified_proofs
                .lock()
                .unwrap()
                .retain(|key| held.contains(key));
        }
        for batch in pending.chunks(SETTLE_BATCH) {
            let (outcomes, scan) = {
                let ledger = self.ledger.lock().await;
                let prover = &self.prover;
                let outcomes: Vec<Outcome<P>> = batch
                    .iter()
                    .map(|(_, record)| match &record.claim.handoff {
                        handoff if handoff_window(handoff) != self.uniqueness_window => {
                            Outcome::Rejected(
                                "the handoff is not under this ledger's consensus window".into(),
                            )
                        }
                        CoinHandoff::Proof(proof) => self.proof_outcome(&record.key, proof),
                        CoinHandoff::Pending(pending) => {
                            pending_outcome(ledger.ledger(), pending, prover)
                        }
                    })
                    .collect();
                (outcomes, ledger.ledger().clone())
            };
            for ((slot, record), outcome) in batch.iter().zip(outcomes) {
                // A payout's depth check and log write are one step to the
                // scan's rewinds ([`PublicationIndex::hold_rewinds`]).
                let _rewinds = match outcome {
                    Outcome::Proven(_) => Some(self.index.hold_rewinds().await),
                    _ => None,
                };
                // Waits for the store and the disk: off the async workers.
                crate::rpc::in_place(|| {
                    self.apply_outcome(*slot, record, outcome, &scan, &mut settled)
                })?;
            }
            // Let whoever waits for the ledger have it before the next batch.
            tokio::task::yield_now().await;
        }
        Ok(settled)
    }

    /// The DA block that carried the ledger block `record`'s coin is proved
    /// under, at `anchor`, as the index has it: known once the scan indexed
    /// it, which under validator sequencing is when its batch landed.
    fn landed(&self, record: &Record<P>, anchor: &StateRoot) -> Option<BlockPublications> {
        match &record.claim.handoff {
            CoinHandoff::Pending(pending) => self
                .index
                .publication_in_block(anchor, &pending.nullifier().0)
                .map(|location| BlockPublications {
                    height: location.height,
                    block_hash: location.block_hash,
                    txids: vec![location.txid],
                }),
            // A completed coin proof keeps its publication key private.
            // Complete canonical block availability at its verified anchor
            // is the required L1 evidence.
            CoinHandoff::Proof(_) => self.index.publications_at(anchor),
        }
    }

    /// The confirmations `landed`, as the index had it, has on the scan
    /// `scan` holds: zero unless its DA block is on the scan's trail, and
    /// counted to the trail's last block, not to the highest block ever
    /// scanned, which a reorganisation leaves at the abandoned tip. A block
    /// above the cursor (one a deferred replay indexed ahead of the scan)
    /// has none yet. A ledger with no trail (an in-memory one fed blocks
    /// directly) is counted to its last height.
    fn confirmations<S2: SigilStore>(scan: &Ledger<S2>, landed: &BlockPublications) -> u32 {
        let Some(scanned) = scan
            .cursor()
            .map(|cursor| cursor.height)
            .or_else(|| scan.last_height())
        else {
            return 0;
        };
        if scanned < landed.height || !on_scanned_branch(scan.trail(), landed) {
            return 0;
        }
        scanned - landed.height + 1
    }

    /// Whether a held completed proof verifies: checked once for each claim
    /// held, since nothing it rests on changes while the bridge runs.
    fn proof_outcome(&self, key: &Digest, proof: &CoinProof<P>) -> Outcome<P> {
        if !self.verified_proofs.lock().unwrap().contains(key) {
            if !self.prover.verify_coin(proof) {
                return Outcome::Rejected("completed proof does not verify".into());
            }
            self.verified_proofs.lock().unwrap().insert(*key);
        }
        Outcome::Proven(Box::new(proof.clone()))
    }

    /// Log and apply what a settlement pass found for `record`, held at
    /// `slot`. For a proven coin the caller holds the scan's rewind guard
    /// ([`PublicationIndex::hold_rewinds`]) from before the depth is read
    /// until the payout is logged: no rewind is half done while the depth
    /// is read (the index rewound, the trail not yet), and none lands
    /// before the log write. The scan trail is read from `scan`, the shared
    /// ledger, under its lock only for that read; ordinary commits in
    /// between only add depth.
    fn apply_outcome(
        &self,
        slot: usize,
        record: &Record<P>,
        outcome: Outcome<P>,
        scan: &glass_core::ledger::SharedLedger<S>,
        settled: &mut Settled,
    ) -> io::Result<()> {
        // A submit may have replaced this snapshot while settlement awaited
        // the ledger: then this outcome is not the held claim's.
        let still_held = |held: &Record<P>| {
            held.key == record.key
                && held.claim == record.claim
                && held.state == ClaimState::Acknowledged
        };
        let mut completed = None;
        let state = match outcome {
            Outcome::Waiting => {
                settled.waiting += 1;
                return Ok(());
            }
            Outcome::Expired => ClaimState::Expired,
            Outcome::Rejected(reason) => ClaimState::Rejected { reason },
            Outcome::Proven(proof) => {
                let landed = self.landed(record, &proof.anchor);
                // A completed proof whose anchor has no indexed complete
                // publication is not waiting for confirmations: no block
                // will supply them unless the index comes to hold the
                // anchor's block (a re-scan, or a reorganisation landing it
                // whole again). It stays acknowledged, since the coin may be
                // as good as any, but says so, and its wallet can replace it
                // with a proof at an indexed anchor. One the index holds
                // but the scan has not reached waits for depth like any.
                let waiting = (landed.is_none()
                    && matches!(record.claim.handoff, CoinHandoff::Proof(_)))
                .then(|| NO_PUBLICATION_EVIDENCE.to_string());
                let confirmations = landed.as_ref().map_or(0, |landed| {
                    Self::confirmations(&scan.lock().unwrap(), landed)
                });
                if confirmations < self.config.depth.max(1) {
                    settled.waiting += 1;
                    // The snapshot carries the reason as it was: most passes
                    // change nothing, and take no lock for it.
                    if record.waiting != waiting {
                        let mut store = self.store.lock().unwrap();
                        if let Some(held) =
                            store.records.get_mut(slot).filter(|held| still_held(held))
                        {
                            if waiting.is_some() {
                                eprintln!(
                                    "bridge: claim {} has a completed proof without publication evidence at its anchor",
                                    hex::encode(record.key)
                                );
                            }
                            held.waiting = waiting;
                        }
                    }
                    return Ok(());
                }
                let payout = Payout {
                    key: hex::encode(record.key),
                    script: hex::encode(record.claim.opening.onchain_script().unwrap_or_default()),
                    value: proof.coin.amount.0,
                    anchor: hex::encode(proof.anchor.digest()),
                    height: landed.expect("counted").height,
                    confirmations,
                    recorded_at: now(),
                    lightning: None,
                };
                // The evidence that authorised this payout, decided again
                // on every reopen; a completed proof's handoff is its own.
                if let CoinHandoff::Pending(_) = &record.claim.handoff {
                    completed = Some(*proof);
                }
                if record.claim.opening.lightning_invoice().is_some() {
                    ClaimState::LightningPending {
                        payout,
                        reason: None,
                    }
                } else {
                    ClaimState::Recorded { payout }
                }
            }
        };
        let mut store = self.store.lock().unwrap();
        if !store.records.get(slot).is_some_and(still_held) {
            return Ok(());
        }
        store.append(&LogEntry::Settled {
            key: hex::encode(record.key),
            state: state.clone(),
            completed: completed.as_ref().map(ToString::to_string),
        })?;
        let held = &mut store.records[slot];
        held.state = state.clone();
        held.waiting = None;
        if completed.is_some() {
            held.completed = completed;
        }
        drop(store);
        self.verified_proofs.lock().unwrap().remove(&record.key);
        match state {
            ClaimState::Recorded { .. } => settled.recorded.push(record.key),
            ClaimState::Expired => settled.expired.push(record.key),
            ClaimState::Rejected { .. } => settled.rejected.push(record.key),
            ClaimState::LightningPending { .. } => settled.waiting += 1,
            ClaimState::Acknowledged => unreachable!("settled to a settled state"),
        }
        Ok(())
    }

    /// Pay finalised Lightning claims, retaining unknown outcomes across
    /// restarts. A payment hash is reserved by one claim at admission; the
    /// LND node identity and intent are durable before the first send.
    pub async fn pay_lightning(&self) -> io::Result<()> {
        self.pay_lightning_at(now()).await
    }

    async fn pay_lightning_at(&self, timestamp: u64) -> io::Result<()> {
        let Some(lnd) = &self.lightning else {
            return Ok(());
        };
        let _one_pass = self.paying.lock().await;
        // A payout needs no coin handoff or historical paid claims. Copy
        // only finalised pending destinations and their recovery metadata.
        let pending: Vec<LightningClaim> = self
            .store
            .lock()
            .unwrap()
            .records
            .iter()
            .filter_map(|record| {
                let ClaimState::LightningPending { payout, .. } = &record.state else {
                    return None;
                };
                // Never pay a claim this bridge's prover does not decide.
                if !record.decided(&self.prover, self.uniqueness_window) {
                    return None;
                }
                Some(LightningClaim {
                    key: record.key,
                    invoice: record
                        .claim
                        .opening
                        .lightning_invoice()
                        .expect("Lightning state has invoice")
                        .to_string(),
                    value: record.claim.coin().amount.0,
                    payout: payout.clone(),
                    lightning_node: record.lightning_node.clone(),
                    lightning_fee_limit_sats: record.lightning_fee_limit_sats,
                })
            })
            .collect();
        for record in pending {
            let payout = &record.payout;
            let invoice_text = record.invoice.as_str();
            let invoice = parse_lightning_invoice(invoice_text, Some(lnd.capability().network), 0)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "stored Lightning invoice is invalid",
                    )
                })?;
            let fee_limit_sats = record
                .lightning_fee_limit_sats
                .unwrap_or(lnd.capability().fee_limit_sats);
            let lookup = lnd
                .lookup(&invoice.payment_hash, record.value, fee_limit_sats)
                .await;
            let payment = match lookup {
                Ok(Payment::InFlight) => {
                    self.lightning_waiting(
                        &record,
                        payout,
                        "Lightning payment is in flight; waiting for settlement",
                    )?;
                    continue;
                }
                Ok(Payment::Succeeded { .. }) if record.lightning_node.is_none() => {
                    self.lightning_waiting(&record, payout, "invoice was already paid outside this withdrawal; manual recovery required")?;
                    continue;
                }
                Ok(payment @ Payment::Succeeded { .. }) => payment,
                Ok(Payment::Missing | Payment::Failed(_)) => {
                    if invoice.expires_at <= timestamp {
                        self.lightning_waiting(&record, payout, "Lightning invoice expired unpaid; funds remain in this claim and need operator recovery")?;
                        continue;
                    }
                    if record.lightning_node.is_none() {
                        let mut store = self.store.lock().unwrap();
                        store.append(&LogEntry::LightningAttempt {
                            key: hex::encode(record.key),
                            node_id: lnd.node_id().to_string(),
                            fee_limit_sats,
                        })?;
                        store
                            .records
                            .iter_mut()
                            .find(|r| r.key == record.key)
                            .expect("held claim")
                            .lightning_node = Some(lnd.node_id().to_string());
                        store
                            .records
                            .iter_mut()
                            .find(|r| r.key == record.key)
                            .expect("held claim")
                            .lightning_fee_limit_sats = Some(fee_limit_sats);
                    }
                    match lnd
                        .send(
                            invoice_text,
                            &invoice.payment_hash,
                            record.value,
                            fee_limit_sats,
                        )
                        .await
                    {
                        Ok(payment) => payment,
                        Err(_) => {
                            self.lightning_waiting(&record, payout, "Lightning payment outcome unknown; checking the node before any retry")?;
                            continue;
                        }
                    }
                }
                Err(_) => {
                    self.lightning_waiting(
                        &record,
                        payout,
                        "Lightning payment lookup unavailable; no new payment submitted",
                    )?;
                    continue;
                }
            };
            match payment {
                Payment::Succeeded { preimage, fee_msat } => {
                    let mut payout = payout.clone();
                    payout.recorded_at = timestamp;
                    payout.lightning = Some(LightningPayout {
                        invoice: invoice_text.to_string(),
                        payment_hash: hex::encode(invoice.payment_hash),
                        preimage,
                        fee_msat,
                    });
                    let state = ClaimState::Recorded { payout };
                    let mut store = self.store.lock().unwrap();
                    store.append(&LogEntry::Settled {
                        key: hex::encode(record.key),
                        state: state.clone(),
                        completed: None,
                    })?;
                    store
                        .records
                        .iter_mut()
                        .find(|r| r.key == record.key)
                        .expect("held claim")
                        .state = state;
                }
                Payment::Failed(reason) => {
                    self.lightning_waiting(
                        &record,
                        payout,
                        &format!("Lightning routing failed ({reason}); retrying this same claim"),
                    )?;
                }
                Payment::InFlight | Payment::Missing => {
                    self.lightning_waiting(
                        &record,
                        payout,
                        "Lightning payment is pending; checking the node before any retry",
                    )?;
                }
            }
        }
        Ok(())
    }

    fn lightning_waiting(
        &self,
        record: &LightningClaim,
        payout: &Payout,
        reason: &str,
    ) -> io::Result<()> {
        let state = ClaimState::LightningPending {
            payout: payout.clone(),
            reason: Some(reason.to_string()),
        };
        let mut store = self.store.lock().unwrap();
        if store
            .find(&record.key)
            .is_some_and(|held| held.state == state)
        {
            return Ok(());
        }
        store.append(&LogEntry::Settled {
            key: hex::encode(record.key),
            state: state.clone(),
            completed: None,
        })?;
        store
            .records
            .iter_mut()
            .find(|r| r.key == record.key)
            .expect("held claim")
            .state = state;
        Ok(())
    }

    /// One payout pass, for a bridge with a payer; a no-op without one.
    ///
    /// Signed payouts are checked in signing order until six confirmations,
    /// and broadcast again, unchanged, if absent from both the chain and mempool.
    /// Next the bridge builds a transaction for each unsigned on-chain payout
    /// using its spendable outputs. It logs each transaction before broadcast. A crash between the log and the
    /// broadcast leaves a logged transaction the next pass broadcasts; one
    /// before the log leaves nothing outside this process, so building anew
    /// is safe. Failed retries are isolated and retain their input reservations.
    /// New payouts stop at a log failure; shortfalls are reported once per
    /// claim and skip to the next claim. First broadcasts
    /// are isolated like retries. A claim whose
    /// value cannot cover its own fee is skipped and stays unpaid on L1.
    ///
    /// Returns the txids broadcast for the first time.
    pub async fn pay(&self) -> Result<Vec<Txid>, PayoutError> {
        let Some(payer) = &self.payer else {
            return Ok(Vec::new());
        };
        let _one_pass = self.paying.lock().await;
        // Keep just what the payer needs. Each claim can hold a handoff
        // up to `MAX_CLAIM_BYTES`.
        let recorded: Vec<RecordedClaim> = self
            .store
            .lock()
            .unwrap()
            .records
            .iter()
            .filter(|r| {
                matches!(r.state, ClaimState::Recorded { .. })
                    && r.claim.opening.onchain_script().is_some()
                    // Never sign a payout this bridge's prover does not decide.
                    && (r.transaction.is_some() || r.decided(&self.prover, self.uniqueness_window))
            })
            .map(|r| RecordedClaim {
                key: r.key,
                script: r
                    .claim
                    .opening
                    .onchain_script()
                    .expect("onchain payout")
                    .to_vec(),
                value: r.claim.coin().amount.0,
                transaction: r.transaction.clone(),
            })
            .collect();
        // Dust entries describe only unresolved claims, never historical payouts.
        let active: HashSet<_> = recorded
            .iter()
            .filter(|r| r.transaction.is_none())
            .map(|r| r.key)
            .collect();
        self.deferred_inputs
            .lock()
            .unwrap()
            .retain(|key, _| active.contains(key));
        self.build_reported
            .lock()
            .unwrap()
            .retain(|key| active.contains(key));
        self.dust_impossible
            .lock()
            .unwrap()
            .retain(|key| active.contains(key));
        // The bridge's own transactions: their unconfirmed change is spendable.
        let mut own: HashSet<Txid> = HashSet::new();
        let order = self.store.lock().unwrap().signing_order.clone();
        let by_key: std::collections::HashMap<_, _> = recorded.iter().map(|r| (r.key, r)).collect();
        let signed_records: Vec<_> = order
            .iter()
            .filter_map(|key| by_key.get(key).copied())
            .collect();
        let mut reserved: HashSet<_> = signed_records
            .iter()
            .flat_map(|r| {
                r.transaction
                    .as_ref()
                    .unwrap()
                    .tx
                    .input
                    .iter()
                    .map(|input| input.previous_output)
            })
            .collect();
        own.extend(
            signed_records
                .iter()
                .map(|r| r.transaction.as_ref().unwrap().txid()),
        );
        let unsigned: Vec<_> = recorded
            .iter()
            .filter(|r| {
                if r.transaction.is_some() || self.dust_impossible.lock().unwrap().contains(&r.key)
                {
                    return false;
                }
                if r.value < Payer::minimum_value(&r.script) {
                    self.dust_impossible.lock().unwrap().insert(r.key);
                    if self.build_reported.lock().unwrap().insert(r.key) {
                        eprintln!(
                            "bridge: withdrawal {} cannot cover the minimum fee and dust limit",
                            hex::encode(r.key)
                        );
                    }
                    return false;
                }
                true
            })
            .collect();
        let mut snapshot = None;
        if !unsigned.is_empty()
            || signed_records
                .iter()
                .any(|r| !self.final_payouts.lock().unwrap().contains(&r.key))
        {
            snapshot = match payer.payout_snapshot().await {
                Ok(snapshot) => Some(snapshot),
                Err(error) => {
                    eprintln!("bridge: payout recheck unavailable: {error}");
                    None
                }
            };
            if let Some((mempool, tip)) = &snapshot {
                for record in signed_records {
                    if self.final_payouts.lock().unwrap().contains(&record.key) {
                        continue;
                    }
                    let signed = record.transaction.as_ref().unwrap();
                    let result = async {
                        match payer
                            .payout_depth(signed.txid(), mempool.as_ref(), *tip)
                            .await?
                        {
                            Some(depth) if depth >= 6 => {
                                self.final_payouts.lock().unwrap().insert(record.key);
                            }
                            Some(_) => {}
                            None => {
                                payer.broadcast(&signed.tx).await?;
                                payer.wait_until_ingested(signed.txid()).await?;
                            }
                        }
                        Ok::<_, PayoutError>(())
                    }
                    .await;
                    let mut failures = self.retry_failures.lock().unwrap();
                    match result {
                        Err(error) => {
                            let message = error.to_string();
                            if failures.get(&record.key) != Some(&message) {
                                eprintln!(
                                    "bridge: payout {} retry failed: {message}",
                                    signed.txid()
                                );
                                failures.insert(record.key, message);
                            }
                        }
                        Ok(()) => {
                            failures.remove(&record.key);
                        }
                    }
                }
            }
        }
        let mut sent = Vec::new();
        let mut utxos = if unsigned.is_empty() {
            Vec::new()
        } else {
            payer
                .utxos(&own, snapshot.as_ref().and_then(|(pool, _)| pool.as_ref()))
                .await?
                .into_iter()
                .filter(|(outpoint, _)| !reserved.contains(outpoint))
                .collect::<Vec<_>>()
        };
        for record in unsigned {
            utxos.sort_unstable();
            if self.deferred_inputs.lock().unwrap().get(&record.key) == Some(&utxos) {
                continue;
            }
            let signed = match payer.build(&utxos, &record.script, record.value, &record.key) {
                Ok(signed) => signed,
                Err(e @ (PayoutError::BelowDust { .. } | PayoutError::TooHeavy { .. })) => {
                    self.deferred_inputs
                        .lock()
                        .unwrap()
                        .insert(record.key, utxos.clone());
                    if self.build_reported.lock().unwrap().insert(record.key) {
                        eprintln!(
                            "bridge: withdrawal {} has no payout: {e}",
                            hex::encode(record.key)
                        );
                    }
                    continue;
                }
                Err(e @ PayoutError::InsufficientFunds { .. }) => {
                    // Not cached: any new funding may cover it next pass.
                    if self.build_reported.lock().unwrap().insert(record.key) {
                        eprintln!(
                            "bridge: withdrawal {} waits for funds: {e}",
                            hex::encode(record.key)
                        );
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            let txid = signed.txid();
            {
                let mut store = self.store.lock().unwrap();
                store
                    .append(&LogEntry::Signed {
                        key: hex::encode(record.key),
                        transaction: serialize_hex(&signed.tx),
                        fee: signed.fee,
                    })
                    .map_err(PayoutError::Log)?;
                let held = store
                    .records
                    .iter_mut()
                    .find(|r| r.key == record.key)
                    .expect("payout records are never removed");
                held.transaction = Some(signed.clone());
                store.signing_order.push(record.key);
            }
            self.deferred_inputs.lock().unwrap().remove(&record.key);
            self.build_reported.lock().unwrap().remove(&record.key);
            self.dust_impossible.lock().unwrap().remove(&record.key);
            reserved.extend(signed.tx.input.iter().map(|input| input.previous_output));
            own.insert(txid);
            utxos.retain(|(outpoint, _)| !reserved.contains(outpoint));
            let result = async {
                payer.broadcast(&signed.tx).await?;
                payer.wait_until_ingested(txid).await
            }
            .await;
            match result {
                Ok(()) => {
                    // Only expose change after backend ingestion; failed first
                    // broadcasts retain inputs but cannot fund dependent claims.
                    for (vout, output) in signed.tx.output.iter().enumerate().skip(2) {
                        if output.script_pubkey == payer.change_script() {
                            utxos.push((
                                ::bitcoin::OutPoint::new(txid, vout as u32),
                                output.value.to_sat(),
                            ));
                        }
                    }
                    sent.push(txid);
                }
                Err(error) => {
                    let message = error.to_string();
                    eprintln!("bridge: payout {txid} first broadcast failed: {message}");
                    self.retry_failures
                        .lock()
                        .unwrap()
                        .insert(record.key, message);
                }
            }
        }
        Ok(sent)
    }
}

/// Settle pending evidence against the canonical local history, completing
/// and deciding the proof with `prover`, the one the bridge holds for the
/// ledger's consensus window.
fn pending_outcome<S: SigilStore, P: AccountProver>(
    ledger: &impl WithLedger<S>,
    pending: &PendingCoin<P>,
    prover: &P,
) -> Outcome<P> {
    let end = pending.prepared.end;
    let start = InclusionStart::After(end);
    let (first, consensus, leaf_count) = ledger.with_ledger(|ledger| {
        (
            start.ordinal(ledger),
            ledger.config().consensus,
            ledger.history_leaf_count(),
        )
    });
    let Some(first) = first else {
        return Outcome::Waiting;
    };
    let age = u64::from(consensus.max_anchor_age);
    let Some(deadline) = (first - 1).checked_add(age) else {
        return Outcome::Waiting;
    };
    let nullifier = pending.nullifier();
    let publication = vrpc::canonical_inclusion_from(ledger, nullifier, start).filter(|proof| {
        (first..=deadline).contains(&proof.inclusion.block.ordinal) && proof.verify(&nullifier)
    });
    let Some(publication) = publication else {
        // A missing publication can also mean pruned or unreadable records.
        // A pruned node may still hold the admissible blocks after losing
        // the preceding history it needs to reconstruct the deadline window.
        let expired = deadline < leaf_count
            && (vrpc::candidate_expiry(ledger, nullifier, &end)
                .and_then(|proof| proof.verify(&nullifier, &end, consensus.uniqueness_window))
                .is_some_and(|covered| covered >= age)
                || ledger.with_ledger(|ledger| {
                    ledger.retained_nullifier_absent(&nullifier, first, deadline)
                }));
        return if expired {
            Outcome::Expired
        } else {
            Outcome::Waiting
        };
    };
    if !publication.matches_sigil(&pending.prepared.sigil) {
        return Outcome::Rejected(
            "superseded by another sigil at the same nullifier; submit a later handoff or completed proof"
                .into(),
        );
    }
    let published_at = publication.root;
    let Ok(chain) = consistency_between_roots(ledger, &end.digest(), &published_at.digest(), age)
    else {
        return Outcome::Waiting;
    };
    match pending
        .clone()
        .complete(publication, published_at, chain, prover)
    {
        Ok(proof) if prover.verify_coin(&proof) => Outcome::Proven(Box::new(proof)),
        Ok(_) => Outcome::Rejected("completed proof does not verify".into()),
        Err(e) => Outcome::Rejected(format!("{e:?}")),
    }
}

/// Whether `landed`'s DA block is on the branch the scan holds, by the
/// scan trail of its last blocks. A block below the trail is past the
/// deepest reorganisation the node repairs; with no trail (an in-memory
/// ledger fed blocks directly) there is no branch to tell apart.
fn on_scanned_branch(
    trail: &std::collections::VecDeque<Cursor>,
    landed: &BlockPublications,
) -> bool {
    match trail.front() {
        Some(oldest) if landed.height >= oldest.height => trail.iter().any(|scanned| {
            scanned.height == landed.height && hex::encode(scanned.block_hash) == landed.block_hash
        }),
        _ => true,
    }
}

/// The ordinal of `root`'s newest block in `ledger`'s history, if the
/// ledger has had `root`.
fn ordinal_of<S: SigilStore>(ledger: &VrpcService<S>, root: &StateRoot) -> Option<u64> {
    ledger
        .ledger()
        .lock()
        .unwrap()
        .history_leaf_count_of(&root.digest())?
        .checked_sub(1)
}

/// Only what a Lightning payout pass needs; the handoff remains in Store.
struct LightningClaim {
    key: Digest,
    invoice: String,
    value: u64,
    payout: Payout,
    lightning_node: Option<String>,
    lightning_fee_limit_sats: Option<u64>,
}

/// A recorded on-chain payout as the payer reads it.
struct RecordedClaim {
    key: Digest,
    script: Vec<u8>,
    /// The coin's value in satoshis.
    value: u64,
    transaction: Option<SignedPayout>,
}

enum Outcome<P: AccountProver> {
    Waiting,
    Expired,
    Rejected(String),
    Proven(Box<CoinProof<P>>),
}

// ---- HTTP

#[derive(Serialize)]
struct StatusResponse {
    /// The bridge's x-only key, hex: what wallets pin acknowledgements to.
    bridge: String,
    receipt_key: String,
    depth: u32,
    scripts: Vec<&'static str>,
    min_value: u64,
    /// The most one withdrawal may be, when there is a ceiling.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_value: Option<u64>,
    /// The post gate, when a new coin needs a withdrawal token.
    #[serde(skip_serializing_if = "Option::is_none")]
    gate: Option<GateResponse>,
    claims: usize,
    payouts_recorded: usize,
    paid: usize,
    /// `recorded`: no L1 transaction is made. `broadcast`: each payout is
    /// a transaction from `address`.
    payouts: &'static str,
    /// The address payouts are made from, when they are broadcast.
    #[serde(skip_serializing_if = "Option::is_none")]
    address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lightning: Option<LightningCapability>,
}

#[derive(Serialize)]
struct GateResponse {
    /// The name withdrawal tokens are bound to.
    issuer: String,
    epoch: String,
    /// The token key's public half: a compressed P-384 point, hex.
    key: String,
    /// Tokens one post earns: the requests `POST /tokens` takes.
    tokens: usize,
    /// Text a post must contain besides the wallet's code.
    require: Vec<String>,
}

#[derive(Deserialize)]
struct TokensRequest {
    /// The post's address on X.
    post: String,
    /// The post secret, hex: what the post's code derives from.
    secret: String,
    /// The token requests, hex, one after another.
    requests: String,
}

#[derive(Serialize)]
struct TokensResponse {
    /// The token responses, hex, in the order of the requests.
    responses: String,
}

#[derive(Serialize)]
struct AcknowledgedResponse {
    key: String,
    /// The bridge's BIP340 signature over the key, hex.
    acknowledgement: String,
    new: bool,
    #[serde(flatten)]
    state: StateResponse,
}

#[derive(Serialize)]
struct RecordResponse {
    key: String,
    script: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    invoice: Option<String>,
    value: u64,
    acknowledgement: String,
    received_at: u64,
    #[serde(flatten)]
    state: StateResponse,
    #[serde(flatten)]
    transaction: Option<TransactionResponse>,
}

/// The transaction details recorded at signing.
#[derive(Serialize)]
struct TransactionResponse {
    txid: String,
    /// Satoshis of fee, taken from the withdrawal's value.
    fee: u64,
    /// Total mining fee, including any discarded bridge change.
    transaction_fee: u64,
    /// Satoshis the script receives.
    paid: u64,
}

impl TransactionResponse {
    fn of<P: AccountProver>(record: &Record<P>) -> Option<Self> {
        record.transaction.as_ref().map(|signed| Self {
            txid: signed.txid().to_string(),
            fee: record.claim.coin().amount.0 - signed.paid(),
            transaction_fee: signed.fee,
            paid: signed.paid(),
        })
    }
}

/// A payout as the API tells it, in the public list and in a claim's
/// record alike: what its L1 transaction carries, and when it was recorded.
/// Not the ledger anchor it was proved under, the DA height of the sigil's
/// block or the confirmations counted from it (which give the height
/// back): those place an L1 payout at one ledger block, often one sigil,
/// and the spec has the payout link to nothing on the ledger. Every route
/// that tells a payout is open to whoever names its key, and a paid
/// claim's key is public (the list and the payout's `OP_RETURN` carry it),
/// so the bridge keeps them in its own record ([`Payout`]) and its log.
#[derive(Serialize)]
struct PublicPayout {
    key: String,
    script: String,
    value: u64,
    recorded_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    lightning: Option<LightningPayout>,
}

impl From<&Payout> for PublicPayout {
    fn from(payout: &Payout) -> Self {
        Self {
            key: payout.key.clone(),
            script: payout.script.clone(),
            value: payout.value,
            recorded_at: payout.recorded_at,
            lightning: payout.lightning.clone(),
        }
    }
}

/// [`ClaimState`] as the API tells it, with the payout type and no ledger location.
#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum StateResponse {
    Acknowledged {
        /// Why the claim is not settled, when it waits for something other
        /// than its sigil landing with depth ([`Record::waiting`]).
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    LightningPending {
        payout: PublicPayout,
        reason: Option<String>,
    },
    PayoutRecorded {
        payout: PublicPayout,
    },
    Paid {
        payout: PublicPayout,
    },
    Expired,
    Rejected {
        reason: String,
    },
}

impl StateResponse {
    /// `state` as the API tells it, with what an acknowledged claim waits
    /// for if that is known.
    fn of(state: &ClaimState, waiting: Option<&str>) -> Self {
        match state {
            ClaimState::Acknowledged => Self::Acknowledged {
                reason: waiting.map(str::to_string),
            },
            ClaimState::LightningPending { payout, reason } => Self::LightningPending {
                payout: payout.into(),
                reason: reason.clone(),
            },
            ClaimState::Recorded { payout } if payout.lightning.is_some() => Self::Paid {
                payout: payout.into(),
            },
            ClaimState::Recorded { payout } => Self::PayoutRecorded {
                payout: payout.into(),
            },
            ClaimState::Expired => Self::Expired,
            ClaimState::Rejected { reason } => Self::Rejected {
                reason: reason.clone(),
            },
        }
    }
}

/// A row of `GET /payouts`.
#[derive(Serialize)]
struct PayoutResponse {
    #[serde(flatten)]
    payout: PublicPayout,
    #[serde(flatten)]
    transaction: Option<TransactionResponse>,
}

fn record_response<P: AccountProver>(record: &Record<P>) -> RecordResponse {
    RecordResponse {
        key: hex::encode(record.key),
        script: hex::encode(record.claim.opening.onchain_script().unwrap_or_default()),
        invoice: record.claim.opening.lightning_invoice().map(str::to_string),
        value: record.claim.coin().amount.0,
        acknowledgement: hex::encode(record.acknowledgement.0.serialize()),
        received_at: record.received_at,
        state: StateResponse::of(&record.state, record.waiting.as_deref()),
        transaction: TransactionResponse::of(record),
    }
}

/// The bridge's HTTP API.
pub fn router<S, P>(bridge: SharedBridge<S, P>) -> Router
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    Router::new()
        .route("/health", get(health::<S, P>))
        .route("/status", get(status::<S, P>))
        .route("/claims", post(submit::<S, P>))
        .route("/gated-claims", post(submit_gated::<S, P>))
        .route("/tokens", post(tokens::<S, P>))
        .route("/tokens/check", post(check_token::<S, P>))
        .route("/lightning/check", post(check_lightning::<S, P>))
        .route(
            "/lightning/address/{address}",
            get(lightning_address::<S, P>),
        )
        .route(
            "/lightning/address/{address}/invoice/{sats}",
            get(lightning_address_invoice::<S, P>),
        )
        .route("/claims/{key}", get(claim::<S, P>))
        .route("/payouts", get(payouts::<S, P>))
        .with_state(bridge)
        .layer(DefaultBodyLimit::max(MAX_CLAIM_BYTES))
        .layer(crate::rpc::timeout())
        .layer(crate::rpc::cors())
}

/// Serve the bridge on `addr`, as every service of a node is served
/// ([`crate::rpc::serve`]).
pub async fn serve<S, P>(bridge: SharedBridge<S, P>, addr: &str) -> io::Result<()>
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    let listener = tokio::net::TcpListener::bind(addr).await?;
    serve_on(listener, bridge, crate::rpc::HEADER_TIMEOUT).await
}

/// Serve the bridge on `listener`, closing a connection that takes longer
/// than `header_timeout` to send the head of a request: the node's services
/// share its file descriptors, so idle connections to one would stop all.
async fn serve_on<S, P>(
    listener: tokio::net::TcpListener,
    bridge: SharedBridge<S, P>,
    header_timeout: Duration,
) -> io::Result<()>
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    crate::rpc::serve_with(listener, router(bridge), header_timeout).await
}

/// Run a settlement pass every [`SETTLE_SECS`], and a payout pass after it.
pub fn spawn_settler<S, P>(bridge: SharedBridge<S, P>)
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(SETTLE_SECS)).await;
            match bridge.settle().await {
                Ok(settled) => {
                    for key in &settled.recorded {
                        println!("bridge: recorded Bitcoin payout {}", hex::encode(key));
                    }
                }
                Err(e) => eprintln!("bridge: settlement failed: {e}"),
            }
            if let Err(error) = bridge.pay_lightning().await {
                eprintln!("bridge: Lightning payout pass failed: {error}");
            }
            match bridge.pay().await {
                Ok(sent) => {
                    for txid in sent {
                        println!("bridge: broadcast payout {txid}");
                    }
                }
                Err(e) => eprintln!("bridge: payout failed: {e}"),
            }
        }
    });
}

async fn health<S, P>(State(bridge): State<SharedBridge<S, P>>) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    if bridge.store.lock().unwrap().write_failed {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "claim log write failed; restart required",
        )
    } else {
        (StatusCode::OK, "OK")
    }
}

async fn status<S, P>(State(bridge): State<SharedBridge<S, P>>) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    let store = bridge.store.lock().unwrap();
    let records = &store.records;
    let config = bridge.config();
    let (payouts_recorded, paid) =
        records
            .iter()
            .fold((0, 0), |(recorded, paid), record| match &record.state {
                ClaimState::Recorded { payout } if payout.lightning.is_some() => {
                    (recorded, paid + 1)
                }
                ClaimState::Recorded { .. } => (recorded + 1, paid),
                _ => (recorded, paid),
            });
    Json(StatusResponse {
        bridge: hex::encode(config.key.public().to_bytes()),
        receipt_key: hex::encode(config.receipt_key.to_bytes()),
        depth: config.depth,
        scripts: config
            .policy
            .scripts
            .iter()
            .map(|s| ScriptType::name(*s))
            .collect(),
        min_value: config.policy.min_value.0,
        max_value: config.policy.max_value.map(|max| max.0),
        gate: bridge.gate.as_ref().map(|gate| GateResponse {
            issuer: gate.config().issuer.clone(),
            epoch: gate.config().epoch.clone(),
            key: hex::encode(gate.public_key()),
            tokens: gate.config().tokens,
            require: gate.config().require.clone(),
        }),
        claims: records.len(),
        payouts_recorded,
        paid,
        payouts: if bridge.payer.is_some() {
            "broadcast"
        } else {
            "recorded"
        },
        address: bridge.payer.as_ref().map(|p| p.address().to_string()),
        lightning: bridge
            .lightning
            .as_ref()
            .map(|lnd| lnd.capability().clone()),
    })
}

async fn submit<S, P>(State(bridge): State<SharedBridge<S, P>>, body: Bytes) -> Response
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    admit(&bridge, &body, None).await
}

/// `POST /gated-claims`: a withdrawal token and then the claim, in one
/// body. The token is the RFC's `Token` structure, a fixed length, so the
/// claim starts right after it.
async fn submit_gated<S, P>(State(bridge): State<SharedBridge<S, P>>, body: Bytes) -> Response
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    if body.len() < TOKEN_LEN {
        return (
            StatusCode::BAD_REQUEST,
            "not a token and a withdrawal claim",
        )
            .into_response();
    }
    let (token, claim) = body.split_at(TOKEN_LEN);
    admit(&bridge, claim, Some(token)).await
}

/// `POST /tokens/check`: whether a withdrawal token would admit a new coin
/// now. `204` if so, and on a bridge with no gate; `403` with the reason.
async fn check_token<S, P>(State(bridge): State<SharedBridge<S, P>>, body: Bytes) -> Response
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    match bridge.check_token(&body).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (StatusCode::FORBIDDEN, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct LightningCheck {
    invoice: String,
    amount: u64,
}

async fn check_lightning<S, P>(
    State(bridge): State<SharedBridge<S, P>>,
    Json(request): Json<LightningCheck>,
) -> Response
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    match bridge
        .check_lightning(&request.invoice, request.amount)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
    }
}

/// `GET /lightning/address/{address}`: what the address's service takes.
async fn lightning_address<S, P>(
    State(bridge): State<SharedBridge<S, P>>,
    RoutePath(address): RoutePath<String>,
) -> Response
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    match bridge.lightning_address(&address).await {
        Ok(pay) => Json(pay).into_response(),
        Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
    }
}

/// `GET /lightning/address/{address}/invoice/{sats}`: a checked invoice
/// of exactly `sats` from the address's service. Marked `no-store`: an
/// invoice is single-use, and one a shared cache handed two wallets asking
/// the same amount of the same address would let both spend a coin for a
/// payout only one claim can have.
async fn lightning_address_invoice<S, P>(
    State(bridge): State<SharedBridge<S, P>>,
    RoutePath((address, sats)): RoutePath<(String, u64)>,
) -> Response
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    let no_store = [(header::CACHE_CONTROL, "no-store")];
    match bridge.lightning_address_invoice(&address, sats).await {
        Ok(invoice) => (no_store, Json(invoice)).into_response(),
        Err(error) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            no_store,
            error.to_string(),
        )
            .into_response(),
    }
}

/// `POST /tokens`: the withdrawal tokens a post earns. A lookup of the post
/// is counted against the request's [`Caller`].
async fn tokens<S, P>(
    State(bridge): State<SharedBridge<S, P>>,
    caller: Caller,
    Json(request): Json<TokensRequest>,
) -> Response
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    let Some(gate) = bridge.gate() else {
        return (StatusCode::NOT_FOUND, "this bridge has no post gate").into_response();
    };
    let (Some(secret), Ok(requests)) = (
        parse_digest(&request.secret),
        hex::decode(&request.requests),
    ) else {
        return (StatusCode::BAD_REQUEST, "malformed secret or requests").into_response();
    };
    match gate.issue(caller, &request.post, &secret, &requests).await {
        Ok(responses) => Json(TokensResponse {
            responses: hex::encode(responses),
        })
        .into_response(),
        Err(e @ (IssueError::Unavailable | IssueError::Storage)) => {
            (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response()
        }
        Err(e @ IssueError::TooMany) => {
            (StatusCode::TOO_MANY_REQUESTS, e.to_string()).into_response()
        }
        Err(e @ (IssueError::NotAPost | IssueError::Requests)) => {
            (StatusCode::BAD_REQUEST, e.to_string()).into_response()
        }
        Err(e) => (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()).into_response(),
    }
}

async fn admit<S, P>(bridge: &SharedBridge<S, P>, body: &[u8], token: Option<&[u8]>) -> Response
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    let Some(claim) = glass_core::wire::decode_exact::<WithdrawalClaim<P>>(body) else {
        return (StatusCode::BAD_REQUEST, "not a withdrawal claim").into_response();
    };
    match bridge.submit_with(claim, token).await {
        Ok(acknowledged) => (
            if acknowledged.new {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            },
            Json(AcknowledgedResponse {
                key: hex::encode(acknowledged.key),
                acknowledgement: hex::encode(acknowledged.acknowledgement.0.serialize()),
                new: acknowledged.new,
                state: StateResponse::of(&acknowledged.state, acknowledged.waiting.as_deref()),
            }),
        )
            .into_response(),
        Err(SubmitError::Storage) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            SubmitError::Storage.to_string(),
        )
            .into_response(),
        // A status of its own, so a wallet knows a claim was refused for
        // its token, and may be made again with another, without reading
        // the reason's words.
        Err(e @ (SubmitError::TokenRequired | SubmitError::BadToken | SubmitError::TokenSpent)) => {
            (StatusCode::FORBIDDEN, e.to_string()).into_response()
        }
        Err(e) => (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()).into_response(),
    }
}

async fn claim<S, P>(
    State(bridge): State<SharedBridge<S, P>>,
    RoutePath(key): RoutePath<String>,
) -> Response
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    let key = match parse_hex32(&key, "key") {
        Ok(key) => key,
        Err(response) => return response,
    };
    match bridge.record(&key) {
        Some(record) => Json(record_response(&record)).into_response(),
        None => (StatusCode::NOT_FOUND, "unknown claim").into_response(),
    }
}

async fn payouts<S, P>(State(bridge): State<SharedBridge<S, P>>) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    // Read in place: this route is open to anyone, and a copy of every
    // record with its claim per request would be theirs to ask for.
    let payouts: Vec<PayoutResponse> = bridge
        .store
        .lock()
        .unwrap()
        .records
        .iter()
        .filter_map(|record| match &record.state {
            ClaimState::Recorded { payout } if payout.lightning.is_none() => Some(PayoutResponse {
                payout: payout.into(),
                transaction: TransactionResponse::of(record),
            }),
            _ => None,
        })
        .collect();
    Json(payouts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publications::{PublishedBlock, PublishedTx};
    use glass_core::claim::coin::Coin;
    use glass_core::claim::sigil::Nullifier;
    use glass_core::claim::sigil::PublisherKey;
    use glass_core::claim::withdrawal::{WithdrawalOpening, verify_acknowledgement};
    use glass_core::relations::{AccountProver, Mock};
    use glass_core::resource::id::IDSeed;
    use glass_core::resource::value::Value;
    use glass_core::state::account::account_state::sent_coin_opening;
    use glass_core::testing::{
        bundle, genesis_account_at, genesis_account_state_at, range_vrpc, refresh_account_stub,
        sigil, sigil_anchored,
    };
    use glass_core::vrpc::{FullVrpc, Vrpc, VrpcConfig};
    use secp256k1::SecretKey;

    const B: u32 = glass_core::parameters::UNIQUENESS_WINDOW;
    const MOCK: Mock = Mock {
        uniqueness_window: B,
    };

    async fn mock_lightning() -> (Lnd, Arc<std::sync::atomic::AtomicUsize>) {
        mock_lightning_paying(Some("5000")).await
    }

    /// A node whose payment of the fixture hash succeeds, its HTTP answer
    /// lost; `amt` is what each send must carry (none for an invoice naming
    /// its own amount, which LND refuses alongside one).
    async fn mock_lightning_paying(
        amt: Option<&'static str>,
    ) -> (Lnd, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let paid = Arc::new(AtomicBool::new(false));
        let sends = Arc::new(AtomicUsize::new(0));
        let preimage = [7u8; 32];
        use bitcoin::hashes::{Hash, sha256};
        let hash = sha256::Hash::hash(&preimage).to_byte_array();
        let lookup_paid = paid.clone();
        let send_paid = paid.clone();
        let send_count = sends.clone();
        let router = Router::new()
            .route("/v2/router/track/{hash}", get(move || {
                let paid = lookup_paid.clone();
                async move {
                    if !paid.load(Ordering::SeqCst) { return (StatusCode::NOT_FOUND, Json(serde_json::json!({"code":5,"message":"payment isn't initiated"}))).into_response(); }
                    Json(serde_json::json!({"result":{"payment_hash":hex::encode(hash),"value_msat":"5000000","payment_preimage":hex::encode(preimage),"fee_msat":"1000","status":"SUCCEEDED"}})).into_response()
                }
            }))
            .route("/v2/router/send", post(move |Json(request): Json<serde_json::Value>| {
                let paid = send_paid.clone();
                let sends = send_count.clone();
                async move {
                    assert_eq!(request.get("amt").and_then(|a| a.as_str()), amt);
                    assert_eq!(request["fee_limit_sat"], "10");
                    assert_eq!(request["no_inflight_updates"], true);
                    sends.fetch_add(1, Ordering::SeqCst);
                    paid.store(true, Ordering::SeqCst);
                    // The payment succeeded but its HTTP response was lost.
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }));
        let url = crate::testing::spawn_router(router).await;
        (Lnd::test_at(&url, bitcoin::Network::Signet), sends)
    }

    #[tokio::test]
    async fn lightning_waits_for_depth_and_recovers_a_lost_success_after_restart() {
        use std::sync::atomic::Ordering;
        let (lnd, sends) = mock_lightning().await;
        let invoice = glass_core::testing::lightning_invoice(
            bitcoin::Network::Signet,
            [7u8; 32],
            now(),
            3_600,
            None,
        );
        let opening = WithdrawalOpening::Lightning {
            invoice: invoice.clone(),
            salt: [1; 32],
        };
        let second_opening = WithdrawalOpening::Lightning {
            invoice: invoice.clone(),
            salt: [2; 32],
        };
        let coin = Coin {
            identifier: [1; 32],
            recipient: opening.commitment(),
            amount: Value(5_000),
            anchor: StateRoot::empty(),
        };
        let second_coin = Coin {
            identifier: [2; 32],
            recipient: second_opening.commitment(),
            amount: Value(5_000),
            anchor: StateRoot::empty(),
        };
        let (ledger, pending, sigil_bundle) = sender(&[coin, second_coin], 0);
        let (_, other_pending, _) = sender(&[coin, second_coin], 1);
        let nullifier = pending.nullifier();
        let ledger = Arc::new(Mutex::new(ledger));
        let index = PublicationIndex::default();
        let dir = temp_dir("lightning-recovery");
        let bridge = Bridge::open(config(2), ledger.clone(), index.clone(), Some(&dir))
            .await
            .unwrap()
            .with_lightning(lnd.clone())
            .unwrap();
        bridge.check_lightning(&invoice, 5_000).await.unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        bridge.submit(claim.clone()).await.unwrap();
        assert!(bridge.check_lightning(&invoice, 5_000).await.is_err());
        let duplicate = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(other_pending)),
            opening: second_opening,
        };
        assert!(matches!(
            bridge.submit(duplicate).await,
            Err(SubmitError::Lightning(_))
        ));
        bridge.pay_lightning().await.unwrap();
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        ledger.lock().await.ingest_block(2, [sigil_bundle]);
        let root = ledger.lock().await.inclusion(nullifier).unwrap().root;
        land(&index, 2, root, nullifier);
        bridge.settle().await.unwrap();
        bridge.pay_lightning().await.unwrap();
        assert_eq!(sends.load(Ordering::SeqCst), 0, "below required depth");
        ledger
            .lock()
            .await
            .ingest_block(3, [bundle(&[sigil(2_000_000)])]);
        bridge.settle().await.unwrap();
        assert!(matches!(
            bridge.record(&claim.key()).unwrap().state,
            ClaimState::LightningPending { .. }
        ));
        bridge.pay_lightning().await.unwrap();
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        let waiting = bridge.record(&claim.key()).unwrap();
        let response = serde_json::to_value(record_response(&waiting)).unwrap();
        assert_eq!(response["state"], "lightning_pending");
        assert!(response["payout"].get("lightning").is_none());
        assert_eq!(waiting.lightning_node.as_deref(), Some(lnd.node_id()));
        drop(bridge);
        let bridge = Bridge::open(config(2), ledger, index, Some(&dir))
            .await
            .unwrap()
            .with_lightning(lnd)
            .unwrap();
        // Expiry does not hide an earlier successful payment from recovery.
        bridge.pay_lightning_at(now() + 7_200).await.unwrap();
        let response =
            serde_json::to_value(record_response(&bridge.record(&claim.key()).unwrap())).unwrap();
        assert_eq!(response["state"], "paid");
        let proof = &response["payout"]["lightning"];
        assert_eq!(proof["invoice"], invoice);
        assert_eq!(proof["preimage"], hex::encode([7u8; 32]));
        assert_eq!(proof["fee_msat"], 1_000);
        assert_eq!(
            sends.load(Ordering::SeqCst),
            1,
            "no resend after lost success"
        );
        assert!(!bridge.submit(claim).await.unwrap().new);
        bridge.pay_lightning().await.unwrap();
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        drop(bridge);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_invoice_naming_the_coins_amount_is_paid_without_another() {
        use std::sync::atomic::Ordering;
        let (lnd, sends) = mock_lightning_paying(None).await;
        // What a Lightning address's LNURL-pay service hands out: an invoice
        // for exactly the amount asked, 5_000 sats.
        let invoice = glass_core::testing::lightning_invoice(
            bitcoin::Network::Signet,
            [7u8; 32],
            now(),
            3_600,
            Some(5_000_000),
        );
        let opening = WithdrawalOpening::Lightning {
            invoice: invoice.clone(),
            salt: [1; 32],
        };
        let wrong_opening = WithdrawalOpening::Lightning {
            invoice: invoice.clone(),
            salt: [2; 32],
        };
        let coin = Coin {
            identifier: [1; 32],
            recipient: opening.commitment(),
            amount: Value(5_000),
            anchor: StateRoot::empty(),
        };
        let wrong_coin = Coin {
            identifier: [2; 32],
            recipient: wrong_opening.commitment(),
            amount: Value(4_000),
            anchor: StateRoot::empty(),
        };
        let (ledger, pending, sigil_bundle) = sender(&[coin, wrong_coin], 0);
        let (_, wrong_pending, _) = sender(&[coin, wrong_coin], 1);
        let nullifier = pending.nullifier();
        let ledger = Arc::new(Mutex::new(ledger));
        let index = PublicationIndex::default();
        let dir = temp_dir("lightning-amounted");
        let bridge = Bridge::open(config(2), ledger.clone(), index.clone(), Some(&dir))
            .await
            .unwrap()
            .with_lightning(lnd)
            .unwrap();
        assert!(matches!(
            bridge.check_lightning(&invoice, 4_000).await,
            Err(SubmitError::Lightning(reason)) if reason.contains("different amount")
        ));
        bridge.check_lightning(&invoice, 5_000).await.unwrap();
        let wrong = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(wrong_pending)),
            opening: wrong_opening,
        };
        assert!(
            bridge.submit(wrong).await.is_err(),
            "a coin of another amount is never admitted for the invoice"
        );
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        bridge.submit(claim.clone()).await.unwrap();
        ledger.lock().await.ingest_block(2, [sigil_bundle]);
        let root = ledger.lock().await.inclusion(nullifier).unwrap().root;
        land(&index, 2, root, nullifier);
        ledger
            .lock()
            .await
            .ingest_block(3, [bundle(&[sigil(2_000_000)])]);
        bridge.settle().await.unwrap();
        bridge.pay_lightning().await.unwrap();
        assert_eq!(
            sends.load(Ordering::SeqCst),
            1,
            "sent with no amount of its own"
        );
        bridge.pay_lightning().await.unwrap();
        let ClaimState::Recorded { payout } = bridge.record(&claim.key()).unwrap().state else {
            panic!("the lost success is found by lookup")
        };
        assert_eq!(payout.value, 5_000);
        assert_eq!(payout.lightning.unwrap().invoice, invoice);
        drop(bridge);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn lightning_addresses_resolve_through_the_bridge_only_with_lightning() {
        const METADATA: &str = r#"[["text/plain","Sats for refund"]]"#;
        let service = Router::new()
            .route(
                "/.well-known/lnurlp/refund",
                get(|| async {
                    Json(serde_json::json!({"tag":"payRequest","callback":"http://pay.test/cb","minSendable":1_000,"maxSendable":20_000_000,"metadata":METADATA}))
                }),
            )
            .route(
                "/cb",
                get(|axum::extract::RawQuery(query): axum::extract::RawQuery| async move {
                    let msat: u64 = query.unwrap().strip_prefix("amount=").unwrap().parse().unwrap();
                    use bitcoin::hashes::{Hash, sha256};
                    let pr = lightning_invoice::InvoiceBuilder::new(lightning_invoice::Currency::Signet)
                        .description_hash(sha256::Hash::hash(METADATA.as_bytes()))
                        .payment_hash(sha256::Hash::hash(&[5u8; 32]))
                        .payment_secret(lightning_invoice::PaymentSecret([8u8; 32]))
                        .duration_since_epoch(Duration::from_secs(now()))
                        .expiry_time(Duration::from_secs(3_600))
                        .min_final_cltv_expiry_delta(18)
                        .amount_milli_satoshis(msat)
                        .build_signed(|m| {
                            secp256k1::SECP256K1.sign_ecdsa_recoverable(m, &SecretKey::from_slice(&[9u8; 32]).unwrap())
                        })
                        .unwrap()
                        .to_string();
                    Json(serde_json::json!({ "pr": pr }))
                }),
            );
        let url = crate::testing::spawn_router(service).await;
        let lnurl =
            crate::lnurl::Lnurl::test_at(url.trim_start_matches("http://").parse().unwrap());
        let coin = Coin {
            identifier: [1; 32],
            recipient: glass_core::resource::id::Address([1; 32]),
            amount: Value(5_000),
            anchor: StateRoot::empty(),
        };
        let ledger = Arc::new(Mutex::new(sender(&[coin], 0).0));
        let dir = temp_dir("lightning-address");
        let without = Bridge::open(
            config(2),
            ledger.clone(),
            PublicationIndex::default(),
            Some(&dir),
        )
        .await
        .unwrap()
        .with_lnurl(lnurl.clone());
        assert!(matches!(
            without.lightning_address("refund@pay.test").await,
            Err(SubmitError::Lightning(reason)) if reason.contains("disabled")
        ));
        drop(without);
        let (lnd, _) = mock_lightning_paying(None).await;
        let bridge = Arc::new(
            Bridge::open(config(2), ledger, PublicationIndex::default(), Some(&dir))
                .await
                .unwrap()
                .with_lightning(lnd)
                .unwrap()
                .with_lnurl(lnurl),
        );
        let base = crate::testing::spawn_router(router(bridge.clone())).await;
        let get = |uri: &str| {
            let url = format!("{base}{uri}");
            async move {
                let response = reqwest::get(url).await.unwrap();
                let cache = response
                    .headers()
                    .get(reqwest::header::CACHE_CONTROL)
                    .map(|value| value.to_str().unwrap().to_owned());
                (response.status(), response.text().await.unwrap(), cache)
            }
        };
        let (status, body, _) = get("/lightning/address/refund%40pay.test").await;
        assert_eq!(status, StatusCode::OK);
        let pay: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(pay["address"], "refund@pay.test");
        assert_eq!(pay["min_msat"], 1_000);
        assert_eq!(pay["max_msat"], 20_000_000);
        assert_eq!(pay["metadata"], METADATA);
        assert!(
            pay.get("callback").is_none(),
            "the callback stays with the bridge"
        );
        let (status, body, cache) = get("/lightning/address/refund%40pay.test/invoice/2000").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            cache.as_deref(),
            Some("no-store"),
            "a single-use invoice is never cached"
        );
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        let info = parse_lightning_invoice(got["invoice"].as_str().unwrap(), None, 0).unwrap();
        assert_eq!(info.amount_msat, Some(2_000_000));
        // The bridge's own policy applies before the service is asked.
        let (status, body, cache) = get("/lightning/address/refund%40pay.test/invoice/999").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert!(body.contains("1000"), "{body}");
        let (status, _, _) = get("/lightning/address/someone%40127.0.0.1").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        drop(bridge);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_expired_lightning_invoice_stays_unpaid_and_visible() {
        use std::sync::atomic::Ordering;
        let (lnd, sends) = mock_lightning().await;
        let timestamp = now();
        let invoice = glass_core::testing::lightning_invoice(
            bitcoin::Network::Signet,
            [7u8; 32],
            timestamp,
            3_600,
            None,
        );
        let opening = WithdrawalOpening::Lightning {
            invoice,
            salt: [1; 32],
        };
        let coin = Coin {
            identifier: [1; 32],
            recipient: opening.commitment(),
            amount: Value(5_000),
            anchor: StateRoot::empty(),
        };
        let (ledger, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let ledger = Arc::new(Mutex::new(ledger));
        let index = PublicationIndex::default();
        let dir = temp_dir("lightning-expiry");
        let bridge = Bridge::open(config(1), ledger.clone(), index.clone(), Some(&dir))
            .await
            .unwrap()
            .with_lightning(lnd.clone())
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        bridge.submit(claim.clone()).await.unwrap();
        ledger.lock().await.ingest_block(2, [sigil_bundle]);
        let root = ledger.lock().await.inclusion(nullifier).unwrap().root;
        land(&index, 2, root, nullifier);
        bridge.settle().await.unwrap();
        bridge.pay_lightning_at(timestamp + 3_600).await.unwrap();
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        drop(bridge);
        let reopened = Bridge::open(config(1), ledger, index, Some(&dir))
            .await
            .unwrap()
            .with_lightning(lnd)
            .unwrap();
        assert!(
            matches!(reopened.record(&claim.key()).unwrap().state, ClaimState::LightningPending { reason: Some(reason), .. } if reason.contains("expired unpaid"))
        );
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A completed proof whose anchor has no complete publication indexed
    /// says what it waits for, costs one verification however long it
    /// waits, and settles once the index holds the anchor's block.
    #[tokio::test]
    async fn a_proof_without_publication_evidence_says_so_and_settles_once_indexed() {
        let (opening, coin) = withdrawal(p2wpkh(2), 2, 5_000, 2);
        let (mut vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        vrpc.ingest_block(2, [sigil_bundle]);
        let publication = vrpc.inclusion(nullifier).unwrap();
        let root = publication.root;
        let chain = vrpc
            .root_consistency_between(&pending.prepared.end, &root)
            .unwrap()
            .proof;
        let proof = pending.complete(publication, root, chain, &MOCK).unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Proof(Box::new(proof)),
            opening,
        };
        let key = claim.key();
        // The ledger has the anchor; the index has only one of its block's
        // carriers, as after a reorganisation that did not land it whole.
        let index = PublicationIndex::default();
        index
            .record(PublishedBlock {
                ordinal: None,
                height: 2,
                block_hash: format!("{:064x}", 2),
                root: hex::encode(root.digest()),
                complete: false,
                txs: vec![PublishedTx {
                    txid: format!("{:064x}", 2),
                    nullifiers: vec![nullifier.to_string()],
                }],
            })
            .unwrap();
        let bridge = Bridge::open(config(1), Arc::new(Mutex::new(vrpc)), index.clone(), None)
            .await
            .unwrap();
        let acknowledged = bridge.submit(claim.clone()).await.unwrap();
        assert!(acknowledged.new && acknowledged.waiting.is_none());

        for _ in 0..3 {
            let settled = bridge.settle().await.unwrap();
            assert_eq!((settled.waiting, settled.recorded.len()), (1, 0));
        }
        assert!(bridge.verified_proofs.lock().unwrap().contains(&key));
        let record = bridge.record(&key).unwrap();
        assert_eq!(record.state, ClaimState::Acknowledged);
        assert_eq!(record.waiting.as_deref(), Some(NO_PUBLICATION_EVIDENCE));
        let response = serde_json::to_value(record_response(&record)).unwrap();
        assert_eq!(response["state"], "acknowledged");
        assert_eq!(response["reason"], NO_PUBLICATION_EVIDENCE);
        // The wallet's retry of the same claim is told too.
        let retried = bridge.submit(claim.clone()).await.unwrap();
        assert!(!retried.new);
        assert_eq!(retried.waiting.as_deref(), Some(NO_PUBLICATION_EVIDENCE));

        // Once the block is indexed complete, the same claim is paid.
        land(&index, 2, root, nullifier);
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![key]);
        let record = bridge.record(&key).unwrap();
        assert!(matches!(record.state, ClaimState::Recorded { .. }));
        assert!(record.waiting.is_none());
        assert!(
            serde_json::to_value(record_response(&record))
                .unwrap()
                .get("reason")
                .is_none()
        );
        assert!(bridge.verified_proofs.lock().unwrap().is_empty());
    }

    /// A settlement pass over many claims gives the ledger up between
    /// batches, so ingest and proof serving are not kept waiting for all.
    #[tokio::test]
    async fn settlement_releases_the_ledger_between_batches() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let withdrawals: Vec<(WithdrawalOpening, Coin)> = (0..2 * SETTLE_BATCH as u8 + 1)
            .map(|i| withdrawal(p2wpkh(i), i, 5_000, i))
            .collect();
        let coins: Vec<Coin> = withdrawals.iter().map(|(_, coin)| *coin).collect();
        let (vrpc, _, sigil_bundle) = sender(&coins, 0);
        let ledger = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let bridge = Bridge::open(config(1), ledger.clone(), index.clone(), None)
            .await
            .unwrap();
        let mut nullifier = None;
        for (i, (opening, _)) in withdrawals.iter().enumerate() {
            let pending = sender(&coins, i).1;
            nullifier = Some(pending.nullifier());
            bridge
                .submit(WithdrawalClaim {
                    handoff: CoinHandoff::Pending(Box::new(pending)),
                    opening: opening.clone(),
                })
                .await
                .unwrap();
        }
        let nullifier = nullifier.unwrap();
        ledger.lock().await.ingest_block(2, [sigil_bundle]);
        let root = ledger.lock().await.inclusion(nullifier).unwrap().root;
        land(&index, 2, root, nullifier);
        // Another user of the ledger, as ingest is: it runs whenever the
        // pass lets go.
        let turns = Arc::new(AtomicUsize::new(0));
        let other = tokio::spawn({
            let (ledger, turns) = (ledger.clone(), turns.clone());
            async move {
                loop {
                    drop(ledger.lock().await);
                    turns.fetch_add(1, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                }
            }
        });
        let settled = bridge.settle().await.unwrap();
        other.abort();
        assert_eq!(settled.recorded.len(), withdrawals.len());
        assert!(
            turns.load(Ordering::SeqCst) >= 3,
            "the ledger was free after each of three batches"
        );
    }

    #[test]
    fn old_bridge_logs_require_a_fresh_directory() {
        let dir = temp_dir("old-format");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(LOG_FILE), b"{}\n").unwrap();
        assert!(
            matches!(Store::<Mock>::open(Some(&dir), &MOCK, B), Err(error) if error.kind() == io::ErrorKind::InvalidData && error.to_string().contains("older bridge store format"))
        );
        std::fs::write(dir.join(FORMAT_FILE), b"1\n").unwrap();
        assert!(
            matches!(Store::<Mock>::open(Some(&dir), &MOCK, B), Err(error) if error.kind() == io::ErrorKind::InvalidData && error.to_string().contains("incompatible bridge store format"))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn p2wpkh(byte: u8) -> Vec<u8> {
        let mut s = vec![0x00, 0x14];
        s.extend_from_slice(&[byte; 20]);
        s
    }

    fn bridge_key() -> BridgeKey {
        BridgeKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap())
    }

    fn publisher() -> PublisherKey {
        PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap())
    }

    fn config(depth: u32) -> BridgeConfig {
        BridgeConfig {
            key: bridge_key(),
            receipt_key: publisher().public(),
            depth,
            policy: WithdrawalPolicy::default(),
        }
    }

    /// A sender whose sigil over `coins` the publisher admitted, with the
    /// receipt: the signed sigil, and the pending coin for `coins[index]`.
    /// The vRPC has one unrelated block; the sigil is not in it yet.
    fn sender(coins: &[Coin], index: usize) -> (FullVrpc, PendingCoin, Vec<u8>) {
        sender_on(range_vrpc(), coins, index)
    }

    fn sender_on<S: SigilStore>(
        vrpc: VrpcService<S>,
        coins: &[Coin],
        index: usize,
    ) -> (VrpcService<S>, PendingCoin, Vec<u8>) {
        let window = vrpc.uniqueness_window();
        sender_under(vrpc, coins, index, window)
    }

    /// [`sender_on`], proved under `window` whatever the ledger's.
    fn sender_under<S: SigilStore>(
        mut vrpc: VrpcService<S>,
        coins: &[Coin],
        index: usize,
        window: u32,
    ) -> (VrpcService<S>, PendingCoin, Vec<u8>) {
        let seed = IDSeed([5; 32]);
        let (id, state) = genesis_account_state_at(seed, StateRoot::genesis());
        let mut account = Mock {
            uniqueness_window: window,
        }
        .genesis(seed.salt(), state, 0)
        .unwrap();
        for coin in coins {
            account.state.sent = account.state.sent.append(&coin.outgoing_leaf());
        }
        refresh_account_stub(&mut account);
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
        let prepared = Mock {
            uniqueness_window: window,
        }
        .prepare_sigil(
            &account,
            7,
            signed,
            range.root,
            &range.range,
            &ancestry.proof,
        )
        .unwrap();
        let pending = PendingCoin {
            prepared,
            coin: coins[index],
            index: index as u64,
            opening: sent_coin_opening(coins, index).expect("in range"),
            receipt: publisher().receipt(&signed),
        };
        (vrpc, pending, bundle(&[signed]))
    }

    #[test]
    fn a_competing_occurrence_only_supersedes_within_the_candidates_live_interval() {
        let (_, coin) = withdrawal(p2wpkh(47), 47, 5_000, 47);
        for competitor_at_deadline in [true, false] {
            let (mut vrpc, pending, _) = sender(&[coin], 0);
            let (id, _) = genesis_account_at(IDSeed([5u8; 32]), StateRoot::genesis());
            let deadline = 1 + vrpc.max_anchor_age();
            let competitor = |vrpc: &mut FullVrpc, height| {
                let root = vrpc.ledger().lock().unwrap().root();
                let sigil = id.genesis_privkey().sign_account_state(
                    &glass_core::claim::sigil::AccountStateCommitment([7; 32]),
                    root.digest(),
                );
                assert_eq!(sigil.nullifier(), pending.nullifier());
                assert_eq!(vrpc.ingest_block(height, [bundle(&[sigil])]).accepted, 1);
            };
            for height in 2..deadline {
                let root = vrpc.ledger().lock().unwrap().root();
                vrpc.ingest_block(
                    height,
                    [bundle(&[sigil_anchored(
                        u128::from(height) + 500_000,
                        root,
                    )])],
                );
            }
            assert!(matches!(
                pending_outcome(
                    vrpc.ledger(),
                    &pending,
                    &Mock {
                        uniqueness_window: vrpc.uniqueness_window(),
                    },
                ),
                Outcome::Waiting
            ));
            if competitor_at_deadline {
                competitor(&mut vrpc, deadline);
                assert!(matches!(
                    pending_outcome(
                        vrpc.ledger(),
                        &pending,
                        &Mock {
                            uniqueness_window: vrpc.uniqueness_window(),
                        },
                    ),
                    Outcome::Rejected(_)
                ));
            } else {
                let root = vrpc.ledger().lock().unwrap().root();
                vrpc.ingest_block(deadline, [bundle(&[sigil_anchored(600_000, root)])]);
                assert!(matches!(
                    pending_outcome(
                        vrpc.ledger(),
                        &pending,
                        &Mock {
                            uniqueness_window: vrpc.uniqueness_window(),
                        },
                    ),
                    Outcome::Expired
                ));
                competitor(&mut vrpc, deadline + 1);
                assert!(matches!(
                    pending_outcome(
                        vrpc.ledger(),
                        &pending,
                        &Mock {
                            uniqueness_window: vrpc.uniqueness_window(),
                        },
                    ),
                    Outcome::Expired
                ));
            }
        }
    }

    #[test]
    fn retained_admissible_blocks_can_prove_expiry_without_a_window_proof() {
        let (_, coin) = withdrawal(p2wpkh(50), 50, 5_000, 50);
        let window = VrpcConfig {
            uniqueness_window: 4,
            max_anchor_age: 2,
            retention: 4,
        };
        let (mut vrpc, pending, _) = sender_on(Vrpc::new(window), &[coin], 0);
        for height in 2..5 {
            let root = vrpc.ledger().lock().unwrap().root();
            let filler = sigil_anchored(u128::from(height), root);
            assert_eq!(vrpc.ingest_block(height, [bundle(&[filler])]).accepted, 1);
        }
        let root = vrpc.ledger().lock().unwrap().root();
        let (id, _) = genesis_account_at(IDSeed([5; 32]), StateRoot::genesis());
        let late = id.genesis_privkey().sign_account_state(
            &glass_core::claim::sigil::AccountStateCommitment([7; 32]),
            root.digest(),
        );
        assert_eq!(late.nullifier(), pending.nullifier());
        assert_eq!(vrpc.ingest_block(5, [bundle(&[late])]).accepted, 1);

        // Blocks 2 and 3 are retained, but the deadline's window needs
        // older history and the tip window includes the late publication.
        assert_eq!(vrpc.ledger().lock().unwrap().first_retained_ordinal(), 2);
        assert!(
            vrpc::candidate_expiry(vrpc.ledger(), pending.nullifier(), &pending.prepared.end)
                .is_none()
        );
        assert!(matches!(
            pending_outcome(
                vrpc.ledger(),
                &pending,
                &Mock {
                    uniqueness_window: vrpc.uniqueness_window(),
                },
            ),
            Outcome::Expired
        ));
    }

    fn withdrawal(script: Vec<u8>, salt: u8, amount: u64, i: u8) -> (WithdrawalOpening, Coin) {
        let opening = WithdrawalOpening::Onchain {
            script,
            salt: [salt; 32],
        };
        let coin = Coin {
            identifier: [i; 32],
            recipient: opening.commitment(),
            amount: Value(amount),
            anchor: StateRoot::empty(),
        };
        (opening, coin)
    }

    /// Record the block at `height` whose commit produced `root` in the
    /// index, as the scan loop would.
    fn land(index: &PublicationIndex, height: u32, root: StateRoot, nullifier: Nullifier) {
        index
            .record(PublishedBlock {
                ordinal: None,
                height,
                block_hash: format!("{height:064x}"),
                root: hex::encode(root.digest()),
                complete: true,
                txs: vec![PublishedTx {
                    txid: format!("{height:064x}"),
                    nullifiers: vec![nullifier.to_string()],
                }],
            })
            .unwrap();
    }

    /// Record `claim` as acknowledged without admitting it: what the log of
    /// a bridge that admitted it under earlier rules holds.
    fn hold<S: SigilStore>(bridge: &Bridge<S>, claim: &WithdrawalClaim) {
        let key = claim.key();
        let acknowledgement = bridge.config.key.acknowledge(&key);
        let mut store = bridge.store.lock().unwrap();
        store
            .append(&LogEntry::Claimed {
                key: hex::encode(key),
                claim: claim.to_string(),
                acknowledgement: hex::encode(acknowledgement.0.serialize()),
                received_at: 0,
                token: None,
            })
            .unwrap();
        store.put(Record {
            key,
            claim: claim.clone(),
            acknowledgement,
            received_at: 0,
            state: ClaimState::Acknowledged,
            transaction: None,
            lightning_node: None,
            lightning_fee_limit_sats: None,
            completed: None,
            waiting: None,
        });
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("glass-bridge-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[tokio::test]
    async fn broadcasting_requires_a_durable_claim_log() {
        use crate::da::network::{BitcoinNetwork, RpcConfig};
        let payer = || {
            Payer::new(
                SecretKey::from_slice(&[7; 32]).unwrap(),
                &BitcoinNetwork::regtest(RpcConfig::new("http://127.0.0.1:18443")),
            )
        };
        let bridge = Bridge::open(
            config(1),
            Arc::new(Mutex::new(range_vrpc())),
            PublicationIndex::default(),
            None,
        )
        .await
        .unwrap();
        assert!(
            matches!(bridge.with_payer(payer()), Err(e) if e.kind() == io::ErrorKind::InvalidInput)
        );
        let dir = temp_dir("durable-payer");
        let bridge = Bridge::open(
            config(1),
            Arc::new(Mutex::new(range_vrpc())),
            PublicationIndex::default(),
            Some(&dir),
        )
        .await
        .unwrap();
        assert!(bridge.with_payer(payer()).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A signed but never broadcast transaction survives reopening, and a
    /// previously confirmed transaction lost in a reorg is sent again verbatim.
    #[tokio::test]
    async fn logged_payout_recovers_before_broadcast_and_after_a_reorg() {
        use crate::da::network::test_esplora;
        use ::bitcoin::{OutPoint, Txid, hashes::Hash};
        use axum::routing::{get, post};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let status = Arc::new(AtomicUsize::new(0)); // absent, confirmed, server error
        let broadcasts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let app = Router::new()
            .route("/blocks/tip/height", get(|| async { "1" }))
            .route("/tx/{txid}/status", get({
                let status = status.clone();
                move || { let status = status.clone(); async move {
                    match status.load(Ordering::SeqCst) {
                        0 => (StatusCode::OK, r#"{"confirmed":false}"#.to_string()),
                        1 => (StatusCode::OK, r#"{"confirmed":true,"block_height":1,"block_hash":"0000000000000000000000000000000000000000000000000000000000000001","block_time":1}"#.to_string()),
                        3 => (StatusCode::OK, r#"{"confirmed":true}"#.to_string()),
                        _ => (StatusCode::INTERNAL_SERVER_ERROR, "unavailable".to_string()),
                    }
                }}
            }))
            .route("/address/{address}/txs/mempool", get(|| async { "[]" }))
            .route("/tx", post({
                let status = status.clone(); let broadcasts = broadcasts.clone();
                move |body: String| { let status = status.clone(); let broadcasts = broadcasts.clone(); async move {
                    broadcasts.lock().unwrap().push(body);
                    status.store(1, Ordering::SeqCst);
                    "ok"
                }}
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = test_esplora(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let payer = || Payer::new(SecretKey::from_slice(&[7; 32]).unwrap(), &backend);
        let dir = temp_dir("payout-recovery");
        let (opening, coin) = withdrawal(p2wpkh(8), 8, 5_000, 8);
        let (vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir))
            .await
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        bridge.submit(claim.clone()).await.unwrap();
        vrpc.lock().await.ingest_block(2, [sigil_bundle]);
        let root = vrpc.lock().await.inclusion(nullifier).unwrap().root;
        land(&index, 2, root, nullifier);
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![claim.key()]);
        // Keep the original JSON log tag for claims recorded by earlier versions.
        let log = std::fs::read_to_string(dir.join("withdrawals.jsonl")).unwrap();
        let settlement: serde_json::Value =
            serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!(settlement["state"], "paid");
        let signed = payer()
            .build(
                &[(OutPoint::new(Txid::from_byte_array([1; 32]), 0), 5_100)],
                claim.opening.onchain_script().unwrap(),
                5_000,
                &claim.key(),
            )
            .unwrap();
        bridge
            .store
            .lock()
            .unwrap()
            .append(&LogEntry::Signed {
                key: hex::encode(claim.key()),
                transaction: serialize_hex(&signed.tx),
                fee: signed.fee,
            })
            .unwrap();
        drop(bridge); // crash after sync, before broadcast
        let bridge = Bridge::open(config(1), vrpc, index, Some(&dir))
            .await
            .unwrap()
            .with_payer(payer())
            .unwrap();
        assert_eq!(
            payer().payout_depth(signed.txid(), None, 1).await.unwrap(),
            None
        );

        let response =
            serde_json::to_value(record_response(&bridge.record(&claim.key()).unwrap())).unwrap();
        assert!(broadcasts.lock().unwrap().is_empty());
        assert_eq!(response["state"], "payout_recorded");
        assert_eq!(response["txid"], signed.txid().to_string());
        let fee = response["fee"].as_u64().unwrap();
        assert_eq!(response["paid"].as_u64().unwrap() + fee, 5_000);
        assert_eq!(response["transaction_fee"], fee + 100);

        bridge.pay().await.unwrap();
        bridge.pay().await.unwrap(); // observes confirmation
        assert_eq!(broadcasts.lock().unwrap().len(), 1);
        status.store(0, Ordering::SeqCst); // reorg and mempool eviction
        bridge.pay().await.unwrap();
        assert_eq!(
            *broadcasts.lock().unwrap(),
            vec![serialize_hex(&signed.tx); 2]
        );
        status.store(2, Ordering::SeqCst);
        assert!(payer().payout_depth(signed.txid(), None, 1).await.is_err());
        bridge.pay().await.unwrap();
        assert_eq!(broadcasts.lock().unwrap().len(), 2);
        assert_eq!(bridge.retry_failures.lock().unwrap().len(), 1);
        bridge.pay().await.unwrap();
        assert_eq!(bridge.retry_failures.lock().unwrap().len(), 1);
        status.store(3, Ordering::SeqCst);
        assert_eq!(
            payer()
                .payout_depth(signed.txid(), None, 100)
                .await
                .unwrap(),
            Some(1)
        );
        bridge.pay().await.unwrap();
        assert!(bridge.retry_failures.lock().unwrap().is_empty());
        assert!(bridge.final_payouts.lock().unwrap().is_empty());
        assert_eq!(broadcasts.lock().unwrap().len(), 2);
        server.abort();
        drop(bridge);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn retries_follow_signing_order_isolate_conflicts_and_stop_at_depth_six() {
        use crate::da::network::test_esplora;
        use ::bitcoin::{OutPoint, Txid, hashes::Hash};
        use axum::routing::{get, post};
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct Chain {
            known: HashSet<Txid>,
            attempts: Vec<Txid>,
            parent: Option<Txid>,
            child: Option<Txid>,
            conflict: Option<Txid>,
            fail_first: bool,
        }
        let chain = Arc::new(std::sync::Mutex::new(Chain::default()));
        let pools = Arc::new(AtomicUsize::new(0));
        let utxo_queries = Arc::new(AtomicUsize::new(0));
        let queries = Arc::new(AtomicUsize::new(0));
        let tip = Arc::new(AtomicUsize::new(1));
        let app = Router::new()
            .route("/address/{address}/utxo", get({
                let utxo_queries = utxo_queries.clone();
                move || { let utxo_queries = utxo_queries.clone(); async move {
                utxo_queries.fetch_add(1, Ordering::SeqCst);
                // The first funding output belongs to the conflicted payout.
                // A new payout must reserve it and use the independent output.
                Json(vec![
                    serde_json::json!({"txid": hex::encode([2; 32]), "vout": 0, "value": 10000, "status": {"confirmed": true, "block_height": 1, "block_hash": hex::encode([9; 32]), "block_time": 1}}),
                    serde_json::json!({"txid": hex::encode([3; 32]), "vout": 0, "value": 10000, "status": {"confirmed": true, "block_height": 1, "block_hash": hex::encode([9; 32]), "block_time": 1}}),
                    serde_json::json!({"txid": hex::encode([4; 32]), "vout": 0, "value": 10000, "status": {"confirmed": true, "block_height": 1, "block_hash": hex::encode([9; 32]), "block_time": 1}}),
                    serde_json::json!({"txid": hex::encode([5; 32]), "vout": 0, "value": 10000, "status": {"confirmed": true, "block_height": 1, "block_hash": hex::encode([9; 32]), "block_time": 1}}),
                ])
            }}}))
            .route("/blocks/tip/height", get({
                let tip = tip.clone();
                move || { let tip = tip.clone(); async move { tip.load(Ordering::SeqCst).to_string() } }
            }))
            .route("/address/{address}/txs/mempool", get({
                let pools = pools.clone();
                move || { let pools = pools.clone(); async move { pools.fetch_add(1, Ordering::SeqCst); "[]" } }
            }))
            .route("/tx/{txid}/status", get({
                let chain = chain.clone(); let queries = queries.clone();
                move |axum::extract::Path(txid): axum::extract::Path<Txid>| {
                    let chain = chain.clone(); let queries = queries.clone();
                    async move {
                        queries.fetch_add(1, Ordering::SeqCst);
                        if chain.lock().unwrap().known.contains(&txid) {
                            (StatusCode::OK, r#"{"confirmed":true,"block_height":1,"block_hash":"0000000000000000000000000000000000000000000000000000000000000001","block_time":1}"#)
                        } else { (StatusCode::OK, r#"{"confirmed":false}"#) }
                    }
                }
            }))
            .route("/tx", post({
                let chain = chain.clone();
                move |body: String| { let chain = chain.clone(); async move {
                    let tx: ::bitcoin::Transaction = deserialize_hex(&body).unwrap();
                    let txid = tx.compute_txid();
                    let mut chain = chain.lock().unwrap();
                    chain.attempts.push(txid);
                    if Some(txid) == chain.conflict || (Some(txid) == chain.child && !chain.known.contains(&chain.parent.unwrap())) {
                        return (StatusCode::BAD_REQUEST, "missing or spent inputs");
                    }
                    if chain.fail_first && Some(txid) != chain.parent && Some(txid) != chain.child {
                        chain.fail_first = false;
                        return (StatusCode::BAD_REQUEST, "first broadcast rejected");
                    }
                    chain.known.insert(txid);
                    (StatusCode::OK, "ok")
                }}
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = test_esplora(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let payer = || Payer::new(SecretKey::from_slice(&[7; 32]).unwrap(), &backend);
        let dir = temp_dir("signing-order");
        let policy = config(1);
        let withdrawals: Vec<_> = (1..=6)
            .map(|i| withdrawal(p2wpkh(i), i, if i == 6 { 400 } else { 5_000 }, i))
            .collect();
        let coins: Vec<_> = withdrawals.iter().map(|(_, coin)| *coin).collect();
        let (vrpc, _, sigil_bundle) = sender(&coins, 0);
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let bridge = Bridge::open(policy.clone(), vrpc.clone(), index.clone(), Some(&dir))
            .await
            .unwrap();
        let mut claims = Vec::new();
        for (i, (opening, _)) in withdrawals.into_iter().enumerate() {
            let (_, pending, _) = sender(&coins, i);
            let claim = WithdrawalClaim {
                handoff: CoinHandoff::Pending(Box::new(pending)),
                opening,
            };
            if i == 5 {
                // Too small for any payout: admission refuses it now, so
                // it is held as a log written before that check would be.
                assert!(matches!(
                    bridge.submit(claim.clone()).await,
                    Err(SubmitError::Claim(ClaimError::Policy(_)))
                ));
                hold(&bridge, &claim);
            } else {
                bridge.submit(claim.clone()).await.unwrap();
            }
            claims.push(claim);
        }
        let nullifier = match &claims[0].handoff {
            CoinHandoff::Pending(p) => p.nullifier(),
            _ => unreachable!(),
        };
        vrpc.lock().await.ingest_block(2, [sigil_bundle]);
        let root = vrpc.lock().await.inclusion(nullifier).unwrap().root;
        land(&index, 2, root, nullifier);
        assert_eq!(bridge.settle().await.unwrap().recorded.len(), 6);
        let parent = payer()
            .build(
                &[(OutPoint::new(Txid::from_byte_array([1; 32]), 0), 20_000)],
                claims[1].opening.onchain_script().unwrap(),
                5_000,
                &claims[1].key(),
            )
            .unwrap();
        let child = payer()
            .build(
                &[(OutPoint::new(parent.txid(), 2), 15_000)],
                claims[0].opening.onchain_script().unwrap(),
                5_000,
                &claims[0].key(),
            )
            .unwrap();
        let conflict = payer()
            .build(
                &[(OutPoint::new(Txid::from_byte_array([2; 32]), 0), 10_000)],
                claims[2].opening.onchain_script().unwrap(),
                5_000,
                &claims[2].key(),
            )
            .unwrap();
        // Conflict first, then parent, then child; arrival order was child, parent, conflict.
        for (claim, signed) in [
            (&claims[2], &conflict),
            (&claims[1], &parent),
            (&claims[0], &child),
        ] {
            bridge
                .store
                .lock()
                .unwrap()
                .append(&LogEntry::Signed {
                    key: hex::encode(claim.key()),
                    transaction: serialize_hex(&signed.tx),
                    fee: signed.fee,
                })
                .unwrap();
        }
        drop(bridge);
        let bridge = Bridge::open(policy.clone(), vrpc, index, Some(&dir))
            .await
            .unwrap()
            .with_payer(payer())
            .unwrap();
        {
            let mut chain = chain.lock().unwrap();
            chain.fail_first = true;
            chain.parent = Some(parent.txid());
            chain.child = Some(child.txid());
            chain.conflict = Some(conflict.txid());
        }
        let sent = bridge.pay().await.unwrap();
        let new = bridge
            .record(&claims[3].key())
            .unwrap()
            .transaction
            .unwrap();
        assert_eq!(
            new.tx.input[0].previous_output.txid,
            Txid::from_byte_array([3; 32]),
            "a failed retry retains its input reservation"
        );
        let next = bridge
            .record(&claims[4].key())
            .unwrap()
            .transaction
            .unwrap();
        assert_eq!(
            next.tx.input[0].previous_output.txid,
            Txid::from_byte_array([4; 32]),
            "the snapshot must not allow reuse of a newly signed input"
        );
        assert_eq!(
            sent,
            vec![next.txid()],
            "first broadcast failure must not stop the next independent payout"
        );
        assert_eq!(utxo_queries.load(Ordering::SeqCst), 1);
        assert!(
            bridge
                .retry_failures
                .lock()
                .unwrap()
                .contains_key(&claims[3].key())
        );
        assert_eq!(
            chain.lock().unwrap().attempts,
            vec![
                conflict.txid(),
                parent.txid(),
                child.txid(),
                new.txid(),
                next.txid()
            ]
        );
        assert_eq!(
            pools.load(Ordering::SeqCst),
            1,
            "one mempool snapshot, including broadcast polling"
        );
        // Once all five reach six confirmations, subsequent passes do no chain queries.
        chain.lock().unwrap().known.insert(conflict.txid());
        chain.lock().unwrap().known.insert(new.txid());
        tip.store(6, Ordering::SeqCst);
        bridge.pay().await.unwrap();
        let before = queries.load(Ordering::SeqCst);
        bridge.pay().await.unwrap();
        assert_eq!(queries.load(Ordering::SeqCst), before);
        assert_eq!(pools.load(Ordering::SeqCst), 2);
        assert!(
            bridge
                .record(&claims[5].key())
                .unwrap()
                .transaction
                .is_none()
        );
        assert!(
            bridge
                .dust_impossible
                .lock()
                .unwrap()
                .contains(&claims[5].key())
        );
        bridge
            .ledger
            .lock()
            .await
            .ingest_block(3, [bundle(&[sigil(2_000_000)])]);
        bridge.pay().await.unwrap();
        assert_eq!(
            pools.load(Ordering::SeqCst),
            2,
            "a new block does not retry an intrinsically too-small claim"
        );
        server.abort();
        drop(bridge);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn fee_limited_claim_retries_when_inputs_change_without_a_new_block() {
        exercise_deferred_inputs(false).await;
    }

    #[tokio::test]
    async fn oversized_claim_is_not_logged_or_allowed_to_block_smaller_payouts() {
        exercise_deferred_inputs(true).await;
    }

    async fn exercise_deferred_inputs(oversized: bool) {
        use crate::da::network::test_esplora;
        use axum::routing::{get, post};
        use std::sync::atomic::{AtomicBool, Ordering};
        let consolidated = Arc::new(AtomicBool::new(false));
        let broadcast = Arc::new(AtomicBool::new(false));
        let app = Router::new()
            .route("/blocks/tip/height", get(|| async { "2" }))
            .route("/address/{address}/txs/mempool", get(|| async { "[]" }))
            .route("/address/{address}/utxo", get({
                let consolidated = consolidated.clone();
                move || { let consolidated = consolidated.clone(); async move {
                    let (count, value) = if consolidated.load(Ordering::SeqCst) { (1, if oversized { 2_002_000 } else { 2_000 }) } else if oversized { (2_000, 1_000) } else { (20, 50) };
                    Json((0..count).map(|i| serde_json::json!({"txid": hex::encode(if consolidated.load(Ordering::SeqCst) { [2; 32] } else { [1; 32] }), "vout": i, "value": value, "status": {"confirmed": true, "block_height": 1, "block_hash": hex::encode([9;32]), "block_time": 1}})).collect::<Vec<_>>())
                }}
            }))
            .route("/tx/{txid}/status", get({
                let broadcast = broadcast.clone();
                move || { let broadcast = broadcast.clone(); async move {
                    if broadcast.load(Ordering::SeqCst) { r#"{"confirmed":true,"block_height":2}"# } else { r#"{"confirmed":false}"# }
                }}
            }))
            .route("/tx", post(move || { let broadcast = broadcast.clone(); async move { broadcast.store(true, Ordering::SeqCst); "ok" } }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = test_esplora(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = temp_dir(if oversized {
            "oversized-input-layout"
        } else {
            "fee-input-layout"
        });
        let (opening, coin) = withdrawal(p2wpkh(8), 8, 1_000, 8);
        let (large_opening, large_coin) =
            withdrawal(p2wpkh(9), 9, if oversized { 2_000_000 } else { 10_000 }, 9);
        let coins = [large_coin, coin];
        let (vrpc, large_pending, sigil_bundle) = sender(&coins, 0);
        let (_, pending, _) = sender(&coins, 1);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir))
            .await
            .unwrap()
            .with_payer(Payer::new(
                SecretKey::from_slice(&[7; 32]).unwrap(),
                &backend,
            ))
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        let large_claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(large_pending)),
            opening: large_opening,
        };
        bridge.submit(large_claim.clone()).await.unwrap();
        bridge.submit(claim.clone()).await.unwrap();
        // Simulate a stale cached layout for a claim no longer held.
        bridge
            .deferred_inputs
            .lock()
            .unwrap()
            .insert([0xff; 32], Vec::new());
        bridge.build_reported.lock().unwrap().insert([0xff; 32]);
        vrpc.lock().await.ingest_block(2, [sigil_bundle]);
        let root = vrpc.lock().await.inclusion(nullifier).unwrap().root;
        land(&index, 2, root, nullifier);
        bridge.settle().await.unwrap();
        assert_eq!(bridge.pay().await.unwrap().len(), usize::from(oversized));
        assert!(
            bridge
                .record(&large_claim.key())
                .unwrap()
                .transaction
                .is_none()
        );
        let deferred_key = if oversized {
            large_claim.key()
        } else {
            claim.key()
        };
        assert_eq!(
            bridge
                .deferred_inputs
                .lock()
                .unwrap()
                .get(&deferred_key)
                .unwrap()
                .len(),
            if oversized { 2_000 } else { 20 }
        );
        assert!(bridge.pay().await.unwrap().is_empty());
        assert!(
            !bridge
                .dust_impossible
                .lock()
                .unwrap()
                .contains(&claim.key())
        );
        consolidated.store(true, Ordering::SeqCst);
        assert_eq!(bridge.pay().await.unwrap().len(), 1);
        assert!(bridge.record(&claim.key()).unwrap().transaction.is_some());
        assert_eq!(
            bridge
                .record(&large_claim.key())
                .unwrap()
                .transaction
                .is_some(),
            oversized
        );
        let signed_events = std::fs::read_to_string(dir.join(LOG_FILE))
            .unwrap()
            .lines()
            .filter(|line| line.contains(r#""event":"signed""#))
            .count();
        assert_eq!(
            signed_events,
            if oversized { 2 } else { 1 },
            "the oversized attempt must not be logged as signed"
        );
        assert!(bridge.deferred_inputs.lock().unwrap().is_empty());
        // The unfunded large claim was reported once and stays reported.
        let reported: Vec<_> = bridge
            .build_reported
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect();
        let expected = if oversized {
            Vec::new()
        } else {
            vec![large_claim.key()]
        };
        assert_eq!(reported, expected);
        assert_eq!(vrpc.lock().await.tip_height(), Some(2));
        server.abort();
        drop(bridge);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn claim_log_excludes_other_openers_and_reopens_after_release() {
        const CHILD_DIR: &str = "GLASS_TEST_BRIDGE_LOCK_DIR";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            assert!(
                matches!(Store::<Mock>::open(Some(Path::new(&dir)), &MOCK, B), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
            );
            return;
        }
        let dir = temp_dir("exclusive-store");
        let mut first = Store::<Mock>::open(Some(&dir), &MOCK, B).unwrap();
        // The second opener must not replay or truncate an incomplete write
        // belonging to the active owner, even from a different process.
        let tail = b"{\"event\":";
        first.file.as_mut().unwrap().write_all(tail).unwrap();
        first.file.as_mut().unwrap().sync_data().unwrap();
        assert!(
            matches!(Store::<Mock>::open(Some(&dir), &MOCK, B), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bridge::tests::claim_log_excludes_other_openers_and_reopens_after_release",
                "--nocapture",
            ])
            .env(CHILD_DIR, &dir)
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "child lock check: {}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert_eq!(std::fs::read(dir.join(LOG_FILE)).unwrap(), tail);
        drop(first);
        let reopened = Store::<Mock>::open(Some(&dir), &MOCK, B).unwrap();
        assert_eq!(std::fs::metadata(dir.join(LOG_FILE)).unwrap().len(), 0);
        drop(reopened);
        assert!(
            dir.join(LOCK_FILE).exists(),
            "the stable lock file is retained after release"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reopens_while_other_threads_spawn_children() {
        let dir = temp_dir("reopen-during-spawns");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spawners: Vec<_> = (0..2)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        std::process::Command::new(std::env::current_exe().unwrap())
                            .args(["--exact", "no-such-test"])
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status()
                            .unwrap();
                    }
                })
            })
            .collect();
        drop(Store::<Mock>::open(Some(&dir), &MOCK, B).unwrap());
        for _ in 0..300 {
            drop(Store::<Mock>::open(Some(&dir), &MOCK, B).unwrap());
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for spawner in spawners {
            spawner.join().unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_replay_releases_the_bridge_store_lock() {
        let dir = temp_dir("lock-replay-error");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(LOG_FILE), b"invalid\n").unwrap();
        assert!(
            matches!(Store::<Mock>::open(Some(&dir), &MOCK, B), Err(error) if error.kind() == io::ErrorKind::InvalidData)
        );
        std::fs::write(dir.join(LOG_FILE), b"").unwrap();
        drop(Store::<Mock>::open(Some(&dir), &MOCK, B).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_reopened_claim_log_keeps_its_spent_tokens() {
        let dir = temp_dir("spent-tokens");
        let (opening, coin) = withdrawal(p2wpkh(1), 1, 5_000, 1);
        let (_, pending, _) = sender(std::slice::from_ref(&coin), 0);
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        {
            let mut store = Store::<Mock>::open(Some(&dir), &MOCK, B).unwrap();
            store
                .append(&LogEntry::Claimed {
                    key: hex::encode(claim.key()),
                    claim: claim.to_string(),
                    acknowledgement: hex::encode(
                        bridge_key().acknowledge(&claim.key()).0.serialize(),
                    ),
                    received_at: 1,
                    token: Some("aa".repeat(32)),
                })
                .unwrap();
        }
        let store = Store::<Mock>::open(Some(&dir), &MOCK, B).unwrap();
        assert_eq!(store.records.len(), 1);
        assert!(store.spent.contains(&"aa".repeat(32)));
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn claim_log_recovers_only_an_unterminated_tail() {
        let dir = temp_dir("torn");
        let mut store = Store::<Mock>::open(Some(&dir), &MOCK, B).unwrap();
        store
            .file
            .as_mut()
            .unwrap()
            .write_all(b"{\"event\":")
            .unwrap();
        drop(store);
        let recovered = Store::<Mock>::open(Some(&dir), &MOCK, B).unwrap();
        assert_eq!(std::fs::metadata(dir.join(LOG_FILE)).unwrap().len(), 0);
        drop(recovered);
        std::fs::write(dir.join(LOG_FILE), b"invalid\n").unwrap();
        assert!(
            matches!(Store::<Mock>::open(Some(&dir), &MOCK, B), Err(e) if e.kind() == io::ErrorKind::InvalidData)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A publication the index still holds for a DA block the scan has
    /// reorganised away is not counted, however tall the replacement branch
    /// grows: the index and the scan move apart, so only a block on the
    /// scan's own trail supplies depth.
    #[tokio::test]
    async fn a_publication_on_an_abandoned_branch_supplies_no_depth() {
        let (opening, coin) = withdrawal(p2wpkh(8), 8, 5_000, 8);
        let (vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let bridge = Bridge::open(config(2), vrpc.clone(), index.clone(), None)
            .await
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        bridge.submit(claim.clone()).await.unwrap();
        let hash = |height: u8, branch: u8| {
            let mut hash = [branch; 32];
            hash[31] = height;
            hash
        };
        let carried = |block_hash: [u8; 32], root: StateRoot| PublishedBlock {
            ordinal: None,
            height: 3,
            block_hash: hex::encode(block_hash),
            root: hex::encode(root.digest()),
            complete: true,
            txs: vec![PublishedTx {
                txid: hex::encode(block_hash),
                nullifiers: vec![nullifier.to_string()],
            }],
        };
        let none: [&[u8]; 0] = [];
        {
            let mut vrpc = vrpc.lock().await;
            vrpc.commit_block(2, hash(2, 0xa), none).unwrap();
            vrpc.commit_block(3, hash(3, 0xa), [&sigil_bundle]).unwrap();
        }
        let root = vrpc.lock().await.inclusion(nullifier).unwrap().root;
        index.record(carried(hash(3, 0xa), root)).unwrap();
        assert_eq!(
            bridge.settle().await.unwrap().waiting,
            1,
            "one confirmation"
        );

        // DA block 3 is reorganised away and the scan goes on to 4 on the
        // replacement branch, while the index still holds the old carrier.
        {
            let vrpc = vrpc.lock().await;
            vrpc.ledger().lock().unwrap().rewind_trail(2).unwrap();
        }
        {
            let mut vrpc = vrpc.lock().await;
            vrpc.commit_block(3, hash(3, 0xb), none).unwrap();
            vrpc.commit_block(4, hash(4, 0xb), none).unwrap();
        }
        assert_eq!(bridge.settle().await.unwrap().waiting, 1);
        assert!(
            bridge.payouts().is_empty(),
            "no depth from an orphaned block"
        );

        // Carried on the scan's own branch, it counts.
        index.record(carried(hash(3, 0xb), root)).unwrap();
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![claim.key()]);
    }

    /// A DA block hash for these tests: `branch` repeated, ending in `height`.
    fn da_hash(height: u8, branch: u8) -> [u8; 32] {
        let mut hash = [branch; 32];
        hash[31] = height;
        hash
    }

    /// A complete carrier of `nullifier`'s block at `root`, in the DA block
    /// at `height` with `block_hash`.
    fn carrier(
        height: u32,
        block_hash: [u8; 32],
        root: StateRoot,
        nullifier: Nullifier,
    ) -> PublishedBlock {
        PublishedBlock {
            ordinal: None,
            height,
            block_hash: hex::encode(block_hash),
            root: hex::encode(root.digest()),
            complete: true,
            txs: vec![PublishedTx {
                txid: hex::encode(block_hash),
                nullifiers: vec![nullifier.to_string()],
            }],
        }
    }

    /// Depth is counted to the scan's retained cursor. A rewind leaves the
    /// ledger's highest scanned height at the abandoned tip; a carrier
    /// that survives at the fork gets no depth from the blocks above it
    /// that were orphaned, even for a claim made after the rewind.
    #[tokio::test]
    async fn depth_is_counted_to_the_retained_cursor_after_a_rewind() {
        let (opening, coin) = withdrawal(p2wpkh(8), 8, 5_000, 8);
        let (vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let none: [&[u8]; 0] = [];
        {
            let mut vrpc = vrpc.lock().await;
            vrpc.commit_block(2, da_hash(2, 0xa), [&sigil_bundle])
                .unwrap();
            vrpc.commit_block(3, da_hash(3, 0xa), none).unwrap();
        }
        let root = vrpc.lock().await.inclusion(nullifier).unwrap().root;
        index
            .record(carrier(2, da_hash(2, 0xa), root, nullifier))
            .unwrap();
        // DA block 3 is reorganised away; the carrier at 2 survives.
        vrpc.lock()
            .await
            .ledger()
            .lock()
            .unwrap()
            .rewind_trail(2)
            .unwrap();
        let bridge = Bridge::open(config(2), vrpc.clone(), index.clone(), None)
            .await
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        bridge.submit(claim.clone()).await.unwrap();
        assert_eq!(
            bridge.settle().await.unwrap().waiting,
            1,
            "one confirmation"
        );
        assert!(bridge.payouts().is_empty());
        vrpc.lock()
            .await
            .commit_block(3, da_hash(3, 0xb), none)
            .unwrap();
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![claim.key()]);
    }

    /// A rewind's two steps, the index's and then the trail's, are one to
    /// settlement: a pass that comes between them waits, and then counts
    /// no depth from the blocks the rewind abandoned.
    #[tokio::test]
    async fn settlement_waits_out_a_half_done_rewind() {
        let (opening, coin) = withdrawal(p2wpkh(8), 8, 5_000, 8);
        let (vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let none: [&[u8]; 0] = [];
        {
            let mut vrpc = vrpc.lock().await;
            vrpc.commit_block(2, da_hash(2, 0xa), [&sigil_bundle])
                .unwrap();
        }
        let root = vrpc.lock().await.inclusion(nullifier).unwrap().root;
        index
            .record(carrier(2, da_hash(2, 0xa), root, nullifier))
            .unwrap();
        let bridge = Arc::new(
            Bridge::open(config(2), vrpc.clone(), index.clone(), None)
                .await
                .unwrap(),
        );
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        bridge.submit(claim.clone()).await.unwrap();
        assert_eq!(
            bridge.settle().await.unwrap().waiting,
            1,
            "one confirmation"
        );
        // Block 3 lands, and is then reorganised away: the scan has rewound
        // the index (the carrier at 2 survives) but not yet the trail.
        vrpc.lock()
            .await
            .commit_block(3, da_hash(3, 0xa), none)
            .unwrap();
        let rewinding = index.hold_rewinds().await;
        index.rewind_after(2).unwrap();
        let pass = tokio::spawn({
            let bridge = bridge.clone();
            async move { bridge.settle().await.unwrap() }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!pass.is_finished(), "the pass waits for the rewind");
        vrpc.lock()
            .await
            .ledger()
            .lock()
            .unwrap()
            .rewind_trail(2)
            .unwrap();
        drop(rewinding);
        assert_eq!(pass.await.unwrap().waiting, 1);
        assert!(
            bridge.payouts().is_empty(),
            "no depth from the abandoned block"
        );
        vrpc.lock()
            .await
            .commit_block(3, da_hash(3, 0xb), none)
            .unwrap();
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![claim.key()]);
    }

    /// A completed proof whose carrier the index holds ahead of the scan
    /// (as a deferred replay indexes it) waits for depth without saying
    /// its publication is missing, and settles once the scan reaches it.
    #[tokio::test]
    async fn a_carrier_ahead_of_the_scan_is_waited_for_not_called_missing() {
        let (opening, coin) = withdrawal(p2wpkh(2), 2, 5_000, 2);
        let (mut vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        vrpc.commit_block(2, da_hash(2, 0xa), [&sigil_bundle])
            .unwrap();
        let publication = vrpc.inclusion(nullifier).unwrap();
        let root = publication.root;
        let chain = vrpc
            .root_consistency_between(&pending.prepared.end, &root)
            .unwrap()
            .proof;
        let proof = pending.complete(publication, root, chain, &MOCK).unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Proof(Box::new(proof)),
            opening,
        };
        let index = PublicationIndex::default();
        index
            .record(carrier(4, da_hash(4, 0xa), root, nullifier))
            .unwrap();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let bridge = Bridge::open(config(1), vrpc.clone(), index, None)
            .await
            .unwrap();
        bridge.submit(claim.clone()).await.unwrap();
        assert_eq!(bridge.settle().await.unwrap().waiting, 1);
        let record = bridge.record(&claim.key()).unwrap();
        assert_eq!(record.state, ClaimState::Acknowledged);
        assert_eq!(record.waiting, None, "indexed, so not missing");
        let none: [&[u8]; 0] = [];
        {
            let mut vrpc = vrpc.lock().await;
            vrpc.commit_block(3, da_hash(3, 0xa), none).unwrap();
            vrpc.commit_block(4, da_hash(4, 0xa), none).unwrap();
        }
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![claim.key()]);
    }

    #[tokio::test]
    async fn a_partial_or_unrelated_carrier_cannot_supply_withdrawal_depth() {
        let (opening, coin) = withdrawal(p2wpkh(8), 8, 5_000, 8);
        let (vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), None)
            .await
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        bridge.submit(claim.clone()).await.unwrap();
        vrpc.lock().await.ingest_block(2, [sigil_bundle]);
        let root = vrpc.lock().await.inclusion(nullifier).unwrap().root;
        let partial = PublishedBlock {
            ordinal: None,
            height: 2,
            block_hash: format!("{:064x}", 2),
            root: hex::encode(root.digest()),
            complete: false,
            txs: vec![PublishedTx {
                txid: "partial".into(),
                nullifiers: vec![nullifier.to_string()],
            }],
        };
        index.record(partial).unwrap();
        assert_eq!(bridge.settle().await.unwrap().waiting, 1);
        // Even a root-level complete location must name this pending
        // handoff's exact sigil, rather than another sigil's transaction.
        index
            .record(PublishedBlock {
                ordinal: None,
                height: 2,
                block_hash: format!("{:064x}", 2),
                root: hex::encode(root.digest()),
                complete: true,
                txs: vec![PublishedTx {
                    txid: "unrelated".into(),
                    nullifiers: vec![sigil(9_999_999).nullifier().to_string()],
                }],
            })
            .unwrap();
        assert_eq!(bridge.settle().await.unwrap().waiting, 1);
        assert!(bridge.payouts().is_empty());
        land(&index, 2, root, nullifier);
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![claim.key()]);
    }

    #[tokio::test]
    async fn equal_terms_from_independent_withdrawals_settle_once_each() {
        let opening = WithdrawalOpening::Onchain {
            script: p2wpkh(1),
            salt: [1; 32],
        };
        let amount = Value(5_000);
        let genesis = StateRoot::genesis();
        let mut vrpc = range_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil(1_000_000)])]);

        let mut claims = Vec::new();
        let mut sigils = Vec::new();
        for seed in [5, 6] {
            let (id, mut account) = genesis_account_at(IDSeed([seed; 32]), genesis);
            account.state.mint(amount).unwrap();
            let mut debited = account.state.clone();
            let coin = debited.send(opening.commitment(), amount).unwrap();
            let account = MOCK.send(account, debited, coin).unwrap();
            let range = vrpc
                .range_non_inclusion(Nullifier::from(account.state.pubkey), &genesis)
                .unwrap();
            let signed = id
                .genesis_privkey()
                .sign_account_state(&account.state.commit(7), range.root.digest());
            let chain = vrpc
                .root_consistency_between(&genesis, &range.root)
                .unwrap();
            let pending = PendingCoin {
                prepared: MOCK
                    .prepare_sigil(&account, 7, signed, range.root, &range.range, &chain.proof)
                    .unwrap(),
                coin,
                index: 0,
                opening: sent_coin_opening(&[coin], 0).unwrap(),
                receipt: publisher().receipt(&signed),
            };
            claims.push(WithdrawalClaim {
                handoff: CoinHandoff::Pending(Box::new(pending)),
                opening: opening.clone(),
            });
            sigils.push(signed);
        }
        assert_ne!(claims[0].key(), claims[1].key());

        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let dir = temp_dir("independent-withdrawals");
        let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir))
            .await
            .unwrap();
        for claim in &claims {
            assert!(bridge.submit(claim.clone()).await.unwrap().new);
        }
        vrpc.lock().await.ingest_block(2, [bundle(&sigils)]);
        let root = vrpc
            .lock()
            .await
            .inclusion(sigils[0].nullifier())
            .unwrap()
            .root;
        index
            .record(PublishedBlock {
                ordinal: None,
                height: 2,
                block_hash: format!("{:064x}", 2),
                root: hex::encode(root.digest()),
                complete: true,
                txs: vec![PublishedTx {
                    txid: format!("{:064x}", 2),
                    nullifiers: sigils
                        .iter()
                        .map(|sigil| sigil.nullifier().to_string())
                        .collect(),
                }],
            })
            .unwrap();

        let settled = bridge.settle().await.unwrap();
        assert_eq!(settled.recorded.len(), claims.len());
        for claim in claims {
            assert!(settled.recorded.contains(&claim.key()));
            let retry = bridge.submit(claim).await.unwrap();
            assert!(!retry.new);
            assert!(matches!(retry.state, ClaimState::Recorded { .. }));
        }
        assert!(bridge.settle().await.unwrap().recorded.is_empty());
        assert_eq!(bridge.payouts().len(), 2);
        drop(bridge);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The relation completing a pending coin reads no signature: the
    /// bridge matches the signed sigil to the publication itself, so a
    /// handoff whose sigil's response scalar alone was altered is never
    /// paid.
    #[tokio::test]
    async fn a_pending_claim_whose_sigil_has_a_bad_signature_is_refused() {
        let (opening, coin) = withdrawal(p2wpkh(2), 2, 5_000, 2);
        let (vrpc, mut pending, sigil_bundle) = sender(&[coin], 0);
        pending.prepared.sigil = glass_core::testing::with_bad_response(pending.prepared.sigil);
        pending.receipt = publisher().receipt(&pending.prepared.sigil);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), None)
            .await
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        bridge.submit(claim.clone()).await.unwrap();
        let root = {
            let mut vrpc = vrpc.lock().await;
            vrpc.ingest_block(2, [sigil_bundle]);
            vrpc.inclusion(nullifier).unwrap().root
        };
        land(&index, 2, root, nullifier);
        let settled = bridge.settle().await.unwrap();
        assert!(settled.recorded.is_empty());
        assert_eq!(settled.rejected, vec![claim.key()]);
        assert!(matches!(
            bridge.record(&claim.key()).unwrap().state,
            ClaimState::Rejected { reason } if reason.starts_with("superseded by another sigil")
        ));
    }

    #[tokio::test]
    async fn a_claim_is_acknowledged_then_paid_once_its_sigil_has_depth() {
        let (opening, coin) = withdrawal(p2wpkh(1), 1, 5_000, 1);
        let (vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let end_ordinal = pending.prepared.end_ordinal;
        let max_anchor_age = vrpc.max_anchor_age();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let dir = temp_dir("pays");
        let bridge = Bridge::open(config(2), vrpc.clone(), index.clone(), Some(&dir))
            .await
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };

        let acknowledged = bridge.submit(claim.clone()).await.unwrap();
        assert!(acknowledged.new);
        assert_eq!(acknowledged.key, claim.key());
        assert!(verify_acknowledgement(
            &bridge_key().public(),
            &acknowledged.key,
            &acknowledged.acknowledgement
        ));
        // Claimed again: the same acknowledgement, nothing new.
        let again = bridge.submit(claim.clone()).await.unwrap();
        assert!(!again.new);
        assert_eq!(again.acknowledgement, acknowledged.acknowledgement);
        assert_eq!(bridge.records().len(), 1);

        // Not landed: nothing moves.
        let settled = bridge.settle().await.unwrap();
        assert_eq!(settled.waiting, 1);
        assert!(settled.recorded.is_empty());

        // Publish in the last eligible block and index the landing. It has
        // one confirmation, below the required depth of 2.
        let publication_height = max_anchor_age + 1;
        let root = {
            let mut vrpc = vrpc.lock().await;
            for height in 2..publication_height {
                let root = vrpc.ledger().lock().unwrap().root();
                let filler = sigil_anchored(u128::from(height) * 1_000, root);
                vrpc.ingest_block(height, [bundle(&[filler])]);
            }
            vrpc.ingest_block(publication_height, [sigil_bundle]);
            let publication = vrpc.inclusion(nullifier).unwrap();
            assert_eq!(
                publication.inclusion.block.ordinal,
                end_ordinal + u64::from(max_anchor_age)
            );
            publication.root
        };
        land(&index, publication_height, root, nullifier);
        let settled = bridge.settle().await.unwrap();
        assert_eq!(settled.waiting, 1, "one confirmation is below the depth");

        // Another block on top: depth reached, the payout is recorded.
        vrpc.lock().await.ingest_block(
            publication_height + 1,
            [bundle(&[sigil_anchored(2_000_000, root)])],
        );
        let settled = bridge.settle().await.unwrap();
        assert_eq!(settled.recorded, vec![claim.key()]);
        let record = bridge.record(&claim.key()).unwrap();
        let ClaimState::Recorded { payout } = &record.state else {
            panic!("paid")
        };
        assert_eq!(payout.script, hex::encode(p2wpkh(1)));
        assert_eq!(payout.value, 5_000);
        assert_eq!(payout.height, publication_height);
        assert_eq!(payout.confirmations, 2);
        assert_eq!(payout.anchor, hex::encode(root.digest()));
        assert_eq!(bridge.payouts(), vec![payout.clone()]);

        // A completed proof recovers the paid acknowledgement without another write.
        let proof = match &claim.handoff {
            CoinHandoff::Pending(pending) => {
                let publication = vrpc.lock().await.inclusion(nullifier).unwrap();
                let chain = vrpc
                    .lock()
                    .await
                    .root_consistency_between(&pending.prepared.end, &root)
                    .unwrap()
                    .proof;
                (**pending)
                    .clone()
                    .complete(publication, root, chain, &MOCK)
                    .unwrap()
            }
            _ => unreachable!(),
        };
        let proven = WithdrawalClaim {
            handoff: CoinHandoff::Proof(Box::new(proof)),
            opening: claim.opening.clone(),
        };
        let paid_log_len = std::fs::metadata(dir.join(LOG_FILE)).unwrap().len();
        let duplicate = bridge.submit(proven).await.unwrap();
        assert!(!duplicate.new);
        assert_eq!(duplicate.acknowledgement, acknowledged.acknowledgement);
        assert_eq!(duplicate.state, record.state);
        assert_eq!(
            std::fs::metadata(dir.join(LOG_FILE)).unwrap().len(),
            paid_log_len
        );

        // Reopened from its log, the bridge holds the same record.
        drop(bridge);
        let reopened = Bridge::open(config(2), vrpc, index, Some(&dir))
            .await
            .unwrap();
        assert_eq!(reopened.record(&claim.key()).unwrap(), record);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_later_occurrence_leaves_a_pruned_claim_recoverable() {
        let window = VrpcConfig {
            uniqueness_window: 4,
            max_anchor_age: 2,
            retention: 4,
        };
        let (opening, coin) = withdrawal(p2wpkh(48), 48, 5_000, 48);
        let (full, pending, payload) = sender_on(FullVrpc::new(window), &[coin], 0);
        let mut pruned = Vrpc::new(window);
        pruned.ingest_block(1, [bundle(&[sigil(1_000_000)])]);
        let full = Arc::new(Mutex::new(full));
        let pruned = Arc::new(Mutex::new(pruned));
        let index = PublicationIndex::default();
        let dir = temp_dir("pruned-claim");
        let archived_bridge = Bridge::open(config(1), full.clone(), index.clone(), None)
            .await
            .unwrap();
        let pruned_bridge = Bridge::open(config(1), pruned.clone(), index.clone(), Some(&dir))
            .await
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending.clone())),
            opening: opening.clone(),
        };
        assert!(archived_bridge.submit(claim.clone()).await.unwrap().new);
        assert!(pruned_bridge.submit(claim.clone()).await.unwrap().new);

        let nullifier = pending.nullifier();
        let mut full = full.lock().await;
        let mut pruned_ledger = pruned.lock().await;
        for outcome in [
            full.ingest_block(2, [&payload]),
            pruned_ledger.ingest_block(2, [&payload]),
        ] {
            assert_eq!(outcome.accepted, 1);
        }
        let publication = full.inclusion(nullifier).unwrap();
        let original_root = publication.root;
        land(&index, 2, original_root, nullifier);
        let chain = full
            .root_consistency_between(&pending.prepared.end, &original_root)
            .unwrap()
            .proof;
        let completed = pending
            .clone()
            .complete(
                publication,
                original_root,
                chain,
                &Mock {
                    uniqueness_window: window.uniqueness_window,
                },
            )
            .unwrap();

        let recurrence_height = 2 + window.uniqueness_window;
        for height in 3..recurrence_height {
            let root = full.ledger().lock().unwrap().root();
            let payload = bundle(&[sigil_anchored(u128::from(height), root)]);
            assert_eq!(full.ingest_block(height, [&payload]).accepted, 1);
            assert_eq!(pruned_ledger.ingest_block(height, [&payload]).accepted, 1);
        }
        let root = full.ledger().lock().unwrap().root();
        let (id, _) = genesis_account_at(IDSeed([5; 32]), StateRoot::genesis());
        let recurrence = id.genesis_privkey().sign_account_state(
            &glass_core::claim::sigil::AccountStateCommitment([7; 32]),
            root.digest(),
        );
        assert_eq!(recurrence.nullifier(), nullifier);
        let payload = bundle(&[recurrence]);
        assert_eq!(full.ingest_block(recurrence_height, [&payload]).accepted, 1);
        assert_eq!(
            pruned_ledger
                .ingest_block(recurrence_height, [&payload])
                .accepted,
            1
        );
        let retained = pruned_ledger.inclusion(nullifier).unwrap();
        assert!(retained.matches_sigil(&recurrence));
        land(&index, recurrence_height, retained.root, nullifier);
        drop(pruned_ledger);
        drop(full);

        assert_eq!(
            archived_bridge.settle().await.unwrap().recorded,
            vec![claim.key()]
        );
        assert_eq!(archived_bridge.payouts()[0].height, 2);

        let settled = pruned_bridge.settle().await.unwrap();
        assert_eq!(settled.waiting, 1);
        assert_eq!(
            pruned_bridge.record(&claim.key()).unwrap().state,
            ClaimState::Acknowledged
        );
        drop(pruned_bridge);

        let reopened = Bridge::open(config(1), pruned, index, Some(&dir))
            .await
            .unwrap();
        assert_eq!(reopened.settle().await.unwrap().waiting, 1);
        let completed_claim = WithdrawalClaim {
            handoff: CoinHandoff::Proof(Box::new(completed)),
            opening,
        };
        assert!(reopened.submit(completed_claim).await.unwrap().new);
        assert_eq!(reopened.settle().await.unwrap().recorded, vec![claim.key()]);
        assert!(reopened.settle().await.unwrap().recorded.is_empty());
        let payouts = reopened.payouts();
        assert_eq!(payouts.len(), 1);
        assert_eq!(payouts[0].height, 2);
        assert_eq!(payouts[0].anchor, hex::encode(original_root.digest()));
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn unavailable_archived_publication_records_leave_a_claim_retryable() {
        let dir = temp_dir("unreadable-claim-publication");
        let window = VrpcConfig {
            uniqueness_window: 4,
            max_anchor_age: 2,
            retention: 4,
        };
        let (opening, coin) = withdrawal(p2wpkh(49), 49, 5_000, 49);
        let (mut vrpc, pending, payload) =
            sender_on(FullVrpc::open(window, dir.clone()).unwrap(), &[coin], 0);
        let index = PublicationIndex::default();
        assert_eq!(vrpc.ingest_block(2, [payload]).accepted, 1);
        let nullifier = pending.nullifier();
        let start = InclusionStart::After(pending.prepared.end);
        let root = vrpc.inclusion(nullifier).unwrap().root;
        land(&index, 2, root, nullifier);
        assert_eq!(
            vrpc.ingest_block(3, [bundle(&[sigil_anchored(49, root)])])
                .accepted,
            1
        );

        let vrpc = Arc::new(Mutex::new(vrpc));
        let bridge = Bridge::open(config(1), vrpc.clone(), index, None)
            .await
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        assert!(bridge.submit(claim.clone()).await.unwrap().new);

        // The index still locates the publication, but its record cannot be read.
        let sigil_log = dir.join("sigils");
        let records = std::fs::read(&sigil_log).unwrap();
        std::fs::write(&sigil_log, b"").unwrap();
        assert!(
            vrpc::canonical_inclusion_from(vrpc.lock().await.ledger(), nullifier, start).is_none()
        );
        let settled = bridge.settle().await.unwrap();
        assert_eq!(settled.waiting, 1);
        assert_eq!(
            bridge.record(&claim.key()).unwrap().state,
            ClaimState::Acknowledged
        );

        std::fs::write(sigil_log, records).unwrap();
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![claim.key()]);
        assert_eq!(bridge.payouts()[0].height, 2);
        drop(bridge);
        drop(vrpc);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn paid_recovery_survives_policy_changes_without_relaxing_claim_checks() {
        let (opening, coin) = withdrawal(p2wpkh(32), 32, 5_000, 32);
        let (vrpc, pending, payload) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let dir = temp_dir("paid-policy-change");
        let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir))
            .await
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending.clone())),
            opening,
        };
        bridge.submit(claim.clone()).await.unwrap();
        vrpc.lock().await.ingest_block(2, [payload]);
        let publication = vrpc.lock().await.inclusion(nullifier).unwrap();
        let root = publication.root;
        land(&index, 2, root, nullifier);
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![claim.key()]);
        let paid_record = bridge.record(&claim.key()).unwrap();
        let chain = vrpc
            .lock()
            .await
            .root_consistency_between(&pending.prepared.end, &root)
            .unwrap()
            .proof;
        let proven = WithdrawalClaim {
            handoff: CoinHandoff::Proof(Box::new(
                pending.complete(publication, root, chain, &MOCK).unwrap(),
            )),
            opening: claim.opening.clone(),
        };
        let log_len = std::fs::metadata(dir.join(LOG_FILE)).unwrap().len();
        drop(bridge);

        let mut minimum = config(1);
        minimum.policy.min_value = Value(6_000);
        let mut scripts = config(1);
        scripts.policy.scripts = vec![ScriptType::P2tr];
        for changed in [minimum, scripts] {
            let bridge = Bridge::open(changed.clone(), vrpc.clone(), index.clone(), Some(&dir))
                .await
                .unwrap();
            for retry in [&claim, &proven] {
                assert!(matches!(
                    retry.verify(&changed.policy, &MOCK),
                    Err(ClaimError::Policy(_))
                ));
                let recovered = bridge.submit(retry.clone()).await.unwrap();
                assert!(!recovered.new);
                assert_eq!(recovered.acknowledgement, paid_record.acknowledgement);
                assert_eq!(recovered.state, paid_record.state);

                let mut wrong_opening = retry.clone();
                match &mut wrong_opening.opening {
                    WithdrawalOpening::Onchain { salt, .. }
                    | WithdrawalOpening::Lightning { salt, .. } => salt[0] ^= 1,
                };
                assert_eq!(
                    bridge.submit(wrong_opening).await,
                    Err(SubmitError::Claim(ClaimError::WrongOpening))
                );
            }
            let mut bad_receipt = claim.clone();
            if let CoinHandoff::Pending(pending) = &mut bad_receipt.handoff {
                pending.receipt = PublisherKey::new(SecretKey::from_slice(&[8; 32]).unwrap())
                    .receipt(&pending.prepared.sigil);
            }
            assert_eq!(
                bridge.submit(bad_receipt).await,
                Err(SubmitError::BadReceipt)
            );
            let mut bad_proof = proven.clone();
            if let CoinHandoff::Proof(proof) = &mut bad_proof.handoff {
                proof.sent_count = 0;
            }
            assert_eq!(
                bridge.submit(bad_proof).await,
                Err(SubmitError::Claim(ClaimError::HandoffRejected))
            );

            // The exemption is only for held keys, never a coin with no claim.
            let (opening, coin) = withdrawal(p2wpkh(33), 33, 5_000, 33);
            let (_, pending, _) = sender(&[coin], 0);
            let unpaid = WithdrawalClaim {
                handoff: CoinHandoff::Pending(Box::new(pending)),
                opening,
            };
            assert!(matches!(
                bridge.submit(unpaid).await,
                Err(SubmitError::Claim(ClaimError::Policy(_)))
            ));
            assert_eq!(bridge.record(&claim.key()).unwrap(), paid_record);
            assert_eq!(bridge.records().len(), 1);
            assert_eq!(bridge.payouts().len(), 1);
            assert!(bridge.settle().await.unwrap().recorded.is_empty());
            assert_eq!(
                std::fs::metadata(dir.join(LOG_FILE)).unwrap().len(),
                log_len
            );
        }
        let reopened = Bridge::open(config(1), vrpc, index, Some(&dir))
            .await
            .unwrap();
        assert_eq!(reopened.record(&claim.key()).unwrap(), paid_record);
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_bridge_opens_while_a_scanner_holds_the_ledger() {
        // A node starts its scanner before its bridge: the ledger may be
        // locked while the bridge opens, which must not fail the opening.
        let ledger = Arc::new(Mutex::new(range_vrpc()));
        let held = ledger.lock().await;
        let dir = temp_dir("busy-ledger-open");
        let opening = tokio::spawn({
            let (ledger, dir) = (ledger.clone(), dir.clone());
            async move {
                Bridge::open_with_prover(
                    config(1),
                    MOCK,
                    ledger,
                    PublicationIndex::default(),
                    Some(&dir),
                )
                .await
            }
        });
        tokio::task::yield_now().await;
        assert!(!opening.is_finished());
        drop(held);
        let bridge = opening.await.unwrap().unwrap();
        assert_eq!(bridge.uniqueness_window, B);
        drop(bridge);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_ledger_window_binds_a_bridge_whatever_its_prover() {
        // A bridge on a ledger with window B, opened with a prover for B + 1.
        let other = Mock {
            uniqueness_window: B + 1,
        };
        let (opening, coin) = withdrawal(p2wpkh(61), 61, 5_000, 61);
        let (vrpc, pending, sigil_bundle) = sender_under(range_vrpc(), &[coin], 0, B + 1);
        assert_eq!(vrpc.uniqueness_window(), B);
        let nullifier = pending.nullifier();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        assert_eq!(claim.verify(&WithdrawalPolicy::default(), &other), Ok(()));
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let bridge = Bridge::open_with_prover(config(1), other, vrpc.clone(), index.clone(), None)
            .await
            .unwrap();
        // The window is the ledger's, not the prover's.
        assert_eq!(bridge.uniqueness_window, B);
        // Refused at admission.
        assert_eq!(
            bridge.submit(claim.clone()).await,
            Err(SubmitError::Claim(ClaimError::HandoffRejected))
        );
        // Held from an earlier log, it is rejected at settlement, not paid.
        hold(&bridge, &claim);
        let root = {
            let mut vrpc = vrpc.lock().await;
            vrpc.ingest_block(2, [sigil_bundle]);
            vrpc.inclusion(nullifier).unwrap().root
        };
        land(&index, 2, root, nullifier);
        let settled = bridge.settle().await.unwrap();
        assert_eq!(settled.rejected, vec![claim.key()]);
        assert!(bridge.payouts().is_empty());
    }

    #[tokio::test]
    async fn a_log_whose_claims_do_not_decode_is_of_another_verifier() {
        // A log of this store format whose claim bytes do not decode here,
        // whether another prover's encoding wrote them or they are corrupt
        // (as this test makes them): an operator's problem, not a stale data
        // directory a ledger rebuild would repair.
        let (opening, coin) = withdrawal(p2wpkh(62), 62, 5_000, 62);
        let (vrpc, pending, _) = sender(&[coin], 0);
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        let ledger = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let dir = temp_dir("undecodable-claim-log");
        let bridge = Bridge::open(config(1), ledger.clone(), index.clone(), Some(&dir))
            .await
            .unwrap();
        bridge.submit(claim).await.unwrap();
        drop(bridge);
        let log = std::fs::read_to_string(dir.join(LOG_FILE)).unwrap();
        let mut rewritten = String::new();
        for line in log.lines() {
            let mut entry: serde_json::Value = serde_json::from_str(line).unwrap();
            if entry["event"] == "claimed" {
                let claim = &mut entry["claim"];
                *claim = serde_json::Value::String("00".into());
            }
            rewritten.push_str(&entry.to_string());
            rewritten.push('\n');
        }
        assert_ne!(rewritten, log);
        std::fs::write(dir.join(LOG_FILE), rewritten).unwrap();
        let refused = Bridge::open(config(1), ledger, index, Some(&dir)).await;
        assert!(matches!(
            refused,
            Err(error) if error
                .get_ref()
                .is_some_and(|inner| inner.is::<ClaimLogOfAnotherVerifier>())
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_log_reopens_only_under_a_prover_that_decides_its_claims() {
        use glass_core::testing::Shim;
        use std::sync::atomic::Ordering;
        let accepting = Shim {
            mock: MOCK,
            rejects: false,
            reblind: false,
            rejects_coins: false,
            refuses_genesis: false,
        };
        let rejecting = Shim {
            rejects: true,
            ..accepting
        };
        let (lnd, sends) = mock_lightning().await;
        let invoice = glass_core::testing::lightning_invoice(
            bitcoin::Network::Signet,
            [8u8; 32],
            now(),
            3_600,
            None,
        );
        let opening = WithdrawalOpening::Lightning {
            invoice,
            salt: [8; 32],
        };
        let coin = Coin {
            identifier: [8; 32],
            recipient: opening.commitment(),
            amount: Value(5_000),
            anchor: StateRoot::empty(),
        };
        let (ledger, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let ledger = Arc::new(Mutex::new(ledger));
        let index = PublicationIndex::default();
        let dir = temp_dir("prover-bound-log");
        let mock = Bridge::open(config(1), ledger.clone(), index.clone(), Some(&dir))
            .await
            .unwrap()
            .with_lightning(lnd.clone())
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        mock.submit(claim.clone()).await.unwrap();
        let root = {
            let mut ledger = ledger.lock().await;
            ledger.ingest_block(2, [sigil_bundle]);
            ledger.inclusion(nullifier).unwrap().root
        };
        land(&index, 2, root, nullifier);
        mock.settle().await.unwrap();
        assert!(matches!(
            mock.record(&claim.key()).unwrap().state,
            ClaimState::LightningPending { .. }
        ));
        drop(mock);

        // A wire-compatible verifier that rejects the stored proof cannot
        // reopen the log, so it can never pay from it.
        let refused = Bridge::open_with_prover(
            config(1),
            rejecting,
            ledger.clone(),
            index.clone(),
            Some(&dir),
        )
        .await;
        let of_another_verifier = |error: &io::Error| {
            error
                .get_ref()
                .is_some_and(|inner| inner.is::<ClaimLogOfAnotherVerifier>())
        };
        assert!(matches!(refused, Err(error) if of_another_verifier(&error)));
        // Its settlement is bound to the coin proof it completed: a verifier
        // that decides the prepared sigil and opening, but not that proof,
        // cannot reopen the log either.
        let coin_rejecting = Shim {
            rejects_coins: true,
            ..accepting
        };
        let refused = Bridge::open_with_prover(
            config(1),
            coin_rejecting,
            ledger.clone(),
            index.clone(),
            Some(&dir),
        )
        .await;
        assert!(matches!(refused, Err(error) if of_another_verifier(&error)));

        // Nor does a bridge pay a claim its prover has since come to reject,
        // the completed coin proof included.
        let mut accepted =
            Bridge::open_with_prover(config(1), accepting, ledger, index, Some(&dir))
                .await
                .unwrap()
                .with_lightning(lnd)
                .unwrap();
        assert!(accepted.record(&claim.key()).unwrap().completed.is_some());
        for prover in [rejecting, coin_rejecting] {
            accepted.prover = prover;
            accepted.pay_lightning().await.unwrap();
            assert_eq!(sends.load(Ordering::SeqCst), 0);
        }
        drop(accepted);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_proof_is_paid_only_under_a_root_this_ledger_had() {
        let (opening, coin) = withdrawal(p2wpkh(2), 2, 5_000, 2);
        let (mut vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        vrpc.ingest_block(2, [sigil_bundle]);
        let publication = vrpc.inclusion(nullifier).unwrap();
        let root = publication.root;
        let chain = vrpc
            .root_consistency_between(&pending.prepared.end, &root)
            .unwrap()
            .proof;
        let proof = pending
            .clone()
            .complete(publication, root, chain, &MOCK)
            .unwrap();
        let index = PublicationIndex::default();
        land(&index, 2, root, nullifier);

        // A bridge on another ledger never had the root: refused.
        let elsewhere = Arc::new(Mutex::new(range_vrpc()));
        let stranger = Bridge::open(config(1), elsewhere, index.clone(), None)
            .await
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Proof(Box::new(proof)),
            opening,
        };
        assert_eq!(
            stranger.submit(claim.clone()).await,
            Err(SubmitError::UnknownAnchor)
        );

        // The bridge whose ledger carried it pays at depth 1 at once.
        let dir = temp_dir("proof-repair");
        let bridge = Bridge::open(config(1), Arc::new(Mutex::new(vrpc)), index, Some(&dir))
            .await
            .unwrap();
        let mut wrong_pending = pending;
        wrong_pending.prepared.uniqueness_window = B + 1;
        let wrong_pending = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(wrong_pending)),
            opening: claim.opening.clone(),
        };
        let mut wrong_proof = claim.clone();
        if let CoinHandoff::Proof(proof) = &mut wrong_proof.handoff {
            proof.uniqueness_window = B + 1;
        }
        for wrong in [wrong_pending, wrong_proof] {
            assert_eq!(
                bridge.submit(wrong).await,
                Err(SubmitError::Claim(ClaimError::HandoffRejected))
            );
        }
        // The current PCD stub permits a self-consistent proof at genesis,
        // which has no complete carrier evidence. Such a claim must not
        // occupy this leaf forever: a later valid completed proof replaces it.
        let mut without_evidence = claim.clone();
        if let CoinHandoff::Proof(proof) = &mut without_evidence.handoff {
            proof.anchor = StateRoot::genesis();
        }
        bridge.submit(without_evidence.clone()).await.unwrap();
        let initial_len = std::fs::metadata(dir.join(LOG_FILE)).unwrap().len();
        let mut equivalent = without_evidence.clone();
        if let CoinHandoff::Proof(proof) = &mut equivalent.handoff {
            proof.sent_count += 1;
        }
        assert!(
            equivalent
                .verify(&WithdrawalPolicy::default(), &MOCK)
                .is_ok()
        );
        assert!(bridge.submit(equivalent).await.is_err());
        assert_eq!(
            std::fs::metadata(dir.join(LOG_FILE)).unwrap().len(),
            initial_len
        );
        assert_eq!(bridge.settle().await.unwrap().waiting, 1);
        assert!(bridge.submit(claim.clone()).await.unwrap().new);
        let repaired_len = std::fs::metadata(dir.join(LOG_FILE)).unwrap().len();
        let mut equivalent = claim.clone();
        if let CoinHandoff::Proof(proof) = &mut equivalent.handoff {
            proof.sent_count += 1;
        }
        for _ in 0..4 {
            assert!(bridge.submit(without_evidence.clone()).await.is_err());
            assert!(bridge.submit(equivalent.clone()).await.is_err());
            assert!(!bridge.submit(claim.clone()).await.unwrap().new);
        }
        assert_eq!(
            std::fs::metadata(dir.join(LOG_FILE)).unwrap().len(),
            repaired_len
        );
        let settled = bridge.settle().await.unwrap();
        assert_eq!(settled.recorded, vec![claim.key()]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_bad_receipt_or_policy_is_refused_and_a_dead_sigil_expires() {
        let (opening, coin) = withdrawal(p2wpkh(3), 3, 5_000, 3);
        let (vrpc, pending, _) = sender(&[coin], 0);
        let vrpc = Arc::new(Mutex::new(vrpc));
        let bridge = Bridge::open(config(1), vrpc.clone(), PublicationIndex::default(), None)
            .await
            .unwrap();

        // Someone else's receipt.
        let mut forged = pending.clone();
        forged.receipt = PublisherKey::new(SecretKey::from_slice(&[8u8; 32]).unwrap())
            .receipt(&pending.prepared.sigil);
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(forged)),
            opening: opening.clone(),
        };
        assert_eq!(bridge.submit(claim).await, Err(SubmitError::BadReceipt));

        // Below the minimum: the policy refuses it before any key is
        // recorded.
        let (small_opening, small) = withdrawal(p2wpkh(4), 4, 500, 4);
        let (_, small_pending, _) = sender(&[small], 0);
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(small_pending)),
            opening: small_opening,
        };
        assert!(matches!(
            bridge.submit(claim).await,
            Err(SubmitError::Claim(ClaimError::Policy(_)))
        ));
        assert!(bridge.records().is_empty());

        // A good claim whose sigil never lands expires unpaid once canonical
        // history covers all `A` admissible blocks.
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        bridge.submit(claim.clone()).await.unwrap();
        // Well past `A` blocks beyond the sigil's anchor.
        let a = glass_core::parameters::MAX_ANCHOR_AGE;
        for height in 2..(a + 10) {
            // Anchored at the current root: consensus refuses a sigil whose
            // anchor is more than `A` blocks old.
            let mut vrpc = vrpc.lock().await;
            let root = vrpc.ledger().lock().unwrap().root();
            vrpc.ingest_block(
                height,
                [bundle(&[sigil_anchored(u128::from(height) * 1_000, root)])],
            );
        }
        let settled = bridge.settle().await.unwrap();
        assert_eq!(settled.expired, vec![claim.key()]);
        assert_eq!(
            bridge.record(&claim.key()).unwrap().state,
            ClaimState::Expired
        );
        assert!(matches!(
            bridge.submit(claim).await,
            Err(SubmitError::Settled(state)) if matches!(*state, ClaimState::Expired)
        ));
    }

    /// Regression: a coin worth less than its payout's own fee plus the
    /// script's dust limit can never be paid, so it is refused at admission
    /// whatever `min_value` says, before any key is recorded. It used to be
    /// admitted, recorded and then skipped by every payout pass.
    #[tokio::test]
    async fn a_coin_no_payout_could_carry_is_refused_at_admission() {
        let minimum = Payer::minimum_value(&p2wpkh(4));
        let claim_of = |amount: u64| {
            let (opening, coin) = withdrawal(p2wpkh(4), 4, amount, 4);
            let (vrpc, pending, _) = sender(&[coin], 0);
            let claim = WithdrawalClaim {
                handoff: CoinHandoff::Pending(Box::new(pending)),
                opening,
            };
            (vrpc, claim)
        };
        let (vrpc, small) = claim_of(400);
        assert!(
            400 < minimum,
            "above P2WPKH's dust limit, below the fee on top of it"
        );
        let mut low = config(1);
        low.policy.min_value = Value(400);
        assert_eq!(small.verify(&low.policy, &MOCK), Ok(()));
        let bridge = Bridge::open(
            low,
            Arc::new(Mutex::new(vrpc)),
            PublicationIndex::default(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            bridge.submit(small).await,
            Err(SubmitError::Unpayable { min: minimum })
        );
        assert!(bridge.records().is_empty());
        // The least coin a payout can carry is admitted.
        let (_, least) = claim_of(minimum);
        assert!(bridge.submit(least).await.unwrap().new);
    }

    /// Regression: the ordinal of a pending coin's exclusion root is this
    /// ledger's to say. Nothing in the handoff binds the stated one (the
    /// receipt is over the sigil, whose anchor is the root's digest), so it
    /// used to be taken on trust: one receipt's holder could resubmit the
    /// claim at ever higher ordinals, each a "later" replacement appended to
    /// the log, and at `u64::MAX` a claim that never lands never expired.
    #[tokio::test]
    async fn a_pending_claims_ordinal_is_its_exclusion_roots_in_this_ledger() {
        let (opening, coin) = withdrawal(p2wpkh(23), 23, 5_000, 23);
        let (vrpc, pending, _) = sender(&[coin], 0);
        let stated = pending.prepared.end_ordinal;
        let claim_at = |ordinal: u64| {
            let mut pending = pending.clone();
            pending.prepared.end_ordinal = ordinal;
            WithdrawalClaim {
                handoff: CoinHandoff::Pending(Box::new(pending)),
                opening: opening.clone(),
            }
        };
        let honest = claim_at(stated);
        // Every one of them verifies as a handoff and carries the receipt.
        assert_eq!(
            claim_at(u64::MAX).verify(&WithdrawalPolicy::default(), &MOCK),
            Ok(())
        );
        let dir = temp_dir("stated-ordinal");
        let vrpc = Arc::new(Mutex::new(vrpc));
        let bridge = Bridge::open(
            config(1),
            vrpc.clone(),
            PublicationIndex::default(),
            Some(&dir),
        )
        .await
        .unwrap();
        let claimed = || {
            std::fs::read_to_string(dir.join(LOG_FILE))
                .unwrap()
                .lines()
                .filter(|line| line.contains(r#""event":"claimed""#))
                .count()
        };

        assert_eq!(
            bridge.submit(claim_at(u64::MAX)).await,
            Err(SubmitError::WrongOrdinal)
        );
        assert!(bridge.records().is_empty());
        assert!(bridge.submit(honest.clone()).await.unwrap().new);
        for later in [stated + 1, stated + 2, u64::MAX] {
            assert_eq!(
                bridge.submit(claim_at(later)).await,
                Err(SubmitError::WrongOrdinal),
                "one receipt admits one claim, not a replacement per ordinal"
            );
        }
        assert_eq!(bridge.record(&honest.key()).unwrap().claim, honest);
        assert_eq!(claimed(), 1);

        // A root this ledger has not had has no ordinal here.
        let behind = Bridge::open(
            config(1),
            Arc::new(Mutex::new(range_vrpc())),
            PublicationIndex::default(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            behind.submit(honest.clone()).await,
            Err(SubmitError::UnknownEnd)
        );

        // A claim held from a log written before the check expires by the
        // ledger's ordinal for its root, not by the one it states.
        let (old_opening, old_coin) = withdrawal(p2wpkh(24), 24, 5_000, 24);
        let (_, mut old_pending, _) = sender(&[old_coin], 0);
        old_pending.prepared.end_ordinal = u64::MAX;
        let old = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(old_pending)),
            opening: old_opening,
        };
        hold(&bridge, &old);
        let a = glass_core::parameters::MAX_ANCHOR_AGE;
        for height in 2..(a + 10) {
            let mut vrpc = vrpc.lock().await;
            let root = vrpc.ledger().lock().unwrap().root();
            vrpc.ingest_block(
                height,
                [bundle(&[sigil_anchored(u128::from(height) * 1_000, root)])],
            );
        }
        let mut expired = bridge.settle().await.unwrap().expired;
        expired.sort_unstable();
        let mut both = vec![honest.key(), old.key()];
        both.sort_unstable();
        assert_eq!(expired, both);
        drop(bridge);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Regression: `GET /payouts` is read by anyone, and used to list each
    /// payout's ledger anchor and DA height beside its script, value and
    /// transaction, which placed an L1 payout at one ledger block. So did
    /// the claim's record, which is served to whoever names the key, and a
    /// paid claim's key is public: the list and the payout's `OP_RETURN`
    /// carry it. No reply says where a paid coin was finalised; the bridge
    /// keeps that to itself.
    #[tokio::test]
    async fn no_reply_places_a_payout_on_the_ledger() {
        let (opening, coin) = withdrawal(p2wpkh(25), 25, 5_000, 25);
        let (vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let bridge = Arc::new(
            Bridge::open(config(1), vrpc.clone(), index.clone(), None)
                .await
                .unwrap(),
        );
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        bridge.submit(claim.clone()).await.unwrap();
        vrpc.lock().await.ingest_block(2, [sigil_bundle]);
        let root = vrpc.lock().await.inclusion(nullifier).unwrap().root;
        land(&index, 2, root, nullifier);
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![claim.key()]);

        let url = crate::testing::spawn_router(router(bridge.clone())).await;
        let get = |path: String| {
            let address = format!("{url}/{path}");
            async move {
                reqwest::get(address)
                    .await
                    .unwrap()
                    .json::<serde_json::Value>()
                    .await
                    .unwrap()
            }
        };
        let status = get("status".into()).await;
        assert_eq!(status["payouts_recorded"], 1);
        assert_eq!(status["paid"], 0);
        let payouts = get("payouts".into()).await;
        let listed = payouts[0].as_object().unwrap();
        let mut fields: Vec<_> = listed.keys().map(String::as_str).collect();
        fields.sort_unstable();
        assert_eq!(fields, ["key", "recorded_at", "script", "value"]);
        assert_eq!(listed["key"], hex::encode(claim.key()));
        assert_eq!(listed["script"], hex::encode(p2wpkh(25)));
        assert_eq!(listed["value"], 5_000);
        assert!(!payouts.to_string().contains(&hex::encode(root.digest())));

        // Nor does the claim's record, read by the key the list gives, or
        // the reply to the claim submitted again.
        let record = get(format!("claims/{}", hex::encode(claim.key()))).await;
        let again: serde_json::Value = reqwest::Client::new()
            .post(format!("{url}/claims"))
            .body(glass_core::wire::encode(&claim))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        for reply in [&record, &again] {
            assert_eq!(reply["state"], "payout_recorded");
            assert!(reply.get("txid").is_none());
            let payout = reply["payout"].as_object().unwrap();
            let mut fields: Vec<_> = payout.keys().map(String::as_str).collect();
            fields.sort_unstable();
            assert_eq!(fields, ["key", "recorded_at", "script", "value"]);
            assert_eq!(payout["key"], hex::encode(claim.key()));
            assert!(!reply.to_string().contains(&hex::encode(root.digest())));
        }
        // The bridge's own record, and its log, keep them.
        let kept = &bridge.payouts()[0];
        assert_eq!(kept.anchor, hex::encode(root.digest()));
        assert_eq!((kept.height, kept.confirmations), (2, 1));
    }

    /// Regression: the bridge was the one service served by `axum::serve`,
    /// which waits for a request for as long as the client likes, so idle
    /// connections could hold the node's file descriptors, which every
    /// service shares. Its listener closes one that sends no request, as
    /// the others' do, and goes on serving.
    #[tokio::test]
    async fn a_connection_that_sends_no_request_is_closed() {
        let bridge = Arc::new(
            Bridge::open(
                config(1),
                Arc::new(Mutex::new(range_vrpc())),
                PublicationIndex::default(),
                None,
            )
            .await
            .unwrap(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve_on(listener, bridge, Duration::from_millis(300)));
        tokio::task::spawn_blocking(move || {
            use std::io::Read;
            use std::net::TcpStream;
            let mut idle = TcpStream::connect(addr).unwrap();
            idle.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            assert!(
                matches!(idle.read(&mut [0u8; 64]), Ok(0)),
                "the server closes it: a read of zero bytes, not a timeout"
            );
            let mut conn = TcpStream::connect(addr).unwrap();
            conn.write_all(b"GET /health HTTP/1.1\r\nhost: x\r\n\r\n")
                .unwrap();
            let mut response = [0u8; 256];
            let n = conn.read(&mut response).unwrap();
            assert!(response[..n].starts_with(b"HTTP/1.1 200"));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_api_takes_claims_and_reports_them() {
        let (opening, coin) = withdrawal(p2wpkh(5), 5, 5_000, 5);
        let (vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let bridge = Arc::new(
            Bridge::open(config(1), vrpc.clone(), index.clone(), None)
                .await
                .unwrap(),
        );
        let url = crate::testing::spawn_router(router(bridge.clone())).await;
        let http = reqwest::Client::new();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };

        let status: serde_json::Value = http
            .get(format!("{url}/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["depth"], 1);
        assert_eq!(
            status["scripts"],
            serde_json::json!(["p2wpkh", "p2wsh", "p2tr"])
        );
        assert_eq!(
            status["bridge"],
            hex::encode(bridge_key().public().to_bytes())
        );

        assert_eq!(
            http.get(format!("{url}/health"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            200
        );
        bridge.store.lock().unwrap().write_failed = true;
        assert_eq!(
            http.get(format!("{url}/health"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            503
        );
        let failed = http
            .post(format!("{url}/claims"))
            .body(glass_core::wire::encode(&claim))
            .send()
            .await
            .unwrap();
        assert_eq!(failed.status().as_u16(), 500);
        assert!(bridge.records().is_empty());
        bridge.store.lock().unwrap().write_failed = false;
        assert_eq!(
            http.get(format!("{url}/health"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            200
        );

        let response = http
            .post(format!("{url}/claims"))
            .body(glass_core::wire::encode(&claim))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 201);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["key"], hex::encode(claim.key()));
        assert_eq!(body["state"], "acknowledged");
        assert_eq!(body["new"], true);
        let ack = secp256k1::schnorr::Signature::from_slice(
            &hex::decode(body["acknowledgement"].as_str().unwrap()).unwrap(),
        )
        .unwrap();
        assert!(verify_acknowledgement(
            &bridge_key().public(),
            &claim.key(),
            &Signature(ack)
        ));

        let response = http
            .post(format!("{url}/claims"))
            .body(glass_core::wire::encode(&claim))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200, "held already");

        let response = http
            .post(format!("{url}/claims"))
            .body(vec![1, 2, 3])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 400);

        let response = http
            .get(format!("{url}/claims/{}", hex::encode([9u8; 32])))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 404);

        vrpc.lock().await.ingest_block(2, [sigil_bundle]);
        let root = vrpc.lock().await.inclusion(nullifier).unwrap().root;
        land(&index, 2, root, nullifier);
        bridge.settle().await.unwrap();

        let record: serde_json::Value = http
            .get(format!("{url}/claims/{}", hex::encode(claim.key())))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(record["state"], "payout_recorded");
        assert!(record.get("txid").is_none());
        assert_eq!(record["value"], 5_000);
        assert_eq!(record["script"], hex::encode(p2wpkh(5)));
        assert_eq!(record["payout"]["value"], 5_000);
        let payouts: serde_json::Value = http
            .get(format!("{url}/payouts"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(payouts.as_array().unwrap().len(), 1);
        assert_eq!(payouts[0]["key"], hex::encode(claim.key()));
    }

    #[tokio::test]
    async fn unpaid_claims_can_be_replaced_and_are_paid_once_after_reopen() {
        for mode in ["expired", "acknowledged", "rejected"] {
            for completed in [false, true] {
                let (opening, coin) = withdrawal(p2wpkh(19), 19, 5_000, 19);
                let (mut vrpc, old, _) = sender(&[coin], 0);
                let old_claim = WithdrawalClaim {
                    handoff: CoinHandoff::Pending(Box::new(old.clone())),
                    opening: opening.clone(),
                };
                let dir = temp_dir(&format!("replace-{mode}-{completed}"));
                let index = PublicationIndex::default();
                let a = glass_core::parameters::MAX_ANCHOR_AGE;
                // The rejected case models a competing account copy whose
                // sigil lands at the last block the old anchor could use.
                // The expired case waits past that interval before re-signing.
                let replacement_anchor = if mode == "rejected" { a } else { a + 2 };
                let replacement_height = replacement_anchor + 1;
                for height in 2..=replacement_anchor {
                    let root = vrpc.ledger().lock().unwrap().root();
                    vrpc.ingest_block(
                        height,
                        [bundle(&[sigil_anchored(90_000 + u128::from(height), root)])],
                    );
                }
                let (id, mut account) = genesis_account_at(IDSeed([5; 32]), StateRoot::genesis());
                account.state.sent = account.state.sent.append(&coin.outgoing_leaf());
                refresh_account_stub(&mut account);
                let range = vrpc
                    .range_non_inclusion(old.nullifier(), &StateRoot::genesis())
                    .unwrap();
                let signed = id
                    .genesis_privkey()
                    .sign_account_state(&account.state.commit(7), range.root.digest());
                let ancestry = vrpc
                    .root_consistency_between(&StateRoot::genesis(), &range.root)
                    .unwrap();
                let new = PendingCoin {
                    prepared: MOCK
                        .prepare_sigil(
                            &account,
                            7,
                            signed,
                            range.root,
                            &range.range,
                            &ancestry.proof,
                        )
                        .unwrap(),
                    coin,
                    index: 0,
                    opening: old.opening.clone(),
                    receipt: publisher().receipt(&signed),
                };
                assert_eq!(new.nullifier(), old.nullifier());
                let vrpc = Arc::new(Mutex::new(vrpc));
                let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir))
                    .await
                    .unwrap();
                bridge.submit(old_claim.clone()).await.unwrap();
                match mode {
                    "expired" => {
                        assert_eq!(
                            bridge.settle().await.unwrap().expired,
                            vec![old_claim.key()]
                        );
                        assert!(matches!(
                            bridge.submit(old_claim.clone()).await,
                            Err(SubmitError::Settled(state)) if matches!(*state, ClaimState::Expired)
                        ));
                    }
                    "rejected" => {
                        // The competing sigil lands within the old claim's interval.
                        vrpc.lock()
                            .await
                            .ingest_block(replacement_height, [bundle(&[signed])]);
                        let root = vrpc.lock().await.inclusion(new.nullifier()).unwrap().root;
                        land(&index, replacement_height, root, new.nullifier());
                        assert_eq!(
                            bridge.settle().await.unwrap().rejected,
                            vec![old_claim.key()]
                        );
                    }
                    _ => {} // Replacement arrives while the old claim is acknowledged.
                }
                drop(bridge);
                let mut replacement = WithdrawalClaim {
                    handoff: CoinHandoff::Pending(Box::new(new.clone())),
                    opening,
                };
                // Both a fresh pending handoff and its completed proof may
                // replace an expired attempt at the same immutable coin key.
                if completed {
                    if mode != "rejected" {
                        vrpc.lock()
                            .await
                            .ingest_block(replacement_height, [bundle(&[signed])]);
                    }
                    let publication = vrpc.lock().await.inclusion(new.nullifier()).unwrap();
                    let root = publication.root;
                    let chain = vrpc
                        .lock()
                        .await
                        .root_consistency_between(&new.prepared.end, &root)
                        .unwrap()
                        .proof;
                    replacement.handoff = CoinHandoff::Proof(Box::new(
                        new.clone()
                            .complete(publication, root, chain, &MOCK)
                            .unwrap(),
                    ));
                    land(&index, replacement_height, root, new.nullifier());
                }
                assert_eq!(replacement.key(), old_claim.key());
                let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir))
                    .await
                    .unwrap();
                assert!(bridge.submit(replacement.clone()).await.unwrap().new);
                assert!(!bridge.submit(replacement.clone()).await.unwrap().new);
                assert_eq!(bridge.records().len(), 1);
                drop(bridge);
                let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir))
                    .await
                    .unwrap();
                assert_eq!(
                    bridge.record(&replacement.key()).unwrap().claim,
                    replacement
                );
                assert_eq!(bridge.records().len(), 1);
                if !completed && mode != "rejected" {
                    vrpc.lock()
                        .await
                        .ingest_block(replacement_height, [bundle(&[signed])]);
                    let root = vrpc.lock().await.inclusion(new.nullifier()).unwrap().root;
                    land(&index, replacement_height, root, new.nullifier());
                }
                assert_eq!(
                    bridge.settle().await.unwrap().recorded,
                    vec![replacement.key()]
                );
                drop(bridge);
                let bridge = Bridge::open(config(1), vrpc, index, Some(&dir))
                    .await
                    .unwrap();
                let duplicate = bridge.submit(replacement).await.unwrap();
                assert!(!duplicate.new);
                assert!(matches!(duplicate.state, ClaimState::Recorded { .. }));
                assert!(bridge.settle().await.unwrap().recorded.is_empty());
                assert_eq!(bridge.payouts().len(), 1);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }
    /// Regression: the wallet re-signs as soon as consensus calls the old anchor
    /// stale; the bridge is live and settles after every block.
    #[tokio::test]
    async fn a_live_bridge_accepts_the_replacement_at_the_consensus_stale_boundary() {
        let (opening, coin) = withdrawal(p2wpkh(21), 21, 5_000, 21);
        let (vrpc, old, _) = sender(&[coin], 0);
        let end_ordinal = old.prepared.end_ordinal;
        let max_anchor_age = vrpc.max_anchor_age();
        let old_claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(old.clone())),
            opening: opening.clone(),
        };
        let index = PublicationIndex::default();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), None)
            .await
            .unwrap();
        bridge.submit(old_claim.clone()).await.unwrap();
        // Leave a gap in DA heights so only the L2 block count can drive expiry.
        let mut height = 10;
        for age in 1..=max_anchor_age {
            height += 1;
            {
                let mut v = vrpc.lock().await;
                let root = v.ledger().lock().unwrap().root();
                v.ingest_block(
                    height,
                    [bundle(&[sigil_anchored(70_000 + u128::from(height), root)])],
                );
                let tip_ordinal = v.non_inclusion(Nullifier::RESERVED).proof.block.ordinal;
                assert_eq!(tip_ordinal, end_ordinal + u64::from(age));
            }
            let settled = bridge.settle().await.unwrap();
            if age < max_anchor_age {
                assert_eq!(settled.waiting, 1);
            } else {
                assert_eq!(settled.expired, vec![old_claim.key()]);
            }
        }
        assert_eq!(
            bridge.record(&old_claim.key()).unwrap().state,
            ClaimState::Expired,
            "bridge expires the claim once canonical history covers the last admissible block"
        );
        // The wallet proves the old sigil dead and signs the same state afresh.
        let (id, mut account) = genesis_account_at(IDSeed([5; 32]), StateRoot::genesis());
        account.state.sent = account.state.sent.append(&coin.outgoing_leaf());
        refresh_account_stub(&mut account);
        let (signed, new) = {
            let v = vrpc.lock().await;
            let range = v
                .range_non_inclusion(old.nullifier(), &StateRoot::genesis())
                .unwrap();
            let signed = id
                .genesis_privkey()
                .sign_account_state(&account.state.commit(7), range.root.digest());
            let ancestry = v
                .root_consistency_between(&StateRoot::genesis(), &range.root)
                .unwrap();
            let new = PendingCoin {
                prepared: MOCK
                    .prepare_sigil(
                        &account,
                        7,
                        signed,
                        range.root,
                        &range.range,
                        &ancestry.proof,
                    )
                    .unwrap(),
                coin,
                index: 0,
                opening: old.opening.clone(),
                receipt: publisher().receipt(&signed),
            };
            (signed, new)
        };
        let replacement = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(new.clone())),
            opening: opening.clone(),
        };
        // The replacement displaces the expired handoff.
        let again = bridge.submit(replacement.clone()).await.unwrap();
        assert!(again.new);
        assert_eq!(bridge.record(&old_claim.key()).unwrap().claim, replacement);
        // The replacement lands in the very next block.
        height += 1;
        vrpc.lock().await.ingest_block(height, [bundle(&[signed])]);
        let publication = vrpc.lock().await.inclusion(new.nullifier()).unwrap();
        let root = publication.root;
        land(&index, height, root, new.nullifier());
        let settled = bridge.settle().await.unwrap();
        assert_eq!(settled.recorded, vec![old_claim.key()]);
        // The replacement finalised this coin: its completed proof verifies.
        let chain = vrpc
            .lock()
            .await
            .root_consistency_between(&new.prepared.end, &root)
            .unwrap()
            .proof;
        let proof = new
            .clone()
            .complete(publication, root, chain, &MOCK)
            .unwrap();
        assert!(MOCK.verify_coin(&proof));
        let proven = WithdrawalClaim {
            handoff: CoinHandoff::Proof(Box::new(proof)),
            opening,
        };
        for claim in [proven, replacement] {
            let duplicate = bridge.submit(claim).await.unwrap();
            assert!(!duplicate.new);
            assert!(matches!(duplicate.state, ClaimState::Recorded { .. }));
        }
        assert_eq!(bridge.payouts().len(), 1);
    }

    /// Regression: a crash mid-append leaves a torn last line.
    #[tokio::test]
    async fn a_torn_tail_preserves_the_acknowledged_claim() {
        let (opening, coin) = withdrawal(p2wpkh(22), 22, 5_000, 22);
        let (vrpc, pending, _) = sender(&[coin], 0);
        let vrpc = Arc::new(Mutex::new(vrpc));
        let dir = temp_dir("audit-torn");
        let bridge = Bridge::open(
            config(1),
            vrpc.clone(),
            PublicationIndex::default(),
            Some(&dir),
        )
        .await
        .unwrap();
        bridge
            .submit(WithdrawalClaim {
                handoff: CoinHandoff::Pending(Box::new(pending)),
                opening,
            })
            .await
            .unwrap();
        drop(bridge);
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.join(LOG_FILE))
            .unwrap();
        f.write_all(b"{\"event\":\"settled\",\"key\":\"ab").unwrap();
        drop(f);
        let reopened = Bridge::open(config(1), vrpc, PublicationIndex::default(), Some(&dir))
            .await
            .unwrap();
        assert_eq!(reopened.records().len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A coin spent and acknowledged under one policy stays payable after
    /// the policy tightens, even when its claim has to be replaced: the
    /// policy admits coins, and this one was admitted.
    #[tokio::test]
    async fn a_held_claim_is_replaced_and_paid_after_the_policy_tightens() {
        for mode in ["rejected", "expired"] {
            for completed in [false, true] {
                let (opening, coin) = withdrawal(p2wpkh(41), 41, 5_000, 41);
                let (mut vrpc, old, _) = sender(&[coin], 0);
                let old_claim = WithdrawalClaim {
                    handoff: CoinHandoff::Pending(Box::new(old.clone())),
                    opening: opening.clone(),
                };
                let dir = temp_dir(&format!("held-policy-{mode}-{completed}"));
                let index = PublicationIndex::default();
                let a = glass_core::parameters::MAX_ANCHOR_AGE;
                // The rejected case models a competing account copy whose
                // sigil lands at the last block the old anchor could use.
                // The expired case waits past that interval before re-signing.
                let replacement_anchor = if mode == "rejected" { a } else { a + 2 };
                let replacement_height = replacement_anchor + 1;
                for height in 2..=replacement_anchor {
                    let root = vrpc.ledger().lock().unwrap().root();
                    vrpc.ingest_block(
                        height,
                        [bundle(&[sigil_anchored(90_000 + u128::from(height), root)])],
                    );
                }
                let (id, mut account) = genesis_account_at(IDSeed([5; 32]), StateRoot::genesis());
                account.state.sent = account.state.sent.append(&coin.outgoing_leaf());
                refresh_account_stub(&mut account);
                let range = vrpc
                    .range_non_inclusion(old.nullifier(), &StateRoot::genesis())
                    .unwrap();
                let signed = id
                    .genesis_privkey()
                    .sign_account_state(&account.state.commit(7), range.root.digest());
                let ancestry = vrpc
                    .root_consistency_between(&StateRoot::genesis(), &range.root)
                    .unwrap();
                let new = PendingCoin {
                    prepared: MOCK
                        .prepare_sigil(
                            &account,
                            7,
                            signed,
                            range.root,
                            &range.range,
                            &ancestry.proof,
                        )
                        .unwrap(),
                    coin,
                    index: 0,
                    opening: old.opening.clone(),
                    receipt: publisher().receipt(&signed),
                };
                let vrpc = Arc::new(Mutex::new(vrpc));
                // The original policy admits and acknowledges the claim.
                let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir))
                    .await
                    .unwrap();
                assert!(bridge.submit(old_claim.clone()).await.unwrap().new);
                if mode == "expired" {
                    assert_eq!(
                        bridge.settle().await.unwrap().expired,
                        vec![old_claim.key()]
                    );
                }
                // The alternative sigil lands and finalises the coin.
                vrpc.lock()
                    .await
                    .ingest_block(replacement_height, [bundle(&[signed])]);
                let publication = vrpc.lock().await.inclusion(new.nullifier()).unwrap();
                let root = publication.root;
                land(&index, replacement_height, root, new.nullifier());
                if mode == "rejected" {
                    assert_eq!(
                        bridge.settle().await.unwrap().rejected,
                        vec![old_claim.key()]
                    );
                }
                drop(bridge);
                let mut replacement = WithdrawalClaim {
                    handoff: CoinHandoff::Pending(Box::new(new.clone())),
                    opening: opening.clone(),
                };
                if completed {
                    let chain = vrpc
                        .lock()
                        .await
                        .root_consistency_between(&new.prepared.end, &root)
                        .unwrap()
                        .proof;
                    replacement.handoff = CoinHandoff::Proof(Box::new(
                        new.clone()
                            .complete(publication, root, chain, &MOCK)
                            .unwrap(),
                    ));
                }

                // Restarted with a minimum above the coin's value.
                let mut tightened = config(1);
                tightened.policy.min_value = Value(6_000);
                assert!(matches!(
                    replacement.verify(&tightened.policy, &MOCK),
                    Err(ClaimError::Policy(_))
                ));
                let bridge = Bridge::open(tightened, vrpc.clone(), index.clone(), Some(&dir))
                    .await
                    .unwrap();
                // Holding the key relaxes nothing but the policy.
                let mut wrong_opening = replacement.clone();
                match &mut wrong_opening.opening {
                    WithdrawalOpening::Onchain { salt, .. }
                    | WithdrawalOpening::Lightning { salt, .. } => salt[0] ^= 1,
                };
                assert_eq!(
                    bridge.submit(wrong_opening).await,
                    Err(SubmitError::Claim(ClaimError::WrongOpening))
                );
                // A coin the bridge holds no claim for meets the new policy.
                let (other_opening, other) = withdrawal(p2wpkh(43), 43, 5_000, 43);
                let (_, other_pending, _) = sender(&[other], 0);
                assert!(matches!(
                    bridge
                        .submit(WithdrawalClaim {
                            handoff: CoinHandoff::Pending(Box::new(other_pending)),
                            opening: other_opening,
                        })
                        .await,
                    Err(SubmitError::Claim(ClaimError::Policy(_)))
                ));
                assert!(bridge.submit(replacement.clone()).await.unwrap().new);
                assert_eq!(
                    bridge.settle().await.unwrap().recorded,
                    vec![old_claim.key()]
                );
                assert_eq!(bridge.records().len(), 1);
                assert_eq!(bridge.payouts().len(), 1);
                assert_eq!(bridge.payouts()[0].value, 5_000);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    /// An acknowledged claim that needs no replacement: its identical retry
    /// returns the stored acknowledgement under a tightened policy, writing
    /// nothing, and the claim is paid.
    #[tokio::test]
    async fn an_acknowledged_claim_is_recovered_and_paid_after_the_policy_tightens() {
        let (opening, coin) = withdrawal(p2wpkh(42), 42, 5_000, 42);
        let (vrpc, pending, payload) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let dir = temp_dir("held-policy-acknowledged");
        let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir))
            .await
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        let acknowledged = bridge.submit(claim.clone()).await.unwrap();
        drop(bridge);
        let log_len = std::fs::metadata(dir.join(LOG_FILE)).unwrap().len();
        let mut tightened = config(1);
        tightened.policy.scripts = vec![ScriptType::P2tr];
        let bridge = Bridge::open(tightened, vrpc.clone(), index.clone(), Some(&dir))
            .await
            .unwrap();
        let again = bridge.submit(claim.clone()).await.unwrap();
        assert!(!again.new);
        assert_eq!(again.acknowledgement, acknowledged.acknowledgement);
        assert_eq!(again.state, ClaimState::Acknowledged);
        assert_eq!(
            std::fs::metadata(dir.join(LOG_FILE)).unwrap().len(),
            log_len
        );
        vrpc.lock().await.ingest_block(2, [payload]);
        let root = vrpc.lock().await.inclusion(nullifier).unwrap().root;
        land(&index, 2, root, nullifier);
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![claim.key()]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
