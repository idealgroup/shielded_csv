//! The bridge: the party that would hold the deposited BTC and pays
//! withdrawals (the spec's withdrawal flow). This demo has no deposits and
//! no BTC behind the ledger's value, so by default the bridge **records**
//! each payout it would make instead of broadcasting an L1 transaction.
//! Given a funded L1 key ([`Bridge::with_payer`]) it also makes the payout:
//! one Bitcoin transaction per withdrawal, from that key's own balance
//! ([`crate::payout`]). That balance is whatever was sent to the key, not
//! deposits the ledger accounts for.
//! Claims are decided with the network's prover ([`Bridge::open_with_prover`]).
//! On a Mock network that is the stub, which accepts a prepare proof of a
//! pending tree without establishing that an account ever committed that
//! tree; on a MORPS network the prepare proof is MORPS's `P`, which does.
//!
//! A sender withdraws by paying a coin to a withdrawal commitment and
//! handing the bridge a [`WithdrawalClaim`]: the coin's ordinary handoff
//! plus the opening of its recipient field to an L1 script. The bridge:
//!
//! - checks the claim as a payee checks a handoff, plus the opening and its
//!   script policy ([`WithdrawalClaim::verify`]), and the receipt against
//!   the key its network pins; a pending coin's sigil's anchor must be a
//!   root this node's own ledger has had, whose block count is what orders
//!   replacements and expires a claim that never lands; a completed coin's
//!   time must be a root
//!   this node's own ledger has had — never a validator's signature alone,
//!   since a validator that signed a root with an invalid sigil could
//!   otherwise have coins under it paid out;
//! - acknowledges it ([`BridgeKey::acknowledge`]), a signed record of what
//!   was claimed, and keeps the claim durably;
//! - once the sigil is in its ledger, completes the coin itself from its
//!   own publication proof ([`PendingCoin::complete`]), as a payee would,
//!   and rejects a coin whose sigil landed behind another entry until the
//!   sender hands over a newer prepare proof for the same sigil;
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
//! - `GET /status` — the bridge key, depth and policy, and the withdrawal
//!   window's `opens` and `closes` days when set, and, on a DA backend that
//!   does not date its blocks, its `closed_at` ledger point once resolved
//!   ([`Bridge::closing_point`]) (JSON).
//! - `POST /claims` — a [`WithdrawalClaim`] as bincode bytes (its hex form
//!   decoded); `201` acknowledged, `200` already held, JSON
//!   `{ key, acknowledgement, new, state }`; `400` undecodable; `422`
//!   refused, with the reason as text: among them a coin the bridge holds
//!   no claim for before the withdrawal window opens
//!   ([`Bridge::with_window`]), or after its deadline one not published by
//!   it ([`Bridge::closing_point`]); `503` for such a coin while the bridge
//!   cannot yet tell ([`SubmitError::ClosingPointPending`],
//!   [`SubmitError::PublicationUndated`]), to be claimed again.
//! - `POST /gated-claims` — a withdrawal token and then the claim: how a
//!   coin the bridge holds no claim for is admitted when it has a post gate
//!   ([`crate::gate`]). There and on `POST /claims`, `403` with
//!   `{ error, reason }` is a claim refused for its token: missing
//!   (`token_required`), not this epoch's (`token_invalid`), or spent
//!   (`token_spent`).
//! - `POST /tokens` — the withdrawal tokens a post on X or a sign-in earns
//!   (JSON `{ post?, pass?, secret, requests }` to `{ responses }`); `404`
//!   without a gate; a refusal for the sign-in pass or its account opens
//!   with a word ([`IssueError::word`]);
//!   outside the withdrawal window `422` for a new batch, while a batch on
//!   record is signed again, so a restored wallet recovers its tokens.
//! - `POST /tokens/check` — whether a withdrawal token would admit a new
//!   coin now: `204`, or `403` refused as there (`422` outside the window,
//!   when no new coin is to be made; a claim for a coin made in time goes
//!   to `POST /gated-claims` with its token all the same).
//! - `POST /tokens/spend` — internal, only with a spend key ([`crate::spend`]):
//!   the Lightning payout service spends a token for a withdrawal it pays.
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
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::gate::{Gate, IssueError, TOKEN_LEN, TokenClaim};
use crate::pass::PassError;
use crate::payout::{Payer, PayoutError, SignedPayout};
use crate::publications::{BlockPublications, PublicationIndex};
use crate::rpc::{Caller, parse_hex};
use crate::spend::{SpendKey, SpendRequest, Spends};
use ::bitcoin::Txid;
use ::bitcoin::consensus::encode::{deserialize_hex, serialize_hex};
use glass_core::claim::coin::{CoinHandoff, PendingCoin};
use glass_core::claim::sigil::{ReceiptKey, Signature};
use glass_core::claim::withdrawal::{
    BridgeKey, ClaimError, ScriptType, WindowShut, WithdrawalClaim, WithdrawalPolicy,
    WithdrawalWindow,
};
use glass_core::hash::Digest;
use glass_core::ledger::serving::{WithLedger, consistency_between_roots};
use glass_core::ledger::{Cursor, Ledger, SigilStore, StateRoot};
use glass_core::parameters::{Consensus, ProofSystem};
use glass_core::relations::coin::SentCoin;
use glass_core::relations::landing::{Landing, next};
use glass_core::relations::prepare::PrepareStatement;
use glass_core::relations::{AccountProver, Mock};
use glass_core::vrpc::{self, VrpcService};
use std::collections::{BTreeMap, HashSet};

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
/// The withdrawal store records claims, their settlement, and when the
/// withdrawal window's close was resolved ([`Bridge::closing_point`]).
/// Each claim first admitted after the close records its deadline
/// ([`Record::cutoff`]). A store of any other format is refused.
const STORE_FORMAT: u32 = 1;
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
/// How long after the withdrawal window closes its deadline falls
/// ([`Bridge::closing_point`]): coins published up to then (on Bitcoin, in
/// a block whose median time past is before then) still count,
/// so a coin made before the close, by the wallet or the web app, which
/// make none after it, is claimable however late its sigil is published
/// within that time and however late its claim comes. A coin made after
/// the close by a wallet that ignores the window is claimable too if its
/// sigil lands within it: the bound on such coins.
pub const CLAIM_GRACE_SECS: u64 = 6 * 60 * 60;
/// Why a completed proof stays acknowledged when confirmations are not what
/// it waits for.
const NO_PUBLICATION_EVIDENCE: &str = "no complete publication of the ledger block at this proof's anchor is indexed here, so its confirmations cannot be counted; the claim settles once one is indexed, and a completed proof at an indexed anchor replaces it";
/// Why a pending coin whose sigil landed behind another entry is rejected
/// ([`pending_outcome`]).
const LANDED_BEHIND: &str = "the sigil landed behind another entry under its nullifier, so this prepare proof does not complete against it; a newer prepare proof for the same sigil replaces this claim";

/// How the bridge runs.
#[derive(Clone)]
pub struct BridgeConfig {
    /// The key acknowledgements are signed with; wallets pin its public
    /// half.
    pub key: BridgeKey,
    /// The key receipts are signed with on this network: the publisher's
    /// under L1 sequencing, the validator's service key under validator
    /// sequencing. A pending coin's receipt is checked against it, as a payee
    /// checks it.
    pub receipt_key: ReceiptKey,
    /// `D`: how many confirmations the DA block carrying a sigil's block
    /// needs before the sigil's withdrawals are paid. At least 1.
    pub depth: u32,
    pub policy: WithdrawalPolicy,
    /// The Lightning payout service's URL, which the status names: a wallet
    /// is given this bridge's address alone and finds both ways to withdraw
    /// from it.
    pub lightning: String,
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
}

/// Where a claim stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ClaimState {
    /// Verified and acknowledged; its sigil has not landed with depth yet.
    Acknowledged,
    /// An on-chain payout record.
    // Keep the original withdrawal log tag so replay retains signed payouts.
    #[serde(rename = "paid")]
    Recorded { payout: Payout },
    /// No retained inclusion was found and the anchor is too old to land.
    /// This does not prove it never landed on a pruned node; a completed
    /// proof can replace this unpaid attempt.
    Expired,
    /// The sigil landed, but the coin proof could not be completed from it.
    /// Settlement no longer weighs it; a handoff whose prepare proof
    /// excludes through a later anchor, or a completed proof, replaces it
    /// ([`Bridge::submit`]).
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
    /// The coin proof settlement completed from a pending handoff: the
    /// evidence that authorised its payout, decided again by the bridge's
    /// prover on every reopen and before any payment. `None` for a
    /// completed-proof handoff, whose own proof is that evidence.
    pub completed: Option<SentCoin<P>>,
    /// Why an acknowledged claim is not settled, when it waits for something
    /// other than its sigil landing with depth. Not logged: each settlement
    /// pass says it anew.
    pub waiting: Option<String>,
    /// For a claim first admitted after the withdrawal window's deadline
    /// ([`CLAIM_GRACE_SECS`] after its close), that deadline in Unix
    /// seconds: every replacement of it is judged again against it, by
    /// its own publication ([`Bridge::closing_point`]).
    pub cutoff: Option<u64>,
}

impl<P: AccountProver> Record<P> {
    fn acknowledged_as(&self, snapshot: &Self) -> bool {
        self.key == snapshot.key
            && self.claim == snapshot.claim
            && self.state == ClaimState::Acknowledged
    }

    /// Whether `prover` decides this record under the ledger's consensus
    /// window `uniqueness_window`: its claim's handoff and, once a pending
    /// coin's settlement authorised a payout, the coin proof it completed.
    fn decided(&self, prover: &P, uniqueness_window: u32) -> bool {
        if !decides(&self.claim, prover, uniqueness_window) {
            return false;
        }
        let payout = match &self.state {
            ClaimState::Recorded { payout } => payout,
            _ => return true,
        };
        let CoinHandoff::Pending(pending) = &self.claim.handoff else {
            return true;
        };
        self.completed.as_ref().is_some_and(|proof| {
            proof.prepared.uniqueness_window == uniqueness_window
                && proof.coin == pending.coin.coin
                && proof
                    .check(prover)
                    .is_ok_and(|time| hex::encode(StateRoot::of(&time).digest()) == payout.anchor)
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
        /// The deadline a claim first admitted after the withdrawal
        /// window's deadline is judged by ([`Record::cutoff`]): absent
        /// otherwise. A replacement keeps the first admission's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cutoff: Option<u64>,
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
    /// The close of the withdrawal window whose last day is `closes`
    /// (`YYYY-MM-DD`) resolved, at `at` (Unix seconds): the scan had read
    /// the DA chain past the deadline ([`Bridge::closing_point`]). On a DA
    /// backend that does not date its blocks, `ordinal` is the newest
    /// ledger block then, the last a claim's coin may be published in;
    /// on one that does there is none, since each claim is judged by its
    /// own carrier. Logged once for a closing day.
    Closed {
        closes: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ordinal: Option<u64>,
        at: u64,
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
    /// The tokens spent for withdrawals this bridge holds no claim for
    /// ([`Bridge::spend_token`]), in a file of their own.
    spends: Spends,
    /// The resolved close of each closing day, with its ledger point on an
    /// undated backend ([`LogEntry::Closed`]).
    closed: BTreeMap<String, Option<u64>>,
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
            spends: Spends::default(),
            closed: BTreeMap::new(),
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
        store.spends = Spends::open(dir)?;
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
                cutoff,
            } => {
                let key = parse_digest(&key).ok_or_else(|| invalid("bad key"))?;
                // The store format matched, so a claim that does not decode
                // was written under another prover's proof encoding or its
                // bytes are corrupt; the two look the same here.
                let claim: WithdrawalClaim<P> = claim
                    .parse()
                    .map_err(|_| io::Error::other(ClaimLogOfAnotherVerifier))?;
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
                // A replacement is judged by its first admission's deadline.
                let cutoff = self.find(&key).map_or(cutoff, |held| held.cutoff);
                self.put(Record {
                    key,
                    claim,
                    acknowledgement,
                    received_at,
                    state: ClaimState::Acknowledged,
                    transaction: None,
                    completed: None,
                    waiting: None,
                    cutoff,
                });
            }
            LogEntry::Closed {
                closes, ordinal, ..
            } => {
                if glass_core::date::parse_date(&closes).is_none() {
                    return Err(invalid("bad closing day"));
                }
                // Resolved once: a second point for a day would move it.
                if self.closed.contains_key(&closes) {
                    return Err(invalid("a second closing point for one day"));
                }
                self.closed.insert(closes, ordinal);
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
                    .map(|text| text.parse::<SentCoin<P>>())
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
        if let Some(held) = self.records.iter_mut().find(|r| r.key == record.key) {
            *held = record;
        } else {
            self.records.push(record);
        }
    }

    /// Whether the token of `nonce` is spent, on a claim or otherwise.
    fn token_spent(&self, nonce: &str) -> bool {
        self.spent.contains(nonce) || self.spends.get(nonce).is_some()
    }

    fn find(&self, key: &Digest) -> Option<&Record<P>> {
        self.records.iter().find(|r| r.key == *key)
    }
}

/// The anchor of the excluded point a pending coin's prepare proof states:
/// a newer proof for the same sigil excludes through a later one.
fn anchor_of<P: AccountProver>(pending: &PendingCoin<P>) -> Option<glass_core::ledger::LedgerRef> {
    match pending.coin.prepared.statement {
        PrepareStatement::Sigil { excluded, .. } => Some(excluded.anchor),
        PrepareStatement::Finalised(_) => None,
    }
}

/// The consensus uniqueness window a claim's handoff states.
fn handoff_window<P: AccountProver>(handoff: &CoinHandoff<P>) -> u32 {
    match handoff {
        CoinHandoff::Coin(coin) => coin.prepared.uniqueness_window,
        CoinHandoff::Pending(pending) => pending.coin.prepared.uniqueness_window,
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
            CoinHandoff::Coin(coin) => coin.check(prover).is_ok(),
            CoinHandoff::Pending(pending) => pending.verify(prover),
        }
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
    /// A pending coin whose sigil's anchor this node's ledger has not had,
    /// so when it can land cannot be told. A ledger that is behind the
    /// wallet's has it later.
    UnknownEnd,
    /// The coin is worth less than `min` satoshis: a payout's own fee plus
    /// the script's dust limit ([`Payer::minimum_value`]), so no transaction
    /// could pay it.
    Unpayable {
        min: u64,
    },
    /// A coin the bridge holds no claim for, before the withdrawal window
    /// opens ([`Bridge::with_window`]); and of tokens, outside it.
    Shut(WindowShut),
    /// After the withdrawal window closed on `closes`: a coin the bridge
    /// holds no claim for, or a replacement of one first admitted after the
    /// deadline, published after it ([`Bridge::closing_point`]).
    PublishedAfterClose {
        closes: String,
    },
    /// As [`Self::PublishedAfterClose`], for a pending coin whose sigil this
    /// node's ledger does not hold: it may be published by the deadline and
    /// not yet indexed here, so the claim may be made again, or with the
    /// coin's completed proof.
    PublicationNotFound {
        closes: String,
    },
    /// After the withdrawal window closed on `closes`, a coin the bridge
    /// holds no claim for, once the deadline has passed
    /// ([`CLAIM_GRACE_SECS`] after the close) and before the bridge has
    /// resolved it ([`Bridge::closing_point`]): whether it was published by
    /// the deadline cannot be told yet, so it is neither admitted nor
    /// refused. Served as `503`, to be claimed again.
    ClosingPointPending {
        closes: String,
    },
    /// As [`Self::ClosingPointPending`], for a coin on the ledger whose
    /// publication's DA block is not indexed on the branch the scan follows
    /// now, or is but not yet dated (an entry an older node wrote, until
    /// the scan dates it): served as `503`, to be claimed again.
    PublicationUndated {
        closes: String,
    },
}

impl SubmitError {
    /// The word a refusal for the withdrawal token is named by in its
    /// `403` answer ([`refusal`]); `None` for every other refusal.
    pub fn token_refusal(&self) -> Option<&'static str> {
        match self {
            Self::TokenRequired => Some("token_required"),
            Self::BadToken => Some("token_invalid"),
            Self::TokenSpent => Some("token_spent"),
            _ => None,
        }
    }
}

/// How a withdrawal window's close was resolved ([`Bridge::closing_point`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosingPoint {
    /// On a DA backend that dates its blocks: each claim is judged by the
    /// median time past of its own carrier on the current branch.
    ByCarrier,
    /// On one that does not: the ordinal of the ledger's newest block when
    /// resolved, the last a claim's coin may be published in.
    Ordinal(u64),
}

impl ClosingPoint {
    fn of(ordinal: Option<u64>) -> Self {
        ordinal.map_or(Self::ByCarrier, Self::Ordinal)
    }
}

/// The deadline of a window whose last day is `closes` (`YYYY-MM-DD`):
/// [`CLAIM_GRACE_SECS`] after that day ends.
fn deadline_of(closes: &str) -> Option<u64> {
    let day = glass_core::date::parse_date(closes)?;
    Some((u64::from(day) + 1) * glass_core::date::DAY_SECS + CLAIM_GRACE_SECS)
}

/// The last day, as `YYYY-MM-DD`, of the window whose deadline is
/// `deadline` ([`deadline_of`]).
fn closes_of(deadline: u64) -> String {
    let end = deadline.saturating_sub(CLAIM_GRACE_SECS) / glass_core::date::DAY_SECS;
    glass_core::date::date_of_day(u32::try_from(end.saturating_sub(1)).unwrap_or(u32::MAX))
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
                ClaimState::Recorded { .. } => f.write_str("this Bitcoin payout has been recorded"),
                ClaimState::Expired => f.write_str("this coin's sigil can no longer land"),
                ClaimState::Rejected { reason } => {
                    write!(f, "this coin's proof was rejected: {reason}")
                }
                ClaimState::Acknowledged => f.write_str("already acknowledged"),
            },
            Self::TokenRequired => f.write_str("a withdrawal token is required"),
            Self::BadToken => f.write_str("not a withdrawal token of this bridge"),
            Self::TokenSpent => f.write_str("this withdrawal token has been spent"),
            Self::UnknownEnd => f.write_str("the sigil's anchor is not a root this ledger has had"),
            Self::Unpayable { min } => write!(
                f,
                "below the {min} sats a payout to this script needs: its fee plus the script's dust limit"
            ),
            Self::Shut(shut) => shut.fmt(f),
            Self::PublishedAfterClose { closes } => write!(
                f,
                "withdrawals closed on {closes} (UTC): this coin was not published by the close"
            ),
            Self::PublicationNotFound { closes } => write!(
                f,
                "withdrawals closed on {closes} (UTC): this coin's publication is not on this ledger yet; claim it again once it is, or with its completed proof"
            ),
            Self::ClosingPointPending { closes } => write!(
                f,
                "withdrawals closed on {closes} (UTC): this bridge cannot yet tell which coins were published by the close; claim again later"
            ),
            Self::PublicationUndated { closes } => write!(
                f,
                "withdrawals closed on {closes} (UTC): this bridge cannot yet tell when this coin was published; claim again later"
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
    AccountProver<AccountProof: Send + Sync, PrepareProof: Send + Sync> + Send + Sync + 'static
{
}

impl<P> BridgeProver for P where
    P: AccountProver<AccountProof: Send + Sync, PrepareProof: Send + Sync> + Send + Sync + 'static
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
    /// The post gate; without one any verified claim is admitted.
    gate: Option<Gate>,
    /// What the Lightning payout service spends tokens with
    /// ([`Self::with_spend_key`]); without one it cannot.
    spend_key: Option<SpendKey>,
    /// The days new coins are admitted on; always, by default.
    window: WithdrawalWindow,
    /// Unix seconds, which the window is judged at: the system's, by
    /// default.
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// One payout pass at a time: two would spend the same outputs.
    paying: Mutex<()>,
    /// The held completed proofs that verified, with their times, so one
    /// waiting for publication evidence is verified once, not every pass. A
    /// replacement is verified anew.
    verified_proofs: std::sync::Mutex<std::collections::HashMap<Digest, StateRoot>>,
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
    /// consensus window, and is refused for a ledger whose proofs are not
    /// Mock's: a node passes its network's prover itself
    /// ([`Bridge::open_with_prover`]).
    pub async fn open(
        config: BridgeConfig,
        ledger: Arc<Mutex<VrpcService<S>>>,
        index: PublicationIndex,
        dir: Option<&Path>,
    ) -> io::Result<Self> {
        let consensus = ledger_consensus(&ledger).await;
        if consensus.proof_system != ProofSystem::Mock {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "this ledger's proofs are not Mock's: open its bridge with its network's prover",
            ));
        }
        let uniqueness_window = consensus.uniqueness_window;
        Self::open_with_prover(config, Mock { uniqueness_window }, ledger, index, dir).await
    }
}

