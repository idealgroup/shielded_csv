//! The publisher node: accepts sigils from clients, bundles them, and
//! writes the bundles to the DA layer.
//!
//! In the permissioned iteration there is exactly one publisher, and it is
//! also the validator: it owns a view of the ledger (shared with co-located
//! services), pre-checks submissions against it, and drives the node's single
//! DA scan loop via [`Publisher::commit_block`].
//!
//! Every sigil it accepts is certain to be ingested, because it controls every
//! condition ingest applies:
//!
//! - **Only its bundles count** (the ledger pins its key), so no one else can
//!   spend an accepted sigil's nullifier first or advance the ledger.
//! - **It accepts one sigil per key** while that sigil is queued or in flight.
//! - **It controls the ledger clock.** One bundle is in flight at a time, and
//!   each adds at most one ledger block, so [`Publisher::submit`] can tell how
//!   many blocks will land before a sigil's own and refuses one whose anchor
//!   would no longer be admissible by then ([`SubmitError::Backlogged`]).
//! - **It never forgets an accepted sigil.** The queue and a log of every
//!   bundle it published are written to its data directory before it answers
//!   or broadcasts ([`Publisher::persist`]).
//! - **It republishes what the DA layer lost.** A bundle in flight, or after a
//!   DA reorganisation one that had landed above the fork point, whose
//!   transactions the DA backend no longer knows is published again, byte for
//!   byte. The ledger never rolls back, and a bundle ingested a second time
//!   changes nothing.
//!
//! The flow is queue → bundle → publish: [`Publisher::submit`] queues;
//! [`Publisher::next_bundle`] signs the next bundle once the previous one has
//! been ingested; [`Publisher::flush`] (or the node's flush loop) republishes
//! whatever is missing and publishes the next bundle; ingesting a block that
//! carries the bundle in flight releases the next one.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::da::NullifierDa;
use glass_core::claim::sigil::{
    Nullifier, PublisherKey, Sigil, Signature, decode_bundle, encode_bundle,
};
use glass_core::hash::{Digest, hash_bytes};
use glass_core::ledger::{
    BlockOutcome, Cursor, Ledger, LedgerConfig, Pruned, SharedLedger, SigilStore, share,
};
use glass_core::parameters::Consensus;
use glass_core::resource::id::PublicKey;

pub mod server;

/// The most sigils a bundle holds by default: as many as always fit one DA
/// payload. A sigil costs 128 bytes in its bundle plus a 33-byte anchor group
/// header when its anchor differs from its neighbour's, so the worst case is
/// 161 bytes each.
pub const MAX_BUNDLE_SIGILS: usize = 2000;

/// The most sigils the queue holds by default. Accepted sigils enter the
/// ledger's window, which costs far more memory than the queue itself, so a
/// flood cannot be allowed to fill the queue at the rate it can submit.
pub const MAX_QUEUE_SIGILS: usize = 10_000;

/// Basename of the queue file in the publisher's data directory.
const QUEUE_FILE: &str = "queue.bin";

/// Basename of the publication log in the publisher's data directory.
const LOG_FILE: &str = "bundles.jsonl";

#[derive(Debug, Clone, Copy)]
pub struct PublisherConfig {
    /// Sigils per bundle: every bundle takes exactly
    /// `min(queue length, max_bundle_size)` from the front of the queue.
    pub max_bundle_size: usize,
    /// The most sigils the queue holds: [`Publisher::submit`] refuses with
    /// [`SubmitError::Backlogged`] once it is full. Does not count the bundle
    /// in flight.
    pub max_queue: usize,
    /// Uniqueness window `B` of the internal validator view.
    pub uniqueness_window: u32,
    /// Maximum anchor age `A` of the internal validator view, which also
    /// bounds the queue ahead of a sigil.
    pub max_anchor_age: u32,
}

/// Why a submission was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    /// The sigil's signature is invalid.
    InvalidSignature,
    /// The sigil's anchor is a root this publisher's ledger has never had:
    /// most likely a root newer than its scan, which it cannot judge yet.
    /// The client should resend once the publisher has caught up.
    UnknownAnchor,
    /// The sigil's anchor is an older root than the last `A` of this
    /// publisher's ledger, so no block will accept it.
    StaleAnchor,
    /// The nullifier is already spent for the next block.
    Spent,
    /// A different sigil under the same nullifier is queued or in flight.
    Conflict,
    /// So many bundles are ahead of this sigil's that its anchor would no
    /// longer be admissible when its bundle is ingested, or the queue is
    /// full. Resend later.
    Backlogged,
}

/// The sigils a publisher accepted that no ingested block holds yet, by
/// nullifier: see [`Publisher::unconfirmed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unconfirmed<H> {
    /// Accepted, each with its receipt, and waiting for a bundle.
    pub queued: Vec<Nullifier>,
    /// The bundle signed and not yet ingested.
    pub in_flight: Option<InFlight<H>>,
}

/// The bundle a publisher signed and no ingested block holds yet, as its
/// bytes: decoded by [`InFlight::nullifiers`], so a caller holding the
/// publisher's lock only copies them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InFlight<H> {
    /// Every transaction sent carrying it; none until it is broadcast.
    pub handles: Vec<H>,
    bytes: Vec<u8>,
}

impl<H> InFlight<H> {
    /// The nullifiers it carries; none should its bytes not decode.
    pub fn nullifiers(&self) -> Vec<Nullifier> {
        decode_bundle(&self.bytes)
            .map(|bundle| bundle.sigils.iter().map(Sigil::nullifier).collect())
            .unwrap_or_default()
    }
}

/// A bundle this publisher published, as its log records it.
struct Published<H> {
    bid: Digest,
    bytes: Vec<u8>,
    /// Every transaction that carried it.
    handles: Vec<H>,
    /// The DA heights the validator scanned a copy of it at.
    landed: Vec<u32>,
    /// Whether a block carrying it has been ingested; only the newest bundle
    /// can still be waiting.
    ingested: bool,
    /// Whether a landing is still on the best chain: cleared by a
    /// reorganisation forking below all of them, set again when a copy lands.
    on_chain: bool,
    /// Its sigils, decoded the first time a submission has to compare with
    /// them (decoding costs a signature-key parse each) and dropped once it is
    /// ingested.
    sigils: OnceLock<Vec<Sigil>>,
}

