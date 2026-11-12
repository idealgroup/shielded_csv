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
//!   the key its network pins; a completed proof's anchor must be a root
//!   this node's own ledger has had — never a validator's signature alone,
//!   since a validator that signed a root with an invalid sigil could
//!   otherwise have coins under it paid out;
//! - acknowledges it ([`BridgeKey::acknowledge`]), a signed record of what
//!   was claimed, and keeps the claim durably;
//! - once the sigil is in its ledger, completes the coin proof itself from
//!   its own publication proof ([`PendingCoin::complete`]), as a payee would;
//! - once the DA block carrying the sigil's block has [`BridgeConfig::depth`]
//!   confirmations, records the withdrawal key as paid and the payout it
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
//! - `GET /claims/{key}` — the claim's record: its state, script, value and
//!   payout if any, and the payout transaction's `txid`, `fee` and `paid`
//!   once it is signed (JSON); `404` unknown.
//! - `GET /payouts` — every payout recorded, oldest first, each with its
//!   transaction once signed (JSON).

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

use crate::payout::{Payer, PayoutError, SignedPayout};
use crate::publications::{BlockPublications, PublicationIndex};
use crate::rpc::parse_hex32;
use ::bitcoin::Txid;
use ::bitcoin::consensus::encode::{deserialize_hex, serialize_hex};
use glass_core::claim::sigil::{Nullifier, Signature, verify_receipt};
use glass_core::claim::withdrawal::{
    BridgeKey, ClaimError, ScriptType, WithdrawalClaim, WithdrawalPolicy,
};
use glass_core::hash::Digest;
use glass_core::ledger::{SigilStore, StateRoot, mmr::MmrConsistencyProof};
use glass_core::relations::coin::{CoinHandoff, CoinProof};
use glass_core::resource::id::PublicKey;
use glass_core::vrpc::VrpcService;
use std::collections::HashSet;

/// Basename of the JSON-lines log the bridge persists to.
pub const LOG_FILE: &str = "withdrawals.jsonl";
/// Largest claim body accepted: a handoff with its Merkle paths, and room
/// for a PCD-sized proof.
pub const MAX_CLAIM_BYTES: usize = 512 * 1024;
/// Seconds between settlement passes on a running node.
pub const SETTLE_SECS: u64 = 5;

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
/// or not this bridge makes one.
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
    /// The key is in the paid set; the payout is recorded.
    Paid { payout: Payout },
    /// No retained inclusion was found and the anchor is too old to land.
    /// This does not prove it never landed on a pruned node; a completed
    /// proof can replace this unpaid attempt.
    Expired,
    /// The sigil landed, but the coin proof could not be completed from it.
    Rejected { reason: String },
}

/// A claim the bridge holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub key: Digest,
    pub claim: WithdrawalClaim,
    pub acknowledgement: Signature,
    /// Unix seconds when the claim was acknowledged.
    pub received_at: u64,
    pub state: ClaimState,
    /// The signed payout transaction of a paid claim, once a bridge with a
    /// payer has logged it. It is the only one this withdrawal ever has.
    pub transaction: Option<SignedPayout>,
}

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
    },
    Settled {
        key: String,
        #[serde(flatten)]
        state: ClaimState,
    },
    /// The payout transaction of a paid claim, signed: written before its
    /// first broadcast.
    Signed {
        key: String,
        /// The transaction, consensus-encoded, hex.
        transaction: String,
        fee: u64,
    },
}

#[derive(Default)]
struct Store {
    records: Vec<Record>,
    file: Option<File>,
    write_failed: bool,
}