/// `ledger`'s consensus, read once its lock is free: a node's scanner may
/// hold it while the bridge opens.
async fn ledger_consensus<S: SigilStore>(ledger: &Mutex<VrpcService<S>>) -> Consensus {
    ledger
        .lock()
        .await
        .ledger()
        .lock()
        .unwrap()
        .config()
        .consensus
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
        let uniqueness_window = ledger_consensus(&ledger).await.uniqueness_window;
        let store = Store::open(dir, &prover, uniqueness_window)?;
        // A claim held to a deadline has its replacements judged by their
        // carriers, whatever the window says now.
        if store.records.iter().any(|record| record.cutoff.is_some()) {
            index.want_dates();
        }
        Ok(Self {
            config,
            prover,
            uniqueness_window,
            ledger,
            index,
            store: std::sync::Mutex::new(store),
            payer: None,
            gate: None,
            spend_key: None,
            window: WithdrawalWindow::default(),
            clock: Arc::new(now),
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

    /// Let whoever holds `key`, the Lightning payout service, spend this
    /// bridge's tokens ([`Self::spend_token`], `POST /tokens/spend`). The
    /// gate comes first ([`Self::with_gate`]): without one there are none.
    pub fn with_spend_key(mut self, key: SpendKey) -> io::Result<Self> {
        if self.gate.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a spend key needs a gated bridge",
            ));
        }
        self.spend_key = Some(key);
        Ok(self)
    }

    /// Admit a coin the bridge holds no claim for only from the day
    /// `window` opens, and from its deadline, [`CLAIM_GRACE_SECS`] after it
    /// closes, only one published by then ([`Self::closing_point`]); issue
    /// withdrawal tokens only within it. Like the policy and the gate it is
    /// an admission check: a claim admitted is still settled and paid, and
    /// its retries and replacements taken, after the close.
    pub fn with_window(mut self, window: WithdrawalWindow) -> Self {
        if window.closes().is_some() {
            // Claims after the deadline are judged by their carriers'
            // dates: the scan dates any entry an older node left undated.
            self.index.want_dates();
        }
        self.window = window;
        self
    }

    /// Judge the window at `clock`'s Unix seconds instead of the system's.
    pub fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// The withdrawal window ([`Self::with_window`]).
    pub fn window(&self) -> &WithdrawalWindow {
        &self.window
    }

    /// Whether new withdrawals are taken now: [`SubmitError::Shut`] outside
    /// the window. What tokens are issued and checked by; claims after the
    /// close are judged by where their coins are on the ledger instead
    /// ([`Self::closing_point`]).
    pub fn open_now(&self) -> Result<(), SubmitError> {
        self.window.check((self.clock)()).map_err(SubmitError::Shut)
    }

    /// How the withdrawal window's close was resolved: `None` with no
    /// closing day, before its deadline ([`CLAIM_GRACE_SECS`] after the end
    /// of the window's last day), and until the bridge can tell which coins
    /// were published by then. After the deadline a claim for a coin the
    /// bridge holds no claim for is judged by where its coin was published,
    /// however late the claim comes ([`Self::published_by`]), and only once
    /// the close is resolved.
    ///
    /// It is resolved once the scan feeding the ledger has read the DA
    /// chain to its tip as it stood at the deadline or later, with nothing
    /// held back, and, on a backend that dates its blocks, holding a block
    /// of the branch it follows whose median time past is the deadline or
    /// later ([`PublicationIndex::caught_up_by`]): every block dated before
    /// the deadline is then on the ledger. A scan that lags, a DA replica
    /// stuck in the past, a reorganisation not yet rescanned, or a DA
    /// backend out of reach puts it off. Meanwhile such a claim is neither
    /// admitted nor refused ([`SubmitError::ClosingPointPending`]).
    ///
    /// On a DA backend that dates its blocks (Bitcoin) that is all it
    /// says ([`ClosingPoint::ByCarrier`]): each claim is judged by its own
    /// carrier, so a coin counts if the DA block carrying its publication
    /// on the chain the scan follows now has a median time past before the
    /// deadline. On a backend that does not (the in-memory one, for tests
    /// and local demos) it is the ledger's newest block when resolved
    /// ([`ClosingPoint::Ordinal`]): blocks accepted before a late
    /// resolution count too. The evidence and the point are read under the
    /// scan's rewind guard ([`PublicationIndex::hold_rewinds`]). It is
    /// logged the first time it is resolved and never moved: the settler
    /// looks every [`SETTLE_SECS`] ([`spawn_settler`]), and a claim or
    /// `GET /status` looks too. A bridge with no data directory keeps it in
    /// memory.
    pub async fn closing_point(&self) -> Result<Option<ClosingPoint>, SubmitError> {
        let (Some(closes), Some(closed_from)) = (self.window.closes(), self.window.closed_from())
        else {
            return Ok(None);
        };
        if let Some(&point) = self.store.lock().unwrap().closed.get(&closes) {
            return Ok(Some(ClosingPoint::of(point)));
        }
        let now = (self.clock)();
        let due = closed_from.saturating_add(CLAIM_GRACE_SECS);
        if now < due {
            return Ok(None);
        }
        let _rewinds = self.index.hold_rewinds().await;
        // Never from a ledger behind the DA chain: a block published by then
        // and not yet scanned would be left out for good.
        if !self.index.caught_up_by(due) {
            return Ok(None);
        }
        let ordinal = if self.index.dates_blocks() {
            None
        } else {
            let ledger = self.ledger.lock().await;
            let ledger = ledger.ledger().lock().unwrap();
            Some(ledger.history_leaf_count().saturating_sub(1))
        };
        let mut store = self.store.lock().unwrap();
        // Another look may have resolved it meanwhile: the first stands.
        if let Some(&point) = store.closed.get(&closes) {
            return Ok(Some(ClosingPoint::of(point)));
        }
        store
            .append(&LogEntry::Closed {
                closes: closes.clone(),
                ordinal,
                at: now,
            })
            .map_err(|e| {
                eprintln!("bridge: cannot log the withdrawal window's closing point: {e}");
                SubmitError::Storage
            })?;
        match ordinal {
            Some(ordinal) => println!(
                "bridge: withdrawals closed on {closes} (UTC); coins published up to ledger block {ordinal} are still claimed"
            ),
            None => println!(
                "bridge: withdrawals closed on {closes} (UTC); coins published in a DA block whose median time past is before {due} are still claimed"
            ),
        }
        store.closed.insert(closes, ordinal);
        Ok(Some(ClosingPoint::of(ordinal)))
    }

    /// What the window says of a claim of `handoff` for a coin the bridge
    /// holds no claim for: refused before the window opens; within it, and
    /// after it closes until the deadline ([`CLAIM_GRACE_SECS`] later),
    /// admitted and held to nothing; from the deadline on, admitted only if
    /// published by it ([`Self::published_by`]), and then judged by it
    /// again on a replacement (the deadline returned).
    async fn window_admits(
        &self,
        handoff: &CoinHandoff<P>,
    ) -> Result<Result<Option<u64>, SubmitError>, SubmitError> {
        let now = (self.clock)();
        match self.window.check(now) {
            Ok(()) => return Ok(Ok(None)),
            Err(shut @ WindowShut::NotYetOpen { .. }) => {
                return Ok(Err(SubmitError::Shut(shut)));
            }
            Err(WindowShut::Closed { .. }) => {}
        }
        let Some(due) =
            (self.window.closed_from()).map(|from| from.saturating_add(CLAIM_GRACE_SECS))
        else {
            return Ok(Ok(None));
        };
        if now < due {
            return Ok(Ok(None));
        }
        Ok(self.published_by(due, handoff).await.map(|()| Some(due)))
    }

    /// How the close whose deadline is `deadline` was resolved: the
    /// current window's by [`Self::closing_point`]; one a held claim keeps
    /// from an earlier configuration (its `closes` since moved or removed)
    /// by the point logged when it was resolved, which was before any claim
    /// was held to it. Failing that, on a backend that dates its blocks,
    /// by the same evidence for that deadline
    /// ([`PublicationIndex::caught_up_by`]).
    async fn closing_point_of(&self, deadline: u64) -> Result<Option<ClosingPoint>, SubmitError> {
        let current = (self.window.closed_from()).map(|from| from.saturating_add(CLAIM_GRACE_SECS));
        if current == Some(deadline) {
            return self.closing_point().await;
        }
        let logged = (self.store.lock().unwrap().closed.iter())
            .find(|(closes, _)| deadline_of(closes) == Some(deadline))
            .map(|(_, &point)| ClosingPoint::of(point));
        if logged.is_some() {
            return Ok(logged);
        }
        if self.index.dates_blocks() {
            let _rewinds = self.index.hold_rewinds().await;
            if self.index.caught_up_by(deadline) {
                return Ok(Some(ClosingPoint::ByCarrier));
            }
        }
        Ok(None)
    }

    /// Whether `handoff`'s coin was published by `deadline`, once the
    /// window's close is resolved ([`Self::closing_point`];
    /// [`SubmitError::ClosingPointPending`] until then). Its publication is
    /// the ledger block that published its sigil: for a completed proof,
    /// the block its time names, checked with the claim and a root this
    /// ledger has had; for a pending coin, only the block this ledger
    /// accepted its own signed sigil in, within its anchor's admissible
    /// blocks, as settlement finds it; one not found is refused as not yet
    /// found ([`SubmitError::PublicationNotFound`]), never placed by where
    /// it might land.
    ///
    /// On a DA backend that dates its blocks the coin counts if the
    /// earliest DA block carrying that ledger block complete (and, for a
    /// pending coin, its sigil) on the branch the scan follows now has a
    /// median time past before `deadline`
    /// ([`PublicationIndex::carrier_time`]); one at or after it is refused
    /// ([`SubmitError::PublishedAfterClose`]). With no such carrier
    /// indexed, or an undated one (written by an older node, until the scan
    /// dates it), it is put off ([`SubmitError::PublicationUndated`]):
    /// never admitted undated. Being read anew for each claim, the carrier
    /// follows a reorganisation, and each block of a validator's is judged
    /// by its own carrier, whatever order they reached the DA chain in. On
    /// a backend that does not date its blocks the coin counts if its block
    /// is at or before the ledger point resolved ([`ClosingPoint::Ordinal`]).
    async fn published_by(
        &self,
        deadline: u64,
        handoff: &CoinHandoff<P>,
    ) -> Result<(), SubmitError> {
        let closes = closes_of(deadline);
        let Some(point) = self.closing_point_of(deadline).await? else {
            return Err(SubmitError::ClosingPointPending { closes });
        };
        // The ledger and the index read as one branch.
        let _rewinds = self.index.hold_rewinds().await;
        let (ordinal, root, nullifier) = match handoff {
            CoinHandoff::Coin(coin) => {
                let Some(time) = coin.time() else {
                    return Err(SubmitError::PublishedAfterClose { closes });
                };
                (time.n.checked_sub(1), StateRoot::of(&time), None)
            }
            CoinHandoff::Pending(pending) => {
                let Some((ordinal, root)) =
                    pending_publication(self.ledger.lock().await.ledger(), pending)
                else {
                    return Err(SubmitError::PublicationNotFound { closes });
                };
                (Some(ordinal), root, Some(pending.nullifier().0))
            }
        };
        match point {
            ClosingPoint::Ordinal(point) => match ordinal {
                Some(ordinal) if ordinal <= point => Ok(()),
                _ => Err(SubmitError::PublishedAfterClose { closes }),
            },
            ClosingPoint::ByCarrier => match self.index.carrier_time(&root, nullifier.as_ref()) {
                Some(Some(time)) if time < deadline => Ok(()),
                Some(Some(_)) => Err(SubmitError::PublishedAfterClose { closes }),
                Some(None) | None => Err(SubmitError::PublicationUndated { closes }),
            },
        }
    }

    /// The post gate, if this bridge has one.
    pub fn gate(&self) -> Option<&Gate> {
        self.gate.as_ref()
    }

    /// Whether `token` would admit a coin this bridge holds no claim for,
    /// as things stand: a token of this gate's epoch that no claim has been
    /// admitted with and no Lightning payout spent ([`Self::spend_token`]). A wallet asks before it makes a coin, since a coin
    /// made with a token the bridge will not take is spent all the same.
    /// Nothing is reserved: of two wallets told yes for one token, the
    /// second to claim is refused. Always `Ok` without a gate, but outside
    /// the withdrawal window, when no token would admit one.
    pub async fn check_token(&self, token: &[u8]) -> Result<(), SubmitError> {
        self.open_now()?;
        let Some(gate) = &self.gate else {
            return Ok(());
        };
        let nonce = gate
            .verify(token)
            .await
            .map(hex::encode)
            .ok_or(SubmitError::BadToken)?;
        if self.store.lock().unwrap().token_spent(&nonce) {
            return Err(SubmitError::TokenSpent);
        }
        Ok(())
    }

    /// Spend `token` for `withdrawal`, one the Lightning payout service
    /// pays: durably recorded before this answers, and from then on refused
    /// to every claim and every other withdrawal. For the same withdrawal it
    /// is `Ok` again, so the service may ask again after a lost answer.
    ///
    /// The withdrawal window is not asked here: the service judges a coin by
    /// when it took it, which may be before the close while this is after.
    pub async fn spend_token(
        &self,
        token: &[u8],
        withdrawal: &[u8; 16],
    ) -> Result<(), SubmitError> {
        let gate = self.gate.as_ref().ok_or(SubmitError::BadToken)?;
        let nonce = gate
            .verify(token)
            .await
            .map(hex::encode)
            .ok_or(SubmitError::BadToken)?;
        let withdrawal = hex::encode(withdrawal);
        // One lock for both records, held from the check to the write: a
        // claim and a spend of one token cannot both go through.
        let mut store = self.store.lock().unwrap();
        if store.write_failed {
            return Err(SubmitError::Storage);
        }
        if store.spends.get(&nonce) == Some(withdrawal.as_str()) {
            return Ok(());
        }
        if store.token_spent(&nonce) {
            return Err(SubmitError::TokenSpent);
        }
        store.spends.record(nonce, withdrawal).map_err(|e| {
            // Whether the spend is in the file is not known, so nothing is
            // admitted until a restart reads it: a claim could otherwise
            // take the same token.
            store.write_failed = true;
            eprintln!("bridge: cannot record a spent token: {e}");
            SubmitError::Storage
        })
    }

    /// The L1 key payouts are made from, if this bridge makes them.
    pub fn payer(&self) -> Option<&Payer> {
        self.payer.as_ref()
    }

    pub fn config(&self) -> &BridgeConfig {
        &self.config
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
    /// no transaction could ever pay it. The withdrawal window is one too
    /// ([`Self::with_window`]): a coin the bridge holds no claim for is
    /// refused before it opens ([`SubmitError::Shut`]), and after its
    /// deadline unless published by it
    /// ([`SubmitError::PublishedAfterClose`]), whatever else it carries.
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
                let min = Payer::minimum_value(claim.opening.onchain_script());
                (claim.coin().amount.0 < min).then_some(SubmitError::Unpayable { min })
            }
            Err(error @ ClaimError::Policy(_)) => Some(SubmitError::Claim(error)),
            Err(error) => return Err(SubmitError::Claim(error)),
        };
        match &claim.handoff {
            CoinHandoff::Pending(pending) => {
                // Replacement and expiry are counted from the anchor's
                // block, so the ledger the prepare proof states for the
                // sigil's anchor has to be this ledger's at its count; the
                // receipt is checked at that ledger.
                let stated = match pending.coin.prepared.statement {
                    PrepareStatement::Sigil { sigil_anchor, .. } => Some(sigil_anchor),
                    PrepareStatement::Finalised(_) => None,
                };
                let at = (self.ledger.lock().await.ledger().lock().unwrap())
                    .ledger_ref_at(pending.sigil.anchor)
                    .filter(|at| Some(*at) == stated);
                let Some(at) = at else {
                    return Err(SubmitError::UnknownEnd);
                };
                if !self
                    .config
                    .receipt_key
                    .verify(&pending.sigil, &at, &pending.receipt)
                {
                    return Err(SubmitError::BadReceipt);
                }
            }
            CoinHandoff::Coin(coin) => match coin.time() {
                Some(time) if self.ledger_had(&StateRoot::of(&time)).await => {}
                _ => return Err(SubmitError::UnknownAnchor),
            },
        }
        let key = claim.key();
        // Judged before the store is locked, since it may read the ledger,
        // and again if the claim was taken meanwhile. Only a coin the bridge
        // holds no claim for is judged by the window. A claim first admitted
        // after the deadline has every replacement judged again by it, by
        // the replacement's own publication; one admitted before is held to
        // nothing. A repeat of the held claim, or
        // any claim for a recorded payout, is answered from the store below
        // without being judged again: its evidence may have aged out of the
        // ledger since it was admitted.
        let held_as = |record: &Record<P>| {
            let repeat =
                matches!(record.state, ClaimState::Recorded { .. }) || record.claim == claim;
            (record.cutoff, repeat)
        };
        let (mut store, cutoff) = loop {
            let held = self.store.lock().unwrap().find(&key).map(held_as);
            let admitted = match held {
                Some((cutoff, true)) | Some((cutoff @ None, false)) => Ok(cutoff),
                Some((Some(deadline), false)) => self
                    .published_by(deadline, &claim.handoff)
                    .await
                    .map(|()| Some(deadline)),
                None => self.window_admits(&claim.handoff).await?,
            };
            let store = self.store.lock().unwrap();
            if store.find(&key).map(held_as) == held {
                break (store, admitted);
            }
        };
        if store.write_failed {
            return Err(SubmitError::Storage);
        }
        let cutoff = cutoff?;
        if let Some(error) = policy_error
            && store.find(&key).is_none()
        {
            return Err(error);
        }
        let spend = if self.gate.is_some() && store.find(&key).is_none() {
            let nonce = nonce
                .ok_or(SubmitError::TokenRequired)?
                .ok_or(SubmitError::BadToken)?;
            if store.token_spent(&nonce) {
                return Err(SubmitError::TokenSpent);
            }
            Some(nonce)
        } else {
            None
        };
        if let Some(held) = store.find(&key) {
            match &held.state {
                ClaimState::Recorded { .. } => {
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
                            // A later handoff is a prepare proof that
                            // excludes through a later anchor: for the same
                            // sigil, or for another the receipt checked
                            // above signs.
                            anchor_of(new).map(|anchor| anchor.n)
                                > anchor_of(old).map(|anchor| anchor.n)
                        }
                        (CoinHandoff::Coin(old), CoinHandoff::Coin(new)) => {
                            // Different bytes alone do not advance settlement.
                            // Repair missing evidence once; alternating proofs
                            // cannot force durable full-claim writes.
                            let held = |t| self.index.publications_at(&StateRoot::of(&t)).is_some();
                            old.time().is_some_and(|t| !held(t)) && new.time().is_some_and(held)
                        }
                        (CoinHandoff::Pending(_), CoinHandoff::Coin(_)) => true,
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
                cutoff,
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
            completed: None,
            waiting: None,
            cutoff,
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
                .retain(|key, _| held.contains(key));
        }
        for batch in pending.chunks(SETTLE_BATCH) {
            let (outcomes, scan) = {
                let ledger = self.ledger.lock().await;
                let prover = &self.prover;
                let outcomes: Vec<Outcome<P>> = batch
                    .iter()
                    .map(|(slot, record)| match &record.claim.handoff {
                        handoff if handoff_window(handoff) != self.uniqueness_window => {
                            Outcome::Rejected(
                                "the handoff is not under this ledger's consensus window".into(),
                            )
                        }
                        CoinHandoff::Coin(coin) => self.proof_outcome(*slot, record, coin),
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
                    Outcome::Proven(..) => Some(self.index.hold_rewinds().await),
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
            CoinHandoff::Coin(_) => self.index.publications_at(anchor),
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
    fn proof_outcome(&self, slot: usize, record: &Record<P>, proof: &SentCoin<P>) -> Outcome<P> {
        let verified = self
            .verified_proofs
            .lock()
            .unwrap()
            .get(&record.key)
            .copied();
        let time = match verified {
            Some(time) if proof.time().is_some_and(|at| StateRoot::of(&at) == time) => time,
            _ => {
                let Ok(time) = proof.check(&self.prover) else {
                    return Outcome::Rejected("completed proof does not verify".into());
                };
                let time = StateRoot::of(&time);
                // A replacement may have cleared the cache after this pass
                // took its snapshot. Check the held claim under the store lock
                // so inserting here cannot restore a superseded proof's time.
                let store = self.store.lock().unwrap();
                if store
                    .records
                    .get(slot)
                    .is_some_and(|held| held.acknowledged_as(record))
                {
                    self.verified_proofs
                        .lock()
                        .unwrap()
                        .insert(record.key, time);
                }
                time
            }
        };
        Outcome::Proven(Box::new(proof.clone()), time)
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
        let still_held = |held: &Record<P>| held.acknowledged_as(record);
        let mut completed = None;
        let state = match outcome {
            Outcome::Waiting => {
                settled.waiting += 1;
                return Ok(());
            }
            Outcome::Expired => ClaimState::Expired,
            Outcome::Rejected(reason) => ClaimState::Rejected { reason },
            Outcome::Proven(proof, anchor) => {
                let landed = self.landed(record, &anchor);
                // A completed proof whose anchor has no indexed complete
                // publication is not waiting for confirmations: no block
                // will supply them unless the index comes to hold the
                // anchor's block (a re-scan, or a reorganisation landing it
                // whole again). It stays acknowledged, since the coin may be
                // as good as any, but says so, and its wallet can replace it
                // with a proof at an indexed anchor. One the index holds
                // but the scan has not reached waits for depth like any.
                let waiting = (landed.is_none()
                    && matches!(record.claim.handoff, CoinHandoff::Coin(_)))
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
                    script: hex::encode(record.claim.opening.onchain_script()),
                    value: proof.coin.amount.0,
                    anchor: hex::encode(anchor.digest()),
                    height: landed.expect("counted").height,
                    confirmations,
                    recorded_at: now(),
                };
                // The evidence that authorised this payout, decided again
                // on every reopen; a completed proof's handoff is its own.
                if let CoinHandoff::Pending(_) = &record.claim.handoff {
                    completed = Some(*proof);
                }
                ClaimState::Recorded { payout }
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
            ClaimState::Acknowledged => unreachable!("settled to a settled state"),
        }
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
                    // Never sign a payout this bridge's prover does not decide.
                    && (r.transaction.is_some() || r.decided(&self.prover, self.uniqueness_window))
            })
            .map(|r| RecordedClaim {
                key: r.key,
                script: r.claim.opening.onchain_script().to_vec(),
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

/// The admissible blocks of a pending coin's sigil, `first..=deadline`:
/// from the block after its anchor through `A` blocks after the anchor.
/// `None` while the anchor is not a root of `ledger` or has no block after
/// it.
fn admissible<S: SigilStore, P: AccountProver>(
    ledger: &impl WithLedger<S>,
    pending: &PendingCoin<P>,
) -> Option<(u64, u64)> {
    let (first, consensus) = ledger.with_ledger(|ledger| {
        let first = ledger.ledger_ref_at(pending.sigil.anchor).map(|at| at.n);
        (first, ledger.config().consensus)
    });
    let first = first?;
    let deadline = first
        .checked_sub(1)?
        .checked_add(u64::from(consensus.max_anchor_age))?;
    Some((first, deadline))
}

/// Where the pending coin's own entry `(d, t)`, the one its prepare
/// statement names, is in its nullifier's list among the admissible blocks
/// `first..=deadline` the ledger has: the ordinal of the first block holding
/// it, read from the retained blocks ([`Ledger::list_blocks`]). The outer
/// `None` when not every one of those blocks is retained; the inner when
/// none holds the entry.
fn entry_landed<S: SigilStore, P: AccountProver>(
    ledger: &impl WithLedger<S>,
    pending: &PendingCoin<P>,
    first: u64,
    deadline: u64,
) -> Option<Option<u64>> {
    let PrepareStatement::Sigil { entry, .. } = &pending.coin.prepared.statement else {
        return Some(None);
    };
    let blocks = ledger.with_ledger(|ledger| {
        let last = deadline.min(ledger.history_leaf_count().checked_sub(1)?);
        ledger.list_blocks(&pending.nullifier(), first, last)
    })?;
    Some(
        (blocks.iter())
            .find(|block| block.entries.contains(entry))
            .map(|block| block.ordinal),
    )
}

/// The landing of the entry found at `ordinal` ([`entry_landed`]): its
/// published record opened in the block's sigil tree, the block the newest
/// of the root after it, the segment after it ([`Ledger::landing`]), and
/// the prefix proof from the statement's excluded anchor, at most `B`
/// blocks long. `None` when the ledger cannot make one of them, the
/// excluded anchor being no root of it at most `B` blocks before the block
/// included.
fn landing_at<S: SigilStore, P: AccountProver>(
    ledger: &impl WithLedger<S>,
    pending: &PendingCoin<P>,
    ordinal: u64,
) -> Option<Landing> {
    let PrepareStatement::Sigil {
        entry, excluded, ..
    } = &pending.coin.prepared.statement
    else {
        return None;
    };
    let ((inclusion, rest), window) = ledger.with_ledger(|ledger| {
        Some((
            ledger.landing(&pending.nullifier(), entry, ordinal).ok()?,
            ledger.config().consensus.uniqueness_window,
        ))
    })?;
    let prefix = consistency_between_roots(
        ledger,
        &StateRoot::of(&excluded.anchor).digest(),
        &StateRoot::of(&inclusion.block.ledger()).digest(),
        u64::from(window),
    )
    .ok()?;
    Some(Landing::new(inclusion, rest, prefix))
}

/// Settle pending evidence against the canonical local history, completing
/// and deciding the proof with `prover`, the one the bridge holds for the
/// ledger's consensus window. The coin settles by the entry `(d, t)` its
/// prepare statement names ([`entry_landed`]):
///
/// - found, its landing made ([`landing_at`]) and the coin's check passing:
///   proven, at the landing's ledger;
/// - found, and the ledger cannot make the landing: waiting;
/// - found, and the check failing at [`next`], as when other entries are
///   ahead of it after the statement's excluded point: rejected
///   ([`LANDED_BEHIND`]), the handoff left to be replaced. A sender must not
///   make the bridge hold payment data without limit by publishing a
///   conflicting sigil first, and only the sender can tell spam from its
///   own sigil, so the bridge does not try: the sender hands over a newer
///   prepare proof for the same sigil (`docs/shielded-csv-sigil-mac.md` §7),
///   which [`Bridge::submit`] takes in its place;
/// - found, and the check failing otherwise: rejected;
/// - not found, with the expiry evidence ([`vrpc::candidate_expiry`],
///   `docs/shielded-csv-sigil-mac.md` §10 item 12) made and verified:
///   expired;
/// - not found otherwise, as while blocks up to the deadline are still to
///   come or the ledger no longer retains what the evidence takes: waiting.
fn pending_outcome<S: SigilStore, P: AccountProver>(
    ledger: &impl WithLedger<S>,
    pending: &PendingCoin<P>,
    prover: &P,
) -> Outcome<P> {
    let Some((first, deadline)) = admissible(ledger, pending) else {
        return Outcome::Waiting;
    };
    let Some(Some(ordinal)) = entry_landed(ledger, pending, first, deadline) else {
        let expired = match &pending.coin.prepared.statement {
            PrepareStatement::Sigil { entry, .. } => {
                let consensus = ledger.with_ledger(|ledger| ledger.config().consensus);
                let nullifier = pending.nullifier();
                let Some(anchor) = ledger.with_ledger(|ledger| {
                    (ledger.ledger_ref_at(pending.sigil.anchor)).map(|at| StateRoot::of(&at))
                }) else {
                    return Outcome::Waiting;
                };
                vrpc::candidate_expiry(ledger, nullifier, &anchor)
                    .is_some_and(|evidence| evidence.verify(&nullifier, entry, &anchor, &consensus))
            }
            // No entry to seek: expired once its deadline has passed.
            PrepareStatement::Finalised(_) => {
                ledger.with_ledger(|ledger| deadline < ledger.history_leaf_count())
            }
        };
        return if expired {
            Outcome::Expired
        } else {
            Outcome::Waiting
        };
    };
    let Some(landing) = landing_at(ledger, pending, ordinal) else {
        return Outcome::Waiting;
    };
    let time = StateRoot::of(&landing.published_at);
    match pending.clone().complete(landing.clone(), prover) {
        Ok(coin) => Outcome::Proven(Box::new(coin), time),
        Err(_)
            if next(
                &pending.coin.prepared.statement,
                &landing,
                prover.uniqueness_window(),
            )
            .is_err() =>
        {
            Outcome::Rejected(LANDED_BEHIND.into())
        }
        Err(e) => Outcome::Rejected(format!("{e:?}")),
    }
}

/// The ordinal and the root after it of the block of `ledger` that
/// accepted a pending coin's own entry, found as settlement finds it
/// ([`pending_outcome`]): the first block after its anchor, within the
/// anchor's admissible blocks, whose list for its nullifier holds the
/// entry its prepare statement names. `None` when there is none, or the
/// anchor is not a root of `ledger`.
fn pending_publication<S: SigilStore, P: AccountProver>(
    ledger: &impl WithLedger<S>,
    pending: &PendingCoin<P>,
) -> Option<(u64, StateRoot)> {
    let (first, deadline) = admissible(ledger, pending)?;
    let ordinal = entry_landed(ledger, pending, first, deadline)??;
    Some((
        ordinal,
        ledger.with_ledger(|ledger| ledger.root_after(ordinal))?,
    ))
}

/// The landing of `pending`'s own entry on `vrpc`, as settlement makes it
/// ([`pending_outcome`]). Panics if the entry has not landed.
#[cfg(test)]
pub(crate) fn landing_on<S: SigilStore, P: AccountProver>(
    vrpc: &VrpcService<S>,
    pending: &PendingCoin<P>,
) -> Landing {
    let ledger = vrpc.ledger();
    let (first, deadline) = admissible(ledger, pending).expect("anchored on this ledger");
    let ordinal = entry_landed(ledger, pending, first, deadline)
        .flatten()
        .expect("the entry landed");
    landing_at(ledger, pending, ordinal).expect("its landing")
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
    /// The completed coin, and its time as [`SentCoin::check`] found it.
    Proven(Box<SentCoin<P>>, StateRoot),
}

// ---- HTTP

#[derive(Serialize)]
struct StatusResponse {
    /// The bridge's x-only key, hex: what a wallet checks acknowledgements
    /// against, and keeps with each withdrawal it makes.
    bridge: String,
    /// The Lightning payout service's URL.
    lightning: String,
    receipt_key: String,
    depth: u32,
    scripts: Vec<&'static str>,
    min_value: u64,
    /// Each paid script type's payout fee with one input and no change
    /// ([`Payer::minimum_fee_of`]), in sats, by the names in `scripts`.
    fees: BTreeMap<&'static str, u64>,
    /// The most one withdrawal may be, when there is a ceiling.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_value: Option<u64>,
    /// The post gate, when a new coin needs a withdrawal token.
    #[serde(skip_serializing_if = "Option::is_none")]
    gate: Option<GateResponse>,
    /// The first day new withdrawals are taken (`YYYY-MM-DD`, UTC), when
    /// there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    opens: Option<String>,
    /// The last day new withdrawals are taken (`YYYY-MM-DD`, UTC,
    /// inclusive), when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    closes: Option<String>,
    /// On a DA backend that does not date its blocks, the closing ledger
    /// point once resolved ([`ClosingPoint::Ordinal`]): the ordinal of the
    /// newest ledger block a coin claimed after the close may have been
    /// published in. Absent on one that does, where each claim is judged
    /// by its own carrier.
    #[serde(skip_serializing_if = "Option::is_none")]
    closed_at: Option<u64>,
    claims: usize,
    payouts_recorded: usize,
    /// `recorded`: no L1 transaction is made. `broadcast`: each payout is
    /// a transaction from `address`.
    payouts: &'static str,
    /// The address payouts are made from, when they are broadcast.
    #[serde(skip_serializing_if = "Option::is_none")]
    address: Option<String>,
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
    /// The sign-in service whose pass `POST /tokens` needs, when it needs
    /// one.
    #[serde(skip_serializing_if = "Option::is_none")]
    signin: Option<SigninResponse>,
}

#[derive(Serialize)]
struct SigninResponse {
    /// The service's public URL.
    issuer: String,
    /// Whether an X account must also make the post; a GitHub account never
    /// does.
    post: bool,
}

#[derive(Deserialize)]
struct TokensRequest {
    /// The post's address on X, where the gate wants a post.
    post: Option<String>,
    /// The sign-in pass ([`crate::pass`]), where the gate has a sign-in
    /// service.
    pass: Option<String>,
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
}

impl From<&Payout> for PublicPayout {
    fn from(payout: &Payout) -> Self {
        Self {
            key: payout.key.clone(),
            script: payout.script.clone(),
            value: payout.value,
            recorded_at: payout.recorded_at,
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
    PayoutRecorded {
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
        script: hex::encode(record.claim.opening.onchain_script()),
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
    let spending = match bridge.spend_key {
        Some(_) => Router::new().route("/tokens/spend", post(spend_token::<S, P>)),
        None => Router::new(),
    };
    Router::new()
        .merge(spending)
        .route("/health", get(health::<S, P>))
        .route("/status", get(status::<S, P>))
        .route("/claims", post(submit::<S, P>))
        .route("/gated-claims", post(submit_gated::<S, P>))
        .route("/tokens", post(tokens::<S, P>))
        .route("/tokens/check", post(check_token::<S, P>))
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

/// Run a settlement pass every [`SETTLE_SECS`], and a payout pass after it,
/// resolving the withdrawal window's close first once its deadline has
/// passed ([`Bridge::closing_point`]).
pub fn spawn_settler<S, P>(bridge: SharedBridge<S, P>)
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(SETTLE_SECS)).await;
            // Resolved when due whether or not any claim comes.
            if let Err(e) = bridge.closing_point().await {
                eprintln!("bridge: closing point: {e}");
            }
            match bridge.settle().await {
                Ok(settled) => {
                    for key in &settled.recorded {
                        println!("bridge: recorded Bitcoin payout {}", hex::encode(key));
                    }
                }
                Err(e) => eprintln!("bridge: settlement failed: {e}"),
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
    // Taken here too once due, so the status never lags the settler.
    let closed_at = match bridge.closing_point().await {
        Ok(Some(ClosingPoint::Ordinal(point))) => Some(point),
        _ => None,
    };
    let store = bridge.store.lock().unwrap();
    let records = &store.records;
    let config = bridge.config();
    let payouts_recorded = records
        .iter()
        .filter(|record| matches!(record.state, ClaimState::Recorded { .. }))
        .count();
    Json(StatusResponse {
        bridge: hex::encode(config.key.public().to_bytes()),
        lightning: config.lightning.clone(),
        receipt_key: hex::encode(config.receipt_key.to_bytes()),
        depth: config.depth,
        scripts: config
            .policy
            .scripts
            .iter()
            .map(|s| ScriptType::name(*s))
            .collect(),
        min_value: config.policy.min_value.0,
        fees: config
            .policy
            .scripts
            .iter()
            .map(|s| (ScriptType::name(*s), Payer::minimum_fee_of(*s)))
            .collect(),
        max_value: config.policy.max_value.map(|max| max.0),
        gate: bridge.gate.as_ref().map(|gate| GateResponse {
            issuer: gate.config().issuer.clone(),
            epoch: gate.config().epoch.clone(),
            key: hex::encode(gate.public_key()),
            tokens: gate.config().tokens,
            require: gate.config().require.clone(),
            signin: gate.signin().map(|signin| SigninResponse {
                issuer: signin.issuer.clone(),
                post: signin.post,
            }),
        }),
        opens: bridge.window.opens(),
        closes: bridge.window.closes(),
        closed_at,
        claims: records.len(),
        payouts_recorded,
        payouts: if bridge.payer.is_some() {
            "broadcast"
        } else {
            "recorded"
        },
        address: bridge.payer.as_ref().map(|p| p.address().to_string()),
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
/// now. `204` if so, and on a bridge with no gate; `403` refused for the
/// token ([`refusal`]); `422` outside the withdrawal window, for any token,
/// a recovered one included: a wallet asks only before it makes a coin, and
/// makes none then. The claim of a coin made in time is not asked about;
/// with its token it is judged by where the coin was published
/// ([`Bridge::submit_with`]).
async fn check_token<S, P>(State(bridge): State<SharedBridge<S, P>>, body: Bytes) -> Response
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    match bridge.check_token(&body).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        // Besides the token's refusals only `Shut` comes here: not the
        // token's fault, since no token would admit a coin now.
        Err(e) => refusal(StatusCode::UNPROCESSABLE_ENTITY, e),
    }
}

/// `POST /tokens/spend`: the Lightning payout service spends a token for a
/// withdrawal it is about to take ([`Bridge::spend_token`]). Internal: the
/// route exists only with a spend key, answers `401` to a request that does
/// not carry it, and belongs behind no public proxy.
async fn spend_token<S, P>(
    State(bridge): State<SharedBridge<S, P>>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response
where
    S: SigilStore + Send + 'static,
    P: BridgeProver,
{
    let given = headers
        .get(axum::http::header::AUTHORIZATION)
        .map(|value| value.as_bytes());
    if !bridge
        .spend_key
        .as_ref()
        .is_some_and(|key| key.authorizes(given))
    {
        return (StatusCode::UNAUTHORIZED, "not the bridge's spend key").into_response();
    }
    let request = serde_json::from_slice::<SpendRequest>(&body)
        .ok()
        .and_then(|request| {
            let withdrawal: [u8; 16] = hex::decode(request.withdrawal).ok()?.try_into().ok()?;
            Some((hex::decode(request.token).ok()?, withdrawal))
        });
    let Some((token, withdrawal)) = request else {
        return (StatusCode::BAD_REQUEST, "not a token and a withdrawal").into_response();
    };
    match bridge.spend_token(&token, &withdrawal).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        // Besides the token's refusals only `Storage` comes here.
        Err(e) => refusal(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `e` answered with `status` and its reason as text; a refusal for the
/// withdrawal token, though, with `403` and `{ "error": word, "reason":
/// text }` ([`SubmitError::token_refusal`]). The status is the bridge's own
/// for those, so a wallet may make the claim again with another token; the
/// word is what tells it the bridge said so, since a proxy or firewall in
/// front of the bridge answers `403` too, and that says nothing of the
/// token.
fn refusal(status: StatusCode, e: SubmitError) -> Response {
    match e.token_refusal() {
        Some(error) => (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": error, "reason": e.to_string() })),
        )
            .into_response(),
        None => (status, e.to_string()).into_response(),
    }
}

/// `POST /tokens`: the withdrawal tokens a post or a sign-in earns. A lookup
/// of the post is counted against the request's [`Caller`]. Outside the withdrawal
/// window no new batch is issued (`422`, the window's reason), but a batch
/// the gate has on record is signed again as at any time: a restored wallet
/// gets back the tokens for coins it made in time, whose claims are judged
/// by their publication, not by the window ([`Bridge::submit_with`]). A
/// refusal for the sign-in pass or its account is `word: reason`
/// ([`IssueError::word`]), under the statuses whose text wallets show.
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
    // Tokens admit new coins, which the bridge takes only within its
    // window: outside it the gate only signs again a batch on record.
    let shut = bridge.open_now().err();
    let (Some(secret), Ok(requests)) = (
        parse_digest(&request.secret),
        hex::decode(&request.requests),
    ) else {
        return (StatusCode::BAD_REQUEST, "malformed secret or requests").into_response();
    };
    let fresh = shut.is_none();
    let claim = TokenClaim {
        post: request.post.as_deref(),
        pass: request.pass.as_deref(),
        secret: &secret,
        requests: &requests,
    };
    match gate
        .issue_tokens(caller, claim, fresh, (bridge.clock)())
        .await
    {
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
        Err(IssueError::Shut) => {
            let shut = shut.map_or_else(|| IssueError::Shut.to_string(), |shut| shut.to_string());
            (StatusCode::UNPROCESSABLE_ENTITY, shut).into_response()
        }
        Err(e) => {
            let status = match e {
                IssueError::Pass(PassError::Malformed) => StatusCode::BAD_REQUEST,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            };
            let text = match e.word() {
                Some(word) => format!("{word}: {e}"),
                None => e.to_string(),
            };
            (status, text).into_response()
        }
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
        // Neither admitted nor refused: the claim is to be made again.
        Err(
            e @ (SubmitError::ClosingPointPending { .. } | SubmitError::PublicationUndated { .. }),
        ) => (StatusCode::SERVICE_UNAVAILABLE, e.to_string()).into_response(),
        // A refusal for the token is `403` with its word, so a wallet knows
        // the claim may be made again with another token.
        Err(e) => refusal(StatusCode::UNPROCESSABLE_ENTITY, e),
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
    let key = match parse_hex(&key, "key") {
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
            ClaimState::Recorded { payout } => Some(PayoutResponse {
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
    use glass_core::account::ExcludedPoint;
    use glass_core::claim::coin::Coin;
    use glass_core::claim::sigil::Nullifier;
    use glass_core::claim::sigil::{PublisherKey, Receipt, Sigil};
    use glass_core::claim::withdrawal::{WithdrawalOpening, verify_acknowledgement};
    use glass_core::ledger::LedgerRef;
    use glass_core::ledger::accumulator::{
        Accumulator, AppendOnlyAccumulator, Finalisations, InclusionAccumulator,
    };
    use glass_core::relations::prepare::PrepareWitness;
    use glass_core::relations::{AccountProver, Mock};
    use glass_core::resource::id::IDSeed;
    use glass_core::resource::value::Value;
    use glass_core::testing::{
        SEED, bundle, bundle_on, genesis_account_at, ledger_ref, range_vrpc, refresh_account_stub,
        sigil, sigil_anchored,
    };
    use glass_core::vrpc::{FullVrpc, Vrpc, VrpcConfig};
    use secp256k1::SecretKey;

    const B: u32 = glass_core::parameters::UNIQUENESS_WINDOW;
    const MOCK: Mock = Mock {
        uniqueness_window: B,
    };

    /// A completed proof whose anchor has no complete publication indexed
    /// says what it waits for, costs one verification however long it
    /// waits, and settles once the index holds the anchor's block.
    #[tokio::test]
    async fn a_proof_without_publication_evidence_says_so_and_settles_once_indexed() {
        let (opening, coin) = withdrawal(p2wpkh(2), 2, 5_000, 2);
        let (mut vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        vrpc.ingest_block(2, [sigil_bundle]);
        let root = vrpc.inclusion(nullifier).unwrap().root;
        let landing = landing_on(&vrpc, &pending);
        let proof = pending.complete(landing, &MOCK).unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Coin(Box::new(proof)),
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
                median_time: None,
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
        assert!(bridge.verified_proofs.lock().unwrap().contains_key(&key));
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

    #[tokio::test]
    async fn settlement_of_a_replaced_claim_keeps_the_replacement_time() {
        let (opening, coin) = withdrawal(p2wpkh(2), 2, 5_000, 2);
        let (mut vrpc, first, first_bundle) = sender(&[coin], 0);
        let first_key = first.nullifier();
        assert_eq!(vrpc.ingest_block(2, [first_bundle]).accepted, 1);

        let replacement = pending_at(&vrpc, IDSeed([6; 32]), &[coin], 0, B);
        let replacement_key = replacement.nullifier();
        assert_eq!(
            vrpc.ingest_block(3, [bundle(&[replacement.sigil])])
                .accepted,
            1
        );
        let complete = |pending: PendingCoin| {
            let root = vrpc.inclusion(pending.nullifier()).unwrap().root;
            let landing = landing_on(&vrpc, &pending);
            let proof = pending.complete(landing, &MOCK).unwrap();
            (
                root,
                WithdrawalClaim {
                    handoff: CoinHandoff::Coin(Box::new(proof)),
                    opening: opening.clone(),
                },
            )
        };
        let (first_root, first) = complete(first);
        let (replacement_root, replacement) = complete(replacement);
        assert_ne!(first_root, replacement_root);
        let key = first.key();
        assert_eq!(key, replacement.key());
        let index = PublicationIndex::default();
        land(&index, 3, replacement_root, replacement_key);
        let bridge = Bridge::open(config(1), Arc::new(Mutex::new(vrpc)), index.clone(), None)
            .await
            .unwrap();
        assert!(bridge.submit(first).await.unwrap().new);
        let snapshot = bridge.record(&key).unwrap();
        assert!(bridge.submit(replacement).await.unwrap().new);

        // A pass took this snapshot before replacement and checked it after.
        let CoinHandoff::Coin(proof) = &snapshot.claim.handoff else {
            unreachable!("the snapshotted claim was completed");
        };
        assert!(matches!(
            bridge.proof_outcome(0, &snapshot, proof),
            Outcome::Proven(_, root) if root == first_root
        ));
        assert!(bridge.verified_proofs.lock().unwrap().is_empty());

        // Even if the first block is indexed again, use the held claim's time.
        land(&index, 2, first_root, first_key);
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![key]);
        let ClaimState::Recorded { payout } = bridge.record(&key).unwrap().state else {
            panic!("the replacement reached payout depth");
        };
        assert_eq!(payout.anchor, hex::encode(replacement_root.digest()));
        assert_eq!(payout.height, 3);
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
        // Include the last pre-publication store.
        for other in [0, STORE_FORMAT + 1, 12] {
            std::fs::write(dir.join(FORMAT_FILE), format!("{other}\n")).unwrap();
            assert!(
                matches!(Store::<Mock>::open(Some(&dir), &MOCK, B), Err(error) if error.kind() == io::ErrorKind::InvalidData && error.to_string().contains("incompatible bridge store format"))
            );
            assert_eq!(std::fs::read(dir.join(LOG_FILE)).unwrap(), b"{}\n");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn p2wpkh(byte: u8) -> Vec<u8> {
        let mut s = vec![0x00, 0x14];
        s.extend_from_slice(&[byte; 20]);
        s
    }

    /// The Lightning payout service the test bridge names.
    const LIGHTNING_URL: &str = "http://127.0.0.1:8160";

    fn bridge_key() -> BridgeKey {
        BridgeKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap())
    }

    fn publisher() -> PublisherKey {
        PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap())
    }

    fn config(depth: u32) -> BridgeConfig {
        BridgeConfig {
            key: bridge_key(),
            receipt_key: ReceiptKey::L1(publisher().public()),
            depth,
            policy: WithdrawalPolicy::default(),
            lightning: LIGHTNING_URL.into(),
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
        vrpc.ingest_block(1, [bundle(&[sigil(1_000_000)])]);
        let pending = pending_at(&vrpc, IDSeed([5; 32]), coins, index, window);
        let signed = pending.sigil;
        (vrpc, pending, bundle(&[signed]))
    }

    /// The pending coin for `coins[index]` of the genesis account of
    /// `seed`, proved under `window`, its sigil anchored at `vrpc`'s tip
    /// ([`glass_core::testing::pending_coins`]). One key and one pending
    /// tree whatever the tip, so a later call re-signs the same coins.
    fn pending_at<S: SigilStore>(
        vrpc: &VrpcService<S>,
        seed: IDSeed,
        coins: &[Coin],
        index: usize,
        window: u32,
    ) -> PendingCoin {
        let tip = {
            let ledger = vrpc.ledger().lock().unwrap();
            ledger.ledger_ref_of(&ledger.root()).unwrap()
        };
        glass_core::testing::pending_coins(seed, coins, window, tip, &publisher())
            .swap_remove(index)
    }

    /// An entry under `pending`'s nullifier that is not its sigil: the
    /// sender's key over another commitment, tagged under no MAC key,
    /// anchored at `vrpc`'s tip.
    fn spam<S: SigilStore>(vrpc: &VrpcService<S>, pending: &PendingCoin) -> Sigil {
        let root = vrpc.ledger().lock().unwrap().tip();
        let (id, _) = genesis_account_at(IDSeed([5u8; 32]), LedgerRef::genesis());
        let sigil = id.genesis_privkey().sign_account_state(
            &glass_core::claim::sigil::AccountStateCommitment([7; 32]),
            &root,
            [0; 16],
        );
        assert_eq!(sigil.nullifier(), pending.nullifier());
        sigil
    }

    /// Another entry under the coin's nullifier supersedes nothing
    /// (`docs/shielded-csv-sigil-mac.md` §7). Ahead of the coin's own entry
    /// it fails the statement's `next`, and the coin is rejected, past the
    /// deadline too, for a newer prepare proof for the same sigil to
    /// replace. With the coin's own entry never landed, the coin expires at
    /// the deadline whether or not another landed there.
    #[test]
    fn a_competing_entry_rejects_the_candidate_or_lets_it_expire() {
        let (_, coin) = withdrawal(p2wpkh(47), 47, 5_000, 47);
        let prover = |vrpc: &FullVrpc| Mock {
            uniqueness_window: vrpc.uniqueness_window(),
        };
        let landed_behind =
            |outcome| matches!(outcome, Outcome::Rejected(reason) if reason == LANDED_BEHIND);
        for competitor_at_deadline in [true, false] {
            let (mut vrpc, pending, own) = sender(&[coin], 0);
            let deadline = 1 + vrpc.max_anchor_age();
            let competitor = |vrpc: &mut FullVrpc, height| {
                let sigil = spam(vrpc, &pending);
                assert_eq!(vrpc.ingest_block(height, [bundle(&[sigil])]).accepted, 1);
            };
            // Ahead of the coin's own entry, on a copy of the ledger.
            let mut contested = sender(&[coin], 0).0;
            competitor(&mut contested, 2);
            assert_eq!(contested.ingest_block(3, [&own]).accepted, 1);
            assert!(pending_publication(contested.ledger(), &pending).is_some());
            assert!(landed_behind(pending_outcome(
                contested.ledger(),
                &pending,
                &prover(&contested)
            )));
            for height in 4..=deadline + 1 {
                let root = contested.ledger().lock().unwrap().tip();
                let filler = sigil_anchored(u128::from(height) + 700_000, root);
                contested.ingest_block(height, [bundle(&[filler])]);
            }
            assert!(landed_behind(pending_outcome(
                contested.ledger(),
                &pending,
                &prover(&contested)
            )));
            for height in 2..deadline {
                let root = vrpc.ledger().lock().unwrap().tip();
                vrpc.ingest_block(
                    height,
                    [bundle(&[sigil_anchored(
                        u128::from(height) + 500_000,
                        root,
                    )])],
                );
            }
            assert!(matches!(
                pending_outcome(vrpc.ledger(), &pending, &prover(&vrpc)),
                Outcome::Waiting
            ));
            if competitor_at_deadline {
                competitor(&mut vrpc, deadline);
            } else {
                let root = vrpc.ledger().lock().unwrap().tip();
                vrpc.ingest_block(deadline, [bundle(&[sigil_anchored(600_000, root)])]);
                assert!(matches!(
                    pending_outcome(vrpc.ledger(), &pending, &prover(&vrpc)),
                    Outcome::Expired
                ));
                competitor(&mut vrpc, deadline + 1);
            }
            assert!(matches!(
                pending_outcome(vrpc.ledger(), &pending, &prover(&vrpc)),
                Outcome::Expired
            ));
        }
    }

    /// The expiry evidence takes the window at a block `m` of `[D, a + B]`,
    /// the tip's while the tip is in that range
    /// (`docs/shielded-csv-sigil-mac.md` §10 item 12). A pruned bridge
    /// expires the coin from its tip at `a + B`, with an entry of another
    /// sigil under the nullifier after `D`; one block later the window at
    /// `a + B` needs a block it no longer retains, so it has no evidence,
    /// and the coin waits rather than expiring on the absence of its entry
    /// from the retained blocks.
    #[test]
    fn a_bridge_past_a_window_of_the_anchor_without_its_blocks_leaves_the_coin_waiting() {
        let (_, coin) = withdrawal(p2wpkh(50), 50, 5_000, 50);
        let window = VrpcConfig {
            uniqueness_window: 4,
            max_anchor_age: 2,
            retention: 4,
        };
        let (mut vrpc, pending, _) = sender_on(Vrpc::new(window), &[coin], 0);
        for height in 2..5 {
            let root = vrpc.ledger().lock().unwrap().tip();
            let filler = sigil_anchored(u128::from(height), root);
            assert_eq!(vrpc.ingest_block(height, [bundle(&[filler])]).accepted, 1);
        }
        let late = spam(&vrpc, &pending);
        assert_eq!(vrpc.ingest_block(5, [bundle(&[late])]).accepted, 1);
        let prover = Mock {
            uniqueness_window: vrpc.uniqueness_window(),
        };
        assert!(matches!(
            pending_outcome(vrpc.ledger(), &pending, &prover),
            Outcome::Expired
        ));

        let root = vrpc.ledger().lock().unwrap().tip();
        let filler = sigil_anchored(6, root);
        assert_eq!(vrpc.ingest_block(6, [bundle(&[filler])]).accepted, 1);
        // The window at `a + B = 5` takes block 2, which has left.
        assert_eq!(vrpc.ledger().lock().unwrap().first_retained_ordinal(), 3);
        let anchor = vrpc
            .ledger()
            .lock()
            .unwrap()
            .ledger_ref_at(pending.sigil.anchor);
        let anchor = StateRoot::of(&anchor.unwrap());
        assert!(vrpc::candidate_expiry(vrpc.ledger(), pending.nullifier(), &anchor).is_none());
        assert!(matches!(
            pending_outcome(vrpc.ledger(), &pending, &prover),
            Outcome::Waiting
        ));
    }

    /// A pending coin waits while its sigil has not landed. Once it lands
    /// behind another entry under its nullifier the claim is rejected and
    /// settlement weighs it no more; the same handoff sent again is refused
    /// without a write. Behind spam, the sender's newer prepare proof for
    /// the same sigil, excluding through the spam's block, replaces it and
    /// is paid. Behind the sender's own other sigil (a double spend) the
    /// claim ends the same way and is never paid: the sender cannot
    /// disprove its own entry.
    #[tokio::test]
    async fn a_coin_landed_behind_another_entry_is_rejected_until_prepared_again() {
        for double_spend in [false, true] {
            let (opening, coin) = withdrawal(p2wpkh(52), 52, 5_000, 52);
            let (vrpc, pending, own) = sender(&[coin], 0);
            let (window, nullifier) = (vrpc.uniqueness_window(), pending.nullifier());
            let ahead = match double_spend {
                false => spam(&vrpc, &pending),
                true => {
                    let (_, other) = withdrawal(p2wpkh(53), 53, 5_000, 53);
                    pending_at(&vrpc, IDSeed([5; 32]), &[other], 0, window).sigil
                }
            };
            assert_eq!(ahead.nullifier(), nullifier);
            let ledger = Arc::new(Mutex::new(vrpc));
            let index = PublicationIndex::default();
            let dir = temp_dir(&format!("landed-behind-{double_spend}"));
            let bridge = Bridge::open(config(1), ledger.clone(), index.clone(), Some(&dir))
                .await
                .unwrap();
            let claim = WithdrawalClaim {
                handoff: CoinHandoff::Pending(Box::new(pending.clone())),
                opening: opening.clone(),
            };
            let key = claim.key();
            assert!(bridge.submit(claim.clone()).await.unwrap().new);
            assert_eq!(bridge.settle().await.unwrap().waiting, 1, "not landed yet");

            let excluded_through = {
                let mut vrpc = ledger.lock().await;
                assert_eq!(vrpc.ingest_block(2, [bundle(&[ahead])]).accepted, 1);
                let ahead = vrpc.inclusion(nullifier).unwrap();
                assert_eq!(vrpc.ingest_block(3, [&own]).accepted, 1);
                (ahead.inclusion.record.head, ledger_ref(&vrpc, &ahead.root))
            };
            let settled = bridge.settle().await.unwrap();
            assert_eq!((settled.waiting, &settled.rejected[..]), (0, &[key][..]));
            let record = bridge.record(&key).unwrap();
            assert_eq!(
                record.state,
                ClaimState::Rejected {
                    reason: LANDED_BEHIND.into()
                }
            );
            assert!(!bridge.verified_proofs.lock().unwrap().contains_key(&key));
            let response = serde_json::to_value(record_response(&record)).unwrap();
            assert_eq!(response["state"], "rejected");
            assert_eq!(response["reason"], LANDED_BEHIND);

            // The same handoff again: refused, nothing written or weighed.
            let log = || std::fs::metadata(dir.join(LOG_FILE)).unwrap().len();
            let logged = log();
            assert!(matches!(
                bridge.submit(claim.clone()).await,
                Err(SubmitError::Settled(state)) if matches!(*state, ClaimState::Rejected { .. })
            ));
            let settled = bridge.settle().await.unwrap();
            assert_eq!((settled.waiting, settled.rejected.len()), (0, 0));
            assert_eq!(log(), logged);
            assert_eq!(bridge.records().len(), 1);

            if double_spend {
                // More blocks change nothing: it is never paid.
                let mut vrpc = ledger.lock().await;
                let root = vrpc.ledger().lock().unwrap().tip();
                vrpc.ingest_block(4, [bundle(&[sigil_anchored(800_000, root)])]);
                let landed = StateRoot::of(&landing_on(&vrpc, &pending).published_at);
                land(&index, 3, landed, nullifier);
                drop(vrpc);
                let settled = bridge.settle().await.unwrap();
                assert!(settled.recorded.is_empty() && settled.waiting == 0);
                assert!(matches!(
                    bridge.record(&key).unwrap().state,
                    ClaimState::Rejected { .. }
                ));
                std::fs::remove_dir_all(dir).unwrap();
                continue;
            }

            // The sender disproved the spam and prepared the same sigil again.
            let PrepareStatement::Sigil {
                sigil_anchor,
                excluded,
                ..
            } = pending.coin.prepared.statement
            else {
                unreachable!("a pending coin's statement names its sigil");
            };
            let (q, anchor) = excluded_through;
            let newer = glass_core::testing::pending_coins_over(
                IDSeed([5; 32]),
                &[coin],
                window,
                sigil_anchor,
                Some(ExcludedPoint {
                    q,
                    anchor,
                    ..excluded
                }),
                &publisher(),
            )
            .swap_remove(0);
            assert_eq!(newer.sigil, pending.sigil);
            let landed = StateRoot::of(&landing_on(&*ledger.lock().await, &newer).published_at);
            land(&index, 3, landed, nullifier);
            let replaced = bridge
                .submit(WithdrawalClaim {
                    handoff: CoinHandoff::Pending(Box::new(newer)),
                    opening,
                })
                .await
                .unwrap();
            assert!(replaced.new && replaced.state == ClaimState::Acknowledged);
            assert_eq!(bridge.settle().await.unwrap().recorded, vec![key]);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    fn withdrawal(script: Vec<u8>, salt: u8, amount: u64, i: u8) -> (WithdrawalOpening, Coin) {
        let opening = WithdrawalOpening::Onchain {
            script,
            salt: [salt; 32],
        };
        let coin = Coin {
            seed: [i; 32],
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
                median_time: None,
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
                cutoff: None,
            })
            .unwrap();
        store.put(Record {
            key,
            claim: claim.clone(),
            acknowledgement,
            received_at: 0,
            state: ClaimState::Acknowledged,
            transaction: None,
            completed: None,
            waiting: None,
            cutoff: None,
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
                claim.opening.onchain_script(),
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
                claims[1].opening.onchain_script(),
                5_000,
                &claims[1].key(),
            )
            .unwrap();
        let child = payer()
            .build(
                &[(OutPoint::new(parent.txid(), 2), 15_000)],
                claims[0].opening.onchain_script(),
                5_000,
                &claims[0].key(),
            )
            .unwrap();
        let conflict = payer()
            .build(
                &[(OutPoint::new(Txid::from_byte_array([2; 32]), 0), 10_000)],
                claims[2].opening.onchain_script(),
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
                    cutoff: None,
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
            median_time: None,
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
            median_time: None,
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
        let root = vrpc.inclusion(nullifier).unwrap().root;
        let landing = landing_on(&vrpc, &pending);
        let proof = pending.complete(landing, &MOCK).unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Coin(Box::new(proof)),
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
            median_time: None,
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
                median_time: None,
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
        let mut vrpc = range_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil(1_000_000)])]);

        let mut claims = Vec::new();
        let mut sigils = Vec::new();
        for seed in [5, 6] {
            let (_, account) = genesis_account_at(IDSeed([seed; 32]), LedgerRef::genesis());
            let coin = account.state.coins_for(&[(opening.commitment(), amount)])[0];
            let pending = pending_at(&vrpc, IDSeed([seed; 32]), &[coin], 0, B);
            let signed = pending.sigil;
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
        let payload = bundle_on(&sigils, &*vrpc.lock().await.ledger().lock().unwrap());
        vrpc.lock().await.ingest_block(2, [payload]);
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
                median_time: None,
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

    /// Settlement reads no signature: a handoff whose sigil's response
    /// scalar alone was altered settles by the entry `(d, t)` its prepare
    /// statement names, which landed under its valid signature, and is
    /// paid.
    #[tokio::test]
    async fn a_pending_claim_settles_by_its_entry_whatever_its_sigils_signature() {
        let (opening, coin) = withdrawal(p2wpkh(2), 2, 5_000, 2);
        let (vrpc, mut pending, sigil_bundle) = sender(&[coin], 0);
        pending.sigil = glass_core::testing::with_bad_response(pending.sigil);
        pending.receipt = Receipt::L1(publisher().receipt(&pending.sigil));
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
        assert_eq!(settled.recorded, vec![claim.key()]);
        assert!(settled.rejected.is_empty());
    }

    #[tokio::test]
    async fn a_claim_is_acknowledged_then_paid_once_its_sigil_has_depth() {
        let (opening, coin) = withdrawal(p2wpkh(1), 1, 5_000, 1);
        let (vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let end_ordinal = anchor_of(&pending).unwrap().n - 1;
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
                let root = vrpc.ledger().lock().unwrap().tip();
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
        let tip = vrpc.lock().await.ledger().lock().unwrap().tip();
        vrpc.lock().await.ingest_block(
            publication_height + 1,
            [bundle(&[sigil_anchored(2_000_000, tip)])],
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
                let landing = landing_on(&*vrpc.lock().await, pending);
                (**pending).clone().complete(landing, &MOCK).unwrap()
            }
            _ => unreachable!(),
        };
        let proven = WithdrawalClaim {
            handoff: CoinHandoff::Coin(Box::new(proof)),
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
        let completed = pending
            .clone()
            .complete(
                landing_on(&full, &pending),
                &Mock {
                    uniqueness_window: window.uniqueness_window,
                },
            )
            .unwrap();

        let recurrence_height = 2 + window.uniqueness_window;
        for height in 3..recurrence_height {
            let root = full.ledger().lock().unwrap().tip();
            let payload = bundle(&[sigil_anchored(u128::from(height), root)]);
            assert_eq!(full.ingest_block(height, [&payload]).accepted, 1);
            assert_eq!(pruned_ledger.ingest_block(height, [&payload]).accepted, 1);
        }
        let root = full.ledger().lock().unwrap().tip();
        let (id, _) = genesis_account_at(IDSeed([5; 32]), LedgerRef::genesis());
        let recurrence = id.genesis_privkey().sign_account_state(
            &glass_core::claim::sigil::AccountStateCommitment([7; 32]),
            &root,
            [0; 16],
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

        // Settlement reads the list from the retained blocks: the archival
        // ledger no longer retains the landing block either, and waits.
        assert_eq!(archived_bridge.settle().await.unwrap().waiting, 1);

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
            handoff: CoinHandoff::Coin(Box::new(completed)),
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
        let landing = landing_on(&*vrpc.lock().await, &pending);
        let proven = WithdrawalClaim {
            handoff: CoinHandoff::Coin(Box::new(pending.complete(landing, &MOCK).unwrap())),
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
                let WithdrawalOpening::Onchain { salt, .. } = &mut wrong_opening.opening;
                salt[0] ^= 1;
                assert_eq!(
                    bridge.submit(wrong_opening).await,
                    Err(SubmitError::Claim(ClaimError::WrongOpening))
                );
            }
            let mut bad_receipt = claim.clone();
            if let CoinHandoff::Pending(pending) = &mut bad_receipt.handoff {
                pending.receipt = Receipt::L1(
                    PublisherKey::new(SecretKey::from_slice(&[8; 32]).unwrap())
                        .receipt(&pending.sigil),
                );
            }
            assert_eq!(
                bridge.submit(bad_receipt).await,
                Err(SubmitError::BadReceipt)
            );
            let mut bad_proof = proven.clone();
            if let CoinHandoff::Coin(proof) = &mut bad_proof.handoff {
                proof.landing = None;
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

    /// A ledger whose proofs are MORPS's opens no bridge with Mock.
    #[tokio::test]
    async fn a_morps_ledger_opens_no_mock_bridge() {
        let vrpc_config = VrpcConfig {
            uniqueness_window: B,
            max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
            retention: B,
        };
        let mut ledger_config = FullVrpc::ledger_config(vrpc_config);
        ledger_config.consensus = ledger_config
            .consensus
            .with_proof_system(ProofSystem::Morps([7; 32]));
        let vrpc = FullVrpc::with_ledger(
            vrpc_config,
            glass_core::ledger::share(Ledger::new(ledger_config)),
        );
        let opened = Bridge::open(
            config(1),
            Arc::new(Mutex::new(vrpc)),
            PublicationIndex::default(),
            None,
        )
        .await;
        assert_eq!(
            opened.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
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
        let accepting = Shim {
            mock: MOCK,
            rejects: false,
            reblind: false,
            refuses_genesis: false,
        };
        let rejecting = Shim {
            rejects: true,
            ..accepting
        };
        let (opening, coin) = withdrawal(p2wpkh(8), 8, 5_000, 8);
        let (ledger, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let ledger = Arc::new(Mutex::new(ledger));
        let index = PublicationIndex::default();
        let dir = temp_dir("prover-bound-log");
        let mock = Bridge::open(config(1), ledger.clone(), index.clone(), Some(&dir))
            .await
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
            ClaimState::Recorded { .. }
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

        // Nor does a bridge sign a payout for a claim its prover has since
        // come to reject ([`Bridge::pay`] signs only claims that `decided`).
        let accepted = Bridge::open_with_prover(config(1), accepting, ledger, index, Some(&dir))
            .await
            .unwrap();
        let record = accepted.record(&claim.key()).unwrap();
        assert!(record.completed.is_some());
        assert!(record.decided(&accepting, accepted.uniqueness_window));
        assert!(!record.decided(&rejecting, accepted.uniqueness_window));
        drop(accepted);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_proof_is_paid_only_under_a_root_this_ledger_had() {
        let (opening, coin) = withdrawal(p2wpkh(2), 2, 5_000, 2);
        let (mut vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        vrpc.ingest_block(2, [sigil_bundle]);
        let root = vrpc.inclusion(nullifier).unwrap().root;
        let proof = pending
            .clone()
            .complete(landing_on(&vrpc, &pending), &MOCK)
            .unwrap();
        let index = PublicationIndex::default();
        land(&index, 2, root, nullifier);

        // A bridge on another ledger never had the root: refused.
        let elsewhere = Arc::new(Mutex::new(range_vrpc()));
        let stranger = Bridge::open(config(1), elsewhere, index.clone(), None)
            .await
            .unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Coin(Box::new(proof)),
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
        wrong_pending.coin.prepared.uniqueness_window = B + 1;
        let wrong_pending = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(wrong_pending)),
            opening: claim.opening.clone(),
        };
        let mut wrong_proof = claim.clone();
        if let CoinHandoff::Coin(proof) = &mut wrong_proof.handoff {
            proof.prepared.uniqueness_window = B + 1;
        }
        for wrong in [wrong_pending, wrong_proof] {
            assert_eq!(
                bridge.submit(wrong).await,
                Err(SubmitError::Claim(ClaimError::HandoffRejected))
            );
        }
        // The current PCD stub permits a sender's state holding a
        // finalisation published at genesis, whose coin has no complete
        // carrier evidence. Such a claim must not occupy this leaf forever:
        // a later valid completed proof replaces it.
        let mut without_evidence = claim.clone();
        if let CoinHandoff::Coin(proof) = &mut without_evidence.handoff {
            let finalisation = glass_core::account::Finalisation {
                pending: proof.prepared.statement.pending(),
                published: LedgerRef::genesis(),
            };
            let mut finalisations = Finalisations::default();
            finalisations.append(finalisation.leaf());
            let (_, mut sender) = genesis_account_at(IDSeed([5; 32]), LedgerRef::genesis());
            sender.state.finalisations = finalisations.frontier();
            refresh_account_stub(&mut sender);
            let witness = PrepareWitness::Finalised {
                finalisation,
                opening: finalisations.get_inclusion_proof(&0).unwrap(),
            };
            proof.prepared = MOCK.prepare(&sender, &witness, SEED).unwrap();
            proof.landing = None;
        }
        bridge.submit(without_evidence.clone()).await.unwrap();
        assert_eq!(bridge.settle().await.unwrap().waiting, 1);
        assert!(bridge.submit(claim.clone()).await.unwrap().new);
        let repaired_len = std::fs::metadata(dir.join(LOG_FILE)).unwrap().len();
        for _ in 0..4 {
            assert!(bridge.submit(without_evidence.clone()).await.is_err());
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
        forged.receipt = Receipt::L1(
            PublisherKey::new(SecretKey::from_slice(&[8u8; 32]).unwrap()).receipt(&pending.sigil),
        );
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
            let root = vrpc.ledger().lock().unwrap().tip();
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

    /// A pending coin's anchor is the root its sigil signs, which binds the
    /// anchor's block count: when it can land is counted in this ledger, so
    /// a bridge whose ledger never had the anchor refuses it.
    #[tokio::test]
    async fn a_pending_claim_anchored_where_this_ledger_never_was_is_refused() {
        let (opening, coin) = withdrawal(p2wpkh(23), 23, 5_000, 23);
        let (vrpc, pending, _) = sender(&[coin], 0);
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        let behind = Bridge::open(
            config(1),
            Arc::new(Mutex::new(range_vrpc())),
            PublicationIndex::default(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            behind.submit(claim.clone()).await,
            Err(SubmitError::UnknownEnd)
        );
        let bridge = Bridge::open(
            config(1),
            Arc::new(Mutex::new(vrpc)),
            PublicationIndex::default(),
            None,
        )
        .await
        .unwrap();
        assert!(bridge.submit(claim).await.unwrap().new);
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
        assert!(status.get("paid").is_none(), "no Lightning payment count");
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
        // Each paid type's one-input, no-change fee, and no other type's.
        assert_eq!(
            status["fees"],
            serde_json::json!({
                "p2wpkh": Payer::minimum_fee_of(ScriptType::P2wpkh),
                "p2wsh": Payer::minimum_fee_of(ScriptType::P2wsh),
                "p2tr": Payer::minimum_fee_of(ScriptType::P2tr),
            })
        );
        assert_eq!(
            status["bridge"],
            hex::encode(bridge_key().public().to_bytes())
        );
        assert_eq!(status["lightning"], LIGHTNING_URL);
        // No window: always open, and none reported.
        assert!(status.get("opens").is_none() && status.get("closes").is_none());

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
        for mode in ["expired", "acknowledged", "competed"] {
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
                // The competed case models a competing account copy whose
                // sigil lands at the last block the old anchor could use:
                // it supersedes nothing, and the old sigil, never landed,
                // expires. The expired case waits past that interval before
                // re-signing.
                let replacement_anchor = if mode == "competed" { a } else { a + 2 };
                let replacement_height = replacement_anchor + 1;
                for height in 2..=replacement_anchor {
                    let root = vrpc.ledger().lock().unwrap().tip();
                    vrpc.ingest_block(
                        height,
                        [bundle(&[sigil_anchored(90_000 + u128::from(height), root)])],
                    );
                }
                let new = pending_at(&vrpc, IDSeed([5; 32]), &[coin], 0, B);
                let signed = new.sigil;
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
                    "competed" => {
                        // The competing sigil lands within the old claim's interval.
                        vrpc.lock()
                            .await
                            .ingest_block(replacement_height, [bundle(&[signed])]);
                        let root = vrpc.lock().await.inclusion(new.nullifier()).unwrap().root;
                        land(&index, replacement_height, root, new.nullifier());
                        assert_eq!(
                            bridge.settle().await.unwrap().expired,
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
                    if mode != "competed" {
                        vrpc.lock()
                            .await
                            .ingest_block(replacement_height, [bundle(&[signed])]);
                    }
                    let root = vrpc.lock().await.inclusion(new.nullifier()).unwrap().root;
                    let landing = landing_on(&*vrpc.lock().await, &new);
                    replacement.handoff =
                        CoinHandoff::Coin(Box::new(new.clone().complete(landing, &MOCK).unwrap()));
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
                if !completed && mode != "competed" {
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
        let end_ordinal = anchor_of(&old).unwrap().n - 1;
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
                let root = v.ledger().lock().unwrap().tip();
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
        let new = pending_at(&*vrpc.lock().await, IDSeed([5; 32]), &[coin], 0, B);
        let signed = new.sigil;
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
        let landing = landing_on(&*vrpc.lock().await, &new);
        let proof = new.clone().complete(landing, &MOCK).unwrap();
        assert!(proof.check(&MOCK).is_ok());
        let proven = WithdrawalClaim {
            handoff: CoinHandoff::Coin(Box::new(proof)),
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
        for mode in ["competed", "expired"] {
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
                // The competed case models a competing account copy whose
                // sigil lands at the last block the old anchor could use:
                // it supersedes nothing, and the old sigil, never landed,
                // expires. The expired case waits past that interval before
                // re-signing.
                let replacement_anchor = if mode == "competed" { a } else { a + 2 };
                let replacement_height = replacement_anchor + 1;
                for height in 2..=replacement_anchor {
                    let root = vrpc.ledger().lock().unwrap().tip();
                    vrpc.ingest_block(
                        height,
                        [bundle(&[sigil_anchored(90_000 + u128::from(height), root)])],
                    );
                }
                let new = pending_at(&vrpc, IDSeed([5; 32]), &[coin], 0, B);
                let signed = new.sigil;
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
                if mode == "competed" {
                    assert_eq!(
                        bridge.settle().await.unwrap().expired,
                        vec![old_claim.key()]
                    );
                }
                drop(bridge);
                let mut replacement = WithdrawalClaim {
                    handoff: CoinHandoff::Pending(Box::new(new.clone())),
                    opening: opening.clone(),
                };
                if completed {
                    let landing = landing_on(&*vrpc.lock().await, &new);
                    replacement.handoff =
                        CoinHandoff::Coin(Box::new(new.clone().complete(landing, &MOCK).unwrap()));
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
                let WithdrawalOpening::Onchain { salt, .. } = &mut wrong_opening.opening;
                salt[0] ^= 1;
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

    /// The tip ordinal of the bridge's ledger.
    async fn tip_ordinal(vrpc: &Mutex<FullVrpc>) -> u64 {
        vrpc.lock()
            .await
            .ledger()
            .lock()
            .unwrap()
            .history_leaf_count()
            - 1
    }

    /// A completed proof of `pending`, whose sigil has landed in `vrpc`.
    fn completed(vrpc: &FullVrpc, pending: &PendingCoin) -> SentCoin {
        pending
            .clone()
            .complete(landing_on(vrpc, pending), &MOCK)
            .unwrap()
    }

    /// Withdrawals are admitted from 00:00 UTC on the window's first day.
    /// Tokens stop at the end of its last; claims are then judged by where
    /// their coins were published: until the deadline, [`CLAIM_GRACE_SECS`]
    /// after the close, a new coin is admitted, and from then on (on this
    /// undated ledger, by the point resolved at the tip) one published by
    /// it is, however late its claim comes, and its replacements judged by
    /// that deadline; one published after it is refused, and a
    /// pending one not found here refused until it is, over the API too. A
    /// claim admitted before is taken again and paid after the close.
    #[tokio::test]
    async fn new_withdrawals_are_judged_by_the_window_and_the_closing_point() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let day = |date| u64::from(glass_core::date::parse_date(date).unwrap()) * 86_400;
        let window = WithdrawalWindow::parse(Some("2026-12-25"), Some("2026-12-31")).unwrap();
        let coin = |i: u8| withdrawal(p2wpkh(i), i, 5_000, i);
        let claim_of = |opening: &WithdrawalOpening, pending: &PendingCoin| WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending.clone())),
            opening: opening.clone(),
        };
        let mut vrpc = range_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil(1_000_000)])]);
        // Each sender an account of its own, so each sigil lands apart:
        // `first` within the window, `grace` within the grace, `early` and
        // `early_proof` (one sigil) before the closing point, `late` after.
        let (first_opening, first_coin) = coin(1);
        let first = pending_at(&vrpc, IDSeed([5; 32]), &[first_coin], 0, B);
        let (grace_opening, grace_coin) = coin(2);
        let grace = pending_at(&vrpc, IDSeed([6; 32]), &[grace_coin], 0, B);
        let ((early_opening, early_coin), (proof_opening, proof_coin)) = (coin(3), coin(4));
        let early_coins = [early_coin, proof_coin];
        let early = pending_at(&vrpc, IDSeed([7; 32]), &early_coins, 0, B);
        let early_proof = pending_at(&vrpc, IDSeed([7; 32]), &early_coins, 1, B);
        let (late_opening, late_coin) = coin(5);
        let late = pending_at(&vrpc, IDSeed([8; 32]), &[late_coin], 0, B);
        let (unlanded_opening, unlanded_coin) = coin(6);
        let first_claim = claim_of(&first_opening, &first);

        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let clock = Arc::new(AtomicU64::new(day("2026-12-25") - 1));
        let time = clock.clone();
        let bridge = Arc::new(
            Bridge::open(config(1), vrpc.clone(), index.clone(), None)
                .await
                .unwrap()
                .with_window(window)
                .with_clock(move || time.load(Ordering::SeqCst)),
        );
        let url = crate::testing::spawn_router(router(bridge.clone())).await;
        let http = reqwest::Client::new();
        let status = || async {
            http.get(format!("{url}/status"))
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        };
        let post = |claim: WithdrawalClaim| {
            let request = http
                .post(format!("{url}/claims"))
                .body(glass_core::wire::encode(&claim));
            async move {
                let response = request.send().await.unwrap();
                (response.status().as_u16(), response.text().await.unwrap())
            }
        };
        let check = || async {
            http.post(format!("{url}/tokens/check"))
                .body(vec![0u8; TOKEN_LEN])
                .send()
                .await
                .unwrap()
        };
        let status_now = status().await;
        assert_eq!(status_now["opens"], "2026-12-25");
        assert_eq!(status_now["closes"], "2026-12-31");
        assert!(status_now.get("closed_at").is_none());

        // The last second before it opens: no claim, and no token would do.
        assert_eq!(
            post(first_claim.clone()).await,
            (422, "withdrawals open on 2026-12-25 (UTC)".into())
        );
        assert_eq!(
            check().await.status().as_u16(),
            422,
            "not the token's fault"
        );
        assert!(bridge.records().is_empty());

        // The first second of the first day, and the last of the last.
        clock.store(day("2026-12-25"), Ordering::SeqCst);
        assert!(bridge.submit(first_claim.clone()).await.unwrap().new);
        assert_eq!(bridge.check_token(&[0u8; TOKEN_LEN]).await, Ok(()));
        clock.store(day("2027-01-01") - 1, Ordering::SeqCst);
        assert_eq!(bridge.check_token(&[0u8; TOKEN_LEN]).await, Ok(()));

        // An hour after the close: no token is good, but no closing point
        // is pinned yet, so a new coin is still admitted, published or not.
        clock.store(day("2027-01-01") + 3_600, Ordering::SeqCst);
        let refused = check().await;
        assert_eq!(refused.status().as_u16(), 422);
        assert!(
            refused
                .text()
                .await
                .unwrap()
                .contains("closed on 2026-12-31")
        );
        assert_eq!(post(claim_of(&grace_opening, &grace)).await.0, 201);
        assert!(status().await.get("closed_at").is_none());

        // The sigils of `first` and `early` land within the grace.
        let payload = bundle_on(
            &[first.sigil, early.sigil],
            &*vrpc.lock().await.ledger().lock().unwrap(),
        );
        vrpc.lock().await.ingest_block(2, [payload]);
        let pinned = tip_ordinal(&vrpc).await;

        // At the grace's end the closing point is the tip, which the status
        // reports, and blocks after it do not move it.
        clock.store(day("2027-01-01") + CLAIM_GRACE_SECS, Ordering::SeqCst);
        assert_eq!(status().await["closed_at"], pinned);
        vrpc.lock().await.ingest_block(3, [bundle(&[late.sigil])]);
        assert_eq!(
            bridge.closing_point().await,
            Ok(Some(ClosingPoint::Ordinal(pinned)))
        );
        let early_completed = completed(&*vrpc.lock().await, &early_proof);
        let late_completed = completed(&*vrpc.lock().await, &late);
        let unlanded = pending_at(&*vrpc.lock().await, IDSeed([9; 32]), &[unlanded_coin], 0, B);

        // A month on, a coin published by the closing point is admitted,
        // pending or proved; one published after it, or not yet published,
        // is refused, as a pending coin and as a completed proof.
        clock.store(day("2027-02-01"), Ordering::SeqCst);
        assert_eq!(post(claim_of(&early_opening, &early)).await.0, 201);
        let proved = WithdrawalClaim {
            handoff: CoinHandoff::Coin(Box::new(early_completed)),
            opening: proof_opening,
        };
        assert!(bridge.submit(proved).await.unwrap().new);
        let after =
            "withdrawals closed on 2026-12-31 (UTC): this coin was not published by the close";
        assert_eq!(
            post(claim_of(&late_opening, &late)).await,
            (422, after.into())
        );
        let late_proved = WithdrawalClaim {
            handoff: CoinHandoff::Coin(Box::new(late_completed)),
            opening: late_opening.clone(),
        };
        assert_eq!(
            bridge.submit(late_proved).await,
            Err(SubmitError::PublishedAfterClose {
                closes: "2026-12-31".into()
            })
        );
        // Not found here, so not placed: refused, to be claimed again.
        let (status, reason) = post(claim_of(&unlanded_opening, &unlanded)).await;
        assert_eq!(status, 422);
        assert!(
            reason.contains("publication is not on this ledger yet"),
            "{reason}"
        );
        let held = bridge
            .record(&claim_of(&early_opening, &early).key())
            .unwrap();
        assert_eq!(
            held.cutoff,
            Some(day("2027-01-01") + CLAIM_GRACE_SECS),
            "judged by the deadline"
        );
        assert_eq!(bridge.record(&first_claim.key()).unwrap().cutoff, None);

        // The claims held are taken again, paid, and still reported.
        let again = bridge.submit(first_claim.clone()).await.unwrap();
        assert!(!again.new, "held, so taken again after the close");
        let root = vrpc.lock().await.inclusion(first.nullifier()).unwrap().root;
        index
            .record(PublishedBlock {
                ordinal: None,
                height: 2,
                block_hash: format!("{:064x}", 2),
                root: hex::encode(root.digest()),
                complete: true,
                txs: vec![PublishedTx {
                    txid: format!("{:064x}", 2),
                    nullifiers: vec![first.nullifier().to_string(), early.nullifier().to_string()],
                }],
                median_time: None,
            })
            .unwrap();
        let recorded = bridge.settle().await.unwrap().recorded;
        assert!(
            recorded.contains(&first_claim.key()),
            "paid after the close"
        );
        assert!(recorded.contains(&claim_of(&early_opening, &early).key()));
        let record = http
            .get(format!("{url}/claims/{}", hex::encode(first_claim.key())))
            .send()
            .await
            .unwrap();
        assert_eq!(record.status().as_u16(), 200, "still served");
    }

    /// Each refusal for the token is `403` with its word beside its reason,
    /// over HTTP on the claim routes and the token check, so a wallet can
    /// tell it from a `403` of a proxy in front of the bridge; the bridge's
    /// other refusals stay text.
    #[tokio::test]
    async fn a_refusal_for_the_token_is_named_by_its_word() {
        use crate::gate::{Gate, GateConfig};
        let named = |error: SubmitError| {
            serde_json::json!({ "error": error.token_refusal(), "reason": error.to_string() })
                .to_string()
        };
        for (error, word) in [
            (SubmitError::TokenRequired, "token_required"),
            (SubmitError::BadToken, "token_invalid"),
            (SubmitError::TokenSpent, "token_spent"),
        ] {
            assert_eq!(error.token_refusal(), Some(word));
            let body = named(error.clone());
            let response = refusal(StatusCode::UNPROCESSABLE_ENTITY, error);
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            let answered = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(answered, body.as_bytes(), "{word}");
        }
        assert_eq!(SubmitError::Storage.token_refusal(), None);

        let dir = temp_dir("token-refusals");
        let gate = Gate::open(
            GateConfig {
                issuer: "https://bridge.example".into(),
                epoch: "test".into(),
                tokens: 1,
                require: Vec::new(),
                oembed: "http://127.0.0.1:9/oembed".into(),
            },
            &dir,
        )
        .unwrap();
        let (opening, coin) = withdrawal(p2wpkh(1), 1, 5_000, 1);
        let (vrpc, pending, _) = sender(&[coin], 0);
        let claim = glass_core::wire::encode(&WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        });
        let bridge = Bridge::open(
            config(1),
            Arc::new(Mutex::new(vrpc)),
            PublicationIndex::default(),
            Some(&dir),
        )
        .await
        .unwrap()
        .with_gate(gate)
        .unwrap();
        let url = crate::testing::spawn_router(router(Arc::new(bridge))).await;
        let http = reqwest::Client::new();
        let post = |route: &str, body: Vec<u8>| {
            let request = http.post(format!("{url}/{route}")).body(body);
            async move {
                let response = request.send().await.unwrap();
                (response.status().as_u16(), response.text().await.unwrap())
            }
        };
        let nobodys = vec![0u8; TOKEN_LEN];
        assert_eq!(
            post("claims", claim.clone()).await,
            (403, named(SubmitError::TokenRequired))
        );
        assert_eq!(
            post("gated-claims", [nobodys.as_slice(), &claim].concat()).await,
            (403, named(SubmitError::BadToken))
        );
        assert_eq!(
            post("tokens/check", nobodys).await,
            (403, named(SubmitError::BadToken))
        );
        assert_eq!(
            post("gated-claims", vec![0; 3]).await,
            (400, "not a token and a withdrawal claim".into())
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The Lightning payout service spends a token at the bridge once, and
    /// again only for the same withdrawal. Spent there a token admits no
    /// claim, and one a claim took is not spent there; both stand when the
    /// bridge opens again. Over HTTP only the key's holder may, and without
    /// a key there is no route.
    #[tokio::test]
    async fn a_token_is_spent_once_over_claims_and_lightning() {
        use crate::gate::{Gate, GateConfig};
        use crate::spend::{Spend, SpendClient, SpendKey};
        let dir = temp_dir("token-spend");
        let secret = "k".repeat(32);
        let key = || SpendKey::new(&secret).unwrap();
        let (opening, coin) = withdrawal(p2wpkh(1), 1, 5_000, 1);
        let (opening_2, coin_2) = withdrawal(p2wpkh(2), 2, 5_000, 2);
        let mut vrpc = range_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil(1_000_000)])]);
        let claim = |index, opening: &WithdrawalOpening| WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending_at(
                &vrpc,
                IDSeed([5; 32]),
                &[coin, coin_2],
                index,
                B,
            ))),
            opening: opening.clone(),
        };
        let (first, second) = (claim(0, &opening), claim(1, &opening_2));
        let vrpc = Arc::new(Mutex::new(vrpc));
        let open = || async {
            let gate = GateConfig {
                issuer: "https://bridge.example".into(),
                epoch: "test".into(),
                tokens: 1,
                require: Vec::new(),
                oembed: "http://127.0.0.1:9/oembed".into(),
            };
            Bridge::open(
                config(1),
                vrpc.clone(),
                PublicationIndex::default(),
                Some(&dir),
            )
            .await
            .unwrap()
            .with_gate(Gate::open(gate, &dir).unwrap())
            .unwrap()
        };

        let bridge = open().await;
        let gate = bridge.gate().unwrap();
        let (paid, claimed) = (gate.mint().await, gate.mint().await);
        let (one, two) = ([1; 16], [0xab; 16]);
        assert_eq!(bridge.spend_token(&paid, &one).await, Ok(()));
        assert_eq!(bridge.spend_token(&paid, &one).await, Ok(()));
        let spent = Err(SubmitError::TokenSpent);
        assert_eq!(bridge.spend_token(&paid, &two).await, spent);
        assert_eq!(bridge.check_token(&paid).await, spent);
        assert!(
            bridge
                .submit_with(first.clone(), Some(&claimed))
                .await
                .unwrap()
                .new
        );
        assert_eq!(bridge.spend_token(&claimed, &two).await, spent);
        assert_eq!(
            bridge.submit_with(second.clone(), Some(&paid)).await,
            Err(SubmitError::TokenSpent)
        );
        drop(bridge);

        // Opened again with no key: the spends stand, and there is no route.
        let bridge = open().await;
        assert_eq!(bridge.spend_token(&paid, &one).await, Ok(()));
        assert_eq!(bridge.spend_token(&paid, &two).await, spent);
        assert_eq!(bridge.spend_token(&claimed, &two).await, spent);
        let http = reqwest::Client::new();
        let post = |url: &str, bearer: Option<&str>, body: serde_json::Value| {
            let mut request = http.post(format!("{url}/tokens/spend")).json(&body);
            if let Some(bearer) = bearer {
                request = request.bearer_auth(bearer);
            }
            async move {
                let response = request.send().await.unwrap();
                (response.status().as_u16(), response.text().await.unwrap())
            }
        };
        let fresh = bridge.gate().unwrap().mint().await;
        let body = |token: &[u8]| serde_json::json!({ "token": hex::encode(token), "withdrawal": hex::encode(two) });
        let keyless = Arc::new(bridge);
        let served = tokio::spawn({
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let app = router(keyless.clone());
            let request = post(&url, Some(&secret), body(&fresh));
            async move {
                tokio::select! {
                    answer = request => answer,
                    _ = async { axum::serve(listener, app).await } => unreachable!(),
                }
            }
        });
        assert_eq!(served.await.unwrap().0, 404);
        assert_eq!(keyless.check_token(&fresh).await, Ok(()));

        let bridge = Arc::into_inner(keyless)
            .expect("no longer served")
            .with_spend_key(key())
            .unwrap();
        let url = crate::testing::spawn_router(router(Arc::new(bridge))).await;
        for bearer in [None, Some("wrong"), Some(&secret[1..])] {
            assert_eq!(post(&url, bearer, body(&fresh)).await.0, 401, "{bearer:?}");
        }
        assert_eq!(
            post(&url, Some(&secret), serde_json::json!({ "token": "" }))
                .await
                .0,
            400
        );
        let named = |error: SubmitError| {
            serde_json::json!({ "error": error.token_refusal(), "reason": error.to_string() })
                .to_string()
        };
        assert_eq!(
            post(&url, Some(&secret), body(&claimed)).await,
            (403, named(SubmitError::TokenSpent))
        );
        assert_eq!(
            post(&url, Some(&secret), body(&[0; TOKEN_LEN])).await,
            (403, named(SubmitError::BadToken))
        );
        let client = SpendClient::new(&url, key()).unwrap();
        let spend =
            async |token: &[u8], id: [u8; 16]| client.spend(token, &hex::encode(id)).await.unwrap();
        assert_eq!(spend(&fresh, two).await, Spend::Spent, "still unspent");
        assert_eq!(spend(&fresh, two).await, Spend::Spent);
        assert_eq!(spend(&fresh, one).await, Spend::AlreadySpent);
        assert_eq!(spend(&claimed, one).await, Spend::AlreadySpent);
        assert_eq!(spend(&[0; TOKEN_LEN], one).await, Spend::Invalid);
        let wrong = SpendClient::new(&url, SpendKey::new(&"w".repeat(32)).unwrap()).unwrap();
        assert!(wrong.spend(&fresh, &hex::encode(two)).await.is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A spend that could not be written is not answered as made, and
    /// admits nothing more until the bridge opens again.
    #[tokio::test]
    async fn a_spend_that_cannot_be_written_stops_admissions() {
        use crate::gate::{Gate, GateConfig};
        let dir = temp_dir("token-spend-unwritten");
        let gate = GateConfig {
            issuer: "https://bridge.example".into(),
            epoch: "test".into(),
            tokens: 1,
            require: Vec::new(),
            oembed: "http://127.0.0.1:9/oembed".into(),
        };
        let bridge = Bridge::open(
            config(1),
            Arc::new(Mutex::new(range_vrpc())),
            PublicationIndex::default(),
            Some(&dir),
        )
        .await
        .unwrap()
        .with_gate(Gate::open(gate, &dir).unwrap())
        .unwrap();
        let token = bridge.gate().unwrap().mint().await;
        // A directory where the record goes: it cannot be opened.
        std::fs::create_dir(dir.join(crate::spend::SPENDS_FILE)).unwrap();
        for _ in 0..2 {
            assert_eq!(
                bridge.spend_token(&token, &[1; 16]).await,
                Err(SubmitError::Storage)
            );
        }
        assert!(bridge.store.lock().unwrap().write_failed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The closing point is the tip at the first look due, logged once and
    /// kept across a restart, whatever the ledger does after. A bridge that
    /// first looks long after the close (its node was down when it fell
    /// due) pins the tip it finds then: blocks accepted meanwhile count.
    #[tokio::test]
    async fn the_closing_point_is_pinned_once_and_kept_across_restarts() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let day = |date| u64::from(glass_core::date::parse_date(date).unwrap()) * 86_400;
        let window = WithdrawalWindow::parse(None, Some("2026-12-31")).unwrap();
        let mut vrpc = range_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil(1_000_000)])]);
        // Accepted three days after the close, before the bridge first looks.
        let (opening, coin) = withdrawal(p2wpkh(1), 1, 5_000, 1);
        let pending = pending_at(&vrpc, IDSeed([5; 32]), &[coin], 0, B);
        vrpc.ingest_block(2, [bundle(&[pending.sigil])]);
        let vrpc = Arc::new(Mutex::new(vrpc));
        let pinned = tip_ordinal(&vrpc).await;
        let clock = Arc::new(AtomicU64::new(day("2027-01-04")));
        let dir = temp_dir("closing-point");
        let open = || {
            let (vrpc, time) = (vrpc.clone(), clock.clone());
            let dir = dir.clone();
            async move {
                Bridge::open(config(1), vrpc, PublicationIndex::default(), Some(&dir))
                    .await
                    .unwrap()
                    .with_window(window)
                    .with_clock(move || time.load(Ordering::SeqCst))
            }
        };
        let bridge = open().await;
        assert_eq!(
            bridge.closing_point().await,
            Ok(Some(ClosingPoint::Ordinal(pinned)))
        );
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        assert!(bridge.submit(claim).await.unwrap().new, "pinned late");
        // Looked at again and after more blocks: the same point, logged once.
        vrpc.lock()
            .await
            .ingest_block(3, [bundle(&[sigil(2_000_000)])]);
        assert_eq!(
            bridge.closing_point().await,
            Ok(Some(ClosingPoint::Ordinal(pinned)))
        );
        drop(bridge);
        clock.store(day("2027-03-01"), Ordering::SeqCst);
        let reopened = open().await;
        assert_eq!(
            reopened.closing_point().await,
            Ok(Some(ClosingPoint::Ordinal(pinned)))
        );
        let log = std::fs::read_to_string(dir.join(LOG_FILE)).unwrap();
        assert_eq!(log.matches("\"event\":\"closed\"").count(), 1, "{log}");
        assert!(log.contains("\"closes\":\"2026-12-31\""), "{log}");
        drop(reopened);

        // A second point for the same day in the log is refused.
        let line = log
            .lines()
            .find(|line| line.contains("\"closed\""))
            .unwrap();
        std::fs::write(dir.join(LOG_FILE), format!("{log}{line}\n")).unwrap();
        assert!(matches!(
            Store::<Mock>::open(Some(&dir), &MOCK, B),
            Err(error) if error.to_string().contains("a second closing point")
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The closing point waits for the scan: from a ledger behind the DA
    /// chain at the time it falls due, none is pinned, and a new claim is
    /// put off (`503`) rather than admitted held to nothing; once the scan
    /// has caught up with the tip as it stood then or later, the point is
    /// the tip, blocks scanned late included, and the claim is admitted. On
    /// a backend that dates its blocks, being at its tip is not enough: the
    /// ledger must hold a block whose median time past is the due time or
    /// later.
    #[tokio::test]
    async fn the_closing_point_waits_for_a_lagging_scan() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let day = |date| u64::from(glass_core::date::parse_date(date).unwrap()) * 86_400;
        let window = WithdrawalWindow::parse(None, Some("2026-12-31")).unwrap();
        let due = day("2027-01-01") + CLAIM_GRACE_SECS;
        let mut vrpc = range_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil(1_000_000)])]);
        let (opening, coin) = withdrawal(p2wpkh(1), 1, 5_000, 1);
        let pending = pending_at(&vrpc, IDSeed([5; 32]), &[coin], 0, B);
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        index.track_scan(false);
        // The scan last stood at the tip a second before the point is due.
        index.mark_caught_up(due - 1);
        let clock = Arc::new(AtomicU64::new(due + 600));
        let time = clock.clone();
        let bridge = Arc::new(
            Bridge::open(config(1), vrpc.clone(), index.clone(), None)
                .await
                .unwrap()
                .with_window(window)
                .with_clock(move || time.load(Ordering::SeqCst)),
        );
        assert_eq!(bridge.closing_point().await, Ok(None), "the scan lags");
        // A claim held before is answered from the store; a new one is put
        // off, not admitted held to nothing, over the API too.
        let (early_opening, early_coin) = withdrawal(p2wpkh(2), 2, 5_000, 2);
        let early = pending_at(&*vrpc.lock().await, IDSeed([6; 32]), &[early_coin], 0, B);
        let early_claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(early)),
            opening: early_opening,
        };
        clock.store(due - 1, Ordering::SeqCst);
        assert!(
            bridge.submit(early_claim.clone()).await.unwrap().new,
            "within the grace"
        );
        clock.store(due + 600, Ordering::SeqCst);
        let again = bridge.submit(early_claim.clone()).await.unwrap();
        assert!(!again.new, "a repeat of a held claim is answered");
        let pending_claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending.clone())),
            opening: opening.clone(),
        };
        let closes = "2026-12-31".to_string();
        assert_eq!(
            bridge.submit(pending_claim.clone()).await,
            Err(SubmitError::ClosingPointPending {
                closes: closes.clone()
            })
        );
        let url = crate::testing::spawn_router(router(bridge.clone())).await;
        let response = reqwest::Client::new()
            .post(format!("{url}/claims"))
            .body(glass_core::wire::encode(&pending_claim))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 503);
        assert!(
            response
                .text()
                .await
                .unwrap()
                .contains("cannot yet tell which coins were published by the close")
        );
        assert!(bridge.record(&pending_claim.key()).is_none(), "not held");

        // The coin's sigil, on the DA chain before the point fell due, is
        // scanned late; then the scan reaches the tip.
        vrpc.lock()
            .await
            .ingest_block(2, [bundle(&[pending.sigil])]);
        index.mark_caught_up(due + 300);
        let pinned = tip_ordinal(&vrpc).await;
        assert_eq!(
            bridge.closing_point().await,
            Ok(Some(ClosingPoint::Ordinal(pinned)))
        );
        let proved = completed(&*vrpc.lock().await, &pending);
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Coin(Box::new(proved)),
            opening,
        };
        assert!(bridge.submit(claim.clone()).await.unwrap().new, "counted");
        assert_eq!(
            bridge.record(&early_claim.key()).unwrap().cutoff,
            None,
            "admitted within the grace, held to nothing"
        );

        // A backend that dates its blocks: at its tip after the deadline,
        // but its newest block dated before it (a replica stuck in the
        // past), so not resolved; once a block dated at the deadline is
        // scanned and the scan has caught up, it is, by carrier. The coin's
        // carrier is indexed undated (as an older node wrote it): its claim
        // is put off, never admitted undated, until the carrier is dated.
        let root = vrpc
            .lock()
            .await
            .inclusion(pending.nullifier())
            .unwrap()
            .root;
        let carrier = |median_time| PublishedBlock {
            ordinal: None,
            height: 2,
            block_hash: format!("{:064x}", 2),
            root: hex::encode(root.digest()),
            complete: true,
            txs: vec![PublishedTx {
                txid: format!("{:064x}", 2),
                nullifiers: vec![pending.nullifier().to_string()],
            }],
            median_time,
        };
        let dated = PublicationIndex::default();
        dated.track_scan(true);
        dated.record(carrier(None)).unwrap();
        dated.scanned_median_time(2, due - 1);
        dated.mark_caught_up(due + 300);
        let stuck = Bridge::open(config(1), vrpc.clone(), dated.clone(), None)
            .await
            .unwrap()
            .with_window(window)
            .with_clock(move || due + 600);
        assert_eq!(stuck.closing_point().await, Ok(None), "dated too early");
        dated.scanned_median_time(3, due);
        assert_eq!(stuck.closing_point().await, Ok(None), "not caught up since");
        dated.mark_caught_up(due + 400);
        assert_eq!(
            stuck.closing_point().await,
            Ok(Some(ClosingPoint::ByCarrier))
        );
        let closes = || "2026-12-31".to_string();
        assert_eq!(
            stuck.submit(claim.clone()).await,
            Err(SubmitError::PublicationUndated { closes: closes() }),
            "undated"
        );
        dated.date_block(2, &format!("{:064x}", 2), due).unwrap();
        assert_eq!(
            stuck.submit(claim.clone()).await,
            Err(SubmitError::PublishedAfterClose { closes: closes() }),
            "dated at the deadline"
        );
        let dated = PublicationIndex::default();
        dated.track_scan(true);
        dated.record(carrier(None)).unwrap();
        dated.scanned_median_time(3, due);
        dated.mark_caught_up(due + 400);
        dated
            .date_block(2, &format!("{:064x}", 2), due - 1)
            .unwrap();
        let on_time = Bridge::open(config(1), vrpc.clone(), dated, None)
            .await
            .unwrap()
            .with_window(window)
            .with_clock(move || due + 600);
        assert!(on_time.submit(claim).await.unwrap().new, "dated before it");

        // A ledger no scan feeds is current: the point is pinned when due.
        let direct = Bridge::open(config(1), vrpc, PublicationIndex::default(), None)
            .await
            .unwrap()
            .with_window(window)
            .with_clock(move || due);
        assert_eq!(
            direct.closing_point().await,
            Ok(Some(ClosingPoint::Ordinal(pinned)))
        );
    }

    /// The closing point is read under the scan's rewind guard: while a
    /// rewind holds it, the bridge waits rather than pin from evidence the
    /// rewind is about to take away.
    #[tokio::test]
    async fn the_closing_point_waits_for_a_rewind_under_way() {
        let day = |date| u64::from(glass_core::date::parse_date(date).unwrap()) * 86_400;
        let window = WithdrawalWindow::parse(None, Some("2026-12-31")).unwrap();
        let due = day("2027-01-01") + CLAIM_GRACE_SECS;
        let mut vrpc = range_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil(1_000_000)])]);
        let vrpc = Arc::new(Mutex::new(vrpc));
        let pinned = tip_ordinal(&vrpc).await;
        let index = PublicationIndex::default();
        index.track_scan(false);
        index.mark_caught_up(due);
        let bridge = Bridge::open(config(1), vrpc, index.clone(), None)
            .await
            .unwrap()
            .with_window(window)
            .with_clock(move || due);
        let rewinding = index.hold_rewinds().await;
        let waiting =
            tokio::time::timeout(std::time::Duration::from_millis(50), bridge.closing_point())
                .await;
        assert!(waiting.is_err(), "waits for the rewind");
        // The rewind lands: the scan must catch up again.
        index.rewind_to(None).unwrap();
        drop(rewinding);
        assert_eq!(bridge.closing_point().await, Ok(None));
        index.mark_caught_up(due);
        assert_eq!(
            bridge.closing_point().await,
            Ok(Some(ClosingPoint::Ordinal(pinned)))
        );
    }

    /// After the close a pending handoff is placed only by its own sigil
    /// found on the ledger by the point: one that never landed (expired), or
    /// whose key landed under another sigil, is refused, however old its
    /// anchor, and one landed after the point too. A claim first admitted
    /// after the deadline keeps it across a restart: a replacement not
    /// found by the point is refused and the held claim stands; one
    /// published by it replaces it, judged by the same deadline.
    #[tokio::test]
    async fn after_the_close_a_pending_coin_needs_its_own_publication() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let day = |date| u64::from(glass_core::date::parse_date(date).unwrap()) * 86_400;
        let window = WithdrawalWindow::parse(None, Some("2026-12-31")).unwrap();
        let (expired_opening, expired_coin) = withdrawal(p2wpkh(1), 1, 5_000, 1);
        let (held_opening, held_coin) = withdrawal(p2wpkh(2), 2, 5_000, 2);
        let mut vrpc = range_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil(1_000_000)])]);
        let expired = pending_at(&vrpc, IDSeed([5; 32]), &[expired_coin], 0, B);
        let first = pending_at(&vrpc, IDSeed([6; 32]), &[held_coin], 0, B);
        vrpc.ingest_block(2, [bundle(&[first.sigil])]);
        // The expired coin's sigil never lands, past its last admissible
        // block.
        let age = u64::from(vrpc.max_anchor_age());
        for height in 3..(4 + age as u32) {
            let root = vrpc.ledger().lock().unwrap().tip();
            vrpc.ingest_block(
                height,
                [bundle(&[sigil_anchored(
                    u128::from(height) + 500_000,
                    root,
                )])],
            );
        }
        let vrpc = Arc::new(Mutex::new(vrpc));
        let pinned = tip_ordinal(&vrpc).await;
        let due = day("2027-01-01") + CLAIM_GRACE_SECS;
        let clock = Arc::new(AtomicU64::new(day("2027-02-01")));
        let dir = temp_dir("pending-after-close");
        let open = || {
            let (vrpc, time, dir) = (vrpc.clone(), clock.clone(), dir.clone());
            async move {
                Bridge::open(config(1), vrpc, PublicationIndex::default(), Some(&dir))
                    .await
                    .unwrap()
                    .with_window(window)
                    .with_clock(move || time.load(Ordering::SeqCst))
            }
        };
        let bridge = open().await;
        assert_eq!(
            bridge.closing_point().await,
            Ok(Some(ClosingPoint::Ordinal(pinned)))
        );
        let closes = || "2026-12-31".to_string();
        let claim = |opening: &WithdrawalOpening, pending: &PendingCoin| WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending.clone())),
            opening: opening.clone(),
        };
        assert_eq!(
            bridge.submit(claim(&expired_opening, &expired)).await,
            Err(SubmitError::PublicationNotFound { closes: closes() }),
            "expired, so never placed by where it might have landed"
        );
        // The same coin re-signed, now landed after the point.
        let later = pending_at(&*vrpc.lock().await, IDSeed([5; 32]), &[expired_coin], 0, B);
        vrpc.lock()
            .await
            .ingest_block(200, [bundle(&[later.sigil])]);
        assert_eq!(
            bridge.submit(claim(&expired_opening, &later)).await,
            Err(SubmitError::PublishedAfterClose { closes: closes() })
        );

        // A coin published by the point: admitted, and held to it.
        let held = claim(&held_opening, &first);
        assert!(bridge.submit(held.clone()).await.unwrap().new);
        drop(bridge);
        let bridge = open().await;
        assert_eq!(bridge.record(&held.key()).unwrap().cutoff, Some(due));
        // Its replacement, re-signed at a later anchor, is not found by the
        // point (its key landed already, under the first sigil): refused,
        // and the held claim stands.
        let replacement = pending_at(&*vrpc.lock().await, IDSeed([6; 32]), &[held_coin], 0, B);
        let replaced = claim(&held_opening, &replacement);
        assert_eq!(
            bridge.submit(replaced).await,
            Err(SubmitError::PublicationNotFound { closes: closes() })
        );
        assert_eq!(bridge.record(&held.key()).unwrap().claim, held, "stands");
        // Its completed proof, published by the point, replaces it, still
        // judged by the deadline.
        let proved = WithdrawalClaim {
            handoff: CoinHandoff::Coin(Box::new(completed(&*vrpc.lock().await, &first))),
            opening: held_opening.clone(),
        };
        assert!(bridge.submit(proved.clone()).await.unwrap().new);
        assert_eq!(bridge.record(&held.key()).unwrap().cutoff, Some(due));
        let held = proved;
        assert_eq!(bridge.record(&held.key()).unwrap().claim, held, "stands");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A claim held to a deadline keeps it when the window is
    /// reconfigured: restarted with no closing day, its completed proof,
    /// published by the original deadline, replaces it, judged by that
    /// deadline and the point logged for it, not put off for a close the
    /// configuration no longer names; a pending replacement not found by
    /// that point is still refused, named by the original closing day.
    #[tokio::test]
    async fn a_held_claim_is_judged_by_its_own_deadline_after_the_window_changes() {
        let day = |date| u64::from(glass_core::date::parse_date(date).unwrap()) * 86_400;
        let (opening, coin) = withdrawal(p2wpkh(4), 4, 5_000, 4);
        let mut vrpc = range_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil(1_000_000)])]);
        let first = pending_at(&vrpc, IDSeed([7; 32]), &[coin], 0, B);
        vrpc.ingest_block(2, [bundle(&[first.sigil])]);
        let vrpc = Arc::new(Mutex::new(vrpc));
        let due = day("2027-01-01") + CLAIM_GRACE_SECS;
        assert_eq!(deadline_of("2026-12-31"), Some(due));
        assert_eq!(closes_of(due), "2026-12-31");
        let dir = temp_dir("held-deadline-reconfigured");
        let open = |window: WithdrawalWindow| {
            let (vrpc, dir) = (vrpc.clone(), dir.clone());
            async move {
                Bridge::open(config(1), vrpc, PublicationIndex::default(), Some(&dir))
                    .await
                    .unwrap()
                    .with_window(window)
                    .with_clock(move || day("2027-02-01"))
            }
        };
        let bridge = open(WithdrawalWindow::parse(None, Some("2026-12-31")).unwrap()).await;
        let held = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(first.clone())),
            opening: opening.clone(),
        };
        assert!(bridge.submit(held.clone()).await.unwrap().new);
        assert_eq!(bridge.record(&held.key()).unwrap().cutoff, Some(due));
        drop(bridge);

        // Restarted with no closing day.
        let bridge = open(WithdrawalWindow::default()).await;
        assert_eq!(bridge.closing_point().await, Ok(None));
        let replacement = pending_at(&*vrpc.lock().await, IDSeed([7; 32]), &[coin], 0, B);
        assert_eq!(
            bridge
                .submit(WithdrawalClaim {
                    handoff: CoinHandoff::Pending(Box::new(replacement)),
                    opening: opening.clone(),
                })
                .await,
            Err(SubmitError::PublicationNotFound {
                closes: "2026-12-31".into()
            })
        );
        let proved = WithdrawalClaim {
            handoff: CoinHandoff::Coin(Box::new(completed(&*vrpc.lock().await, &first))),
            opening,
        };
        assert!(bridge.submit(proved.clone()).await.unwrap().new);
        let record = bridge.record(&held.key()).unwrap();
        assert_eq!((record.claim, record.cutoff), (proved, Some(due)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A repeat of a claim judged by the deadline is answered with its
    /// acknowledgement once the sigil that placed it has aged out of the
    /// ledger's retained blocks: it is not judged again. A replacement is.
    #[tokio::test]
    async fn a_repeated_claim_is_answered_after_its_evidence_ages_out() {
        let day = |date| u64::from(glass_core::date::parse_date(date).unwrap()) * 86_400;
        let window = WithdrawalWindow::parse(None, Some("2026-12-31")).unwrap();
        let (opening, coin) = withdrawal(p2wpkh(3), 3, 5_000, 3);
        let mut vrpc = Vrpc::new(VrpcConfig {
            uniqueness_window: 4,
            max_anchor_age: 2,
            retention: 4,
        });
        vrpc.ingest_block(1, [bundle(&[sigil(1_000_000)])]);
        let pending = pending_at(&vrpc, IDSeed([6; 32]), &[coin], 0, 4);
        vrpc.ingest_block(2, [bundle(&[pending.sigil])]);
        let vrpc = Arc::new(Mutex::new(vrpc));
        let bridge = Bridge::open(config(1), vrpc.clone(), PublicationIndex::default(), None)
            .await
            .unwrap()
            .with_window(window)
            .with_clock(move || day("2027-02-01"));
        let Some(ClosingPoint::Ordinal(pinned)) = bridge.closing_point().await.unwrap() else {
            panic!("resolved at the tip");
        };
        let due = day("2027-01-01") + CLAIM_GRACE_SECS;
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending.clone())),
            opening: opening.clone(),
        };
        let first = bridge.submit(claim.clone()).await.unwrap();
        assert!(first.new);
        assert_eq!(bridge.record(&claim.key()).unwrap().cutoff, Some(due));

        // The sigil's block leaves the retained blocks.
        for height in 3..12 {
            let mut vrpc = vrpc.lock().await;
            let root = vrpc.ledger().lock().unwrap().tip();
            let filler = sigil_anchored(u128::from(height) + 500_000, root);
            assert_eq!(vrpc.ingest_block(height, [bundle(&[filler])]).accepted, 1);
        }
        assert!(
            vrpc.lock()
                .await
                .ledger()
                .lock()
                .unwrap()
                .first_retained_ordinal()
                > pinned
        );
        assert!(bridge.published_by(due, &claim.handoff).await.is_err());

        let again = bridge.submit(claim.clone()).await.unwrap();
        assert!(!again.new);
        assert_eq!(again.acknowledgement, first.acknowledgement);
        assert_eq!(again.state, ClaimState::Acknowledged);
        // A replacement, re-signed at the tip, is still judged by the point.
        let replacement = pending_at(&*vrpc.lock().await, IDSeed([6; 32]), &[coin], 0, 4);
        let replaced = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(replacement)),
            opening,
        };
        assert!(matches!(
            bridge.submit(replaced).await,
            Err(SubmitError::PublicationNotFound { .. })
        ));
        assert_eq!(bridge.record(&claim.key()).unwrap().claim, claim, "stands");
    }
}