/// One line of the publication log, the only durable record of bundles.
#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event<H> {
    /// A bundle was signed: the bundle in flight until `Ingested`.
    Published { bytes: String },
    /// A transaction carrying it was sent.
    Broadcast { bid: String, handle: H },
    /// The validator scanned a copy of it at this DA height.
    Landed { bid: String, height: u32 },
    /// A block carrying it was ingested.
    Ingested { bid: String },
    /// A DA reorganisation forked the chain at this height, dropping every
    /// landing above it: a bundle with none left is disconnected until a copy
    /// lands again.
    Reorg { fork: u32 },
}

/// A publisher backed by the DA layer `D`, over any ledger shape (its
/// `is_spent` checks only need the window SMT, which every shape carries).
/// The default shape is [`Pruned`]; a node sharing one ledger across services
/// hands in e.g. an [`Archival`](glass_core::ledger::Archival) handle via
/// [`Publisher::with_ledger`].
pub struct Publisher<D: NullifierDa, S: SigilStore = Pruned> {
    config: PublisherConfig,
    da: D,
    /// The identity this publisher signs its bundles with.
    key: PublisherKey,
    /// Sigils accepted but not yet in a bundle, in acceptance order.
    queue: Vec<Sigil>,
    /// Every bundle published, oldest first.
    published: Vec<Published<D::Handle>>,
    /// Where the queue and the log are kept; `None` keeps them in memory.
    dir: Option<PathBuf>,
    /// The publisher's view of the ledger (publisher = validator in the
    /// permissioned iteration) — possibly shared with co-located services.
    validator: SharedLedger<S>,
}

impl<D: NullifierDa> Publisher<D, Pruned> {
    pub fn new(da: D, config: PublisherConfig, key: PublisherKey) -> Self {
        Self::with_ledger(
            da,
            config,
            key,
            share(Ledger::new(Self::validator_config(config))),
        )
    }

    /// A publisher whose validator, queue and publication log persist to (and
    /// reload from) `dir`, so it resumes with its accumulators, window, scan
    /// cursor, accepted sigils and bundles after a restart.
    pub fn open(
        da: D,
        config: PublisherConfig,
        key: PublisherKey,
        dir: PathBuf,
    ) -> io::Result<Self> {
        let mut publisher = Self::with_ledger(
            da,
            config,
            key,
            share(Ledger::open(Self::validator_config(config), dir.clone())?),
        );
        publisher.persist(&dir)?;
        Ok(publisher)
    }

    fn validator_config(config: PublisherConfig) -> LedgerConfig {
        LedgerConfig {
            consensus: Consensus::new(config.max_anchor_age, config.uniqueness_window),
            ..LedgerConfig::new(config.uniqueness_window)
        }
    }
}

impl<D: NullifierDa, S: SigilStore> Publisher<D, S> {
    /// A publisher over an externally owned (shared) ledger — how the node
    /// runs one ledger under several services. The caller is responsible for
    /// the ledger's window and anchor age matching `config`.
    pub fn with_ledger(
        da: D,
        config: PublisherConfig,
        key: PublisherKey,
        validator: SharedLedger<S>,
    ) -> Self {
        assert!(
            config.max_bundle_size > 0,
            "bundles must hold at least one sigil"
        );
        Self {
            config,
            da,
            key,
            queue: Vec::new(),
            published: Vec::new(),
            dir: None,
            validator,
        }
    }