impl Store {
    fn open(dir: Option<&Path>) -> io::Result<Self> {
        let Some(dir) = dir else {
            return Ok(Self::default());
        };
        let path: PathBuf = dir.join(LOG_FILE);
        std::fs::create_dir_all(dir)?;
        let mut store = Self::default();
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
            } => {
                let key = parse_digest(&key).ok_or_else(|| invalid("bad key"))?;
                let claim: WithdrawalClaim = claim.parse().map_err(|_| invalid("bad claim"))?;
                let acknowledgement = hex::decode(acknowledgement)
                    .ok()
                    .and_then(|bytes| secp256k1::schnorr::Signature::from_slice(&bytes).ok())
                    .map(Signature)
                    .ok_or_else(|| invalid("bad acknowledgement"))?;
                if self
                    .find(&key)
                    .is_some_and(|r| matches!(r.state, ClaimState::Paid { .. }))
                {
                    return Err(invalid("replacement of a paid claim"));
                }
                self.put(Record {
                    key,
                    claim,
                    acknowledgement,
                    received_at,
                    state: ClaimState::Acknowledged,
                    transaction: None,
                });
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
                if !matches!(record.state, ClaimState::Paid { .. }) {
                    return Err(invalid("payout of an unpaid claim"));
                }
                if record.transaction.is_some() {
                    return Err(invalid("a second payout of one claim"));
                }
                record.transaction = Some(SignedPayout { tx, fee });
            }
            LogEntry::Settled { key, state } => {
                let key = parse_digest(&key).ok_or_else(|| invalid("bad key"))?;
                let record = self
                    .records
                    .iter_mut()
                    .find(|r| r.key == key)
                    .ok_or_else(|| invalid("settlement of an unknown claim"))?;
                record.state = state;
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

    fn put(&mut self, record: Record) {
        if let Some(held) = self.records.iter_mut().find(|r| r.key == record.key) {
            *held = record;
        } else {
            self.records.push(record);
        }
    }

    fn find(&self, key: &Digest) -> Option<&Record> {
        self.records.iter().find(|r| r.key == *key)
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
    Settled(ClaimState),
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
            Self::Settled(ClaimState::Paid { .. }) => f.write_str("this coin has been paid"),
            Self::Settled(ClaimState::Expired) => {
                f.write_str("this coin's sigil can no longer land")
            }
            Self::Settled(ClaimState::Rejected { reason }) => {
                write!(f, "this coin's proof was rejected: {reason}")
            }
            Self::Settled(ClaimState::Acknowledged) => f.write_str("already acknowledged"),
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
}

/// What a settlement pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settled {
    /// The keys paid this pass.
    pub paid: Vec<Digest>,
    pub expired: Vec<Digest>,
    pub rejected: Vec<Digest>,
    /// Claims whose sigil has not landed, or landed without depth yet.
    pub waiting: usize,
}

/// The bridge over this node's own ledger view and publication index.
pub struct Bridge<S: SigilStore> {
    config: BridgeConfig,
    ledger: Arc<Mutex<VrpcService<S>>>,
    index: PublicationIndex,
    store: std::sync::Mutex<Store>,
    /// The L1 key payouts are made from; without one they are recorded only.
    payer: Option<Payer>,
    /// One payout pass at a time: two would spend the same outputs.
    paying: Mutex<()>,
    /// Paid claims whose transaction this process has seen in a block: not
    /// asked about again until restart.
    confirmed: std::sync::Mutex<HashSet<Digest>>,
}

/// A shared bridge handle.
pub type SharedBridge<S> = Arc<Bridge<S>>;

impl<S: SigilStore> Bridge<S> {
    /// A bridge whose log lives under `dir`, reloading what it holds; in
    /// memory only without one.
    pub fn open(
        config: BridgeConfig,
        ledger: Arc<Mutex<VrpcService<S>>>,
        index: PublicationIndex,
        dir: Option<&Path>,
    ) -> io::Result<Self> {
        Ok(Self {
            config,
            ledger,
            index,
            store: std::sync::Mutex::new(Store::open(dir)?),
            payer: None,
            paying: Mutex::new(()),
            confirmed: std::sync::Mutex::new(HashSet::new()),
        })
    }

    /// Make the payouts as well as record them: each paid claim gets one
    /// transaction from `payer`'s address ([`Bridge::pay`]).
    pub fn with_payer(mut self, payer: Payer) -> Self {
        self.payer = Some(payer);
        self
    }

    /// The L1 key payouts are made from, if this bridge makes them.
    pub fn payer(&self) -> Option<&Payer> {
        self.payer.as_ref()
    }

    pub fn config(&self) -> &BridgeConfig {
        &self.config
    }

    /// The claims held, oldest first.
    pub fn records(&self) -> Vec<Record> {
        self.store.lock().unwrap().records.clone()
    }