    /// Keep the queue and the publication log in `dir` from now on, first
    /// loading what an earlier run left there.
    pub fn persist(&mut self, dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)?;
        match std::fs::read(dir.join(QUEUE_FILE)) {
            Ok(bytes) => {
                self.queue = glass_core::wire::decode_exact(&bytes).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "undecodable publisher queue")
                })?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let log = dir.join(LOG_FILE);
        match std::fs::read(&log) {
            Ok(bytes) => {
                let mut complete = 0;
                for line in bytes.split_inclusive(|byte| *byte == b'\n') {
                    // A crash mid-append leaves an unterminated last line;
                    // every event before it was synced, and the action it
                    // records never happened. Drop it. A line that ends in a
                    // newline was written whole, so one that does not parse
                    // is corruption.
                    if !line.ends_with(b"\n") {
                        break;
                    }
                    let event = serde_json::from_slice(line)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    self.apply(event);
                    complete += line.len();
                }
                if complete < bytes.len() {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&log)?
                        .set_len(complete as u64)?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.dir = Some(dir.to_path_buf());
        // The log notes a bundle ingested just before the ledger checkpoints
        // the block, so after a crash in between it is ahead of the ledger;
        // and a crash after the checkpoint but before the note leaves it
        // behind. The ledger decides: the newest bundle is ingested iff all
        // its nullifiers are in the window.
        if let Some(newest) = self.published.last() {
            let sigils = decode_bundle(&newest.bytes)
                .expect("the log holds this publisher's bundles")
                .sigils;
            let ledger = self.validator.lock().unwrap();
            let ingested = sigils
                .iter()
                .all(|sigil| ledger.window().is_spent(&sigil.nullifier()));
            drop(ledger);
            self.published.last_mut().expect("checked above").ingested = ingested;
        }
        // A crash between logging a bundle and rewriting the queue leaves its
        // sigils in both.
        let published: Vec<Sigil> = self
            .published
            .iter()
            .rev()
            .take(1)
            .flat_map(|p| {
                decode_bundle(&p.bytes)
                    .expect("this publisher's bundle")
                    .sigils
            })
            .collect();
        let before = self.queue.len();
        self.queue.retain(|sigil| !published.contains(sigil));
        if self.queue.len() != before {
            self.save_queue();
        }
        Ok(())
    }

    /// Apply a log event to the in-memory record.
    fn apply(&mut self, event: Event<D::Handle>) {
        fn find<'a, H>(
            published: &'a mut [Published<H>],
            bid: &str,
        ) -> Option<&'a mut Published<H>> {
            let bid = hex::decode(bid).ok()?;
            published.iter_mut().rev().find(|p| p.bid[..] == bid[..])
        }
        match event {
            Event::Published { bytes } => {
                let bytes = hex::decode(bytes).expect("the log holds hex bundles");
                self.published.push(Published {
                    bid: hash_bytes(&bytes),
                    bytes,
                    handles: Vec::new(),
                    landed: Vec::new(),
                    ingested: false,
                    on_chain: true,
                    sigils: OnceLock::new(),
                });
            }
            Event::Broadcast { bid, handle } => {
                if let Some(p) = find(&mut self.published, &bid) {
                    p.handles.push(handle);
                }
            }
            Event::Landed { bid, height } => {
                if let Some(p) = find(&mut self.published, &bid) {
                    p.landed.push(height);
                    p.on_chain = true;
                }
            }
            Event::Ingested { bid } => {
                if let Some(p) = find(&mut self.published, &bid) {
                    p.ingested = true;
                    p.sigils.take();
                }
            }
            Event::Reorg { fork } => {
                for p in &mut self.published {
                    if p.landed.iter().any(|height| *height > fork) {
                        p.landed.retain(|height| *height <= fork);
                        p.on_chain = !p.landed.is_empty();
                    }
                }
            }
        }
    }

    /// Record `event`: append it to the log and sync, then apply it.
    fn record(&mut self, event: Event<D::Handle>) {
        if let Some(dir) = &self.dir {
            let mut line = serde_json::to_string(&event).expect("log events serialise");
            line.push('\n');
            let path = dir.join(LOG_FILE);
            let created = !path.exists();
            let written = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut file| {
                    file.write_all(line.as_bytes())?;
                    file.sync_all()
                })
                .and_then(|()| if created { sync_dir(dir) } else { Ok(()) });
            if let Err(e) = written {
                fatal("writing the publication log", e);
            }
        }
        self.apply(event);
    }

    /// Replace the queue file: write a temporary file, sync it, rename it
    /// over the old one, and sync the directory so the rename survives a
    /// crash.
    fn save_queue(&self) {
        let Some(dir) = &self.dir else {
            return;
        };
        let tmp = dir.join(format!("{QUEUE_FILE}.tmp"));
        let written = std::fs::File::create(&tmp)
            .and_then(|mut file| {
                file.write_all(&glass_core::wire::encode(&self.queue))?;
                file.sync_all()
            })
            .and_then(|()| std::fs::rename(&tmp, dir.join(QUEUE_FILE)))
            .and_then(|()| sync_dir(dir));
        if let Err(e) = written {
            fatal("writing the publisher queue", e);
        }
    }

    /// This publisher's identity — what its bundles are signed by and what
    /// ingest attributes its sigils to.
    pub fn publisher_pubkey(&self) -> PublicKey {
        self.key.public()
    }

    /// The validator's resume cursor (last ingested block), or `None` if it has
    /// ingested nothing yet.
    pub fn cursor(&self) -> Option<Cursor> {
        self.validator.lock().unwrap().cursor()
    }

    pub fn config(&self) -> &PublisherConfig {
        &self.config
    }

    /// The shared handle to the internal ledger view.
    pub fn validator(&self) -> &SharedLedger<S> {
        &self.validator
    }

    /// Number of sigils waiting for a bundle.
    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// The sigils accepted and not yet ingested: those queued for a bundle,
    /// and the bundle in flight with the transactions that carried it.
    pub fn unconfirmed(&self) -> Unconfirmed<D::Handle> {
        Unconfirmed {
            queued: self.queue.iter().map(Sigil::nullifier).collect(),
            in_flight: self.in_flight().map(|p| InFlight {
                handles: p.handles.clone(),
                bytes: p.bytes.clone(),
            }),
        }
    }

    /// The bytes of a bundle this publisher published, found by the DA
    /// handle of a transaction sent carrying it.
    pub fn bundle_carried_by(&self, carried: impl Fn(&D::Handle) -> bool) -> Option<Vec<u8>> {
        self.published
            .iter()
            .rev()
            .find(|p| p.handles.iter().any(&carried))
            .map(|p| p.bytes.clone())
    }

    /// The bundle published and not yet ingested, if any.
    fn in_flight(&self) -> Option<&Published<D::Handle>> {
        self.published.last().filter(|p| !p.ingested)
    }

    fn in_flight_sigils(&self) -> &[Sigil] {
        self.in_flight().map_or(&[], |p| {
            p.sigils.get_or_init(|| {
                decode_bundle(&p.bytes)
                    .expect("the log holds this publisher's bundles")
                    .sigils
            })
        })
    }

    /// Accept a client's sigil into the publication queue, durably, so that
    /// it is certain to be ingested — see the module documentation for why —
    /// and return the receipt promising so
    /// ([`receipt_message`](glass_core::claim::sigil::receipt_message)).
    ///
    /// Uniqueness is enforced from the publisher's own consensus view, not
    /// from a client-supplied proof: in the real protocol the nullifier's
    /// uniqueness is proven inside the client PCD, so nothing about it is
    /// transported alongside the sigil. The same sigil submitted again is
    /// accepted again, unchanged.
    pub fn submit(&mut self, sigil: Sigil) -> Result<Signature, SubmitError> {
        if !sigil.verify(&sigil.sig) {
            return Err(SubmitError::InvalidSignature);
        }
        let nullifier = sigil.nullifier();
        if let Some(held) = self
            .queue
            .iter()
            .chain(self.in_flight_sigils())
            .find(|held| held.nullifier() == nullifier)
        {
            return if *held == sigil {
                Ok(self.key.receipt(&sigil))
            } else {
                Err(SubmitError::Conflict)
            };
        }
        let validator = self.validator.lock().unwrap();
        // A root this ledger has never had cannot be judged: the block that
        // produced it may simply not have been scanned here yet.
        let Some(anchor) = validator.history_leaf_count_of(&sigil.anchor) else {
            return Err(SubmitError::UnknownAnchor);
        };
        // Refused up front rather than at ingest: a stale-anchored sigil
        // would occupy a DA slot only to be dropped by every node, and its
        // wallet would wait on a publication that never comes.
        if !validator.anchor_is_fresh(&sigil.anchor) {
            return Err(SubmitError::StaleAnchor);
        }
        if validator.nullifier_is_spent(&nullifier) {
            return Err(SubmitError::Spent);
        }
        // The bundles ingested before this sigil's: the one in flight, then
        // one per full `max_bundle_size` of the queue ahead of it. Each adds
        // at most one ledger block, and nothing else adds any, so the anchor
        // must stay among the last `A` roots that many blocks on.
        let ahead = u64::from(self.in_flight().is_some())
            + (self.queue.len() / self.config.max_bundle_size) as u64;
        let age = validator.history_leaf_count() - anchor;
        if ahead + age > u64::from(self.config.max_anchor_age) - 1
            || self.queue.len() >= self.config.max_queue
        {
            return Err(SubmitError::Backlogged);
        }
        drop(validator);
        self.queue.push(sigil);
        self.save_queue();
        Ok(self.key.receipt(&sigil))
    }

    /// Republish whatever the DA layer lost, then publish the next bundle if
    /// none is in flight, returning one DA handle per transaction sent.
    ///
    /// Holds `&mut self` across the DA calls; the node's flush loop drives
    /// [`Self::watched`], [`known`], [`Self::broadcast`] and
    /// [`Self::next_bundle`] itself, releasing the publisher between them.
    pub async fn flush(&mut self) -> Result<Vec<D::Handle>, D::Error> {
        let mut sent = Vec::new();
        for (bid, bytes, handles) in self.watched() {
            if !known(&self.da, &handles).await? {
                let handle = self.da.publish(&bytes).await?;
                self.broadcast(bid, handle.clone());
                sent.push(handle);
            }
        }
        if let Some((bid, bytes)) = self.next_bundle() {
            let handle = self.da.publish(&bytes).await?;
            self.broadcast(bid, handle.clone());
            sent.push(handle);
        }
        Ok(sent)
    }

    /// The bundles to look for on the DA layer, oldest first, as (bid,
    /// bytes, handles): the bundle in flight, and every bundle a DA
    /// reorganisation disconnected until a copy of it lands again. Any of them
    /// the backend no longer knows is published again.
    pub fn watched(&self) -> Vec<(Digest, Vec<u8>, Vec<D::Handle>)> {
        self.published
            .iter()
            .filter(|p| !p.ingested || !p.on_chain)
            .map(|p| (p.bid, p.bytes.clone(), p.handles.clone()))
            .collect()
    }

    /// A DA reorganisation forked the chain at `fork`: every bundle with no
    /// landing left at or below it is watched until a copy lands again. Logged, so a
    /// restart does not forget it; the scan loop calls this before it rewinds
    /// its own checkpoint.
    pub fn reorganised(&mut self, fork: u32) {
        self.record(Event::Reorg { fork });
    }

    /// Record that a transaction carrying bundle `bid` was sent.
    pub fn broadcast(&mut self, bid: Digest, handle: D::Handle) {
        self.record(Event::Broadcast {
            bid: hex::encode(bid),
            handle,
        });
    }

    /// Sign the next bundle — exactly `min(queue length, max_bundle_size)`
    /// sigils from the front of the queue — and log it before it is
    /// published, returning its bid and bytes. `None` while the previous
    /// bundle is not yet ingested, or when the queue is empty.
    pub fn next_bundle(&mut self) -> Option<(Digest, Vec<u8>)> {
        if self.in_flight().is_some() || self.queue.is_empty() {
            return None;
        }
        let take = self.queue.len().min(self.config.max_bundle_size);
        let bundle = self.key.sign(self.queue[..take].to_vec());
        let bytes = encode_bundle(&bundle);
        self.record(Event::Published {
            bytes: hex::encode(&bytes),
        });
        self.queue.drain(..take);
        self.save_queue();
        Some((hash_bytes(&bytes), bytes))
    }

    /// Feed a scanned DA block to the internal validator and prune queued
    /// sigils whose nullifier is now spent on-chain. Pure in-memory core; use
    /// [`Publisher::commit_block`] to also persist a disk-backed validator.
    pub fn ingest_block(
        &mut self,
        height: u32,
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> BlockOutcome {
        let payloads: Vec<_> = payloads.into_iter().collect();
        self.note_landings(height, &payloads);
        self.validator
            .lock()
            .unwrap()
            .ingest_block(height, payloads)
    }

    /// Like [`Publisher::ingest_block`], but records the block hash and
    /// checkpoints the validator to disk (a no-op for an in-memory validator).
    /// Services driving a scan loop should use this. The publication log
    /// notes the block's copies of this publisher's bundles first: a crash
    /// before the checkpoint re-ingests the block, which changes nothing.
    pub fn commit_block(
        &mut self,
        height: u32,
        block_hash: [u8; 32],
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> io::Result<BlockOutcome> {
        let payloads: Vec<_> = payloads.into_iter().collect();
        self.note_landings(height, &payloads);
        self.validator
            .lock()
            .unwrap()
            .commit_block(height, block_hash, payloads)
    }

    /// Log every payload that is a copy of one of this publisher's bundles
    /// as landed at `height`, and the bundle in flight as ingested once a
    /// copy of it is scanned — matched by its bytes, since a republished
    /// copy travels in another transaction and a re-landed one is accepted
    /// with nothing new.
    fn note_landings(&mut self, height: u32, payloads: &[impl AsRef<[u8]>]) {
        for payload in payloads {
            let bid = hash_bytes(payload.as_ref());
            let Some(position) = self.published.iter().rposition(|p| p.bid == bid) else {
                continue;
            };
            self.record(Event::Landed {
                bid: hex::encode(bid),
                height,
            });
            if !self.published[position].ingested {
                self.record(Event::Ingested {
                    bid: hex::encode(bid),
                });
            }
        }
    }
}

/// Stop the node: a publisher that cannot record what it accepted or
/// published cannot keep its promises, and answering on would hand out
/// promises that are not on disk.
fn fatal(what: &str, e: io::Error) -> ! {
    eprintln!("fatal: {what}: {e}");
    std::process::exit(1)
}

/// Sync a directory, so a file created or renamed in it survives a crash.
/// Unix only; elsewhere a directory cannot be opened as a file.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Whether the DA backend still knows any of `handles`.
pub async fn known<D: NullifierDa>(da: &D, handles: &[D::Handle]) -> Result<bool, D::Error> {
    for handle in handles {
        if da.known(handle).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::da::memory::MemoryDa;
    use glass_core::claim::sigil::AccountStateCommitment;
    use glass_core::ledger::StateRoot;
    use glass_core::parameters::MAX_ANCHOR_AGE;
    use glass_core::resource::id::IDSeed;
    use glass_core::testing::{bundle, sigil};

    fn config(max_bundle_size: usize) -> PublisherConfig {
        PublisherConfig {
            max_bundle_size,
            max_queue: 10_000,
            uniqueness_window: 200,
            max_anchor_age: MAX_ANCHOR_AGE,
        }
    }

    fn publisher(max_bundle_size: usize) -> Publisher<MemoryDa> {
        Publisher::new(
            MemoryDa::default(),
            config(max_bundle_size),
            glass_core::testing::test_publisher(),
        )
    }

    /// The sigil [`sigil`] would make for `i`, but over another commitment:
    /// a different sigil under the same nullifier.
    fn other_sigil(i: u128) -> Sigil {
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&i.to_le_bytes());
        IDSeed(bytes)
            .genesis_privkey(&glass_core::hash::ZERO_DIGEST)
            .sign_account_state(
                &AccountStateCommitment::dummy(i + 1_000_000),
                StateRoot::genesis().digest(),
            )
    }

    /// Scan the block at `height` back into the publisher, as the node's
    /// scan loop would.
    fn scan(publisher: &mut Publisher<MemoryDa>, height: u32) -> BlockOutcome {
        let payloads = publisher
            .da
            .payloads(height)
            .expect("a block at that height");
        publisher.ingest_block(height, payloads)
    }

    fn root(publisher: &Publisher<MemoryDa>) -> StateRoot {
        publisher.validator().lock().unwrap().root()
    }

    /// A root the publisher's ledger has never had is neither fresh nor
    /// stale: the publisher may be behind the block that produced it, so the
    /// answer is to resend later, not to re-sign.
    #[test]
    fn submit_defers_an_anchor_it_has_not_seen() {
        let mut publisher = publisher(8);
        let unseen = glass_core::testing::sigil_anchored(9, StateRoot([7u8; 32]));
        assert_eq!(publisher.submit(unseen), Err(SubmitError::UnknownAnchor));
        // A root the ledger has had is judged on freshness instead: the
        // genesis root is fresh on a new ledger.
        assert!(publisher.submit(sigil(9)).is_ok());
    }

    /// A sigil whose anchor has aged past `A` roots is refused at submit,
    /// the same rule ingest would apply to it.
    #[test]
    fn submit_rejects_a_stale_anchor() {
        let mut publisher = publisher(8);
        let mut anchor = StateRoot::genesis();
        for i in 1..=u128::from(MAX_ANCHOR_AGE) {
            let filler = glass_core::testing::sigil_anchored(1_000 + i, anchor);
            publisher.ingest_block(i as u32, [bundle(&[filler])]);
            anchor = root(&publisher);
        }
        assert_eq!(publisher.submit(sigil(7)), Err(SubmitError::StaleAnchor));
        let fresh = glass_core::testing::sigil_anchored(7, anchor);
        assert!(publisher.submit(fresh).is_ok());
    }

    /// One sigil per key: the same sigil again is accepted again, unchanged;
    /// a different sigil under its nullifier is refused while it is queued
    /// and while it is in flight.
    #[tokio::test]
    async fn submit_holds_one_sigil_per_key() {
        let mut publisher = publisher(8);
        let receipt = publisher.submit(sigil(1)).unwrap();
        assert!(glass_core::claim::sigil::verify_receipt(
            &publisher.publisher_pubkey(),
            &sigil(1),
            &receipt
        ));
        assert_eq!(publisher.submit(sigil(1)), Ok(receipt));
        assert_eq!(publisher.pending(), 1);
        assert_eq!(publisher.submit(other_sigil(1)), Err(SubmitError::Conflict));

        publisher.flush().await.unwrap();
        assert_eq!(publisher.pending(), 0);
        assert!(publisher.submit(sigil(1)).is_ok());
        assert_eq!(publisher.pending(), 0, "already in flight");
        assert_eq!(publisher.submit(other_sigil(1)), Err(SubmitError::Conflict));

        scan(&mut publisher, 0);
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::Spent));
    }

    /// What the explorer shows as unconfirmed: queued sigils, then the
    /// bundle in flight with its transaction, then nothing once ingested.
    #[tokio::test]
    async fn unconfirmed_follows_a_sigil_to_its_block() {
        let mut publisher = publisher(8);
        publisher.submit(sigil(1)).unwrap();
        let unconfirmed = publisher.unconfirmed();
        assert_eq!(unconfirmed.queued, vec![sigil(1).nullifier()]);
        assert!(unconfirmed.in_flight.is_none());

        let sent = publisher.flush().await.unwrap();
        let unconfirmed = publisher.unconfirmed();
        assert!(unconfirmed.queued.is_empty());
        let in_flight = unconfirmed.in_flight.unwrap();
        assert_eq!(in_flight.nullifiers(), vec![sigil(1).nullifier()]);
        assert_eq!(in_flight.handles, sent);
        // The explorer reads the annex a transaction carried from the log.
        let bytes = publisher.bundle_carried_by(|h| *h == sent[0]).unwrap();
        assert_eq!(decode_bundle(&bytes).unwrap().sigils, vec![sigil(1)]);
        assert!(publisher.bundle_carried_by(|_| false).is_none());

        scan(&mut publisher, 0);
        assert_eq!(
            publisher.unconfirmed(),
            Unconfirmed {
                queued: vec![],
                in_flight: None
            }
        );
    }

    /// A sigil is refused before it is accepted when so many bundles would
    /// land ahead of its own that its anchor would no longer be admissible.
    #[tokio::test]
    async fn submit_refuses_what_could_not_land_in_time() {
        let mut publisher = publisher(1);
        // The anchor is the genesis root, age 0: at most `A − 1` bundles may
        // land before this sigil's own, so with one sigil per bundle the
        // queue holds `A` of them.
        for i in 0..u128::from(MAX_ANCHOR_AGE) {
            assert!(publisher.submit(sigil(i)).is_ok());
        }
        assert_eq!(publisher.submit(sigil(500)), Err(SubmitError::Backlogged));

        // One bundle out of the queue and in flight still counts as ahead.
        publisher.flush().await.unwrap();
        assert_eq!(publisher.submit(sigil(500)), Err(SubmitError::Backlogged));
        // Once it lands the ledger is one block on and the anchor one older:
        // the bound is the same.
        scan(&mut publisher, 0);
        assert_eq!(publisher.submit(sigil(500)), Err(SubmitError::Backlogged));
    }

    /// A full queue refuses further sigils, but still answers one it holds.
    #[test]
    fn submit_refuses_a_full_queue() {
        let mut publisher = Publisher::new(
            MemoryDa::default(),
            PublisherConfig {
                max_queue: 3,
                ..config(8)
            },
            glass_core::testing::test_publisher(),
        );
        for i in 0..3 {
            assert!(publisher.submit(sigil(i)).is_ok());
        }
        assert_eq!(publisher.submit(sigil(3)), Err(SubmitError::Backlogged));
        assert!(publisher.submit(sigil(0)).is_ok());
        assert_eq!(publisher.pending(), 3);
    }

    /// One bundle is in flight at a time, of exactly `min(queue,
    /// max_bundle_size)` sigils, and the next follows once a block carrying
    /// it has been ingested.
    #[tokio::test]
    async fn one_bundle_is_in_flight_at_a_time() {
        let mut publisher = publisher(2);
        for i in 1..=5 {
            publisher.submit(sigil(i)).unwrap();
        }
        assert_eq!(publisher.flush().await.unwrap().len(), 1);
        assert_eq!(publisher.pending(), 3);
        assert!(publisher.flush().await.unwrap().is_empty());

        let outcome = scan(&mut publisher, 0);
        assert_eq!((outcome.accepted, outcome.rejected), (2, 0));
        publisher.flush().await.unwrap();
        scan(&mut publisher, 1);
        publisher.flush().await.unwrap();
        let outcome = scan(&mut publisher, 2);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));
        assert_eq!(publisher.pending(), 0);
        assert!(publisher.flush().await.unwrap().is_empty());
    }

    /// A bundle in flight that the DA layer loses is published again, byte
    /// for byte.
    #[tokio::test]
    async fn a_lost_bundle_in_flight_is_published_again() {
        let mut publisher = publisher(8);
        publisher.da.mine(vec![]);
        publisher.submit(sigil(1)).unwrap();
        let sent = publisher.flush().await.unwrap();
        let bytes = publisher.da.payloads(sent[0].height).unwrap();

        publisher.da.reorg(0);
        let again = publisher.flush().await.unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(publisher.da.payloads(again[0].height).unwrap(), bytes);
        let outcome = scan(&mut publisher, again[0].height);
        assert_eq!(outcome.accepted, 1);
    }

    /// After a reorganisation, a bundle that had landed above the fork point
    /// and is gone from the chain is published again; ingesting it a second
    /// time changes nothing.
    #[tokio::test]
    async fn a_reorg_republishes_what_it_disconnected() {
        let mut publisher = publisher(8);
        publisher.da.mine(vec![]);
        publisher.submit(sigil(1)).unwrap();
        let sent = publisher.flush().await.unwrap();
        let bytes = publisher.da.payloads(sent[0].height).unwrap();
        scan(&mut publisher, sent[0].height);
        let after = root(&publisher);
        assert!(publisher.flush().await.unwrap().is_empty());

        publisher.da.reorg(0);
        publisher.da.mine(vec![]);
        publisher.reorganised(0);
        let again = publisher.flush().await.unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(publisher.da.payloads(again[0].height).unwrap(), bytes);
        let outcome = scan(&mut publisher, again[0].height);
        assert_eq!(outcome.accepted, 0);
        assert_eq!(root(&publisher), after);
        assert!(publisher.flush().await.unwrap().is_empty());
    }

    /// The queue and the publication log outlive the process: a reopened
    /// publisher still holds its queued sigils and knows its bundle in flight.
    #[tokio::test]
    async fn the_queue_and_log_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("glass-publisher-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = glass_core::testing::test_publisher;
        {
            let mut publisher = Publisher::open(da.clone(), config(2), key(), dir.clone()).unwrap();
            for i in 1..=3 {
                publisher.submit(sigil(i)).unwrap();
            }
            publisher.flush().await.unwrap();
        }
        let mut publisher = Publisher::open(da.clone(), config(2), key(), dir.clone()).unwrap();
        assert_eq!(publisher.pending(), 1);
        assert_eq!(publisher.submit(other_sigil(1)), Err(SubmitError::Conflict));
        assert!(
            publisher.flush().await.unwrap().is_empty(),
            "still in flight"
        );
        scan(&mut publisher, 0);
        assert_eq!(publisher.flush().await.unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The bound refuses exactly what could not land in time: every one of
    /// the `A` sigils it accepts behind a full queue is ingested.
    #[tokio::test]
    async fn every_sigil_the_bound_accepts_lands() {
        let mut publisher = publisher(1);
        for i in 0..u128::from(MAX_ANCHOR_AGE) {
            publisher.submit(sigil(i)).unwrap();
        }
        for height in 0..MAX_ANCHOR_AGE {
            assert_eq!(publisher.flush().await.unwrap().len(), 1);
            let outcome = scan(&mut publisher, height);
            assert_eq!(
                (outcome.accepted, outcome.rejected),
                (1, 0),
                "block {height}"
            );
        }
        assert_eq!(publisher.pending(), 0);
    }

    /// A bundle a reorganisation disconnected stays watched until a copy
    /// lands again: a copy pending in the mempool is left alone, and if that
    /// copy is dropped later the bundle is still published again.
    #[tokio::test]
    async fn a_disconnected_bundle_is_watched_until_it_lands_again() {
        let mut publisher = publisher(8);
        publisher.da.mine(vec![]);
        publisher.submit(sigil(1)).unwrap();
        let sent = publisher.flush().await.unwrap();
        scan(&mut publisher, sent[0].height);

        publisher.da.reorg(0);
        publisher.reorganised(0);
        let again = publisher.flush().await.unwrap();
        assert_eq!(again.len(), 1);
        // That copy is disconnected too before anyone scans it.
        publisher.da.reorg(0);
        let third = publisher.flush().await.unwrap();
        assert_eq!(third.len(), 1, "still watched");
        scan(&mut publisher, third[0].height);
        assert!(publisher.flush().await.unwrap().is_empty());
    }

    /// A reorganisation drops only the landings above its fork: a bundle that
    /// landed above it, was disconnected, and landed again below a later fork
    /// is on the chain, and a restart replaying the log agrees.
    #[tokio::test]
    async fn a_landing_below_a_later_fork_keeps_the_bundle_on_chain() {
        let dir =
            std::env::temp_dir().join(format!("glass-publisher-forks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = glass_core::testing::test_publisher;
        {
            let mut publisher = Publisher::open(da.clone(), config(8), key(), dir.clone()).unwrap();
            for _ in 0..6 {
                publisher.da.mine(vec![]);
            }
            publisher.submit(sigil(1)).unwrap();
            let sent = publisher.flush().await.unwrap();
            assert_eq!(sent[0].height, 6);
            let payloads = publisher.da.payloads(6).unwrap();
            publisher.commit_block(6, [6; 32], payloads).unwrap();

            // Landed at 6, disconnected, landed again at 2.
            publisher.da.reorg(1);
            publisher.reorganised(1);
            let again = publisher.flush().await.unwrap();
            assert_eq!(again[0].height, 2);
            let payloads = publisher.da.payloads(2).unwrap();
            publisher.commit_block(2, [2; 32], payloads).unwrap();
            assert!(publisher.watched().is_empty());

            // A fork above the surviving landing leaves the bundle alone.
            for _ in 0..4 {
                publisher.da.mine(vec![]);
            }
            publisher.da.reorg(3);
            publisher.reorganised(3);
            assert!(publisher.watched().is_empty());
            assert!(publisher.flush().await.unwrap().is_empty());
        }
        let publisher = Publisher::open(da, config(8), key(), dir.clone()).unwrap();
        assert!(publisher.watched().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The log and the ledger checkpoint are written one after the other; a
    /// restart between them follows the ledger. A bundle the log calls
    /// ingested but the ledger lacks is still in flight, and a bundle's
    /// sigils left in the queue file by a crash before it was rewritten are
    /// dropped.
    #[tokio::test]
    async fn a_restart_follows_the_ledger_and_trims_the_queue() {
        let dir =
            std::env::temp_dir().join(format!("glass-publisher-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = glass_core::testing::test_publisher;
        {
            let mut publisher = Publisher::open(da.clone(), config(2), key(), dir.clone()).unwrap();
            for i in 1..=3 {
                publisher.submit(sigil(i)).unwrap();
            }
            let queue = std::fs::read(dir.join(QUEUE_FILE)).unwrap();
            publisher.flush().await.unwrap();
            // The bundle is noted as landed and ingested, but the ledger
            // never checkpoints it; and the queue file is the one from before
            // the bundle was taken out of it.
            publisher.note_landings(0, &da.payloads(0).unwrap());
            std::fs::write(dir.join(QUEUE_FILE), queue).unwrap();
        }
        let mut publisher = Publisher::open(da.clone(), config(2), key(), dir.clone()).unwrap();
        assert_eq!(
            publisher.pending(),
            1,
            "the bundle's sigils are not queued again"
        );
        assert!(
            publisher.flush().await.unwrap().is_empty(),
            "still in flight"
        );
        let outcome = publisher
            .commit_block(0, [1u8; 32], da.payloads(0).unwrap())
            .unwrap();
        assert_eq!(outcome.accepted, 2);
        assert_eq!(publisher.flush().await.unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A crash mid-append leaves a partial last line in the log; the
    /// publisher drops it and opens.
    #[tokio::test]
    async fn a_torn_last_log_line_is_dropped() {
        let dir = std::env::temp_dir().join(format!("glass-publisher-torn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = glass_core::testing::test_publisher;
        {
            let mut publisher = Publisher::open(da.clone(), config(2), key(), dir.clone()).unwrap();
            publisher.submit(sigil(1)).unwrap();
            publisher.flush().await.unwrap();
        }
        let log = dir.join(LOG_FILE);
        let mut bytes = std::fs::read(&log).unwrap();
        let intact = bytes.len();
        bytes.extend_from_slice(br#"{"event":"landed","bid":"ab"#);
        std::fs::write(&log, bytes).unwrap();

        let mut publisher = Publisher::open(da.clone(), config(2), key(), dir.clone()).unwrap();
        assert_eq!(std::fs::metadata(&log).unwrap().len(), intact as u64);
        assert!(
            publisher.flush().await.unwrap().is_empty(),
            "the bundle is still in flight"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A complete last line that does not parse is corruption, not a torn
    /// write, and is reported rather than truncated.
    #[tokio::test]
    async fn a_corrupt_terminated_last_log_line_is_an_error() {
        let dir =
            std::env::temp_dir().join(format!("glass-publisher-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = glass_core::testing::test_publisher;
        {
            let mut publisher = Publisher::open(da.clone(), config(2), key(), dir.clone()).unwrap();
            publisher.submit(sigil(1)).unwrap();
            publisher.flush().await.unwrap();
        }
        let log = dir.join(LOG_FILE);
        let mut bytes = std::fs::read(&log).unwrap();
        bytes.extend_from_slice(b"{\"event\":\"landed\",\"bid\":\"ab\n");
        std::fs::write(&log, &bytes).unwrap();

        let Err(e) = Publisher::open(da, config(2), key(), dir.clone()) else {
            panic!("a corrupt log opened");
        };
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read(&log).unwrap(), bytes, "left as found");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ignored network tests against Mutinynet. They share the DA-layer test
    /// wallet (see [`crate::da::annex::test_support`]); fund the address
    /// printed by `print_publisher_address` via
    /// <https://faucet.mutinynet.com/>.
    mod mutinynet {
        use std::collections::HashSet;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        use super::*;
        use crate::da::NullifierScanner;
        use crate::da::annex::test_support::shared_da;
        use glass_core::ledger::accumulator::{Accumulator, NonInclusionAccumulator};
        use glass_core::ledger::smt::{SmtAccumulator, key_of};

        /// Print the shared test wallet's funding address.
        ///
        /// Run with
        /// `cargo test print_publisher_address -- --ignored --nocapture`.
        #[test]
        #[ignore]
        fn print_publisher_address() {
            println!("Publisher address: {}", shared_da().address());
        }

        /// Full publisher round-trip against Mutinynet: submit three
        /// sigils, flush them as one annex bundle, then scan the chain and feed our own publications
        /// back through the internal validator until both bundles confirm.
        ///
        /// `#[ignore]` — needs network access and a funded wallet. If it
        /// fails with `InsufficientFunds`, fund the printed address from
        /// <https://faucet.mutinynet.com/> and re-run:
        ///
        /// `cargo test publisher_flush_and_ingest_mutinynet -- --ignored --nocapture`
        ///
        /// Takes ~1-2 Mutinynet blocks (~30-60s).
        #[tokio::test]
        #[ignore]
        async fn publisher_flush_and_ingest_mutinynet() {
            let da = shared_da();
            println!(
                "Publisher address: {} (fund via https://faucet.mutinynet.com/ on InsufficientFunds)",
                da.address()
            );

            // Several Mutinynet blocks (~30s each), so the test fails fast
            // instead of hanging if the chain stalls.
            const TEST_TIMEOUT: Duration = Duration::from_secs(300);

            // Unique seeds per run so repeated runs spend fresh nullifiers.
            let base = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos();
            let sigils: Vec<Sigil> = (0..3).map(|i| sigil(base + i as u128)).collect();

            let mut publisher = tokio::time::timeout(TEST_TIMEOUT, async {
                let start_tip = da.backend().tip_height().await.expect("tip height");

                let mut publisher = Publisher::new(
                    da,
                    PublisherConfig {
                        max_bundle_size: 3,
                        max_queue: 10_000,
                        uniqueness_window: 200,
                        max_anchor_age: MAX_ANCHOR_AGE,
                    },
                    glass_core::testing::test_publisher(),
                );
                for sigil in &sigils {
                    publisher.submit(*sigil).expect("submit");
                }
                assert_eq!(publisher.pending(), 3);

                let handles = publisher
                    .flush()
                    .await
                    .expect("flush (fund the address above if this is InsufficientFunds)");
                assert_eq!(
                    handles.len(),
                    1,
                    "3 sigils at bundle size 3 → one publication"
                );
                assert_eq!(publisher.pending(), 0);
                for handle in &handles {
                    println!("published bundle: https://mutinynet.com/tx/{}", handle.0);
                }

                // Scan our publications back, as any full node would, and feed
                // them to the internal validator until both bundles are seen.
                let mut waiting: HashSet<_> = handles.iter().map(|h| h.0).collect();
                let mut scanner = da.scanner(start_tip + 1);
                while !waiting.is_empty() {
                    let block = scanner.next_block().await.expect("scan");
                    for publication in &block.publications {
                        waiting.remove(&publication.handle.0);
                    }
                    let payloads: Vec<Vec<u8>> = block
                        .publications
                        .iter()
                        .map(|publication| publication.data.clone())
                        .collect();
                    let outcome = publisher.ingest_block(block.height, payloads);
                    println!(
                        "block {}: accepted {}, rejected {}",
                        block.height, outcome.accepted, outcome.rejected
                    );
                }
                publisher
            })
            .await
            .expect("bundles did not confirm within the timeout");

            // Every published nullifier is now spent within the window.
            for sigil in &sigils {
                assert_eq!(
                    publisher.submit(*sigil),
                    Err(SubmitError::Spent),
                    "confirmed nullifier must be spent in the window"
                );
            }

            // The scanned publications landed in the window SMT: each
            // nullifier's non-inclusion proof must fail against the live SMT
            // root, which the signed root's tip history leaf commits to.
            let validator = publisher.validator().lock().unwrap();
            let (window, root) = (validator.window(), validator.root());
            assert_ne!(root.digest(), glass_core::hash::ZERO_DIGEST);
            let non_inclusion_root = window.smt().get_root();
            for sigil in &sigils {
                let key = key_of(&sigil.nullifier().0);
                let proof = window.smt().get_non_inclusion_proof(&key);
                assert!(
                    !SmtAccumulator::verify_non_inclusion(&non_inclusion_root, &key, &proof),
                    "spent nullifier must not have a valid non-inclusion proof"
                );
            }

            // A nullifier we never published still proves non-inclusion
            // against the same on-chain-derived root.
            let unseen = sigil(base + 999).nullifier();
            let key = key_of(&unseen.0);
            let proof = window.smt().get_non_inclusion_proof(&key);
            assert!(
                SmtAccumulator::verify_non_inclusion(&non_inclusion_root, &key, &proof),
                "unseen nullifier must prove non-inclusion"
            );
        }
    }
}