    pub fn record(&self, key: &Digest) -> Option<Record> {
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
                ClaimState::Paid { payout } => Some(payout.clone()),
                _ => None,
            })
            .collect()
    }

    /// Take a claim: verify it, acknowledge it and keep it. Idempotent for
    /// an identical acknowledged claim and for any verified claim of a paid
    /// coin: return its stored acknowledgement and outcome without writing
    /// or paying again. Any unpaid attempt may be replaced
    /// by a later prepared sigil or a completed proof. Replacing a completed
    /// proof must repair missing complete publication evidence;
    /// the immutable coin key still prevents paying it twice.
    ///
    /// The script policy is an admission check: it applies to a coin the
    /// bridge holds no claim for. A held key was admitted under the policy
    /// in force when its coin was spent, so its retries and replacements
    /// are not refused under a later, tighter one.
    pub async fn submit(&self, claim: WithdrawalClaim) -> Result<Acknowledged, SubmitError> {
        // Admission policy can change across restarts. Keep all handoff,
        // opening and receipt checks, but defer a policy refusal until we
        // know whether the bridge already holds a claim for this coin: one
        // it admitted earlier stays payable and recoverable.
        let policy_error = match claim.verify(&self.config.policy) {
            Ok(()) => None,
            Err(error @ ClaimError::Policy(_)) => Some(error),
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
            }
            CoinHandoff::Proof(proof) => {
                if !self.ledger_had(&proof.anchor).await {
                    return Err(SubmitError::UnknownAnchor);
                }
            }
        }
        let key = claim.key();
        let mut store = self.store.lock().unwrap();
        if store.write_failed {
            return Err(SubmitError::Storage);
        }
        if let Some(error) = policy_error
            && store.find(&key).is_none()
        {
            return Err(SubmitError::Claim(error));
        }
        if let Some(held) = store.find(&key) {
            match &held.state {
                ClaimState::Paid { .. } => {
                    return Ok(Acknowledged {
                        key,
                        acknowledgement: held.acknowledgement,
                        new: false,
                        state: held.state.clone(),
                    });
                }
                ClaimState::Acknowledged if held.claim == claim => {
                    return Ok(Acknowledged {
                        key,
                        acknowledgement: held.acknowledgement,
                        new: false,
                        state: held.state.clone(),
                    });
                }
                ClaimState::Acknowledged | ClaimState::Expired | ClaimState::Rejected { .. }
                    if match (&held.claim.handoff, &claim.handoff) {
                        (CoinHandoff::Pending(old), CoinHandoff::Pending(new)) => {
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
                settled => return Err(SubmitError::Settled(settled.clone())),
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
            })
            .map_err(|e| {
                eprintln!("bridge: cannot log a claim: {e}");
                SubmitError::Storage
            })?;
        store.put(Record {
            key,
            claim,
            acknowledgement,
            received_at,
            state: ClaimState::Acknowledged,
            transaction: None,
        });
        Ok(Acknowledged {
            key,
            acknowledgement,
            new: true,
            state: ClaimState::Acknowledged,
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
    pub async fn settle(&self) -> io::Result<Settled> {
        let mut settled = Settled::default();
        let pending: Vec<Record> = self
            .records()
            .into_iter()
            .filter(|r| r.state == ClaimState::Acknowledged)
            .collect();
        if pending.is_empty() {
            return Ok(settled);
        }
        let ledger = self.ledger.lock().await;
        let max_anchor_age = u64::from(ledger.max_anchor_age());
        let uniqueness_window = ledger.uniqueness_window();
        let scanned = ledger.tip_height();
        let tip_ordinal = ledger
            .non_inclusion(Nullifier::RESERVED)
            .proof
            .block
            .ordinal;
        for record in pending {
            let outcome = match &record.claim.handoff {
                CoinHandoff::Proof(proof) => Outcome::Proven((**proof).clone()),
                CoinHandoff::Pending(pending) => match ledger.inclusion(pending.nullifier()) {
                    None => {
                        if tip_ordinal.saturating_sub(pending.prepared.end_ordinal) > max_anchor_age
                        {
                            Outcome::Expired
                        } else {
                            Outcome::Waiting
                        }
                    }
                    Some(publication) if publication.signature != pending.prepared.sigil.sig => {
                        Outcome::Rejected("superseded by another sigil at the same nullifier; submit a later handoff or completed proof".into())
                    }
                    Some(publication) => {
                        let published_at = publication.root;
                        let chain = if pending.prepared.end == published_at {
                            Some(MmrConsistencyProof::identity())
                        } else {
                            ledger
                                .root_consistency_between(&pending.prepared.end, &published_at)
                                .map(|r| r.proof)
                        };
                        match chain {
                            None => Outcome::Rejected(
                                "no history from the exclusion root to the publication".into(),
                            ),
                            Some(chain) => match (**pending).clone().complete(
                                publication,
                                published_at,
                                chain,
                                uniqueness_window,
                            ) {
                                Ok(proof) if proof.verify() => Outcome::Proven(proof),
                                Ok(_) => {
                                    Outcome::Rejected("completed proof does not verify".into())
                                }
                                Err(e) => Outcome::Rejected(format!("{e:?}")),
                            },
                        }
                    }
                },
            };
            let state = match outcome {
                Outcome::Waiting => {
                    settled.waiting += 1;
                    continue;
                }
                Outcome::Expired => ClaimState::Expired,
                Outcome::Rejected(reason) => ClaimState::Rejected { reason },
                Outcome::Proven(proof) => {
                    // The DA block that carried the sigil's block: known once
                    // the scan indexed it, which under validator sequencing
                    // is when its batch landed.
                    let landed = match &record.claim.handoff {
                        CoinHandoff::Pending(pending) => self
                            .index
                            .publication_in_block(&proof.anchor, &pending.nullifier().0)
                            .map(|location| BlockPublications {
                                height: location.height,
                                block_hash: location.block_hash,
                                txids: vec![location.txid],
                            }),
                        // A completed coin proof keeps its publication key
                        // private. Complete canonical block availability at
                        // its verified anchor is the required L1 evidence.
                        CoinHandoff::Proof(_) => self.index.publications_at(&proof.anchor),
                    };
                    let confirmations = match (landed.as_ref(), scanned) {
                        (Some(landed), Some(scanned)) if scanned >= landed.height => {
                            scanned - landed.height + 1
                        }
                        _ => 0,
                    };
                    if confirmations < self.config.depth.max(1) {
                        settled.waiting += 1;
                        continue;
                    }
                    ClaimState::Paid {
                        payout: Payout {
                            key: hex::encode(record.key),
                            script: hex::encode(&record.claim.opening.script),
                            value: proof.coin.amount.0,
                            anchor: hex::encode(proof.anchor.digest()),
                            height: landed.expect("counted").height,
                            confirmations,
                            recorded_at: now(),
                        },
                    }
                }
            };
            let mut store = self.store.lock().unwrap();
            // A submit may have replaced this snapshot while settlement awaited the ledger.
            if !store.find(&record.key).is_some_and(|held| {
                held.claim == record.claim && held.state == ClaimState::Acknowledged
            }) {
                continue;
            }
            store.append(&LogEntry::Settled {
                key: hex::encode(record.key),
                state: state.clone(),
            })?;
            let held = store
                .records
                .iter_mut()
                .find(|r| r.key == record.key)
                .expect("held");
            held.state = state.clone();
            match state {
                ClaimState::Paid { .. } => settled.paid.push(record.key),
                ClaimState::Expired => settled.expired.push(record.key),
                ClaimState::Rejected { .. } => settled.rejected.push(record.key),
                ClaimState::Acknowledged => unreachable!("settled to a settled state"),
            }
        }
        Ok(settled)
    }

    /// One payout pass, for a bridge with a payer; a no-op without one.
    ///
    /// First every signed payout this process has not seen confirmed is
    /// looked up, and broadcast again, unchanged, if the chain has it
    /// neither in a block nor in the mempool. Then each paid claim without
    /// a transaction gets one: built from the bridge's spendable outputs,
    /// logged, and only then broadcast. A crash between the log and the
    /// broadcast leaves a logged transaction the next pass broadcasts; one
    /// before the log leaves nothing outside this process, so building anew
    /// is safe. The pass stops at the first chain or log failure and at a
    /// shortfall of funds, leaving the rest for the next pass; a claim whose
    /// value cannot cover its own fee is skipped and stays unpaid on L1.
    ///
    /// Returns the txids broadcast for the first time.
    pub async fn pay(&self) -> Result<Vec<Txid>, PayoutError> {
        let Some(payer) = &self.payer else {
            return Ok(Vec::new());
        };
        let _one_pass = self.paying.lock().await;
        let paid: Vec<Record> = self
            .records()
            .into_iter()
            .filter(|r| matches!(r.state, ClaimState::Paid { .. }))
            .collect();
        // The bridge's own transactions: their unconfirmed change is spendable.
        let mut own: HashSet<Txid> = HashSet::new();
        for record in &paid {
            let Some(signed) = &record.transaction else {
                continue;
            };
            let txid = signed.txid();
            own.insert(txid);
            if self.confirmed.lock().unwrap().contains(&record.key) {
                continue;
            }
            if payer.is_confirmed(txid).await? {
                self.confirmed.lock().unwrap().insert(record.key);
            } else if !payer.is_ingested(txid).await? {
                payer.broadcast(&signed.tx).await?;
                payer.wait_until_ingested(txid).await?;
                println!(
                    "bridge: broadcast payout {txid} again for withdrawal {}",
                    hex::encode(record.key)
                );
            }
        }
        let mut sent = Vec::new();
        for record in paid.iter().filter(|r| r.transaction.is_none()) {
            let utxos = payer.utxos(&own).await?;
            let signed = match payer.build(
                &utxos,
                &record.claim.opening.script,
                record.claim.coin().amount.0,
                &record.key,
            ) {
                Ok(signed) => signed,
                Err(e @ PayoutError::BelowDust { .. }) => {
                    eprintln!(
                        "bridge: withdrawal {} has no payout: {e}",
                        hex::encode(record.key)
                    );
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
                    .expect("paid records are never removed");
                held.transaction = Some(signed.clone());
            }
            own.insert(txid);
            payer.broadcast(&signed.tx).await?;
            payer.wait_until_ingested(txid).await?;
            sent.push(txid);
        }
        Ok(sent)
    }
}

enum Outcome {
    Waiting,
    Expired,
    Rejected(String),
    Proven(CoinProof),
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
    claims: usize,
    paid: usize,
    /// `recorded`: no L1 transaction is made. `broadcast`: each payout is
    /// a transaction from `address`.
    payouts: &'static str,
    /// The address payouts are made from, when they are broadcast.
    #[serde(skip_serializing_if = "Option::is_none")]
    address: Option<String>,
}

#[derive(Serialize)]
struct AcknowledgedResponse {
    key: String,
    /// The bridge's BIP340 signature over the key, hex.
    acknowledgement: String,
    new: bool,
    #[serde(flatten)]
    state: ClaimState,
}

#[derive(Serialize)]
struct RecordResponse {
    key: String,
    script: String,
    value: u64,
    acknowledgement: String,
    received_at: u64,
    #[serde(flatten)]
    state: ClaimState,
    #[serde(flatten)]
    transaction: Option<TransactionResponse>,
}

/// A paid claim's payout transaction, once signed.
#[derive(Serialize)]
struct TransactionResponse {
    txid: String,
    /// Satoshis of fee, taken from the withdrawal's value.
    fee: u64,
    /// Satoshis the script receives.
    paid: u64,
}

impl TransactionResponse {
    fn of(record: &Record) -> Option<Self> {
        record.transaction.as_ref().map(|signed| Self {
            txid: signed.txid().to_string(),
            fee: signed.fee,
            paid: signed.paid(),
        })
    }
}

#[derive(Serialize)]
struct PayoutResponse {
    #[serde(flatten)]
    payout: Payout,
    #[serde(flatten)]
    transaction: Option<TransactionResponse>,
}

fn record_response(record: &Record) -> RecordResponse {
    RecordResponse {
        key: hex::encode(record.key),
        script: hex::encode(&record.claim.opening.script),
        value: record.claim.coin().amount.0,
        acknowledgement: hex::encode(record.acknowledgement.0.serialize()),
        received_at: record.received_at,
        state: record.state.clone(),
        transaction: TransactionResponse::of(record),
    }
}

/// The bridge's HTTP API.
pub fn router<S>(bridge: SharedBridge<S>) -> Router
where
    S: SigilStore + Send + 'static,
{
    Router::new()
        .route("/health", get(health::<S>))
        .route("/status", get(status::<S>))
        .route("/claims", post(submit::<S>))
        .route("/claims/{key}", get(claim::<S>))
        .route("/payouts", get(payouts::<S>))
        .with_state(bridge)
        .layer(DefaultBodyLimit::max(MAX_CLAIM_BYTES))
        .layer(crate::rpc::timeout())
        .layer(crate::rpc::cors())
}

/// Serve the bridge on `addr`.
pub async fn serve<S>(bridge: SharedBridge<S>, addr: &str) -> io::Result<()>
where
    S: SigilStore + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(bridge)).await
}

/// Run a settlement pass every [`SETTLE_SECS`], and a payout pass after it.
pub fn spawn_settler<S>(bridge: SharedBridge<S>)
where
    S: SigilStore + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(SETTLE_SECS)).await;
            match bridge.settle().await {
                Ok(settled) => {
                    for key in &settled.paid {
                        println!("bridge: paid withdrawal {}", hex::encode(key));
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

async fn health<S>(State(bridge): State<SharedBridge<S>>) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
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

async fn status<S>(State(bridge): State<SharedBridge<S>>) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let store = bridge.store.lock().unwrap();
    let records = &store.records;
    let config = bridge.config();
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
        claims: records.len(),
        paid: records
            .iter()
            .filter(|r| matches!(r.state, ClaimState::Paid { .. }))
            .count(),
        payouts: if bridge.payer.is_some() {
            "broadcast"
        } else {
            "recorded"
        },
        address: bridge.payer.as_ref().map(|p| p.address().to_string()),
    })
}

async fn submit<S>(State(bridge): State<SharedBridge<S>>, body: Bytes) -> Response
where
    S: SigilStore + Send + 'static,
{
    let Some(claim) = glass_core::wire::decode_exact::<WithdrawalClaim>(&body) else {
        return (StatusCode::BAD_REQUEST, "not a withdrawal claim").into_response();
    };
    match bridge.submit(claim).await {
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
                state: acknowledged.state,
            }),
        )
            .into_response(),
        Err(SubmitError::Storage) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            SubmitError::Storage.to_string(),
        )
            .into_response(),
        Err(e) => (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()).into_response(),
    }
}

async fn claim<S>(
    State(bridge): State<SharedBridge<S>>,
    RoutePath(key): RoutePath<String>,
) -> Response
where
    S: SigilStore + Send + 'static,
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

async fn payouts<S>(State(bridge): State<SharedBridge<S>>) -> impl IntoResponse
where
    S: SigilStore + Send + 'static,
{
    let payouts: Vec<PayoutResponse> = bridge
        .records()
        .iter()
        .filter_map(|record| match &record.state {
            ClaimState::Paid { payout } => Some(PayoutResponse {
                payout: payout.clone(),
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
    use glass_core::claim::sigil::PublisherKey;
    use glass_core::claim::withdrawal::{WithdrawalOpening, verify_acknowledgement};
    use glass_core::relations::coin::PendingCoin;
    use glass_core::relations::prepare_sigil::prepare_sigil;
    use glass_core::resource::id::IDSeed;
    use glass_core::resource::value::Value;
    use glass_core::state::account::account_state::sent_coin_opening;
    use glass_core::testing::{bundle, genesis_account_at, range_vrpc, sigil, sigil_anchored};
    use glass_core::vrpc::FullVrpc;
    use secp256k1::SecretKey;

    const B: u32 = glass_core::parameters::UNIQUENESS_WINDOW;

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
        let (id, mut account) = genesis_account_at(IDSeed([5u8; 32]), StateRoot::genesis());
        for coin in coins {
            account.state.sent = account.state.sent.append(&coin.outgoing_leaf());
        }
        account.proof.sent_root = account.state.sent_root();
        let mut vrpc = range_vrpc();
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
        let prepared = prepare_sigil(&account, 7, signed, &range, &ancestry.proof, B).unwrap();
        let pending = PendingCoin {
            prepared,
            coin: coins[index],
            index: index as u64,
            opening: sent_coin_opening(coins, index).expect("in range"),
            receipt: publisher().receipt(&signed),
        };
        (vrpc, pending, bundle(&[signed]))
    }

    fn withdrawal(script: Vec<u8>, salt: u8, amount: u64, i: u8) -> (WithdrawalOpening, Coin) {
        let opening = WithdrawalOpening {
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

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("glass-bridge-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn claim_log_recovers_only_an_unterminated_tail() {
        let dir = temp_dir("torn");
        let mut store = Store::open(Some(&dir)).unwrap();
        store
            .file
            .as_mut()
            .unwrap()
            .write_all(b"{\"event\":")
            .unwrap();
        drop(store);
        let recovered = Store::open(Some(&dir)).unwrap();
        assert_eq!(std::fs::metadata(dir.join(LOG_FILE)).unwrap().len(), 0);
        drop(recovered);
        std::fs::write(dir.join(LOG_FILE), b"invalid\n").unwrap();
        assert!(
            matches!(Store::open(Some(&dir)), Err(e) if e.kind() == io::ErrorKind::InvalidData)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_partial_or_unrelated_carrier_cannot_supply_withdrawal_depth() {
        let (opening, coin) = withdrawal(p2wpkh(8), 8, 5_000, 8);
        let (vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), None).unwrap();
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
        assert_eq!(bridge.settle().await.unwrap().paid, vec![claim.key()]);
    }

    #[tokio::test]
    async fn a_claim_is_acknowledged_then_paid_once_its_sigil_has_depth() {
        let (opening, coin) = withdrawal(p2wpkh(1), 1, 5_000, 1);
        let (vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let dir = temp_dir("pays");
        let bridge = Bridge::open(config(2), vrpc.clone(), index.clone(), Some(&dir)).unwrap();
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
        assert!(settled.paid.is_empty());

        // The sigil lands in block 2 and the scan indexes it: one
        // confirmation, below the depth of 2.
        vrpc.lock().await.ingest_block(2, [sigil_bundle]);
        let root = vrpc.lock().await.inclusion(nullifier).unwrap().root;
        land(&index, 2, root, nullifier);
        let settled = bridge.settle().await.unwrap();
        assert_eq!(settled.waiting, 1, "one confirmation is below the depth");

        // Another block on top: depth reached, the payout is recorded.
        vrpc.lock()
            .await
            .ingest_block(3, [bundle(&[sigil(2_000_000)])]);
        let settled = bridge.settle().await.unwrap();
        assert_eq!(settled.paid, vec![claim.key()]);
        let record = bridge.record(&claim.key()).unwrap();
        let ClaimState::Paid { payout } = &record.state else {
            panic!("paid")
        };
        assert_eq!(payout.script, hex::encode(p2wpkh(1)));
        assert_eq!(payout.value, 5_000);
        assert_eq!(payout.height, 2);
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
                    .complete(publication, root, chain, B)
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
        let reopened = Bridge::open(config(2), vrpc, index, Some(&dir)).unwrap();
        assert_eq!(reopened.record(&claim.key()).unwrap(), record);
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
        let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir)).unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending.clone())),
            opening,
        };
        bridge.submit(claim.clone()).await.unwrap();
        vrpc.lock().await.ingest_block(2, [payload]);
        let publication = vrpc.lock().await.inclusion(nullifier).unwrap();
        let root = publication.root;
        land(&index, 2, root, nullifier);
        assert_eq!(bridge.settle().await.unwrap().paid, vec![claim.key()]);
        let paid_record = bridge.record(&claim.key()).unwrap();
        let chain = vrpc
            .lock()
            .await
            .root_consistency_between(&pending.prepared.end, &root)
            .unwrap()
            .proof;
        let proven = WithdrawalClaim {
            handoff: CoinHandoff::Proof(Box::new(
                pending.complete(publication, root, chain, B).unwrap(),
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
            let bridge =
                Bridge::open(changed.clone(), vrpc.clone(), index.clone(), Some(&dir)).unwrap();
            for retry in [&claim, &proven] {
                assert!(matches!(
                    retry.verify(&changed.policy),
                    Err(ClaimError::Policy(_))
                ));
                let recovered = bridge.submit(retry.clone()).await.unwrap();
                assert!(!recovered.new);
                assert_eq!(recovered.acknowledgement, paid_record.acknowledgement);
                assert_eq!(recovered.state, paid_record.state);

                let mut wrong_opening = retry.clone();
                wrong_opening.opening.salt[0] ^= 1;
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
            assert!(bridge.settle().await.unwrap().paid.is_empty());
            assert_eq!(
                std::fs::metadata(dir.join(LOG_FILE)).unwrap().len(),
                log_len
            );
        }
        let reopened = Bridge::open(config(1), vrpc, index, Some(&dir)).unwrap();
        assert_eq!(reopened.record(&claim.key()).unwrap(), paid_record);
        drop(reopened);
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
        let proof = pending.complete(publication, root, chain, B).unwrap();
        let index = PublicationIndex::default();
        land(&index, 2, root, nullifier);

        // A bridge on another ledger never had the root: refused.
        let elsewhere = Arc::new(Mutex::new(range_vrpc()));
        let stranger = Bridge::open(config(1), elsewhere, index.clone(), None).unwrap();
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
        let bridge =
            Bridge::open(config(1), Arc::new(Mutex::new(vrpc)), index, Some(&dir)).unwrap();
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
        assert!(equivalent.verify(&WithdrawalPolicy::default()).is_ok());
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
        assert_eq!(settled.paid, vec![claim.key()]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_bad_receipt_or_policy_is_refused_and_a_dead_sigil_expires() {
        let (opening, coin) = withdrawal(p2wpkh(3), 3, 5_000, 3);
        let (vrpc, pending, _) = sender(&[coin], 0);
        let vrpc = Arc::new(Mutex::new(vrpc));
        let bridge =
            Bridge::open(config(1), vrpc.clone(), PublicationIndex::default(), None).unwrap();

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

        // A good claim whose sigil never lands: once the ledger has passed
        // its anchor by more than `A` blocks it expires, unpaid.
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
            Err(SubmitError::Settled(ClaimState::Expired))
        ));
    }

    #[tokio::test]
    async fn the_api_takes_claims_and_reports_them() {
        let (opening, coin) = withdrawal(p2wpkh(5), 5, 5_000, 5);
        let (vrpc, pending, sigil_bundle) = sender(&[coin], 0);
        let nullifier = pending.nullifier();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let index = PublicationIndex::default();
        let bridge = Arc::new(Bridge::open(config(1), vrpc.clone(), index.clone(), None).unwrap());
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
        assert_eq!(record["state"], "paid");
        assert_eq!(record["value"], 5_000);
        assert_eq!(record["script"], hex::encode(p2wpkh(5)));
        assert_eq!(record["payout"]["height"], 2);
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
                for height in 2..=a + 2 {
                    let root = vrpc.ledger().lock().unwrap().root();
                    vrpc.ingest_block(
                        height,
                        [bundle(&[sigil_anchored(90_000 + u128::from(height), root)])],
                    );
                }
                let (id, mut account) = genesis_account_at(IDSeed([5; 32]), StateRoot::genesis());
                account.state.sent = account.state.sent.append(&coin.outgoing_leaf());
                account.proof.sent_root = account.state.sent_root();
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
                    prepared: prepare_sigil(&account, 7, signed, &range, &ancestry.proof, B)
                        .unwrap(),
                    coin,
                    index: 0,
                    opening: old.opening.clone(),
                    receipt: publisher().receipt(&signed),
                };
                assert_eq!(new.nullifier(), old.nullifier());
                let vrpc = Arc::new(Mutex::new(vrpc));
                let bridge =
                    Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir)).unwrap();
                bridge.submit(old_claim.clone()).await.unwrap();
                match mode {
                    "expired" => {
                        assert_eq!(
                            bridge.settle().await.unwrap().expired,
                            vec![old_claim.key()]
                        );
                        assert!(matches!(
                            bridge.submit(old_claim.clone()).await,
                            Err(SubmitError::Settled(ClaimState::Expired))
                        ));
                    }
                    "rejected" => {
                        // The replacement lands before the bridge examines the old claim.
                        vrpc.lock().await.ingest_block(a + 3, [bundle(&[signed])]);
                        let root = vrpc.lock().await.inclusion(new.nullifier()).unwrap().root;
                        land(&index, a + 3, root, new.nullifier());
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
                        vrpc.lock().await.ingest_block(a + 3, [bundle(&[signed])]);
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
                        new.clone().complete(publication, root, chain, B).unwrap(),
                    ));
                    land(&index, a + 3, root, new.nullifier());
                }
                assert_eq!(replacement.key(), old_claim.key());
                let bridge =
                    Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir)).unwrap();
                assert!(bridge.submit(replacement.clone()).await.unwrap().new);
                assert!(!bridge.submit(replacement.clone()).await.unwrap().new);
                assert_eq!(bridge.records().len(), 1);
                drop(bridge);
                let bridge =
                    Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir)).unwrap();
                assert_eq!(
                    bridge.record(&replacement.key()).unwrap().claim,
                    replacement
                );
                assert_eq!(bridge.records().len(), 1);
                if !completed && mode != "rejected" {
                    vrpc.lock().await.ingest_block(a + 3, [bundle(&[signed])]);
                    let root = vrpc.lock().await.inclusion(new.nullifier()).unwrap().root;
                    land(&index, a + 3, root, new.nullifier());
                }
                assert_eq!(bridge.settle().await.unwrap().paid, vec![replacement.key()]);
                drop(bridge);
                let bridge = Bridge::open(config(1), vrpc, index, Some(&dir)).unwrap();
                let duplicate = bridge.submit(replacement).await.unwrap();
                assert!(!duplicate.new);
                assert!(matches!(duplicate.state, ClaimState::Paid { .. }));
                assert!(bridge.settle().await.unwrap().paid.is_empty());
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
        let old_anchor = old.prepared.end.digest();
        let old_claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(old.clone())),
            opening: opening.clone(),
        };
        let index = PublicationIndex::default();
        let vrpc = Arc::new(Mutex::new(vrpc));
        let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), None).unwrap();
        bridge.submit(old_claim.clone()).await.unwrap();
        let mut height = 1;
        loop {
            let stale = {
                let v = vrpc.lock().await;
                let fresh = v.ledger().lock().unwrap().anchor_is_fresh(&old_anchor);
                !fresh
            };
            if stale {
                break;
            }
            height += 1;
            {
                let mut v = vrpc.lock().await;
                let root = v.ledger().lock().unwrap().root();
                v.ingest_block(
                    height,
                    [bundle(&[sigil_anchored(70_000 + u128::from(height), root)])],
                );
            }
            let settled = bridge.settle().await.unwrap();
            assert!(settled.paid.is_empty());
        }
        assert_eq!(
            bridge.record(&old_claim.key()).unwrap().state,
            ClaimState::Acknowledged,
            "bridge has not expired the claim when consensus already calls it dead"
        );
        // The wallet proves the old sigil dead and signs the same state afresh.
        let (id, mut account) = genesis_account_at(IDSeed([5; 32]), StateRoot::genesis());
        account.state.sent = account.state.sent.append(&coin.outgoing_leaf());
        account.proof.sent_root = account.state.sent_root();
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
                prepared: prepare_sigil(&account, 7, signed, &range, &ancestry.proof, B).unwrap(),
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
        // The replacement must displace the still-acknowledged old handoff.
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
        assert_eq!(settled.paid, vec![old_claim.key()]);
        // The replacement finalised this coin: its completed proof verifies.
        let chain = vrpc
            .lock()
            .await
            .root_consistency_between(&new.prepared.end, &root)
            .unwrap()
            .proof;
        let proof = new.clone().complete(publication, root, chain, B).unwrap();
        assert!(proof.verify());
        let proven = WithdrawalClaim {
            handoff: CoinHandoff::Proof(Box::new(proof)),
            opening,
        };
        for claim in [proven, replacement] {
            let duplicate = bridge.submit(claim).await.unwrap();
            assert!(!duplicate.new);
            assert!(matches!(duplicate.state, ClaimState::Paid { .. }));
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
        let reopened =
            Bridge::open(config(1), vrpc, PublicationIndex::default(), Some(&dir)).unwrap();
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
                for height in 2..=a + 2 {
                    let root = vrpc.ledger().lock().unwrap().root();
                    vrpc.ingest_block(
                        height,
                        [bundle(&[sigil_anchored(90_000 + u128::from(height), root)])],
                    );
                }
                let (id, mut account) = genesis_account_at(IDSeed([5; 32]), StateRoot::genesis());
                account.state.sent = account.state.sent.append(&coin.outgoing_leaf());
                account.proof.sent_root = account.state.sent_root();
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
                    prepared: prepare_sigil(&account, 7, signed, &range, &ancestry.proof, B)
                        .unwrap(),
                    coin,
                    index: 0,
                    opening: old.opening.clone(),
                    receipt: publisher().receipt(&signed),
                };
                let vrpc = Arc::new(Mutex::new(vrpc));
                // The original policy admits and acknowledges the claim.
                let bridge =
                    Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir)).unwrap();
                assert!(bridge.submit(old_claim.clone()).await.unwrap().new);
                if mode == "expired" {
                    assert_eq!(
                        bridge.settle().await.unwrap().expired,
                        vec![old_claim.key()]
                    );
                }
                // The re-signed sigil lands: the coin is finalised.
                vrpc.lock().await.ingest_block(a + 3, [bundle(&[signed])]);
                let publication = vrpc.lock().await.inclusion(new.nullifier()).unwrap();
                let root = publication.root;
                land(&index, a + 3, root, new.nullifier());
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
                        new.clone().complete(publication, root, chain, B).unwrap(),
                    ));
                }

                // Restarted with a minimum above the coin's value.
                let mut tightened = config(1);
                tightened.policy.min_value = Value(6_000);
                assert!(matches!(
                    replacement.verify(&tightened.policy),
                    Err(ClaimError::Policy(_))
                ));
                let bridge =
                    Bridge::open(tightened, vrpc.clone(), index.clone(), Some(&dir)).unwrap();
                // Holding the key relaxes nothing but the policy.
                let mut wrong_opening = replacement.clone();
                wrong_opening.opening.salt[0] ^= 1;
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
                assert_eq!(bridge.settle().await.unwrap().paid, vec![old_claim.key()]);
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
        let bridge = Bridge::open(config(1), vrpc.clone(), index.clone(), Some(&dir)).unwrap();
        let claim = WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        };
        let acknowledged = bridge.submit(claim.clone()).await.unwrap();
        drop(bridge);
        let log_len = std::fs::metadata(dir.join(LOG_FILE)).unwrap().len();
        let mut tightened = config(1);
        tightened.policy.scripts = vec![ScriptType::P2tr];
        let bridge = Bridge::open(tightened, vrpc.clone(), index.clone(), Some(&dir)).unwrap();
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
        assert_eq!(bridge.settle().await.unwrap().paid, vec![claim.key()]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
