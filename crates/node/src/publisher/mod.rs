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
//! - **It admits each pair `(d, t)` once.** Distinct pairs under one key are
//!   each admitted, as consensus accepts each; an exact repeat of a held or
//!   landed pair is answered, never queued again ([`Publisher::submit`]).
//! - **It bounds the ledger clock.** Each L1 bundle can advance the ledger
//!   once. Admission counts the outstanding bundles that can still add a
//!   block and the queued bundles ahead of a sigil. Publication also checks that a later bundle landing
//!   first would leave every outstanding receipt's anchor admissible.
//! - **It never forgets an accepted sigil.** The queue and a log of every
//!   bundle it published are written to its data directory before it answers
//!   or broadcasts ([`Publisher::persist`]).
//! - **It republishes what the DA layer lost.** A bundle in flight, or after a
//!   DA reorganisation one that had landed above the fork point, whose
//!   transactions the DA backend no longer knows is published again, byte for
//!   byte. The ledger never rolls back, and a bundle ingested a second time
//!   changes nothing.
//!
//! # Validator sequencing
//!
//! Under [`Sequencing::Validator`] the node's validator is the sequencer
//! and the publisher both: there is no publisher key of its own, and the
//! ledger leaves attribute every sigil to the validator's key. The publisher
//! service runs the validator's side. It admits sigils as above but answers
//! with the validator's receipt ([`ValidatorKey::receipt`]).
//! [`Publisher::sequence`], run every minimum block time, orders the queue
//! into the next ledger block and signs the block, so every co-located
//! service serves it at once. The block is logged in full before the ledger
//! checkpoints it, so a crash in between replays it on restart. Flushing then
//! posts consecutive blocks in as many size-limited batches as needed.
//!
//! In either mode, a flush retries missing payloads and logs and sends each
//! fresh payload separately. Each landing updates the matching publication.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, BufRead, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::da::{FeeScope, NullifierDa};
use shielded_csv_core::claim::sigil::{
    AnchorRoots, Bundle, Nullifier, PublishedSigil, PublisherId, PublisherKey, Receipt, Sigil,
    decode_bundle, encode_bundle,
};
use shielded_csv_core::hash::{Digest, Untagged, hash};
use shielded_csv_core::ledger::batch::{Batch, CarriedBlock, L2Block};
use shielded_csv_core::ledger::{
    BlockOutcome, Cursor, Ledger, LedgerConfig, Pruned, SharedLedger, SigilStore, StateRoot, share,
    sigil_log::SigilRecord,
};
use shielded_csv_core::parameters::Consensus;
use shielded_csv_core::parameters::Sequencing;
use shielded_csv_core::validator::ValidatorKey;

mod index;
pub mod server;

/// The most sigils a bundle holds by default: as many as always fit one DA
/// payload. A sigil costs 112 bytes in its bundle plus a 9-byte anchor group
/// header when its anchor differs from its neighbour's, so the worst case is
/// 121 bytes each.
pub const MAX_BUNDLE_SIGILS: usize = 2000;

/// The most sigils the queue holds by default. Accepted sigils enter the
/// ledger's window, which costs far more memory than the queue itself, so a
/// flood cannot be allowed to fill the queue at the rate it can submit.
pub const MAX_QUEUE_SIGILS: usize = 10_000;

/// The most bytes one batch takes under validator sequencing: what always
/// fits one DA payload. A block of [`MAX_BUNDLE_SIGILS`] fits on its own.
pub const MAX_BATCH_BYTES: usize = 360_000;
/// Ephemeral validators apply backpressure before the signed history they
/// retain in memory, every block and the batch that posts it, exceeds this
/// budget. Persisted validators keep both on disk.
pub const MAX_MEMORY_HISTORY_BYTES: usize = 8 * 1024 * 1024;

const _: () = assert!(
    shielded_csv_core::ledger::batch::BATCH_OVERHEAD
        + shielded_csv_core::ledger::batch::CARRIED_BLOCK_OVERHEAD
        + MAX_BUNDLE_SIGILS * shielded_csv_core::ledger::batch::CARRIED_SIGIL_BYTES
        <= MAX_BATCH_BYTES
);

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
    /// [`SubmitError::Backlogged`] once it is full. Excludes bundles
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
    /// This exact pair `(d, t)` is already in the ledger, in a block of the
    /// current uniqueness window: reported whatever its anchor's age.
    Landed,
    /// So many bundles are ahead of this sigil's that its anchor would no
    /// longer be admissible when its bundle is ingested, or the queue is
    /// full. Resend later.
    Backlogged,
    /// Ephemeral signed history is full. Operator action is required; retrying
    /// later cannot free this capacity and restarting would lose local state.
    PersistenceRequired,
    /// Under validator sequencing, the validator signs no more receipts:
    /// its receipt leaves are used up or their store failed
    /// ([`ValidatorKey::receipt`]). Nothing was queued; blocks and roots
    /// still sign.
    NoReceipt,
}

/// The sigils a publisher accepted that no ingested block holds yet, by
/// nullifier: see [`Publisher::unconfirmed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unconfirmed<H> {
    /// Accepted, each with its receipt, and waiting for a bundle.
    pub queued: Vec<Nullifier>,
    /// The oldest signed bundle awaiting ingestion.
    pub in_flight: Option<InFlight<H>>,
    /// Subsequent bundles, in publication order.
    pub additional_in_flight: Vec<InFlight<H>>,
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
    /// The digest of its signed bytes, which the publication log knows it
    /// by: one per bundle, where two bundles in flight can hold the same
    /// nullifier.
    pub fn id(&self) -> Digest {
        hash(Untagged, &[&self.bytes])
    }

    /// The nullifiers it carries; none should its bytes not decode.
    pub fn nullifiers(&self) -> Vec<Nullifier> {
        decode_bundle(&self.bytes)
            .map(|bundle| {
                bundle
                    .sigils
                    .iter()
                    .map(PublishedSigil::nullifier)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Where a validator-sequenced block stands on its way to the DA layer: see
/// [`Publisher::sequenced_blocks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Posting<H> {
    /// Signed and in the ledger, in no batch yet.
    Sequenced,
    /// In a batch sent to the DA layer that no scanned block holds yet, with
    /// every transaction sent carrying it (none until it is broadcast).
    Posted { handles: Vec<H> },
    /// A copy of its batch landed in the DA block at `height`, and was
    /// scanned back into the ledger.
    Landed { handles: Vec<H>, height: u32 },
}

/// A block the validator sequenced, with where its batch stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequencedBlock<H> {
    pub block: L2Block,
    pub posting: Posting<H>,
}

/// One line of the publication log, the only durable record of bundles.
#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event<H> {
    /// The consensus version the log is written under: the first line of
    /// every log, written when its directory is first opened. See
    /// [`LogOfAnotherVersion`].
    Version { consensus: u32 },
    /// Under validator sequencing, a block was sequenced and signed: logged
    /// before the ledger checkpoints it.
    Sequenced { block: String },
    /// A bundle was signed (under validator sequencing, a batch was
    /// built): the payload in flight until `Ingested`.
    Published { bytes: String },
    /// A transaction carrying it was sent.
    Broadcast { bid: String, handle: H },
    /// The validator scanned a copy of it at this DA height.
    Landed { bid: String, height: u32 },
    /// The validator scanned carrier `handle` of it at this DA height, which
    /// the DA backend or an earlier broadcast says was sent for
    /// `generation` (see [`index::Index::generation`]): logged whether or not
    /// it is the current one, so the attribution outlives the backend's
    /// record of it.
    Carried {
        bid: String,
        handle: String,
        generation: u64,
        height: u32,
    },
    /// A block carrying it was ingested. Under L1 sequencing, `refused`
    /// is the evidence, when the ingestion established it, that the ledger
    /// refused every sigil of the bundle for good: the ledger root right
    /// after that block, which the evidence holds for only while the ledger
    /// has it. Every anchor must have expired at that root. Startup
    /// reconciliation and older logs omit the evidence.
    /// `accepted` is the ledger root after a block that accepted a sigil of
    /// the bundle, when this ingestion, or a later copy's, saw one (an event
    /// for a later copy carries only `accepted`): that the bundle contributed,
    /// which holds while the ledger has the root, however much it has
    /// pruned since. A later ingestion that knows none keeps it.
    Ingested {
        bid: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refused: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accepted: Option<String>,
    },
    /// A DA reorganisation forked the chain at this height, dropping every
    /// landing above it: a bundle with none left is disconnected until a copy
    /// lands again.
    Reorg { fork: u32 },
    /// Discard landing claims beyond the checkpointed scan on startup/reset.
    Reconciled { through: Option<u32> },
}

/// A carrier the DA backend holds its word for whose scan the log still
/// has standing (see [`Publisher::acknowledge_scanned`]): `stored` is the
/// height the backend was given, `logged` the one the log has, and `bid`
/// the payload's digest.
struct HeldScan {
    handle: String,
    data: Vec<u8>,
    bid: Digest,
    stored: u32,
    logged: u32,
}

/// A publisher backed by the DA layer `D`, over any ledger shape (its
/// repeat checks only need the retained blocks, which every shape carries).
/// The default shape is [`Pruned`]; a node sharing one ledger across services
/// hands in e.g. an [`Archival`](shielded_csv_core::ledger::Archival) handle via
/// [`Publisher::with_ledger`].
pub struct Publisher<D: NullifierDa, S: SigilStore = Pruned> {
    config: PublisherConfig,
    da: D,
    /// Under L1 sequencing, the identity this publisher signs its bundles
    /// and receipts with. `None` under validator sequencing, where the
    /// publisher is the validator.
    key: Option<PublisherKey>,
    /// Under validator sequencing, the key that signs receipts and blocks,
    /// and the publisher's identity: absent until
    /// [`Self::sequencing_with`], and nothing is admitted or persisted
    /// without it.
    validator_key: Option<std::sync::Arc<ValidatorKey>>,
    /// The consensus version of the ledger, which the log is written under.
    consensus_version: u32,
    /// The data directory, once [`Self::persist`] has loaded it.
    directory: Option<PathBuf>,
    /// Every bundle published and block sequenced, as the log records them:
    /// on disk beside the log, in memory without a data directory.
    index: index::Index,
    /// Sigils accepted but not yet in a bundle, in acceptance order.
    queue: Vec<Sigil>,
    /// The sigils of each L1 bundle in flight, which the ledger does not hold
    /// yet. Empty under validator sequencing, where it holds every block.
    in_flight: BTreeMap<Digest, Vec<PublishedSigil>>,
    /// Without a data directory, the bytes the index holds for the blocks
    /// sequenced so far and their batches ([`history_cost`] bounds them), and
    /// the most [`Self::submit`] lets them reach.
    history_bytes: usize,
    history_limit: usize,
    #[cfg(test)]
    replayed_log_events: usize,
    /// The publisher's view of the ledger (publisher = validator in the
    /// permissioned iteration) — possibly shared with co-located services.
    validator: SharedLedger<S>,
}

impl<D: NullifierDa> Publisher<D, Pruned> {
    pub fn new(da: D, config: PublisherConfig, key: PublisherKey) -> Self {
        Self::with_ledger(
            da,
            config,
            Some(key),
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
            Some(key),
            share(Ledger::open(Self::validator_config(config), dir.clone())?),
        );
        publisher.persist(&dir)?;
        Ok(publisher)
    }

    /// The ledger config a standalone publisher runs.
    pub fn validator_config(config: PublisherConfig) -> LedgerConfig {
        LedgerConfig {
            consensus: Consensus::new(config.max_anchor_age, config.uniqueness_window),
            ..LedgerConfig::new(config.uniqueness_window)
        }
    }
}

impl<D: NullifierDa, S: SigilStore> Publisher<D, S> {
    /// A publisher over an externally owned (shared) ledger — how the node
    /// runs one ledger under several services. The caller is responsible for
    /// the ledger's window and anchor age matching `config`. Under L1
    /// sequencing `key` is the publisher's key; under validator sequencing
    /// it is `None`, since the validator is the publisher
    /// ([`Self::sequencing_with`] supplies its key).
    ///
    /// # Panics
    /// If `key` is absent under L1 sequencing or present under validator
    /// sequencing.
    pub fn with_ledger(
        da: D,
        config: PublisherConfig,
        key: impl Into<Option<PublisherKey>>,
        validator: SharedLedger<S>,
    ) -> Self {
        assert!(
            config.max_bundle_size > 0,
            "bundles must hold at least one sigil"
        );
        let key = key.into();
        let consensus = validator.lock().unwrap().config().consensus;
        let sequencing = consensus.sequencing;
        assert_eq!(
            key.is_some(),
            sequencing == Sequencing::L1,
            "an L1 publisher signs with a publisher key; under validator sequencing the \
             validator is the publisher"
        );
        Self {
            config,
            da,
            key,
            validator_key: None,
            consensus_version: consensus.version,
            directory: None,
            index: index::Index::open(None, sequencing).expect("an in-memory index opens"),
            queue: Vec::new(),
            in_flight: BTreeMap::new(),
            history_bytes: 0,
            history_limit: MAX_MEMORY_HISTORY_BYTES,
            #[cfg(test)]
            replayed_log_events: 0,
            validator,
        }
    }

    /// Under validator sequencing, the co-located validator's key, which
    /// signs this publisher's receipts and the blocks it sequences. Set it
    /// before [`Self::persist`], which may replay logged blocks.
    ///
    /// # Panics
    /// Under L1 sequencing, or if `key` is not the ledger's pinned validator.
    pub fn sequencing_with(mut self, key: impl Into<std::sync::Arc<ValidatorKey>>) -> Self {
        let key = key.into();
        assert_eq!(
            self.sequencing(),
            Sequencing::Validator,
            "only validator sequencing signs with the validator key"
        );
        assert_eq!(
            self.validator.lock().unwrap().config().validator,
            Some(key.service_key()),
            "the validator key is the ledger's pinned validator"
        );
        self.validator_key = Some(key);
        self
    }

    /// Keep the queue and the publication log in `dir` from now on, first
    /// loading what an earlier run left there.
    pub fn persist(&mut self, dir: &Path) -> io::Result<()> {
        self.require_configured()?;
        std::fs::create_dir_all(dir)?;
        let log = dir.join(LOG_FILE);
        // Before anything else is read: the queue and the index of a log of
        // another consensus version may not decode under this one, and that
        // must not hide what the log is.
        match std::fs::File::open(&log) {
            Ok(mut file) => check_version(&mut file, self.consensus_version)
                .map_err(|error| self.corroborated(error))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        match std::fs::read(dir.join(QUEUE_FILE)) {
            Ok(bytes) => {
                self.queue = shielded_csv_core::wire::decode_exact(&bytes).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "undecodable publisher queue")
                })?;
                // A sigil anchored at a count the ledger has not reached is
                // checked when it is signed into a bundle or sequenced.
                let ledger = self.validator.lock().unwrap();
                if (self.queue.iter()).any(|sigil| {
                    (ledger.root_at(sigil.anchor)).is_some_and(|root| !sigil.verify(&root))
                }) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid signed sigil in publisher queue",
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut index = index::Index::open(Some(dir), self.sequencing())?;
        let offset = index.offset()?;
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&log)
        {
            Ok(mut file) => {
                if offset > file.metadata()?.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "publisher log is shorter than its durable index",
                    ));
                }
                file.seek(SeekFrom::Start(offset))?;
                let mut reader = io::BufReader::new(file);
                let mut complete = offset;
                // One transaction for the whole tail: a rebuilt index replays
                // every event, and each carries its offset with its changes.
                index.begin()?;
                loop {
                    let mut line = Vec::new();
                    if reader.read_until(b'\n', &mut line)? == 0 {
                        break;
                    }
                    // A crash mid-append leaves an unterminated last line;
                    // every event before it was synced, and the action it
                    // records never happened. Drop it. A line that ends in a
                    // newline was written whole, so one that does not parse
                    // is corruption.
                    if !line.ends_with(b"\n") {
                        reader.get_ref().set_len(complete)?;
                        break;
                    }
                    complete += line.len() as u64;
                    let event: Event<D::Handle> = serde_json::from_slice(&line)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    index.check_signatures(&event, &*self.validator.lock().unwrap())?;
                    index.apply(event, complete)?;
                    #[cfg(test)]
                    {
                        self.replayed_log_events += 1;
                    }
                }
                index.commit()?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && offset == 0 => {}
            Err(e) => return Err(e),
        }
        // The log names its version from the first time the directory is
        // opened, before anything is admitted: a queue never stands beside a
        // log that cannot say which version wrote it.
        if std::fs::metadata(&log).map_or(true, |log| log.len() == 0) {
            let mut line = serde_json::to_string(&Event::<D::Handle>::Version {
                consensus: self.consensus_version,
            })
            .expect("log events serialise");
            line.push('\n');
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log)?;
            file.write_all(line.as_bytes())?;
            file.sync_all()?;
            sync_dir(dir)?;
        }
        self.index = index;
        self.directory = Some(dir.to_path_buf());
        self.recover()?;
        // Only scans the reconciliation above left standing.
        self.acknowledge_scanned();
        Ok(())
    }

    /// A log of another consensus version ends its network once a deploy
    /// acts on it, so the claim is checked against the ledger. A real change
    /// of version refuses the ledger first, and the ledger is rebuilt empty
    /// before the log is read, holding only the blocks it builds itself
    /// ([`Ledger::first_signed_ordinal`]). A ledger of this node's version
    /// that holds more beside a log naming another version is no version
    /// change: one of the two is damaged, a flipped digit in the version
    /// line being enough, and that is an ordinary error.
    fn corroborated(&self, error: io::Error) -> io::Error {
        let Some(refusal) = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<LogOfAnotherVersion>())
        else {
            return error;
        };
        let ledger = self.validator.lock().unwrap();
        let blocks = ledger.history_leaf_count() - 1;
        // Blocks the ledger builds itself before the first signed one are
        // there in a rebuilt ledger too (`recover`).
        if blocks < ledger.first_signed_ordinal() {
            return error;
        }
        drop(ledger);
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} beside a ledger of version {} that holds {blocks} blocks, so one of the two \
                 is damaged; nothing was changed; restore {LOG_FILE} from a backup",
                match refusal.logged {
                    Some(logged) => format!("{LOG_FILE} names consensus version {logged}"),
                    None => format!("{LOG_FILE} names no consensus version"),
                },
                refusal.running,
            ),
        )
    }

    /// After a restart, bring the ledger, the log and the queue back in step.
    /// Under validator sequencing a block logged but not yet checkpointed by
    /// the ledger is applied again. Under L1 sequencing an outstanding bundle
    /// with a logged landing at or below the scan cursor was already
    /// ingested, whatever the ledger made of each sigil. The queue
    /// loses every sigil the ledger or an outstanding bundle already holds,
    /// and landing claims beyond the durable scan cursor are invalidated by
    /// a logged reconciliation before publication resumes; a complete
    /// ledger reset invalidates every landing.
    fn recover(&mut self) -> io::Result<()> {
        let invalid = |message| io::Error::new(io::ErrorKind::InvalidData, message);
        let shared = self.validator.clone();
        let mut ledger = shared.lock().unwrap();
        if self.sequencing() == Sequencing::Validator {
            // Blocks below the first signed one are the ledger's own (the
            // genesis block, and block 1 when a genesis deposit is
            // configured): no log holds them, and one that does belongs to
            // another network. From the first signed block on, the log
            // holds the ledger's tip under the same root.
            let first = ledger.first_signed_ordinal();
            let count = self.index.count();
            let tip = ledger.history_leaf_count() - 1;
            if (1..first).any(|ordinal| self.index.block(ordinal).is_some())
                || (tip >= first
                    && (tip > count
                        || self
                            .index
                            .block(tip)
                            .is_none_or(|block| block.root != ledger.root())))
            {
                return Err(invalid("publisher log conflicts with ledger history"));
            }
            let mut applied = false;
            while ledger.history_leaf_count() <= count {
                let block = self
                    .index
                    .block(ledger.history_leaf_count())
                    .ok_or_else(|| invalid("publisher log has a gap before a signed block"))?;
                // The log holds each sigil's full signature, which
                // `apply_block` checks one by one: a logged block is not in
                // a batch whose aggregate could vouch for it.
                ledger.apply_block(&block).map_err(|e| {
                    unreplayable(format_args!(
                        "the ledger refuses a block in the publisher log ({e}); if this \
                                 node's pinned validator key is not the one the log was \
                                 signed with, correct the configuration"
                    ))
                })?;
                applied = true;
            }
            if applied {
                ledger.checkpoint()?;
            }
        }
        let through = ledger.cursor().map(|cursor| cursor.height);
        if self.index.needs_reconcile(through)? {
            self.record(Event::Reconciled { through });
        }
        if self.sequencing() == Sequencing::L1 {
            self.in_flight.clear();
            for bundle in self.in_flight_bundles() {
                let bid = hash(Untagged, &[&bundle.bytes]);
                let sigils = decode_bundle(&bundle.bytes)
                    // A bundle anchored past a ledger still catching up is
                    // checked once the ledger has its roots, by ingest.
                    .filter(|bundle| {
                        bundle.publisher == self.l1_key().public()
                            && ((bundle.sigils.iter())
                                .any(|sigil| ledger.root_at(sigil.anchor).is_none())
                                || bundle.verify(&*ledger))
                    })
                    .ok_or_else(|| invalid("the log holds this publisher's bundles"))?
                    .sigils;
                // A crash can leave the checkpoint ahead of the ingestion event.
                // The landing was logged before the ledger scanned the block,
                // and the reconciliation above dropped every landing beyond
                // the checkpoint, so one that remains is a block the ledger
                // holds. That block will not be scanned again, whatever the
                // ledger made of each sigil: a bundle with a refused sigil is
                // ingested all the same, as it is without a restart.
                //
                // One put back in flight keeps any acceptance on record: a
                // reorganisation can rewind the scan cursor below the landing
                // it was accepted from while the ledger keeps the block, and
                // a bundle signed again is the same bytes. Its retry then
                // keeps its priority ([`Self::is_dead_payload`]).
                if self.index.landed(bid) {
                    let records = published_records(&ledger, &sigils, self.publisher_pubkey());
                    let accepted = self.accepted_now(&ledger, &records);
                    self.record(Event::Ingested {
                        bid: hex::encode(bid),
                        refused: None,
                        accepted,
                    });
                } else {
                    self.in_flight.insert(bid, sigils);
                }
            }
            // A crash can also leave the checkpoint ahead of the acceptance
            // of a later copy of a bundle ingested before
            // ([`Self::mark_accepted`]): that copy landed in the block at
            // the cursor, the last the ledger checkpointed.
            if let Some(height) = through {
                for bytes in self.index.ingested_landed_at(height) {
                    // Evidence under a root this ledger lacks is another
                    // history's, as after a rebuild, and counts for nothing.
                    let Some(bundle) = decode_bundle(&bytes)
                        .filter(|_| !self.accepted_known(&ledger, hash(Untagged, &[&bytes])))
                    else {
                        continue;
                    };
                    if let Some(accepted) =
                        self.accepted_now(&ledger, &bundle_records(&ledger, &bundle))
                    {
                        self.record(Event::Ingested {
                            bid: hex::encode(hash(Untagged, &[&bytes])),
                            refused: None,
                            accepted: Some(accepted),
                        });
                    }
                }
            }
        }
        // A crash between logging a block or bundle and rewriting the queue
        // leaves its sigils in both, and a queue file older than that holds
        // sigils long since ingested. Neither may be published again. A
        // queued sigil that differs from the outstanding ones under its
        // nullifier is another pair ([`Self::submit`]), and stays.
        let before = self.queue.len();
        let mut outstanding: HashMap<Nullifier, Vec<PublishedSigil>> = HashMap::new();
        for sigil in self.in_flight.values().flatten() {
            outstanding
                .entry(sigil.nullifier())
                .or_default()
                .push(*sigil);
        }
        self.queue.retain(|sigil| {
            !outstanding
                .get(&sigil.nullifier())
                .is_some_and(|held| held.contains(&sigil.published()))
                && !ledger.is_repeat(&sigil.published())
        });
        drop(ledger);
        // Nor is a sigil that died while it waited ever signed.
        self.drop_dead_queued();
        if before != self.queue.len() {
            self.save_queue();
        }
        Ok(())
    }

    fn require_configured(&self) -> io::Result<()> {
        if self.sequencing() == Sequencing::Validator && self.validator_key.is_none() {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "validator publisher requires its pinned signing key",
            ))
        } else {
            Ok(())
        }
    }

    /// Under validator sequencing, refuse before the first block is signed
    /// if the ledger's last block, one this validator signed, has no record
    /// in the block duty's store: the store is behind the history (lost, or
    /// restored from an older copy), and signing from it would sign used
    /// leaves again. The last block alone, since nothing is signed before
    /// this check. Without the key (L1 sequencing), or before the first
    /// signed block, there is nothing to hold.
    pub fn check_block_store(&self) -> Result<(), String> {
        let Some(key) = &self.validator_key else {
            return Ok(());
        };
        let ledger = self.validator.lock().unwrap();
        let count = ledger.history_leaf_count();
        if count <= ledger.first_signed_ordinal() || key.holds_block(&ledger.network(), count - 1) {
            return Ok(());
        }
        Err(format!(
            "the validator's block leaf store has no record of block {}, the last the ledger \
             holds and one this validator signed: the store is behind the ledger, lost or \
             restored from an older copy, and signing from it would sign used leaves again",
            count - 1
        ))
    }

    fn validator_key(&self) -> &std::sync::Arc<ValidatorKey> {
        self.validator_key
            .as_ref()
            .expect("validator sequencing needs the validator key")
    }

    /// Append the event to the log and sync it, so the audit log stays ahead
    /// of the index derived from it.
    fn record(&mut self, event: Event<D::Handle>) {
        // The event can drop carrier scans, whose word to the DA backend
        // (see `NullifierDa::recorded`) is withdrawn once it is logged.
        let drops = matches!(event, Event::Reorg { .. } | Event::Reconciled { .. });
        let mut offset = 0;
        if let Some(directory) = &self.directory {
            let path = directory.join(LOG_FILE);
            // Opening the directory wrote the version line. A log emptied
            // since, as by a crash before its first line was whole, gets it
            // again here, in the same write as the event.
            let created = !path.exists();
            let mut line = String::new();
            if std::fs::metadata(&path).map_or(true, |log| log.len() == 0) {
                line = serde_json::to_string(&Event::<D::Handle>::Version {
                    consensus: self.consensus_version,
                })
                .expect("log events serialise");
                line.push('\n');
            }
            line += &serde_json::to_string(&event).expect("log events serialise");
            line.push('\n');
            let written = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut file| {
                    file.write_all(line.as_bytes())?;
                    file.sync_all()?;
                    offset = file.metadata()?.len();
                    Ok(())
                })
                .and_then(|()| if created { sync_dir(directory) } else { Ok(()) });
            if let Err(error) = written {
                fatal("writing the publication log", error);
            }
        }
        if let Err(error) = self.index.apply(event, offset) {
            fatal("applying the publication log", error);
        }
        if drops {
            self.withdraw_unscanned();
        }
    }

    /// Replace the queue file: write a temporary file, sync it, rename it
    /// over the old one, and sync the directory so the rename survives a
    /// crash.
    fn save_queue(&self) {
        let Some(dir) = &self.directory else {
            return;
        };
        let tmp = dir.join(format!("{QUEUE_FILE}.tmp"));
        let written = std::fs::File::create(&tmp)
            .and_then(|mut file| {
                file.write_all(&shielded_csv_core::wire::encode(&self.queue))?;
                file.sync_all()
            })
            .and_then(|()| std::fs::rename(&tmp, dir.join(QUEUE_FILE)))
            .and_then(|()| sync_dir(dir));
        if let Err(e) = written {
            fatal("writing the publisher queue", e);
        }
    }

    /// This publisher's identity — what ingest attributes its sigils to:
    /// its own key under L1 sequencing, which also signs its bundles and
    /// receipts, and the validator's service ID under validator sequencing,
    /// where the validator is the publisher.
    ///
    /// # Panics
    /// Under validator sequencing before [`Self::sequencing_with`].
    pub fn publisher_pubkey(&self) -> PublisherId {
        match &self.key {
            Some(key) => key.public().into(),
            None => PublisherId::from(&self.validator_key().service_key()),
        }
    }

    /// The L1 publisher key.
    fn l1_key(&self) -> &PublisherKey {
        self.key
            .as_ref()
            .expect("L1 sequencing signs with the publisher key")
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

    /// At most `limit` queued nullifiers, without copying the rest of the
    /// queue or loading any publication bodies.
    pub fn queued_nullifiers(&self, limit: usize) -> Vec<Nullifier> {
        self.queue
            .iter()
            .take(limit)
            .map(Sigil::nullifier)
            .collect()
    }

    /// All signed L1 bundles awaiting ingestion, oldest first. A validator's
    /// posted batches already belong to its ledger.
    pub fn in_flight_bundles(&self) -> Vec<InFlight<D::Handle>> {
        if self.sequencing() == Sequencing::Validator {
            return Vec::new();
        }
        self.index.in_flight_bundles(-1)
    }

    /// The oldest `limit` L1 bundles awaiting ingestion, and how many await
    /// it in all, without loading the bodies of the rest.
    pub fn in_flight_page(&self, limit: usize) -> (Vec<InFlight<D::Handle>>, usize) {
        if self.sequencing() == Sequencing::Validator {
            return (Vec::new(), 0);
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        // The outstanding bundles are held in memory; only the page's
        // bodies are read from the index.
        (self.index.in_flight_bundles(limit), self.in_flight.len())
    }

    /// The oldest L1 bundle awaiting ingestion.
    pub fn in_flight_bundle(&self) -> Option<InFlight<D::Handle>> {
        if self.sequencing() == Sequencing::Validator {
            return None;
        }
        self.index.in_flight_bundles(1).pop()
    }

    /// The sigils accepted and not yet ingested.
    pub fn unconfirmed(&self) -> Unconfirmed<D::Handle> {
        let mut bundles = self.in_flight_bundles().into_iter();
        Unconfirmed {
            queued: self.queued_nullifiers(usize::MAX),
            in_flight: bundles.next(),
            additional_in_flight: bundles.collect(),
        }
    }

    /// The bytes of a bundle this publisher published, found by the DA
    /// handle of a transaction sent carrying it.
    pub fn bundle_carried_by(&self, handle: &D::Handle) -> Option<Vec<u8>> {
        self.index.carried(handle)
    }

    /// The ledger's sequencing mode, which this publisher runs its side of.
    pub fn sequencing(&self) -> Sequencing {
        self.index.sequencing()
    }

    /// Under validator sequencing, the blocks this validator sequenced,
    /// newest first: those with an ordinal below `before` when given, at
    /// most `limit`, each with where its batch stands. Read from the
    /// index of the publication log, which holds every block since the
    /// ledger's genesis; a page stops early rather than exceed
    /// [`MAX_BATCH_BYTES`] of block bodies. Empty under L1 sequencing.
    pub fn sequenced_blocks(
        &self,
        before: Option<u64>,
        limit: usize,
    ) -> Vec<SequencedBlock<D::Handle>> {
        self.index.listing(before, limit)
    }

    /// How many blocks [`Self::sequenced_blocks`] lists in all, without
    /// decoding historical batches: the log holds every signed block, from
    /// the first ([`Ledger::first_signed_ordinal`]) to the newest, without
    /// a gap (`recover`).
    pub fn sequenced_count(&self) -> u64 {
        match self.index.count() {
            0 => 0,
            newest => {
                (newest + 1).saturating_sub(self.validator.lock().unwrap().first_signed_ordinal())
            }
        }
    }

    /// Accept a client's sigil into the publication queue, durably, so that
    /// it is certain to be ingested — see the module documentation for why —
    /// and return the receipt promising so
    /// ([`receipt_message`](shielded_csv_core::claim::sigil::receipt_message)).
    ///
    /// Admission follows consensus (`docs/shielded-csv-sigil-mac.md` §4):
    /// every distinct pair `(d, t)` under a nullifier is admitted, and an
    /// exact repeat of one, whatever its Schnorr nonce, adds nothing. A
    /// repeat of a live held pair, queued or in flight, is answered with
    /// the receipt again and not queued; a held sigil is live until it is
    /// dead ([`Self::is_dead`]), and a repeat of a dead one is stale too
    /// ([`SubmitError::StaleAnchor`]). A dead queued sigil leaves the queue
    /// in the next write. A dead sigil in flight stays in its signed bundle,
    /// which is published again byte for byte until it lands: its aggregate
    /// covers the dead sigil, and consensus refuses that one sigil for its
    /// anchor, in whatever order the outstanding bundles land.
    ///
    /// A pair the ledger holds in its current uniqueness window is reported
    /// before anything else is judged, so a wallet resending one whose first
    /// answer was lost learns that it landed ([`SubmitError::Landed`])
    /// however old the anchor.
    /// # Panics
    /// Under validator sequencing until [`Self::sequencing_with`] completes
    /// the signing-mode configuration. No sigil is queued before that check.
    pub fn submit(&mut self, sigil: Sigil) -> Result<Receipt, SubmitError> {
        self.require_configured()
            .expect("configure the validator signing key before admission");
        let published = sigil.published();
        let validator = self.validator.lock().unwrap();
        // The sigil is checked over this ledger's own root at its count, so
        // one signed over another history fails here. A count this ledger
        // has not reached cannot be judged: the block that reaches it may
        // simply not have been scanned here yet.
        let Some(anchor) = validator.ledger_ref_at(sigil.anchor) else {
            return Err(SubmitError::UnknownAnchor);
        };
        if !sigil.verify(&StateRoot::of(&anchor)) {
            return Err(SubmitError::InvalidSignature);
        }
        // First of all: a sigil that landed keeps its answer once its anchor
        // is stale, and a wallet told only that would set about proving a
        // published sigil dead.
        if self.has_landed(&validator, &sigil) {
            return Err(SubmitError::Landed);
        }
        // The live queue: what this sigil would join. Dead sigils in it are
        // dropped before the next bundle or block is signed, so they are
        // not ahead of it.
        let mut ahead = 0;
        let queued = self.queue.iter().map(Sigil::published).inspect(|held| {
            ahead += usize::from(!self.is_dead(&validator, held.anchor));
        });
        let in_flight = self.in_flight.values().flatten().copied();
        for held in queued.chain(in_flight) {
            // The same pair under the same key, whatever its nonce.
            let repeat = PublishedSigil {
                nonce: published.nonce,
                ..held
            } == published;
            if repeat && !self.is_dead(&validator, held.anchor) {
                return self.receipt(&validator, &sigil);
            }
        }
        // The pair landed, under another publisher's carrier or in a block
        // `has_landed` did not read: the next block would suppress it.
        if validator.is_repeat(&published) {
            return Err(SubmitError::Landed);
        }
        // Refused up front rather than at ingest: a stale-anchored sigil
        // would occupy a DA slot only to be dropped by every node, and its
        // wallet would wait on a publication that never comes.
        if !validator.anchor_is_fresh(sigil.anchor) {
            return Err(SubmitError::StaleAnchor);
        }
        // An ephemeral validator keeps every block it signs in memory:
        // leave room for the queue, this sigil included, to be sequenced
        // and posted.
        let queued = ahead + 1;
        if self.sequencing() == Sequencing::Validator
            && self.directory.is_none()
            && self.history_bytes
                + history_cost(queued, queued.div_ceil(self.config.max_bundle_size))
                > self.history_limit
        {
            return Err(SubmitError::PersistenceRequired);
        }
        if !self.lands_in_time(&validator, ahead, anchor.n) || ahead >= self.config.max_queue {
            return Err(SubmitError::Backlogged);
        }
        // Signed before the sigil is queued: a refusal queues nothing.
        let receipt = self.receipt(&validator, &sigil)?;
        drop(validator);
        // In the same write as the sigil: every dead queued sigil.
        if ahead < self.queue.len() {
            self.drop_dead_queued();
        }
        self.queue.push(sigil);
        self.save_queue();
        Ok(receipt)
    }

    /// Whether a block of the current uniqueness window accepted exactly
    /// this sigil. The current window is the last `B` blocks. It reaches one
    /// block further back than [`Ledger::is_repeat`], which answers for the
    /// next block and so leaves out the oldest of them: a sigil is reported
    /// as landed through the last block that still holds it, even with
    /// `A = B = 1`.
    ///
    /// A sigil whose anchor has leaf count `c` can only be in one of the
    /// `A` blocks `c..c + A`, so only the records of those in the window
    /// are read, and only when the window holds the nullifier at all. No
    /// proof is built: this runs under the publisher and ledger locks.
    fn has_landed(&self, validator: &Ledger<S>, sigil: &Sigil) -> bool {
        if !validator.window().is_spent(&sigil.nullifier()) {
            return false;
        }
        let Some(ledger) = validator.ledger_ref_at(sigil.anchor) else {
            return false;
        };
        let consensus = validator.config().consensus;
        let tip = validator.history_leaf_count();
        let first = (ledger.n).max(tip.saturating_sub(u64::from(consensus.uniqueness_window)));
        let last = (ledger.n + u64::from(consensus.max_anchor_age)).min(tip) - 1;
        let record = SigilRecord::of(sigil, ledger, self.publisher_pubkey());
        validator.accepted_between(&record, first, last)
    }

    /// The admission bound: whether a sigil anchored at history leaf count
    /// `anchor`, with `position` queued sigils ahead of it, is taken into a
    /// block while its anchor is still fresh.
    ///
    /// At most all bundles in flight that can still add a block
    /// ([`Self::blocks_in_flight`]) can land before this sigil, plus one per
    /// full `max_bundle_size` of the live queue ahead of it. Each adds
    /// at most one ledger block, and nothing else adds any, so the anchor
    /// must stay among the last `A` roots that many blocks on. Under
    /// validator sequencing nothing in flight is still to land: only the
    /// blocks sequenced from the queue ahead of it count.
    fn lands_in_time(&self, validator: &Ledger<S>, position: usize, anchor: u64) -> bool {
        let ahead =
            self.blocks_in_flight(validator) + (position / self.config.max_bundle_size) as u64;
        self.fresh_after(validator, ahead, anchor)
    }

    /// How many bundles in flight can still add a ledger block: those with a
    /// sigil that is not dead. Consensus refuses every sigil of a bundle
    /// that is dead throughout, so its landing appends nothing.
    fn blocks_in_flight(&self, validator: &Ledger<S>) -> u64 {
        self.in_flight
            .values()
            .filter(|sigils| {
                sigils
                    .chunk_by(|a, b| a.anchor == b.anchor)
                    .any(|group| !self.is_dead(validator, group[0].anchor))
            })
            .count() as u64
    }

    /// Whether `payload` is a bundle of this publisher's that is dead
    /// throughout and gave the ledger nothing: every sigil's anchor is dead,
    /// and no block accepted any of them. It is watched and retried byte for
    /// byte like any other, but no node would accept anything it carries: a
    /// failure to look for it or to publish it again holds up no receipt,
    /// and must not hold up the bundles behind it, its sigils' replacements
    /// among them.
    ///
    /// A bundle some block accepted a sigil of is another matter, however
    /// old its anchors: a node rebuilding the ledger needs it back on the DA
    /// layer ahead of the bundles that build on it, so its retry keeps its
    /// place. That it gave nothing must be certain. A bundle in flight was
    /// never ingested. One that landed and that a DA reorganisation
    /// disconnected passes on the evidence logged when it was first
    /// ingested ([`Event::Ingested`]); without that, as for one ingested
    /// before a restart, it is checked against the ledger's records over
    /// every block its anchors allowed, and passes only if all of those
    /// blocks are still retained. Never a validator's
    /// batch, whose blocks the ledger holds.
    pub fn is_dead_payload(&self, payload: &[u8]) -> bool {
        if self.sequencing() == Sequencing::Validator {
            return false;
        }
        let Some(bundle) = decode_bundle(payload) else {
            return false;
        };
        let validator = self.validator.lock().unwrap();
        let mut anchors = Vec::new();
        for group in bundle.sigils.chunk_by(|a, b| a.anchor == b.anchor) {
            match validator
                .ledger_ref_at(group[0].anchor)
                .map(|anchor| anchor.n)
            {
                Some(anchor) if !self.fresh_after(&validator, 0, anchor) => anchors.push(anchor),
                _ => return false,
            }
        }
        let bid = hash(Untagged, &[payload]);
        if self.accepted_known(&validator, bid) {
            return false;
        }
        if self
            .index
            .refused_under(bid)
            .is_some_and(|root| validator.history_leaf_count_of(&root).is_some())
        {
            return true;
        }
        let records = bundle_records(&validator, &bundle);
        match self.landing_range(&validator, &anchors) {
            // The ledger's own blocks decide, for a bundle in flight too: a
            // restart after a reorganisation rewound the scan cursor below
            // its landing puts an accepted bundle back in flight.
            Some((first, last)) => validator.accepted_none_between(&records, first, last),
            // Pruned: only a bundle in flight, never ingested since it was
            // signed, is known to have given nothing.
            None => self.in_flight.contains_key(&bid),
        }
    }

    /// The blocks in which a sigil anchored at one of the leaf counts
    /// `anchors` could have landed, `c..c + A` for each, when the ledger
    /// still retains all of them.
    fn landing_range(&self, validator: &Ledger<S>, anchors: &[u64]) -> Option<(u64, u64)> {
        let first = *anchors.iter().min()?;
        let last = anchors.iter().max()? + u64::from(self.config.max_anchor_age) - 1;
        (validator.first_retained_ordinal() <= first).then_some((first, last))
    }

    /// Whether the log records that the ledger accepted a sigil of bundle
    /// `bid` under a root the ledger still has ([`Event::Ingested`]).
    fn accepted_known(&self, validator: &Ledger<S>, bid: Digest) -> bool {
        self.index
            .accepted_under(bid)
            .is_some_and(|root| validator.history_leaf_count_of(&root).is_some())
    }

    /// The current root, if the ledger's retained blocks show that it
    /// accepted one of `sigils`: the `accepted` evidence for an ingestion
    /// logged at startup.
    ///
    /// Only an acceptance is sought, so the search covers whatever part of
    /// the landing blocks is still retained: a sigil whose anchor the ledger
    /// does not know cannot have been accepted, and an older sigil's pruned
    /// blocks do not hide a newer one's acceptance.
    fn accepted_now(&self, validator: &Ledger<S>, records: &[SigilRecord]) -> Option<String> {
        let anchors: Vec<_> = records
            .chunk_by(|a, b| a.anchor == b.anchor)
            .map(|group| group[0].anchor.n)
            .collect();
        let first = (*anchors.iter().min()?).max(validator.first_retained_ordinal());
        let last = (anchors.iter().max()? + u64::from(self.config.max_anchor_age) - 1)
            .min(validator.history_leaf_count().checked_sub(1)?);
        (first <= last && !validator.accepted_none_between(records, first, last))
            .then(|| hex::encode(validator.root().digest()))
    }

    /// The dead sigils in the bundle in flight `bid`: what it carries that
    /// can no longer land, so that a reader does not take them for pending.
    /// Each comes with its anchor's leaf count `c`, the history ordinal of
    /// the first block after the anchor: a sigil under its nullifier that a
    /// block from `c` on accepted is its replacement, and one in an earlier
    /// block an earlier use of the key. Empty for a bundle not in flight.
    pub fn dead_in_flight(&self, bid: &Digest) -> Vec<(Nullifier, u64)> {
        let validator = self.validator.lock().unwrap();
        self.in_flight
            .get(bid)
            .into_iter()
            .flatten()
            .filter_map(|sigil| {
                let anchor = validator.ledger_ref_at(sigil.anchor)?.n;
                (!self.fresh_after(&validator, 0, anchor)).then_some((sigil.nullifier(), anchor))
            })
            .collect()
    }

    /// Drop the queued sigils the ledger's last block left dead, durably:
    /// the queue is cleared of them as soon as they die, so a reader of it
    /// sees only receipts that can still be kept.
    fn forget_dead_queued(&mut self) {
        if self.drop_dead_queued() {
            self.save_queue();
        }
    }

    /// Remove every dead sigil from the queue, in memory: the caller writes
    /// the queue file. Nothing can make consensus accept one, so signing it
    /// into a bundle or offering it to a block would spend a DA slot, and a
    /// block's turn, on a refusal.
    fn drop_dead_queued(&mut self) -> bool {
        let shared = self.validator.clone();
        let ledger = shared.lock().unwrap();
        let mut live = self
            .queue
            .iter()
            .map(|sigil| !self.is_dead(&ledger, sigil.anchor))
            .collect::<Vec<_>>()
            .into_iter();
        drop(ledger);
        let before = self.queue.len();
        self.queue.retain(|_| live.next().expect("one per sigil"));
        before != self.queue.len()
    }

    /// Whether the root at history leaf count `anchor` is still among the
    /// ledger's last `A` once `ahead` more blocks are appended. With none
    /// ahead this is [`Ledger::anchor_is_fresh`], by leaf count.
    fn fresh_after(&self, validator: &Ledger<S>, ahead: u64, anchor: u64) -> bool {
        let age = validator.history_leaf_count() - anchor;
        ahead + age < u64::from(self.config.max_anchor_age)
    }

    /// Whether a held sigil anchored at leaf count `anchor` is dead: the
    /// ledger has reached that count and its root there is older than its
    /// last `A`, so the next block refuses the sigil, and so does every
    /// later one, since roots only age and the ledger never rolls back. No
    /// order in which the outstanding bundles land can make consensus
    /// accept it, so its receipt no longer reserves its key. A count the
    /// ledger has not reached is not dead: a ledger still catching up, as
    /// after a rebuild, may not have reached it.
    fn is_dead(&self, validator: &Ledger<S>, anchor: u64) -> bool {
        (validator.ledger_ref_at(anchor))
            .is_some_and(|anchor| !self.fresh_after(validator, 0, anchor.n))
    }

    /// How many queued sigils the admission bound no longer covers. Zero
    /// while `max_bundle_size` is what they were admitted under, or larger:
    /// the bound a sigil met at [`submit`](Self::submit) keeps holding as the
    /// queue drains. The queue file does not record that size, so a restart
    /// with a smaller one puts more blocks ahead of each queued sigil than
    /// its receipt allowed for, and those counted here are dropped, before
    /// their turn to be signed or sequenced, once their anchors go stale. A
    /// sigil whose anchor this ledger does not know cannot be judged and is
    /// not counted. Dead sigils are counted, and are not ahead of any other.
    pub fn queued_past_admission_bound(&self) -> usize {
        let validator = self.validator.lock().unwrap();
        let in_flight = self.blocks_in_flight(&validator);
        let mut position = 0;
        self.queue
            .iter()
            .filter(|sigil| {
                let Some(anchor) = validator.ledger_ref_at(sigil.anchor).map(|anchor| anchor.n)
                else {
                    position += 1;
                    return false;
                };
                let ahead = in_flight + (position / self.config.max_bundle_size) as u64;
                position += usize::from(self.fresh_after(&validator, 0, anchor));
                !self.fresh_after(&validator, ahead, anchor)
            })
            .count()
    }

    /// The receipt for an admitted `sigil`, whose anchor `ledger` has had:
    /// the L1 publisher's BIP340 receipt under L1 sequencing
    /// ([`PublisherKey::receipt`]), the validator's service signature over
    /// the sigil's pair `(d, t)` under validator sequencing
    /// ([`ValidatorKey::receipt`]): the one place the two modes' receipts
    /// part. The same pair again is the same receipt and takes no leaf.
    fn receipt(&self, ledger: &Ledger<S>, sigil: &Sigil) -> Result<Receipt, SubmitError> {
        if let Some(key) = &self.key {
            return Ok(Receipt::L1(key.receipt(sigil)));
        }
        let anchor = ledger
            .ledger_ref_at(sigil.anchor)
            .ok_or(SubmitError::UnknownAnchor)?;
        let record = SigilRecord::of(sigil, anchor, self.publisher_pubkey());
        self.validator_key()
            .receipt(&record.digest(), &sigil.t)
            .map(Receipt::Validator)
            .map_err(|_| SubmitError::NoReceipt)
    }

    /// Under validator sequencing, order the front of the queue, up to
    /// `max_bundle_size` sigils, into the next ledger block and sign its
    /// root: what the node runs every minimum block time. The block is
    /// logged, then checkpointed, while the ledger is held, so no service
    /// shows its root before a restart could replay it. Dead sigils leave
    /// the queue first, so none takes a live one's place in the block; of
    /// those taken, sigils the rules now refuse are dropped; `None` if the queue was empty or nothing in
    /// it is still admissible.
    ///
    /// # Panics
    /// Without the validator key ([`Self::sequencing_with`]).
    pub fn sequence(&mut self) -> Option<L2Block> {
        let key = std::sync::Arc::clone(self.validator_key());
        if self.drop_dead_queued() {
            self.save_queue();
        }
        if self.queue.is_empty() {
            return None;
        }
        let take = self.queue.len().min(self.config.max_bundle_size);
        let shared = self.validator.clone();
        let mut ledger = shared.lock().unwrap();
        // A refusal leaves the ledger and the queue as they were: no block
        // is sequenced until the block signer signs again.
        let block = match ledger.sequence_block(&self.queue[..take], &key) {
            Ok(block) => block,
            Err(e) => {
                eprintln!("warning: the validator did not sign the next block: {e}");
                return None;
            }
        };
        if let Some(block) = &block {
            self.record(Event::Sequenced {
                block: hex::encode(block.encode()),
            });
            // Its logged body, and its place in the batch that will post it.
            self.history_bytes += block.encoded_len()
                + block.carried_len()
                + shielded_csv_core::ledger::batch::BATCH_OVERHEAD;
            if let Err(e) = ledger.checkpoint() {
                fatal("checkpointing a sequenced block", e);
            }
        }
        drop(ledger);
        self.queue.drain(..take);
        // The block may have aged the last anchor of sigils left behind.
        self.drop_dead_queued();
        self.save_queue();
        block
    }

    /// Retry missing payloads and send every ready bundle or batch, returning
    /// one DA handle per payload sent.
    ///
    /// A watched payload the DA layer cannot be asked about, or refuses,
    /// ends the flush with the error, except a bundle dead throughout
    /// ([`Self::is_dead_payload`]): no receipt waits on that bundle, so the
    /// flush goes on to the rest and the bundle, kept as it is, is tried
    /// again by the next flush.
    ///
    /// Holds `&mut self` across the DA calls; the node's flush loop drives
    /// [`Self::watched`], [`known`], [`Self::broadcast`] and
    /// [`Self::next_bundle`] itself, releasing the publisher between them.
    pub async fn flush(&mut self) -> Result<Vec<D::Handle>, D::Error> {
        self.acknowledge_scanned();
        let watched = self.watched();
        // Only a watched bundle the ledger can still accept something from
        // gets a new fee; a dead one's retry below signs nothing new: what
        // was signed is sent again.
        let scope = self.fee_scope(watched.iter().map(|(bid, bytes, _)| (*bid, &bytes[..])));
        self.da.bump_fees(&scope).await;
        let mut sent = Vec::new();
        for (bid, bytes, handles) in watched {
            let republished = match known(&self.da, &bytes, &handles).await {
                Ok(true) => continue,
                Ok(false) => self.da.publish(&bytes, self.generation(bid)).await,
                Err(error) => Err(error),
            };
            match republished {
                Ok(handle) => {
                    self.broadcast(bid, handle.clone());
                    sent.push(handle);
                }
                Err(_) if self.is_dead_payload(&bytes) => {}
                Err(error) => return Err(error),
            }
        }
        while let Some((bid, bytes)) = self.next_bundle() {
            let handle = self.da.publish(&bytes, self.generation(bid)).await?;
            self.broadcast(bid, handle.clone());
            sent.push(handle);
        }
        Ok(sent)
    }

    /// The bundles to look for on the DA layer, oldest first, as (bid,
    /// bytes, handles): bundles in flight and every bundle a DA
    /// reorganisation disconnected until a copy of it lands again. Any of them
    /// the backend no longer knows is published again.
    /// Each call lists at most [`index::MAX_WATCHED`]: the newest
    /// and the next page of the older ones, which
    /// successive calls work through.
    ///
    /// A bundle's handles include the carriers of its current generation the
    /// scan found, which the DA backend can name (see
    /// [`NullifierDa::handle_of`]): a carrier whose broadcast was never
    /// answered, scanned and then dropped by a reorganisation, is asked
    /// about before the bundle is sent again.
    pub fn watched(&self) -> Vec<(Digest, Vec<u8>, Vec<D::Handle>)> {
        let mut watched = self.index.watched();
        for (bid, _, handles) in &mut watched {
            for scanned in self.index.current_carriers(*bid) {
                if let Some(handle) = self.da.handle_of(&scanned)
                    && !handles.contains(&handle)
                {
                    handles.push(handle);
                }
            }
        }
        watched
    }

    /// Which publication of payload `bid` is the current one, as
    /// [`NullifierDa::publish`] takes it: the same for every retry of it,
    /// across restarts, and a new one each time the log records the bytes
    /// published again.
    /// What this round establishes about `watched`, the bundles it looks
    /// at, for [`NullifierDa::bump_fees`]: which the ledger can still
    /// accept something from, under the generation each is published for,
    /// and which it can accept nothing from ([`Self::is_dead_payload`]). A
    /// bundle not among them, as one past the page [`Self::watched`] lists,
    /// is in neither, and gets no new fee.
    pub fn fee_scope<'a>(&self, watched: impl IntoIterator<Item = (Digest, &'a [u8])>) -> FeeScope {
        let mut scope = FeeScope::default();
        for (bid, bytes) in watched {
            if self.is_dead_payload(bytes) {
                scope.dead.push(bytes.to_vec());
            } else {
                scope.live.push((bytes.to_vec(), self.generation(bid)));
            }
        }
        scope
    }

    pub fn generation(&self, bid: Digest) -> u64 {
        self.index.generation(bid).expect("a logged payload")
    }

    /// A DA reorganisation forked the chain at `fork`: every bundle with no
    /// landing left at or below it is watched until a copy lands again. Logged, so a
    /// restart does not forget it; the scan loop calls this before it rewinds
    /// its own checkpoint.
    pub fn reorganised(&mut self, fork: u32) {
        self.record(Event::Reorg { fork });
    }

    /// Record that a transaction carrying bundle `bid` was sent. A handle
    /// the bundle already has is not recorded again: a backend that still
    /// holds the signed transaction sends that one again and answers with
    /// the same handle, round after round while it does not show.
    pub fn broadcast(&mut self, bid: Digest, handle: D::Handle) {
        if self.index.has_handle(bid, &handle) {
            return;
        }
        self.record(Event::Broadcast {
            bid: hex::encode(bid),
            handle,
        });
    }

    /// Sign the next bundle — exactly `min(queue length, max_bundle_size)`
    /// sigils from the front of the queue — and log it before it is
    /// published, returning its bid and bytes. Under validator sequencing
    /// the blocks are signed already, and the next payload is a batch of
    /// every sequenced block not posted yet, as many as fit
    /// [`MAX_BATCH_BYTES`]. Returns `None` if there is no work or another L1
    /// bundle could age out a receipt already in flight.
    pub fn next_bundle(&mut self) -> Option<(Digest, Vec<u8>)> {
        self.next_flush_payload()
            .map(|(bid, bytes, _)| (bid, bytes))
    }

    /// Bound a node flush round to the work ready when it starts, so that
    /// continuous submissions cannot starve the next round of retries.
    pub(crate) fn ready_items(&self) -> usize {
        match self.sequencing() {
            Sequencing::L1 => self.queue.len(),
            Sequencing::Validator => self.index.unposted_count(),
        }
    }

    /// Also report how many ready items this payload took.
    pub(crate) fn next_flush_payload(&mut self) -> Option<(Digest, Vec<u8>, usize)> {
        let (bytes, items) = match self.sequencing() {
            Sequencing::L1 => {
                // A dead sigil is never signed into a bundle: a queue left
                // past the admission bound would otherwise go out as bundles
                // consensus refuses whole.
                if self.drop_dead_queued() {
                    self.save_queue();
                }
                if self.queue.is_empty() {
                    return None;
                }
                let take = self.queue.len().min(self.config.max_bundle_size);
                // The new transaction could land before any of the outstanding
                // ones, including one whose anchor is about to expire. A dead
                // sigil in flight has nothing left to lose: it does not hold
                // back the bundle that may carry its replacement.
                let ledger = self.validator.lock().unwrap();
                let ahead = self.blocks_in_flight(&ledger);
                if self.in_flight.values().any(|sigils| {
                    sigils.chunk_by(|a, b| a.anchor == b.anchor).any(|group| {
                        ledger.ledger_ref_at(group[0].anchor).is_none_or(|anchor| {
                            self.fresh_after(&ledger, 0, anchor.n)
                                && !self.fresh_after(&ledger, ahead, anchor.n)
                        })
                    })
                }) {
                    return None;
                }
                // The bundle is signed over the ledger's roots at its sigils'
                // counts, so it waits for a ledger still catching up.
                if (self.queue[..take].iter()).any(|sigil| ledger.root_at(sigil.anchor).is_none()) {
                    return None;
                }
                // A sigil whose signature does not verify over that root is
                // dropped, never signed into a bundle.
                let sigils: Vec<_> = (self.queue.drain(..take))
                    .filter(|sigil| {
                        ledger
                            .root_at(sigil.anchor)
                            .is_some_and(|root| sigil.verify(&root))
                    })
                    .collect();
                if sigils.is_empty() {
                    drop(ledger);
                    self.save_queue();
                    return None;
                }
                let take = sigils.len();
                let bundle = self.l1_key().sign(sigils, &*ledger);
                drop(ledger);
                let bytes = encode_bundle(&bundle);
                self.in_flight
                    .insert(hash(Untagged, &[&bytes]), bundle.sigils);
                (bytes, take)
            }
            Sequencing::Validator => {
                let blocks = self.index.unposted();
                if blocks.is_empty() {
                    return None;
                }
                let ledger = self.validator.lock().unwrap();
                (Batch::encode_blocks(&blocks, &*ledger), blocks.len())
            }
        };
        self.record(Event::Published {
            bytes: hex::encode(&bytes),
        });
        if self.sequencing() == Sequencing::L1 {
            self.save_queue();
        }
        Some((hash(Untagged, &[&bytes]), bytes, items))
    }

    /// Feed a scanned DA block to the internal validator, first logging the
    /// copies of this publisher's own payloads it carries. Queued sigils
    /// the block left dead are dropped from the queue; the checks before a
    /// bundle or block is signed and at admission remain for a shared ledger
    /// another service advanced. Pure in-memory core; use
    /// [`Publisher::commit_block`] to also persist a disk-backed validator.
    pub fn ingest_block(
        &mut self,
        height: u32,
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> BlockOutcome {
        let payloads: Vec<_> = payloads.into_iter().collect();
        let noted = self.note_landings(height, payloads.iter().map(|p| (None, p.as_ref())));
        let before = self.validator.lock().unwrap().history_leaf_count();
        let outcome = self
            .validator
            .lock()
            .unwrap()
            .ingest_block(height, payloads);
        self.after_block(height, noted, before);
        self.forget_dead_queued();
        outcome
    }

    /// Like [`Publisher::ingest_block`], but records the block hash and
    /// checkpoints the validator to disk (a no-op for an in-memory validator).
    /// The publication log notes the block's copies of this publisher's
    /// bundles first: a crash before the checkpoint re-ingests the block,
    /// which changes nothing.
    pub fn commit_block(
        &mut self,
        height: u32,
        block_hash: [u8; 32],
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> io::Result<BlockOutcome> {
        let payloads: Vec<_> = payloads.into_iter().collect();
        let noted = self.note_landings(height, payloads.iter().map(|p| (None, p.as_ref())));
        let before = self.validator.lock().unwrap().history_leaf_count();
        let outcome = self
            .validator
            .lock()
            .unwrap()
            .commit_block(height, block_hash, payloads)?;
        self.after_block(height, noted, before);
        self.forget_dead_queued();
        Ok(outcome)
    }

    /// [`Publisher::commit_block`] for a scanned block's publications, as
    /// `(handle, payload)` (see [`ScannedBlock::publications`]): what
    /// services driving a scan loop use. A carrier the DA backend knows was
    /// published for an earlier generation of its bytes (see
    /// [`NullifierDa::generation`]) is not logged as a landing of the
    /// current one, which still has to land itself.
    ///
    /// [`ScannedBlock::publications`]: crate::da::ScannedBlock::publications
    pub fn commit_scanned(
        &mut self,
        height: u32,
        block_hash: [u8; 32],
        publications: &[(String, Vec<u8>)],
    ) -> io::Result<BlockOutcome> {
        let noted = self.note_landings(
            height,
            (publications.iter()).map(|(handle, payload)| (Some(handle.as_str()), &payload[..])),
        );
        let before = self.validator.lock().unwrap().history_leaf_count();
        let outcome = self.validator.lock().unwrap().commit_block(
            height,
            block_hash,
            publications.iter().map(|(_, payload)| payload),
        )?;
        self.after_block(height, noted, before);
        self.forget_dead_queued();
        Ok(outcome)
    }

    /// Log matching carriers by their payload digest, each `(handle,
    /// payload)` with the handle when the block names it. Return the L1
    /// bundles whose ingestion can be recorded once the ledger commits the
    /// block, and the L1 bundles ingested already with no acceptance on
    /// record, with their records, whose acceptance by this block is to be
    /// logged ([`Self::mark_accepted`]). A named carrier whose generation is
    /// known is logged with it ([`Event::Carried`]) and counts only for that
    /// generation; once it is logged, the DA backend is told (see
    /// [`NullifierDa::recorded`]). One of an earlier generation of an L1
    /// bundle with no acceptance on record is still the bundle's bytes,
    /// which the ledger ingests like any copy: it is left to
    /// [`Self::after_block`], which logs it as the bundle's landing if the
    /// ledger accepted a sigil from it. One whose generation neither the log
    /// nor the backend knows counts by its digest.
    fn note_landings<'a>(
        &mut self,
        height: u32,
        carriers: impl IntoIterator<Item = (Option<&'a str>, &'a [u8])>,
    ) -> Noted {
        let mut noted = Noted::default();
        let mut seen = HashSet::new();
        let mut earlier = HashSet::new();
        for (handle, payload) in carriers {
            let bid = hash(Untagged, &[payload]);
            let Some(ingested) = self.index.ingested(bid) else {
                continue;
            };
            // As the log has it, from a broadcast or an earlier scan, or
            // else as the DA backend does; logged, so that it no longer
            // depends on the backend keeping its record.
            let generation = handle.and_then(|handle| {
                (self.index.carrier_generation(handle, bid))
                    .or_else(|| self.da.generation(handle, payload))
            });
            if let (Some(handle), Some(generation)) = (handle, generation) {
                self.record(Event::Carried {
                    bid: hex::encode(bid),
                    handle: handle.to_string(),
                    generation,
                    height,
                });
                self.da.recorded(handle, payload, height);
            }
            if generation.is_some_and(|generation| Some(generation) != self.index.generation(bid)) {
                if self.sequencing() == Sequencing::L1
                    && !seen.contains(&bid)
                    && earlier.insert(bid)
                    && let Some(bundle) = decode_bundle(payload)
                {
                    let ledger = self.validator.lock().unwrap();
                    if !self.accepted_known(&ledger, bid) {
                        noted.earlier.push((bid, bundle_records(&ledger, &bundle)));
                    }
                }
                continue;
            }
            self.record(Event::Landed {
                bid: hex::encode(bid),
                height,
            });
            if !seen.insert(bid) {
                continue;
            }
            // A copy of the current generation stands for the bundle.
            noted.earlier.retain(|(earlier, _)| *earlier != bid);
            if !ingested {
                noted.landed.push(bid);
            } else if self.sequencing() == Sequencing::L1
                && let Some(bundle) = decode_bundle(payload)
            {
                let ledger = self.validator.lock().unwrap();
                if !self.accepted_known(&ledger, bid) {
                    noted.relanded.push((bid, bundle_records(&ledger, &bundle)));
                }
            }
        }
        // Validator blocks were checkpointed at sequencing. Their publication
        // state can be logged in full before the DA scan checkpoint.
        if self.sequencing() == Sequencing::Validator {
            self.mark_ingested(std::mem::take(&mut noted.landed), None);
            return Noted::default();
        }
        noted
    }

    /// Log what [`Self::note_landings`] left once the ledger has ingested
    /// the block at `height`, `before` its leaf count before it. A copy of an
    /// earlier generation the ledger accepted a sigil from is logged as the
    /// bundle's landing first, and then ingested or accepted as a copy of
    /// the current generation would be: an acceptance is the bundle's
    /// whichever copy brought it, and a bundle whose acceptance is not on
    /// record could later be judged refused for good once the accepting
    /// block is pruned. A copy it refused stays unlogged, and the current
    /// generation still has to land.
    fn after_block(&mut self, height: u32, mut noted: Noted, before: u64) {
        for (bid, records) in std::mem::take(&mut noted.earlier) {
            let accepted = {
                let ledger = self.validator.lock().unwrap();
                let tip = ledger.history_leaf_count();
                tip > before && !ledger.accepted_none_between(&records, before, tip - 1)
            };
            if !accepted {
                continue;
            }
            self.record(Event::Landed {
                bid: hex::encode(bid),
                height,
            });
            match self.index.ingested(bid) {
                Some(false) => noted.landed.push(bid),
                Some(true) => noted.relanded.push((bid, records)),
                None => {}
            }
        }
        self.mark_ingested(noted.landed, Some(before));
        self.mark_accepted(noted.relanded, before);
    }

    /// [`Self::note_landings`] for payloads whose carriers are not named.
    #[cfg(test)]
    fn note_payloads(&mut self, height: u32, payloads: &[impl AsRef<[u8]>]) -> Noted {
        self.note_landings(height, payloads.iter().map(|p| (None, p.as_ref())))
    }

    /// Withdraw the DA backend's word for each carrier whose scan the log no
    /// longer has standing, and tell it again of each carrier it holds that
    /// the log records a standing scan of (see [`NullifierDa::unrecorded`]),
    /// in scan order, so the latest scan of a publication is the one it
    /// keeps: on startup, and before each flush, so a word the backend
    /// could not keep is given again. That includes the word it does hold,
    /// at the height the log has: when the writes of a reorganisation's
    /// revocation and of the rescan that followed both failed, the backend
    /// still names the same carrier, scanned at the height the
    /// reorganisation dropped. A carrier is its handle and payload
    /// together: a scan of one payload's carrier says nothing of another's
    /// under the same handle.
    ///
    /// A word the backend holds at the logged height is given again only
    /// when another carrier of its payload is, so that the latest scan
    /// still comes last: an idle flush tells the backend nothing.
    pub fn acknowledge_scanned(&self) {
        // First withdraw any word whose scan no longer stands, as when the
        // node stopped after logging the reorganisation that dropped it.
        let held = self.withdraw_unscanned();
        let mut told = HashSet::new();
        let mut standing: Vec<(u32, String, Vec<u8>)> = (self.da.unrecorded().into_iter())
            .filter_map(|(handle, data)| {
                let bid = hash(Untagged, &[&data]);
                let height = self.index.carrier_scanned(&handle, bid)?;
                told.insert(bid);
                Some((height, handle, data))
            })
            .collect();
        standing.extend(
            (held.into_iter())
                .filter(|held| held.stored != held.logged || told.contains(&held.bid))
                .map(|held| (held.logged, held.handle, held.data)),
        );
        standing.sort();
        standing.dedup();
        for (height, handle, data) in standing {
            self.da.recorded(&handle, &data, height);
        }
    }

    /// Withdraw the DA backend's word for each carrier it holds one for
    /// whose scan the log no longer has standing. Only what the backend
    /// still holds is looked at, so a reconciliation that drops every scan
    /// of a long history costs what the backend keeps, not that history.
    /// The others are returned, each with the payload digest its log
    /// lookup used.
    fn withdraw_unscanned(&self) -> Vec<HeldScan> {
        let mut standing = Vec::new();
        for (handle, data, stored) in self.da.recorded_handles() {
            let bid = hash(Untagged, &[&data]);
            match self.index.carrier_scanned(&handle, bid) {
                None => self.da.revoked(&handle, &data),
                Some(logged) => standing.push(HeldScan {
                    handle,
                    data,
                    bid,
                    stored,
                    logged,
                }),
            }
        }
        standing
    }

    /// Log the acceptance of each of `relanded` by the block just ingested,
    /// `before` the ledger's leaf count before it, if it accepted one of its
    /// records. A bundle's first copy can be refused for a time, its anchor
    /// not reached yet by a ledger catching up, and a later copy accepted:
    /// that bundle contributed.
    fn mark_accepted(&mut self, relanded: Vec<(Digest, Vec<SigilRecord>)>, before: u64) {
        for (bid, records) in relanded {
            let accepted = {
                let ledger = self.validator.lock().unwrap();
                let tip = ledger.history_leaf_count();
                (tip > before && !ledger.accepted_none_between(&records, before, tip - 1))
                    .then(|| hex::encode(ledger.root().digest()))
            };
            if accepted.is_some() {
                self.record(Event::Ingested {
                    bid: hex::encode(bid),
                    refused: None,
                    accepted,
                });
            }
        }
    }

    /// Log the ingestion of each of `landed`. Under L1 sequencing `before`
    /// is the ledger's leaf count before the block. A block that accepted a
    /// sigil of the bundle is logged as `accepted`, under the root after it.
    /// Record a permanent refusal only if the bundle has no acceptance on
    /// record, every anchor has expired at the recorded root, and no block
    /// in which a sigil of it could have landed accepted one. When the
    /// ledger has pruned some of those blocks only this one is checked, as
    /// for a bundle judged at its first ingestion.
    fn mark_ingested(&mut self, landed: Vec<Digest>, before: Option<u64>) {
        for bid in landed {
            let (refused, accepted) = before
                .and_then(|before| {
                    let ledger = self.validator.lock().unwrap();
                    let sigils = self.in_flight.get(&bid)?;
                    let records = published_records(&ledger, sigils, self.publisher_pubkey());
                    let tip = ledger.history_leaf_count();
                    let root = hex::encode(ledger.root().digest());
                    if tip > before && !ledger.accepted_none_between(&records, before, tip - 1) {
                        return Some((None, Some(root)));
                    }
                    if self.accepted_known(&ledger, bid) {
                        return None;
                    }
                    let mut anchors = Vec::new();
                    for group in sigils.chunk_by(|a, b| a.anchor == b.anchor) {
                        let anchor = ledger.ledger_ref_at(group[0].anchor)?.n;
                        if self.fresh_after(&ledger, 0, anchor) {
                            return None;
                        }
                        anchors.push(anchor);
                    }
                    if let Some((first, last)) = self.landing_range(&ledger, &anchors)
                        && !ledger.accepted_none_between(&records, first, last)
                    {
                        return None;
                    }
                    Some((Some(root), None))
                })
                .unwrap_or_default();
            self.record(Event::Ingested {
                bid: hex::encode(bid),
                refused,
                accepted,
            });
            self.in_flight.remove(&bid);
        }
    }
}

/// What [`Publisher::note_landings`] leaves to log once the ledger has
/// ingested the block (see [`Publisher::after_block`]).
#[derive(Default)]
struct Noted {
    /// Bundles ingested for the first time.
    landed: Vec<Digest>,
    /// Bundles ingested before with no acceptance on record, with their
    /// records.
    relanded: Vec<(Digest, Vec<SigilRecord>)>,
    /// Bundles with no acceptance on record of which the block carries
    /// only a copy of an earlier generation, with their records.
    earlier: Vec<(Digest, Vec<SigilRecord>)>,
}

/// The ledger records `sigils` make once `ledger` accepted them from
/// `publisher`'s bundle, each naming its anchor's ledger. A sigil whose
/// anchor `ledger` never had makes none: no block of it accepted one.
fn published_records<S: SigilStore>(
    ledger: &Ledger<S>,
    sigils: &[PublishedSigil],
    publisher: PublisherId,
) -> Vec<SigilRecord> {
    sigils
        .iter()
        .filter_map(|sigil| {
            let anchor = ledger.ledger_ref_at(sigil.anchor)?;
            Some(SigilRecord::published(sigil, anchor, publisher))
        })
        .collect()
}

/// The ledger records a bundle's sigils make once accepted
/// ([`published_records`]).
fn bundle_records<S: SigilStore>(ledger: &Ledger<S>, bundle: &Bundle) -> Vec<SigilRecord> {
    published_records(ledger, &bundle.sigils, bundle.publisher.into())
}

/// From which history ordinal on a sigil under each of `expired` (as
/// [`Publisher::dead_in_flight`] gives them) is a replacement, by nullifier:
/// the newest anchor's leaf count it is listed under, since a sigil
/// under the key signed later can only follow that one. An acceptance
/// under the key in an earlier block is an earlier use of it.
pub fn replacements_from(expired: &[(Nullifier, u64)]) -> Vec<(Nullifier, u64)> {
    let mut newest: BTreeMap<Nullifier, u64> = BTreeMap::new();
    for (nullifier, anchor) in expired {
        let start = newest.entry(*nullifier).or_insert(*anchor);
        *start = (*start).max(*anchor);
    }
    newest.into_iter().collect()
}

/// The publisher log in the data directory was written under another
/// consensus version, so it records a network this binary cannot continue:
/// its blocks and bundles are signed under other rules, and no replay of them
/// can succeed. Unlike a ledger that cannot be resumed, which is rebuilt from
/// the log, the remedy is a new network: a data directory without this log
/// and its queue. The node exits with a status of its own for it
/// (`EXIT_LOG_OF_ANOTHER_VERSION` in `cli`), so a deploy can tell this from a
/// damaged log, which it must never discard.
#[derive(Debug, PartialEq, Eq)]
pub struct LogOfAnotherVersion {
    /// The version the log names, or `None` for a log from before logs
    /// named one.
    pub logged: Option<u32>,
    /// The version of the ledger the publisher runs over.
    pub running: u32,
}

impl std::fmt::Display for LogOfAnotherVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.logged {
            Some(logged) => write!(f, "the publisher log is of consensus version {logged}")?,
            None => f.write_str("the publisher log names no consensus version, so it is older")?,
        }
        write!(
            f,
            "; this node runs version {} and cannot continue that network: start a new one \
             in a data directory without {LOG_FILE} and {QUEUE_FILE}",
            self.running
        )
    }
}

impl std::error::Error for LogOfAnotherVersion {}

/// A line a log could start with before logs named their version: every
/// event there was then, with the fields it had. The set is closed; an event
/// added since can only follow a version line. The DA handle is left as it
/// reads, since its shape is the backend's and may be an older one's, and a
/// field beyond these is let pass: an older build may have written one, and
/// it is no sign of damage.
#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Unversioned {
    Sequenced {
        block: String,
    },
    Published {
        bytes: String,
    },
    Broadcast {
        bid: String,
        handle: serde_json::Value,
    },
    Landed {
        bid: String,
        #[allow(dead_code)]
        height: u32,
    },
    Ingested {
        bid: String,
    },
    Reorg {
        #[allow(dead_code)]
        fork: u32,
    },
    Reconciled {
        // Required, though it may be null: the event always wrote it.
        #[serde(deserialize_with = "present")]
        #[allow(dead_code)]
        through: Option<u32>,
    },
}

/// An optional field that must be written, as `null` if nothing else.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<u32>, D::Error> {
    Option::deserialize(deserializer)
}

impl Unversioned {
    /// Whether the fields hold what the event wrote in them: hex for a
    /// block or payload, a 32-byte hex id for a payload's hash, and a
    /// handle that is there.
    fn well_formed(&self) -> bool {
        let hex = |text: &str| !text.is_empty() && hex::decode(text).is_ok();
        let id = |text: &str| hex::decode(text).is_ok_and(|bytes| bytes.len() == 32);
        match self {
            Self::Sequenced { block } => hex(block),
            Self::Published { bytes } => hex(bytes),
            Self::Broadcast { bid, handle } => id(bid) && !handle.is_null(),
            Self::Landed { bid, .. } | Self::Ingested { bid } => id(bid),
            Self::Reorg { .. } | Self::Reconciled { .. } => true,
        }
    }
}

/// Check that the log's first line names the consensus version `running`.
/// An empty log, or one whose only line was cut short by a crash, has no
/// version yet and passes: [`Publisher::persist`] writes the line once the
/// rest has opened.
///
/// [`LogOfAnotherVersion`] has a deploy set the log aside, so it takes
/// evidence: a whole version line naming another version, or a first line
/// that is a whole [`Unversioned`] event, every field there and of its
/// type, which only a log from before the version line starts with.
/// Anything else in that place is damage, a version line without a readable
/// version or an old event with a field missing or malformed included, and
/// is an ordinary error that leaves the log for repair.
fn check_version(log: &mut std::fs::File, running: u32) -> io::Result<()> {
    #[derive(Deserialize)]
    struct Line {
        event: String,
    }
    /// The fields of [`Event::Version`], whatever the DA handle type.
    #[derive(Deserialize)]
    struct Version {
        consensus: u32,
    }
    let damaged = |what: &dyn std::fmt::Display| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the first line of {LOG_FILE} is damaged ({what}); nothing was changed; \
                 restore the log from a backup"
            ),
        )
    };
    let mut first = Vec::new();
    io::BufReader::new(log).read_until(b'\n', &mut first)?;
    if !first.ends_with(b"\n") {
        return Ok(());
    }
    let line: Line = serde_json::from_slice(&first).map_err(|e| damaged(&e))?;
    let logged = if line.event == "version" {
        let version: Version = serde_json::from_slice(&first).map_err(|e| damaged(&e))?;
        Some(version.consensus)
    } else {
        let event: Unversioned = serde_json::from_slice(&first).map_err(|e| damaged(&e))?;
        if !event.well_formed() {
            return Err(damaged(&format_args!("a malformed {:?} event", line.event)));
        }
        None
    };
    if logged == Some(running) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            LogOfAnotherVersion { logged, running },
        ))
    }
}

/// The publisher log holds a block or batch that cannot be replayed: it does
/// not decode, or the ledger refuses it. The log is this network's signed
/// history, so the node stops rather than skip it. A log of another
/// consensus version never gets this far ([`LogOfAnotherVersion`]), so this
/// one should replay, and what is left is damage. A refusal by the ledger has
/// one more cause, keys pinned other than the log's, which the caller puts
/// in `what`.
fn unreplayable(what: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "{what}; nothing was changed; the log is of this node's consensus version and \
             should replay, so otherwise it is damaged: restore it from a backup, and keep \
             {LOG_FILE} and {QUEUE_FILE} as they are meanwhile"
        ),
    )
}

/// The most bytes an ephemeral validator's index takes for `sigils` sigils
/// sequenced into `blocks` blocks: each block's logged body, and the same
/// block again in the batch that posts it, were every block to get a batch
/// (its first ordinal and aggregate response) and every sigil an anchor
/// group of its own.
fn history_cost(sigils: usize, blocks: usize) -> usize {
    use shielded_csv_core::claim::sigil::SIGIL_BYTES;
    use shielded_csv_core::ledger::batch::{
        BATCH_OVERHEAD, BLOCK_OVERHEAD, CARRIED_BLOCK_OVERHEAD, CARRIED_SIGIL_BYTES,
    };
    sigils * (SIGIL_BYTES + CARRIED_SIGIL_BYTES)
        + blocks * (BLOCK_OVERHEAD + CARRIED_BLOCK_OVERHEAD + BATCH_OVERHEAD)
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

/// Whether the DA backend still knows any of `handles` as carrying `bytes`.
/// Every handle is asked: one the backend cannot answer for does not keep a
/// later one that it knows from settling the question. If none is known
/// and one could not be answered for, that is the error: the bundle may
/// well be on its way.
pub async fn known<D: NullifierDa>(
    da: &D,
    bytes: &[u8],
    handles: &[D::Handle],
) -> Result<bool, D::Error> {
    let mut failed = None;
    for handle in handles {
        match da.known(handle, bytes).await {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(error) => failed = Some(error),
        }
    }
    failed.map_or(Ok(false), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::da::memory::MemoryDa;
    use shielded_csv_core::claim::sigil::AccountStateCommitment;
    use shielded_csv_core::ledger::LedgerRef;
    use shielded_csv_core::ledger::StateRoot;
    use shielded_csv_core::parameters::MAX_ANCHOR_AGE;
    use shielded_csv_core::resource::id::IDSeed;
    use shielded_csv_core::testing::{bundle, genesis_roots, sigil};

    fn config(max_bundle_size: usize) -> PublisherConfig {
        PublisherConfig {
            max_bundle_size,
            max_queue: 10_000,
            uniqueness_window: 200,
            max_anchor_age: MAX_ANCHOR_AGE,
        }
    }

    /// Whether `receipt` is `publisher`'s receipt for `sigil`, checked as a
    /// payee checks it, at the sigil's anchor.
    fn receipt_verifies<D: NullifierDa>(
        publisher: &Publisher<D>,
        sigil: &Sigil,
        receipt: &Receipt,
    ) -> bool {
        let key = match &publisher.key {
            Some(key) => shielded_csv_core::claim::sigil::ReceiptKey::L1(key.public()),
            None => shielded_csv_core::claim::sigil::ReceiptKey::Validator(
                publisher.validator_key().service_key(),
            ),
        };
        let at = publisher
            .validator
            .lock()
            .unwrap()
            .ledger_ref_at(sigil.anchor);
        at.is_some_and(|at| key.verify(sigil, &at, receipt))
    }

    /// The receipt `publisher` answers for `sigil` against its ledger.
    fn receipt_of<D: NullifierDa>(publisher: &Publisher<D>, sigil: &Sigil) -> Receipt {
        publisher
            .receipt(&publisher.validator.lock().unwrap(), sigil)
            .unwrap()
    }

    fn publisher(max_bundle_size: usize) -> Publisher<MemoryDa> {
        Publisher::new(
            MemoryDa::default(),
            config(max_bundle_size),
            shielded_csv_core::testing::test_publisher(),
        )
    }

    /// The sigil [`sigil`] would make for `i`, but over another commitment:
    /// a different sigil under the same nullifier.
    fn other_sigil(i: u128) -> Sigil {
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&i.to_le_bytes());
        IDSeed(bytes)
            .genesis_privkey(&shielded_csv_core::hash::ZERO_DIGEST)
            .sign_account_state(
                &AccountStateCommitment::dummy(i + 1_000_000),
                &LedgerRef::genesis(),
                [0; 16],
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

    fn tip(publisher: &Publisher<MemoryDa>) -> LedgerRef {
        publisher.validator().lock().unwrap().tip()
    }

    /// The ledger at `root`, which `publisher`'s ledger has had.
    fn at(publisher: &Publisher<MemoryDa>, root: StateRoot) -> LedgerRef {
        (publisher.validator().lock().unwrap().ledger_ref_of(&root)).expect("a root it had")
    }

    /// A count the publisher's ledger has not reached is neither fresh nor
    /// stale: the publisher may be behind the block that reaches it, so the
    /// answer is to resend later, not to re-sign. A sigil at a count it has
    /// reached, signed over another root there, is refused for its
    /// signature.
    #[test]
    fn submit_defers_an_anchor_it_has_not_seen() {
        let mut publisher = publisher(8);
        let tip = tip(&publisher);
        let unseen = LedgerRef {
            n: tip.n + 1,
            ..tip
        };
        let unseen = shielded_csv_core::testing::sigil_anchored(9, unseen);
        assert_eq!(publisher.submit(unseen), Err(SubmitError::UnknownAnchor));
        let forked = shielded_csv_core::testing::sigil_anchored(
            9,
            LedgerRef {
                root: [7; 32],
                ..tip
            },
        );
        assert_eq!(publisher.submit(forked), Err(SubmitError::InvalidSignature));
        assert_eq!(publisher.pending(), 0);
        // A root the ledger has had is judged on freshness instead: the
        // genesis root is fresh on a new ledger.
        assert!(publisher.submit(sigil(9)).is_ok());
    }

    /// A sigil whose anchor has aged past `A` roots is refused at submit,
    /// the same rule ingest would apply to it.
    #[test]
    fn submit_rejects_a_stale_anchor() {
        let mut publisher = publisher(8);
        let mut anchor = LedgerRef::genesis();
        for i in 1..=u128::from(MAX_ANCHOR_AGE) {
            let filler = shielded_csv_core::testing::sigil_anchored(1_000 + i, anchor);
            publisher.ingest_block(i as u32, [bundle(&[filler])]);
            anchor = tip(&publisher);
        }
        assert_eq!(publisher.submit(sigil(7)), Err(SubmitError::StaleAnchor));
        let fresh = shielded_csv_core::testing::sigil_anchored(7, anchor);
        assert!(publisher.submit(fresh).is_ok());
    }

    /// Each pair once: the same sigil again is answered with its receipt and
    /// not queued again; a different sigil under its nullifier is another
    /// pair, admitted while the first is queued. Both land in one block, and
    /// an exact repeat of either is then suppressed there.
    #[tokio::test]
    async fn submit_admits_each_pair_under_a_key_once() {
        let mut publisher = publisher(8);
        let receipt = publisher.submit(sigil(1)).unwrap();
        assert!(receipt_verifies(&publisher, &sigil(1), &receipt));
        assert_eq!(publisher.submit(sigil(1)), Ok(receipt.clone()));
        assert_eq!(publisher.pending(), 1);
        let other = publisher.submit(other_sigil(1)).unwrap();
        assert_eq!(publisher.pending(), 2);

        publisher.flush().await.unwrap();
        assert_eq!(publisher.pending(), 0);
        assert_eq!(publisher.submit(sigil(1)), Ok(receipt));
        assert_eq!(publisher.submit(other_sigil(1)), Ok(other));
        assert_eq!(publisher.pending(), 0, "already in flight");

        assert_eq!(scan(&mut publisher, 0).accepted, 2);
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::Landed));
        assert_eq!(publisher.submit(other_sigil(1)), Err(SubmitError::Landed));
        let ledger = publisher.validator();
        let mut ledger = ledger.lock().unwrap();
        assert!(ledger.is_repeat(&sigil(1).published()));
        let repeat = ledger
            .commit_block(1, [1; 32], [bundle(&[sigil(1), sigil(2)])])
            .unwrap();
        assert_eq!((repeat.accepted, repeat.rejected), (1, 1));
    }

    /// `A` = 4 and `B` = 8, so a genesis-anchored sigil is dead four blocks on.
    fn short(max_bundle_size: usize) -> PublisherConfig {
        PublisherConfig {
            max_bundle_size,
            max_queue: 10_000,
            uniqueness_window: 8,
            max_anchor_age: 4,
        }
    }

    /// Append `blocks` ledger blocks from `height` on, each one filler sigil
    /// in a bundle of this publisher's that it never queued. They go to the
    /// ledger directly, as a service sharing it would advance it, so the
    /// publisher's own handling of a block is not what a test here relies
    /// on: see `a_block_drops_the_queued_sigils_it_leaves_dead` for that.
    fn advance(publisher: &mut Publisher<MemoryDa>, height: u32, blocks: u32) {
        for height in height..height + blocks {
            let filler = shielded_csv_core::testing::sigil_anchored(
                1_000 + u128::from(height),
                tip(publisher),
            );
            let outcome = publisher
                .validator()
                .lock()
                .unwrap()
                .commit_block(height, [height as u8; 32], [bundle(&[filler])])
                .unwrap();
            assert_eq!(outcome.accepted, 1);
        }
    }

    /// A block the publisher ingests takes the queued sigils it leaves dead
    /// out of the queue and its file at once, so the queue only ever shows
    /// receipts that can still be kept. A restart drops them too.
    #[tokio::test]
    async fn a_block_drops_the_queued_sigils_it_leaves_dead() {
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-dead-queue-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let key = shielded_csv_core::testing::test_publisher;
        let saved = |dir: &Path| -> Vec<Sigil> {
            shielded_csv_core::wire::decode_exact(&std::fs::read(dir.join(QUEUE_FILE)).unwrap())
                .unwrap()
        };
        let live = {
            let mut publisher =
                Publisher::open(MemoryDa::default(), short(8), key(), dir.clone()).unwrap();
            publisher.submit(sigil(1)).unwrap();
            for height in 1..=3 {
                let filler =
                    shielded_csv_core::testing::sigil_anchored(1_000 + height, tip(&publisher));
                publisher
                    .commit_block(height as u32, [height as u8; 32], [bundle(&[filler])])
                    .unwrap();
            }
            let live = shielded_csv_core::testing::sigil_anchored(2, tip(&publisher));
            publisher.submit(live).unwrap();
            assert_eq!(publisher.queue, vec![sigil(1), live]);
            let filler = shielded_csv_core::testing::sigil_anchored(1_004, tip(&publisher));
            publisher
                .commit_block(4, [4; 32], [bundle(&[filler])])
                .unwrap();
            assert_eq!(publisher.queue, vec![live]);
            assert_eq!(saved(&dir), vec![live]);
            // Four more reach the ledger without the publisher seeing them.
            advance(&mut publisher, 5, 4);
            assert_eq!(publisher.queue, vec![live]);
            live
        };
        assert_eq!(saved(&dir), vec![live]);
        let reopened = Publisher::open(MemoryDa::default(), short(8), key(), dir.clone()).unwrap();
        assert_eq!(reopened.pending(), 0);
        assert!(saved(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whether the held sigil's anchor is dead, checked against the rule
    /// ingest applies.
    fn dead(publisher: &Publisher<MemoryDa>, held: &Sigil) -> bool {
        let ledger = publisher.validator().lock().unwrap();
        assert!(ledger.ledger_ref_at(held.anchor).is_some());
        let dead = publisher.is_dead(&ledger, held.anchor);
        assert_eq!(dead, !ledger.anchor_is_fresh(held.anchor));
        dead
    }

    /// A queued sigil is answered with its receipt while the next block
    /// could take it. Once its anchor is stale it leaves the queue in the
    /// write that admits a new sigil under its key, and is itself answered
    /// as stale.
    #[tokio::test]
    async fn a_dead_queued_sigil_gives_way_to_its_replacement() {
        let mut publisher = Publisher::new(
            MemoryDa::default(),
            short(8),
            shielded_csv_core::testing::test_publisher(),
        );
        let receipt = publisher.submit(sigil(1)).unwrap();
        advance(&mut publisher, 1, 3);
        assert!(!dead(&publisher, &sigil(1)));
        assert_eq!(publisher.submit(sigil(1)), Ok(receipt));

        advance(&mut publisher, 4, 1);
        assert!(dead(&publisher, &sigil(1)));
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::StaleAnchor));
        assert_eq!(publisher.queue, vec![sigil(1)], "a refusal changes nothing");
        // A replacement the bound refuses does not displace it either.
        publisher.config.max_queue = 0;
        let replacement = shielded_csv_core::testing::sigil_anchored(1, tip(&publisher));
        assert_eq!(publisher.submit(replacement), Err(SubmitError::Backlogged));
        assert_eq!(publisher.queue, vec![sigil(1)]);
        publisher.config.max_queue = 1;
        let receipt = publisher.submit(replacement).unwrap();
        assert!(receipt_verifies(&publisher, &replacement, &receipt));
        assert_eq!(publisher.queue, vec![replacement]);
        assert_eq!(publisher.submit(replacement), Ok(receipt.clone()));
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::StaleAnchor));

        let sent = publisher.flush().await.unwrap();
        assert_eq!(scan(&mut publisher, sent[0].height).accepted, 1);
        assert_eq!(publisher.submit(replacement), Err(SubmitError::Landed));
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::StaleAnchor));
    }

    /// A sigil in flight is answered with its receipt while the next block
    /// could take it. Once its anchor is stale a replacement is admitted beside the signed
    /// bundle, which stays as it is. The replacement survives a restart, is
    /// published without waiting for the dead bundle, and lands whichever of
    /// the two bundles comes first; the dead bundle is ingested whole with
    /// its sigils refused.
    #[tokio::test]
    async fn a_dead_sigil_in_flight_gives_way_to_its_replacement() {
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-dead-flight-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
        let (replacement, receipt, bytes) = {
            let mut publisher = Publisher::open(da.clone(), short(8), key(), dir.clone()).unwrap();
            let held = publisher.submit(sigil(1)).unwrap();
            publisher.submit(sigil(2)).unwrap();
            assert_eq!(publisher.flush().await.unwrap().len(), 1);
            let bytes = da.payloads(0).unwrap();
            advance(&mut publisher, 1, 3);
            assert!(!dead(&publisher, &sigil(1)));
            assert_eq!(publisher.submit(sigil(1)), Ok(held));

            advance(&mut publisher, 4, 1);
            assert!(dead(&publisher, &sigil(1)));
            assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::StaleAnchor));
            assert_eq!(publisher.submit(sigil(2)), Err(SubmitError::StaleAnchor));
            let replacement = shielded_csv_core::testing::sigil_anchored(1, tip(&publisher));
            let receipt = publisher.submit(replacement).unwrap();
            assert_eq!(publisher.queue, vec![replacement]);
            assert_eq!(publisher.in_flight_bundles().len(), 1);
            let carrier = publisher.in_flight_bundles()[0].id();
            assert!(publisher.is_dead_payload(&bytes[0]));
            // Both anchored at the genesis root, which no block produced.
            // Both anchored at the genesis root, leaf count 1.
            let expired: Vec<_> = publisher.in_flight_bundles()[0]
                .nullifiers()
                .into_iter()
                .map(|nullifier| (nullifier, 1))
                .collect();
            assert_eq!(publisher.dead_in_flight(&carrier), expired);
            (replacement, receipt, bytes)
        };

        // The restart keeps the replacement beside the bundle that holds the
        // dead sigil under its nullifier.
        let mut publisher = Publisher::open(da.clone(), short(8), key(), dir.clone()).unwrap();
        assert_eq!(publisher.queue, vec![replacement]);
        assert_eq!(publisher.submit(replacement), Ok(receipt.clone()));
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::StaleAnchor));

        // The dead bundle is still watched, unchanged, and does not hold the
        // replacement's bundle back.
        assert_eq!(publisher.watched().len(), 1);
        assert_eq!(publisher.watched()[0].1, bytes[0]);
        let sent = publisher.flush().await.unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(publisher.in_flight_bundles().len(), 2);
        assert_eq!(publisher.submit(replacement), Ok(receipt));

        // The replacement's bundle lands first, then the dead one.
        let landed = publisher
            .commit_block(5, [5; 32], da.payloads(sent[0].height).unwrap())
            .unwrap();
        assert_eq!((landed.accepted, landed.rejected), (1, 0));
        let stale = publisher.commit_block(6, [6; 32], bytes).unwrap();
        assert_eq!((stale.accepted, stale.rejected), (0, 2));
        assert!(publisher.in_flight_bundles().is_empty());
        assert!(publisher.watched().is_empty());
        assert_eq!(publisher.submit(replacement), Err(SubmitError::Landed));
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::StaleAnchor));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The dead bundle landing before the replacement's changes nothing for
    /// the replacement.
    #[tokio::test]
    async fn a_dead_bundle_landing_first_leaves_the_replacement_to_land() {
        let da = MemoryDa::default();
        let mut publisher = Publisher::new(
            da.clone(),
            short(8),
            shielded_csv_core::testing::test_publisher(),
        );
        publisher.submit(sigil(1)).unwrap();
        publisher.flush().await.unwrap();
        advance(&mut publisher, 1, 4);
        let replacement = shielded_csv_core::testing::sigil_anchored(1, tip(&publisher));
        publisher.submit(replacement).unwrap();
        let stale = publisher.ingest_block(5, da.payloads(0).unwrap());
        assert_eq!((stale.accepted, stale.rejected), (0, 1));
        assert!(publisher.in_flight_bundles().is_empty());
        assert_eq!(publisher.queue, vec![replacement]);
        let sent = publisher.flush().await.unwrap();
        assert_eq!(scan(&mut publisher, sent[0].height).accepted, 1);
        assert_eq!(publisher.submit(replacement), Err(SubmitError::Landed));
    }

    /// A bundle in flight whose every sigil is dead adds no block when it
    /// lands, so it is not counted among the blocks ahead of a new sigil.
    #[tokio::test]
    async fn a_dead_bundle_in_flight_is_not_counted_against_the_admission_bound() {
        let mut publisher = Publisher::new(
            MemoryDa::default(),
            short(8),
            shielded_csv_core::testing::test_publisher(),
        );
        publisher.submit(sigil(1)).unwrap();
        publisher.flush().await.unwrap();
        // Three blocks old with a live bundle ahead: one block too many.
        advance(&mut publisher, 1, 3);
        assert!(!dead(&publisher, &sigil(1)));
        assert_eq!(publisher.submit(sigil(2)), Err(SubmitError::Backlogged));
        // Three blocks old again, behind the same bundle, now dead.
        advance(&mut publisher, 4, 1);
        assert!(dead(&publisher, &sigil(1)));
        let aged = shielded_csv_core::testing::sigil_anchored(3, tip(&publisher));
        advance(&mut publisher, 5, 3);
        assert_eq!(publisher.in_flight_bundles().len(), 1);
        assert!(publisher.submit(aged).is_ok());
    }

    /// A dead queued sigil is dropped before a block is sequenced, so it
    /// does not take a live sigil's place in it.
    #[test]
    fn sequencing_drops_dead_queued_sigils_first() {
        use shielded_csv_core::testing::test_validator;
        let ledger = Ledger::new(LedgerConfig {
            consensus: Consensus::new(4, 8).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(8)
        });
        let mut publisher =
            Publisher::with_ledger(MemoryDa::default(), short(1), None, share(ledger))
                .sequencing_with(test_validator());
        for i in 10..14 {
            publisher.submit(sigil(i)).unwrap();
            assert!(publisher.sequence().is_some());
        }
        let live = shielded_csv_core::testing::sigil_anchored(2, tip(&publisher));
        publisher.queue = vec![sigil(1), live];
        assert!(dead(&publisher, &sigil(1)));
        assert_eq!(publisher.sequence().unwrap().sigils, vec![live]);
        assert_eq!(publisher.pending(), 0);
    }

    /// A bundle that landed with every sigil refused, and that a DA
    /// reorganisation then disconnected, is known to have added nothing
    /// from the evidence logged at its ingestion: after the blocks its
    /// anchors allowed are pruned, and after a restart. Without that
    /// evidence, only retained blocks could have shown it.
    #[tokio::test]
    async fn a_refused_bundle_keeps_its_evidence_after_pruning_and_a_restart() {
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-refused-whole-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
        let bytes = {
            let mut publisher = Publisher::open(da.clone(), short(8), key(), dir.clone()).unwrap();
            publisher.submit(sigil(1)).unwrap();
            publisher.flush().await.unwrap();
            let bytes = da.payloads(0).unwrap().remove(0);
            advance(&mut publisher, 1, 4);
            let outcome = publisher.commit_block(5, [5; 32], [bytes.clone()]).unwrap();
            assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
            assert!(publisher.in_flight_bundles().is_empty());
            publisher.reorganised(4);
            assert_eq!(publisher.watched().len(), 1);
            advance(&mut publisher, 6, 9);
            {
                let ledger = publisher.validator().lock().unwrap();
                assert!(ledger.first_retained_ordinal() > 4, "its blocks are pruned");
                let record = SigilRecord::of(
                    &sigil(1),
                    shielded_csv_core::ledger::LedgerRef::genesis(),
                    publisher.publisher_pubkey(),
                );
                assert!(!ledger.accepted_none_between(&[record], 1, 4));
            }
            assert!(publisher.is_dead_payload(&bytes));
            let refused = publisher
                .index
                .refused_under(hash(Untagged, &[&bytes]))
                .unwrap();
            let ledger = publisher.validator().lock().unwrap();
            assert_eq!(ledger.history_leaf_count_of(&refused), Some(5));
            drop(ledger);
            bytes
        };
        let reopened = Publisher::open(da.clone(), short(8), key(), dir.clone()).unwrap();
        assert_eq!(reopened.watched().len(), 1);
        assert!(reopened.is_dead_payload(&bytes));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A reorganisation rewinds the scan cursor below the landing of a
    /// bundle the ledger accepted, and the ledger keeps the block. A retry
    /// lands, and the process dies before that block is checkpointed: the
    /// restart drops every landing of the accepted bundle and puts it back
    /// in flight, but its retry keeps its priority, both then and after the
    /// retry's block, refused since its sigils are in the ledger already, is
    /// scanned again.
    #[tokio::test]
    async fn a_restart_below_an_accepted_landing_keeps_its_retry_first() {
        let dir = std::env::temp_dir().join(format!(
            "shielded-csv-orphan-restart-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
        let bytes = {
            let mut publisher = Publisher::open(da.clone(), short(8), key(), dir.clone()).unwrap();
            publisher.submit(sigil(1)).unwrap();
            publisher.flush().await.unwrap();
            let bytes = da.payloads(0).unwrap().remove(0);
            assert_eq!(
                publisher
                    .commit_block(1, [1; 32], [&bytes])
                    .unwrap()
                    .accepted,
                1
            );
            advance(&mut publisher, 2, 4);
            // The node's reorg order: publisher log, then the scan trail.
            publisher.reorganised(0);
            publisher
                .validator()
                .lock()
                .unwrap()
                .rewind_trail(0)
                .unwrap();
            assert!(!publisher.is_dead_payload(&bytes));
            publisher.note_payloads(1, std::slice::from_ref(&bytes));
            bytes
        };
        let mut publisher = Publisher::open(da.clone(), short(8), key(), dir.clone()).unwrap();
        assert_eq!(publisher.in_flight_bundles().len(), 1, "back in flight");
        assert!(!publisher.is_dead_payload(&bytes));
        let again = publisher.commit_block(1, [11; 32], [&bytes]).unwrap();
        assert_eq!(again.accepted, 0);
        assert_eq!(
            publisher.index.refused_under(hash(Untagged, &[&bytes])),
            None
        );
        assert!(!publisher.is_dead_payload(&bytes));
        drop(publisher);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// As above, but the reorganisation is one block deep and ordinary
    /// growth then prunes the block that accepted the bundle, so the ledger
    /// can no longer show it. The acceptance logged at its ingestion still
    /// keeps its retry first across the restart, and the rescan logs no
    /// refusal.
    #[tokio::test]
    async fn an_accepted_bundle_keeps_its_retry_first_after_its_block_is_pruned() {
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-orphan-pruned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
        let bytes = {
            let mut publisher = Publisher::open(da.clone(), short(8), key(), dir.clone()).unwrap();
            publisher.submit(sigil(1)).unwrap();
            publisher.flush().await.unwrap();
            let bytes = da.payloads(0).unwrap().remove(0);
            assert_eq!(
                publisher
                    .commit_block(1, [1; 32], [&bytes])
                    .unwrap()
                    .accepted,
                1
            );
            publisher.reorganised(0);
            publisher
                .validator()
                .lock()
                .unwrap()
                .rewind_trail(0)
                .unwrap();
            advance(&mut publisher, 1, 12);
            {
                let ledger = publisher.validator().lock().unwrap();
                assert!(ledger.first_retained_ordinal() > 1, "its block is pruned");
            }
            assert!(!publisher.is_dead_payload(&bytes));
            publisher.note_payloads(13, std::slice::from_ref(&bytes));
            bytes
        };
        let mut publisher = Publisher::open(da.clone(), short(8), key(), dir.clone()).unwrap();
        assert_eq!(publisher.in_flight_bundles().len(), 1, "back in flight");
        assert!(!publisher.is_dead_payload(&bytes));
        publisher.commit_block(13, [13; 32], [&bytes]).unwrap();
        assert_eq!(
            publisher.index.refused_under(hash(Untagged, &[&bytes])),
            None
        );
        assert!(!publisher.is_dead_payload(&bytes));
        drop(publisher);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A crash after the checkpoint of the block that ingested a bundle with
    /// sigils under two anchors, the older dead there and the newer
    /// accepted, and once the older anchor's first landing block is pruned:
    /// startup still finds the newer sigil's acceptance in the retained
    /// blocks and logs it.
    #[tokio::test]
    async fn startup_finds_a_mixed_anchor_bundles_acceptance_past_pruning() {
        use shielded_csv_core::testing::sigil_anchored;
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-mixed-anchor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
        let config = PublisherConfig {
            uniqueness_window: 4,
            max_anchor_age: 4,
            ..short(8)
        };
        let bytes = {
            let mut publisher = Publisher::open(da.clone(), config, key(), dir.clone()).unwrap();
            advance(&mut publisher, 1, 2);
            let anchor = tip(&publisher);
            publisher.submit(sigil(1)).unwrap();
            publisher.submit(sigil_anchored(2, anchor)).unwrap();
            publisher.flush().await.unwrap();
            let bytes = da.payloads(0).unwrap().remove(0);
            advance(&mut publisher, 3, 2);
            // Landed and checkpointed; the process dies before the ingestion
            // is logged.
            publisher.note_payloads(5, std::slice::from_ref(&bytes));
            let ledger = publisher.validator();
            let mut ledger = ledger.lock().unwrap();
            let outcome = ledger.commit_block(5, [5; 32], [&bytes]).unwrap();
            assert_eq!((outcome.accepted, outcome.rejected), (1, 1));
            assert!(
                ledger.first_retained_ordinal() > 1,
                "the older range is cut"
            );
            drop(ledger);
            bytes
        };
        let publisher = Publisher::open(da.clone(), config, key(), dir.clone()).unwrap();
        assert!(publisher.in_flight_bundles().is_empty());
        assert!(
            publisher
                .index
                .accepted_under(hash(Untagged, &[&bytes]))
                .is_some()
        );
        drop(publisher);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Signing the same bytes again, as a resubmission of a sigil it already
    /// carries makes the next flush do, keeps the acceptance on record: once
    /// a reorganisation orphans the accepted carrier and the ledger prunes
    /// its block, the retry still keeps its priority.
    #[tokio::test]
    async fn signing_a_bundle_again_keeps_its_acceptance() {
        let dir = std::env::temp_dir().join(format!(
            "shielded-csv-resigned-accept-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
        let mut publisher = Publisher::open(da.clone(), short(8), key(), dir.clone()).unwrap();
        publisher.submit(sigil(1)).unwrap();
        publisher.flush().await.unwrap();
        let bytes = da.payloads(0).unwrap().remove(0);
        assert_eq!(
            publisher
                .commit_block(1, [1; 32], [&bytes])
                .unwrap()
                .accepted,
            1
        );
        publisher.record(Event::Published {
            bytes: hex::encode(&bytes),
        });
        assert!(
            publisher
                .index
                .accepted_under(hash(Untagged, &[&bytes]))
                .is_some()
        );
        publisher.reorganised(0);
        publisher
            .validator()
            .lock()
            .unwrap()
            .rewind_trail(0)
            .unwrap();
        advance(&mut publisher, 1, 12);
        assert!(
            publisher
                .validator()
                .lock()
                .unwrap()
                .first_retained_ordinal()
                > 1
        );
        assert!(!publisher.is_dead_payload(&bytes));
        drop(publisher);
        let reopened = Publisher::open(da.clone(), short(8), key(), dir.clone()).unwrap();
        assert!(!reopened.is_dead_payload(&bytes));
        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A bundle the ledger accepted, whose carrier a reorganisation then
    /// orphaned while the ledger kept its block, is refused in every later
    /// block, its sigils being in the ledger already. Refusal is judged only
    /// at a bundle's first ingestion, so that later refusal leaves no
    /// evidence and its retry keeps its priority.
    #[test]
    fn a_refused_copy_of_an_accepted_bundle_is_not_evidence() {
        use shielded_csv_core::testing::{sigil_anchored, test_publisher};
        let mut publisher = Publisher::new(MemoryDa::default(), short(8), test_publisher());
        publisher.submit(sigil(1)).unwrap();
        let (bid, bytes) = publisher.next_bundle().unwrap();
        assert_eq!(publisher.ingest_block(1, [&bytes]).accepted, 1);
        for height in 2..=5 {
            let filler = bundle(&[sigil_anchored(1_000 + u128::from(height), tip(&publisher))]);
            assert_eq!(publisher.ingest_block(height, [&filler]).accepted, 1);
        }
        publisher.reorganised(0);
        assert!(!publisher.is_dead_payload(&bytes));

        // The retry lands after its anchor expired, and is refused.
        let again = publisher.ingest_block(6, [&bytes]);
        assert_eq!((again.accepted, again.rejected), (0, 1));
        assert!(publisher.is_dead(&publisher.validator().lock().unwrap(), sigil(1).anchor));
        assert_eq!(publisher.index.refused_under(bid), None);

        publisher.reorganised(5);
        assert!(!publisher.is_dead_payload(&bytes));
    }

    /// A bundle is signed over the ledger's roots at its sigils' counts, so
    /// a queued sigil anchored at a count a ledger still catching up has not
    /// reached waits in the queue, and goes out once the ledger reaches it.
    #[tokio::test]
    async fn a_sigil_anchored_past_the_ledger_waits_in_the_queue() {
        let da = MemoryDa::default();
        let mut publisher = Publisher::new(
            da.clone(),
            short(8),
            shielded_csv_core::testing::test_publisher(),
        );
        let ahead = LedgerRef {
            n: 2,
            ..tip(&publisher)
        };
        let ahead = shielded_csv_core::testing::sigil_anchored(1, ahead);
        publisher.queue.push(ahead);
        assert!(publisher.flush().await.unwrap().is_empty());
        assert_eq!(publisher.queue, vec![ahead]);
        assert_eq!(publisher.ingest_block(1, [bundle(&[sigil(2)])]).accepted, 1);
        let reached = shielded_csv_core::testing::sigil_anchored(1, tip(&publisher));
        publisher.queue = vec![reached];
        assert_eq!(publisher.flush().await.unwrap().len(), 1);
    }

    /// A replacement is judged from the newest anchor its key was listed
    /// under.
    #[test]
    fn a_replacement_is_judged_from_the_newest_expired_anchor() {
        let (one, two) = (sigil(1).nullifier(), sigil(2).nullifier());
        let mut starts = replacements_from(&[(one, 3), (two, 2), (one, 5), (one, 4)]);
        starts.sort();
        let mut expected = vec![(one, 5), (two, 2)];
        expected.sort();
        assert_eq!(starts, expected);
    }

    /// A held sigil whose anchor count the ledger has not reached cannot be
    /// judged dead: another pair under its key is admitted beside it. Sent
    /// again, it is `behind`, since its signature cannot be checked there.
    #[test]
    fn a_held_sigil_with_an_unknown_anchor_is_still_held() {
        let mut publisher = publisher(8);
        let unknown = LedgerRef {
            n: 2,
            ..tip(&publisher)
        };
        let unknown = shielded_csv_core::testing::sigil_anchored(1, unknown);
        publisher.queue.push(unknown);
        assert!(!publisher.is_dead(&publisher.validator().lock().unwrap(), unknown.anchor));
        assert!(publisher.submit(sigil(1)).is_ok());
        assert_eq!(publisher.submit(unknown), Err(SubmitError::UnknownAnchor));
        assert_eq!(publisher.queue, vec![unknown, sigil(1)]);
    }

    /// A sigil that landed is reported as landed when it is sent again after
    /// its anchor went stale, while its block is in the uniqueness window;
    /// another sigil under its key, and one that never landed, as stale.
    #[tokio::test]
    async fn a_landed_sigil_sent_again_after_its_anchor_expired_is_reported_landed() {
        let mut publisher = Publisher::new(
            MemoryDa::default(),
            short(8),
            shielded_csv_core::testing::test_publisher(),
        );
        publisher.submit(sigil(1)).unwrap();
        publisher.flush().await.unwrap();
        assert_eq!(scan(&mut publisher, 0).accepted, 1);
        advance(&mut publisher, 1, 4);
        assert!(dead(&publisher, &sigil(1)));
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::Landed));
        assert_eq!(
            publisher.submit(other_sigil(1)),
            Err(SubmitError::StaleAnchor)
        );
        assert_eq!(publisher.submit(sigil(7)), Err(SubmitError::StaleAnchor));
        // Its block is the oldest of the window: the next block would not
        // suppress the pair, and the sigil itself is still reported as
        // landed.
        advance(&mut publisher, 5, 3);
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::Landed));
        // Once its block has left the window the ledger no longer holds the
        // pair, and only the anchor's age is left to report.
        advance(&mut publisher, 8, 1);
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::StaleAnchor));
    }

    /// With `A = B = 1` a sigil's block is the whole window, and the next
    /// block would not suppress its pair. Sent again right after it lands, the
    /// sigil is still reported as landed.
    #[tokio::test]
    async fn a_landed_sigil_is_reported_landed_in_a_window_of_one_block() {
        let mut publisher = Publisher::new(
            MemoryDa::default(),
            PublisherConfig {
                uniqueness_window: 1,
                max_anchor_age: 1,
                ..config(8)
            },
            shielded_csv_core::testing::test_publisher(),
        );
        publisher.submit(sigil(1)).unwrap();
        publisher.flush().await.unwrap();
        assert_eq!(scan(&mut publisher, 0).accepted, 1);
        assert!(
            !publisher
                .validator()
                .lock()
                .unwrap()
                .is_repeat(&sigil(1).published())
        );
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::Landed));
        advance(&mut publisher, 1, 1);
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::StaleAnchor));
    }

    /// Under validator sequencing a queued sigil goes stale when more blocks
    /// are sequenced ahead of it than its receipt allowed for, as after a
    /// restart with a smaller block size, and leaves the queue then; a new
    /// sigil under its key takes its place and is sequenced.
    #[test]
    fn a_dead_queued_sigil_gives_way_under_validator_sequencing() {
        use shielded_csv_core::testing::test_validator;
        let ledger = Ledger::new(LedgerConfig {
            consensus: Consensus::new(4, 8).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(8)
        });
        let mut publisher =
            Publisher::with_ledger(MemoryDa::default(), short(4), None, share(ledger))
                .sequencing_with(test_validator());
        for i in 10..18 {
            publisher.submit(sigil(i)).unwrap();
        }
        let held = publisher.submit(sigil(1)).unwrap();
        publisher.config.max_bundle_size = 1;
        for _ in 0..3 {
            assert!(publisher.sequence().is_some());
        }
        assert!(!dead(&publisher, &sigil(1)));
        assert_eq!(publisher.submit(sigil(1)), Ok(held));

        // The fourth block leaves the held sigil dead, and the fillers ahead
        // of it: all leave the queue with it.
        assert!(publisher.sequence().is_some());
        assert!(dead(&publisher, &sigil(1)));
        assert_eq!(publisher.pending(), 0);
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::StaleAnchor));
        let replacement = shielded_csv_core::testing::sigil_anchored(1, tip(&publisher));
        let receipt = publisher.submit(replacement).unwrap();
        assert!(receipt_verifies(&publisher, &replacement, &receipt));
        assert_eq!(publisher.queue, vec![replacement]);
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::StaleAnchor));
        assert_eq!(publisher.sequence().unwrap().sigils, vec![replacement]);
        assert_eq!(publisher.submit(replacement), Err(SubmitError::Landed));
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::StaleAnchor));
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
        let bytes = publisher.bundle_carried_by(&sent[0]).unwrap();
        assert_eq!(
            decode_bundle(&bytes).unwrap().sigils,
            vec![sigil(1).published()]
        );
        let unknown = crate::da::memory::MemoryHandle {
            height: u32::MAX,
            hash: [0; 32],
        };
        assert!(publisher.bundle_carried_by(&unknown).is_none());

        scan(&mut publisher, 0);
        assert_eq!(
            publisher.unconfirmed(),
            Unconfirmed {
                queued: vec![],
                in_flight: None,
                additional_in_flight: vec![],
            }
        );
    }

    /// The queue file does not record the bundle size its sigils were
    /// admitted under. Reopened with the same size every receipt still
    /// holds; reopened with a smaller one, the sigils now too far back are
    /// counted, so the node can say so, and once their anchors expire they
    /// are dropped unpublished.
    #[tokio::test]
    async fn a_smaller_bundle_size_on_restart_is_counted_against_the_queue() {
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-bundle-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
        // `A` = 4: a genesis-anchored sigil may have three blocks ahead of it.
        let config = |max_bundle_size| PublisherConfig {
            max_anchor_age: 4,
            uniqueness_window: 8,
            ..config(max_bundle_size)
        };
        {
            let mut publisher = Publisher::open(da.clone(), config(4), key(), dir.clone()).unwrap();
            for i in 0..16 {
                publisher.submit(sigil(i)).unwrap();
            }
            assert_eq!(publisher.submit(sigil(16)), Err(SubmitError::Backlogged));
            assert_eq!(publisher.queued_past_admission_bound(), 0);
        }
        {
            let same = Publisher::open(da.clone(), config(4), key(), dir.clone()).unwrap();
            assert_eq!(same.queued_past_admission_bound(), 0);
            let larger = Publisher::open(da.clone(), config(8), key(), dir.clone()).unwrap();
            assert_eq!(larger.queued_past_admission_bound(), 0);
        }

        // Two per bundle: positions 8 and up now have four blocks ahead.
        let mut smaller = Publisher::open(da.clone(), config(2), key(), dir.clone()).unwrap();
        assert_eq!(smaller.pending(), 16);
        assert_eq!(smaller.queued_past_admission_bound(), 8);
        // The first four bundles go out; a fifth could age out their receipts.
        let sent = smaller.flush().await.unwrap();
        assert_eq!(sent.len(), 4);
        assert_eq!(smaller.pending(), 8);
        assert_eq!(smaller.queued_past_admission_bound(), 8);
        let mut accepted = 0;
        for handle in sent {
            accepted += scan(&mut smaller, handle.height).accepted;
        }
        assert_eq!(accepted, 8);
        // The eight counted sigils held receipts and expired. They are not
        // signed into bundles consensus would refuse whole, and they do not
        // stand ahead of a sigil submitted now.
        assert_eq!(
            smaller.pending(),
            0,
            "dropped by the block that killed them"
        );
        assert_eq!(smaller.queued_past_admission_bound(), 0);
        assert!(smaller.flush().await.unwrap().is_empty());
        let saved: Vec<Sigil> =
            shielded_csv_core::wire::decode_exact(&std::fs::read(dir.join(QUEUE_FILE)).unwrap())
                .unwrap();
        assert!(saved.is_empty(), "the queue file lost them too");
        let fresh = shielded_csv_core::testing::sigil_anchored(100, tip(&smaller));
        assert!(smaller.submit(fresh).is_ok());
        let sent = smaller.flush().await.unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(scan(&mut smaller, sent[0].height).accepted, 1);
        assert!(da.payloads(5).is_none(), "five bundles in all");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A queued sigil whose signature does not verify over the ledger's
    /// root at its count, as one loaded from a queue file before the ledger
    /// reached that count may be, is dropped when its bundle is taken: the
    /// bundle carries the valid one alone, and the queue file loses both.
    #[tokio::test]
    async fn a_bundle_drops_a_queued_sigil_whose_signature_fails() {
        let dir = std::env::temp_dir().join(format!(
            "shielded-csv-publisher-unsigned-queue-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
        let mut publisher = Publisher::open(da.clone(), config(8), key(), dir.clone()).unwrap();
        let forged = Sigil {
            t: [0xff; 16],
            ..sigil(2)
        };
        assert!(!forged.verify(&root(&publisher)));
        publisher.queue.extend([sigil(1), forged]);
        let sent = publisher.flush().await.unwrap();
        assert_eq!(sent.len(), 1);
        let bundle = decode_bundle(&da.payloads(sent[0].height).unwrap()[0]).unwrap();
        assert_eq!(bundle.sigils, vec![sigil(1).published()]);
        assert_eq!(publisher.pending(), 0);
        let saved: Vec<Sigil> =
            shielded_csv_core::wire::decode_exact(&std::fs::read(dir.join(QUEUE_FILE)).unwrap())
                .unwrap();
        assert!(saved.is_empty());
        // A queue of the forged sigil alone sends nothing, and keeps nothing.
        publisher.queue.push(forged);
        assert!(publisher.flush().await.unwrap().is_empty());
        assert_eq!(publisher.pending(), 0);
        let saved: Vec<Sigil> =
            shielded_csv_core::wire::decode_exact(&std::fs::read(dir.join(QUEUE_FILE)).unwrap())
                .unwrap();
        assert!(saved.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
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

        // All outstanding bundles still count toward the admission bound.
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
            shielded_csv_core::testing::test_publisher(),
        );
        for i in 0..3 {
            assert!(publisher.submit(sigil(i)).is_ok());
        }
        assert_eq!(publisher.submit(sigil(3)), Err(SubmitError::Backlogged));
        assert!(publisher.submit(sigil(0)).is_ok());
        assert_eq!(publisher.pending(), 3);
    }

    #[tokio::test]
    async fn one_flush_sends_every_bundle_and_tracks_each_landing() {
        let mut publisher = publisher(2);
        for i in 1..=5 {
            publisher.submit(sigil(i)).unwrap();
        }
        let handles = publisher.flush().await.unwrap();
        assert_eq!(handles.len(), 3);
        assert_eq!(publisher.pending(), 0);
        assert!(publisher.flush().await.unwrap().is_empty());
        // The partial tail lands first.
        let outcome = publisher.ingest_block(0, publisher.da.payloads(handles[2].height).unwrap());
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));
        assert_eq!(publisher.submit(sigil(5)), Err(SubmitError::Landed));
        let together = handles[..2]
            .iter()
            .flat_map(|h| publisher.da.payloads(h.height).unwrap())
            .collect::<Vec<_>>();
        let outcome = publisher.ingest_block(1, together);
        assert_eq!((outcome.accepted, outcome.rejected), (4, 0));
        assert!(publisher.in_flight_bundles().is_empty());
    }

    #[tokio::test]
    async fn a_later_bundle_cannot_age_out_an_outstanding_receipt() {
        let mut publisher = Publisher::new(
            MemoryDa::default(),
            PublisherConfig {
                max_anchor_age: 2,
                ..config(1)
            },
            shielded_csv_core::testing::test_publisher(),
        );
        publisher.submit(sigil(1)).unwrap();
        publisher.submit(sigil(2)).unwrap();
        let handles = publisher.flush().await.unwrap();
        assert_eq!(handles.len(), 2);
        let later = publisher.da.payloads(handles[1].height).unwrap();
        assert_eq!(publisher.ingest_block(0, later).accepted, 1);
        publisher
            .submit(shielded_csv_core::testing::sigil_anchored(
                3,
                tip(&publisher),
            ))
            .unwrap();
        assert!(
            publisher.flush().await.unwrap().is_empty(),
            "the first anchor must land next"
        );
        let first = publisher.da.payloads(handles[0].height).unwrap();
        assert_eq!(publisher.ingest_block(1, first).accepted, 1);
        assert_eq!(publisher.flush().await.unwrap().len(), 1);
    }

    #[test]
    fn duplicate_carriers_log_each_landing_and_one_ingestion_per_payload() {
        for mode in [Sequencing::L1, Sequencing::Validator] {
            let dir = std::env::temp_dir().join(format!(
                "shielded-csv-duplicate-carriers-{mode:?}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let da = MemoryDa::default();
            let mut publisher = match mode {
                Sequencing::L1 => l1_publisher(&da, &dir, &dir).unwrap(),
                Sequencing::Validator => sequencing_publisher(&da, &dir, &dir),
            };
            let mut publish = |i| {
                publisher.submit(sigil(i)).unwrap();
                if mode == Sequencing::Validator {
                    publisher.sequence().unwrap();
                }
                publisher.next_bundle().unwrap()
            };
            let (a, first) = publish(1);
            let (b, second) = publish(2);
            publisher
                .commit_block(0, [1; 32], [&first, &second, &first])
                .unwrap();
            let mut landings = Vec::new();
            let mut ingestions = Vec::new();
            for line in std::fs::read_to_string(dir.join(LOG_FILE)).unwrap().lines() {
                match serde_json::from_str::<Event<crate::da::memory::MemoryHandle>>(line).unwrap()
                {
                    Event::Landed { bid, .. } => landings.push(bid),
                    Event::Ingested { bid, .. } => ingestions.push(bid),
                    _ => {}
                }
            }
            assert_eq!(landings, [hex::encode(a), hex::encode(b), hex::encode(a)]);
            assert_eq!(ingestions, [hex::encode(a), hex::encode(b)], "{mode:?}");
            drop(publisher);
            std::fs::remove_dir_all(dir).unwrap();
        }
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

    /// A [`MemoryDa`] that says which generation chosen handles were
    /// published for, and notes the landings it is told were recorded.
    #[derive(Default)]
    struct GenerationDa {
        inner: MemoryDa,
        of: std::sync::Mutex<std::collections::HashMap<String, u64>>,
        recorded: std::sync::Mutex<Vec<String>>,
        /// The height each [`recorded`](NullifierDa::recorded) call gave.
        heights: std::sync::Mutex<Vec<(String, u32)>>,
        unrecorded: std::sync::Mutex<Vec<(String, Vec<u8>)>>,
        revoked: std::sync::Mutex<Vec<String>>,
        held: std::sync::Mutex<Vec<(String, Vec<u8>, u32)>>,
    }

    impl NullifierDa for GenerationDa {
        type Handle = crate::da::memory::MemoryHandle;
        type Error = std::convert::Infallible;
        type Scanner = <MemoryDa as NullifierDa>::Scanner;
        const MAY_LAG: bool = false;

        async fn publish(&self, data: &[u8], generation: u64) -> Result<Self::Handle, Self::Error> {
            self.inner.publish(data, generation).await
        }
        async fn known(&self, handle: &Self::Handle, data: &[u8]) -> Result<bool, Self::Error> {
            self.inner.known(handle, data).await
        }
        fn generation(&self, handle: &str, _data: &[u8]) -> Option<u64> {
            self.of.lock().unwrap().get(handle).copied()
        }
        fn revoked(&self, handle: &str, _data: &[u8]) {
            self.revoked.lock().unwrap().push(handle.to_string());
        }
        fn recorded_handles(&self) -> Vec<(String, Vec<u8>, u32)> {
            self.held.lock().unwrap().clone()
        }
        fn recorded(&self, handle: &str, _data: &[u8], height: u32) {
            self.recorded.lock().unwrap().push(handle.to_string());
            (self.heights.lock().unwrap()).push((handle.to_string(), height));
        }
        fn unrecorded(&self) -> Vec<(String, Vec<u8>)> {
            self.unrecorded.lock().unwrap().clone()
        }
        async fn tip_height(&self) -> Result<Option<u32>, Self::Error> {
            self.inner.tip_height().await
        }
        async fn block_hash(&self, height: u32) -> Result<Option<[u8; 32]>, Self::Error> {
            self.inner.block_hash(height).await
        }
        fn scanner(&self, from_height: u32) -> Self::Scanner {
            self.inner.scanner(from_height)
        }
    }

    /// The same bytes published again are a new generation, which must land
    /// itself: a carrier the DA backend knows was sent for the earlier one
    /// is not logged as its landing unless the ledger accepted a sigil from
    /// it, since an acceptance is the bundle's whichever copy brought it.
    /// One of the current generation is, and the backend is told of each
    /// once the log has it. The log keeps the attribution, so a rescan after
    /// the backend forgot the carrier does not count it either. A carrier
    /// neither knows counts by its payload, as before.
    #[tokio::test]
    async fn a_landing_counts_for_the_generation_it_was_published_for() {
        let mut repeated = Publisher::new(
            GenerationDa::default(),
            config(8),
            shielded_csv_core::testing::test_publisher(),
        );
        repeated.submit(sigil(1)).unwrap();
        let (bid, bytes) = repeated.next_bundle().unwrap();
        let earlier = repeated.generation(bid);
        repeated.record(Event::Published {
            bytes: hex::encode(&bytes),
        });
        let current = repeated.generation(bid);
        assert!(current > earlier);
        let of = |handle: &str, generation| {
            (repeated.da.of.lock().unwrap()).insert(handle.into(), generation)
        };
        of("old", earlier);
        of("new", current);
        let landings = |repeated: &Publisher<GenerationDa>| repeated.index.landed(bid);
        repeated.commit_scanned(0, [9; 32], &[]).unwrap();
        repeated
            .commit_scanned(1, [1; 32], &[("old".into(), bytes.clone())])
            .unwrap();
        assert!(landings(&repeated), "an earlier generation's accepted copy");
        assert!(
            (repeated.accepted_known(&repeated.validator.lock().unwrap(), bid)),
            "and its acceptance is on record"
        );
        assert_eq!(*repeated.da.recorded.lock().unwrap(), ["old"]);
        repeated.record(Event::Reorg { fork: 0 });
        assert!(!landings(&repeated));
        repeated.da.of.lock().unwrap().remove("old");
        // The ledger keeps what it accepted, so this copy gives nothing.
        repeated
            .commit_scanned(2, [2; 32], &[("old".into(), bytes.clone())])
            .unwrap();
        assert!(!landings(&repeated), "attributed by the log");
        repeated
            .commit_scanned(3, [3; 32], &[("new".into(), bytes.clone())])
            .unwrap();
        assert!(landings(&repeated));
        assert_eq!(*repeated.da.recorded.lock().unwrap(), ["old", "old", "new"]);
        // Its scanned carrier is a handle of the current generation, which a
        // retry asks about even if its broadcast was never answered; the
        // earlier generation's is not.
        assert_eq!(repeated.index.current_carriers(bid), ["new"]);

        let mut fallback = publisher(8);
        fallback.submit(sigil(2)).unwrap();
        let (bid, bytes) = fallback.next_bundle().unwrap();
        fallback
            .commit_scanned(0, [1; 32], &[("unknown".into(), bytes)])
            .unwrap();
        assert!(fallback.index.landed(bid));
    }

    /// A word the DA backend did not keep is given again: before each
    /// flush, for every carrier it still holds unrecorded that the log has a
    /// standing scan of, latest scan last. A scan a reorganisation dropped
    /// is not one, and a word it holds for such a scan, which its
    /// revocation did not reach, is withdrawn.
    #[tokio::test]
    async fn scanned_carriers_are_acknowledged_again() {
        let mut publisher = Publisher::new(
            GenerationDa::default(),
            config(8),
            shielded_csv_core::testing::test_publisher(),
        );
        publisher.submit(sigil(1)).unwrap();
        let (bid, bytes) = publisher.next_bundle().unwrap();
        let generation = publisher.generation(bid);
        for handle in ["late", "early", "dropped"] {
            (publisher.da.of.lock().unwrap()).insert(handle.into(), generation);
        }
        for (height, handle) in [(0, "early"), (1, "late"), (2, "dropped")] {
            publisher
                .commit_scanned(
                    height,
                    [height as u8 + 1; 32],
                    &[(handle.into(), bytes.clone())],
                )
                .unwrap();
        }
        let carrier = |handle: &str, data: &[u8]| (handle.to_string(), data.to_vec());
        let held = |handle: &str, data: &[u8], height| (handle.to_string(), data.to_vec(), height);
        // What the backend holds a word for is what a reorganisation looks
        // at, not every scan the log has.
        *publisher.da.held.lock().unwrap() = vec![held("dropped", &bytes, 2)];
        publisher.record(Event::Reorg { fork: 1 });
        publisher.da.recorded.lock().unwrap().clear();
        // A carrier is its handle and payload: a standing scan of "late"
        // says nothing of another payload's carrier under that handle.
        *publisher.da.unrecorded.lock().unwrap() = vec![
            carrier("dropped", &bytes),
            carrier("late", b"other"),
            carrier("late", &bytes),
            carrier("never", &bytes),
            carrier("early", &bytes),
        ];
        assert_eq!(*publisher.da.revoked.lock().unwrap(), ["dropped"]);
        publisher.da.revoked.lock().unwrap().clear();
        // "late" is held at the height the log has, and still told again
        // after "early", another carrier of its payload, so it stays last.
        *publisher.da.held.lock().unwrap() = vec![
            held("dropped", &bytes, 2),
            held("early", b"other", 0),
            held("late", &bytes, 1),
        ];
        publisher.flush().await.unwrap();
        assert_eq!(*publisher.da.revoked.lock().unwrap(), ["dropped", "early"]);
        assert_eq!(*publisher.da.recorded.lock().unwrap(), ["early", "late"]);
    }

    /// A flush with every held word at the height the log has, and nothing
    /// unrecorded, tells the DA backend nothing. Once an earlier carrier of
    /// the same payload is told again, the held one is too, after it, so
    /// the latest scan stays the one the backend keeps.
    #[tokio::test]
    async fn a_held_carrier_at_its_logged_height_is_not_told_again() {
        let mut publisher = Publisher::new(
            GenerationDa::default(),
            config(8),
            shielded_csv_core::testing::test_publisher(),
        );
        publisher.submit(sigil(1)).unwrap();
        let (bid, bytes) = publisher.next_bundle().unwrap();
        let generation = publisher.generation(bid);
        for (height, handle) in [(2, "early"), (3, "landed")] {
            (publisher.da.of.lock().unwrap()).insert(handle.into(), generation);
            publisher
                .commit_scanned(
                    height,
                    [height as u8 + 1; 32],
                    &[(handle.into(), bytes.clone())],
                )
                .unwrap();
        }
        *publisher.da.held.lock().unwrap() = vec![("landed".into(), bytes.clone(), 3)];
        publisher.da.recorded.lock().unwrap().clear();
        publisher.flush().await.unwrap();
        assert!(publisher.da.recorded.lock().unwrap().is_empty());
        assert!(publisher.da.revoked.lock().unwrap().is_empty());
        *publisher.da.unrecorded.lock().unwrap() = vec![("early".into(), bytes)];
        publisher.flush().await.unwrap();
        assert_eq!(*publisher.da.recorded.lock().unwrap(), ["early", "landed"]);
    }

    /// A reorganisation can mine the same carrier again lower down. If the
    /// DA backend kept neither the revocation nor the rescan, it still holds
    /// its word for that carrier at the dropped height, which it does not
    /// list as unrecorded: the reconciliation gives it the height the log
    /// has.
    #[tokio::test]
    async fn a_held_carrier_is_given_the_height_the_log_has() {
        let mut publisher = Publisher::new(
            GenerationDa::default(),
            config(8),
            shielded_csv_core::testing::test_publisher(),
        );
        publisher.submit(sigil(1)).unwrap();
        let (bid, bytes) = publisher.next_bundle().unwrap();
        let generation = publisher.generation(bid);
        (publisher.da.of.lock().unwrap()).insert("relanded".into(), generation);
        publisher
            .commit_scanned(3, [4; 32], &[("relanded".into(), bytes.clone())])
            .unwrap();
        // Held at the height a reorganisation dropped.
        *publisher.da.held.lock().unwrap() = vec![("relanded".into(), bytes, 5)];
        publisher.da.heights.lock().unwrap().clear();
        publisher.flush().await.unwrap();
        assert_eq!(
            *publisher.da.heights.lock().unwrap(),
            [("relanded".to_string(), 3)]
        );
        assert!(publisher.da.revoked.lock().unwrap().is_empty());
    }

    /// A handle recorded for a bundle is not recorded a second time, as when
    /// a backend sends the same transaction again and answers with it.
    #[tokio::test]
    async fn a_handle_the_bundle_already_has_is_not_recorded_again() {
        let mut publisher = publisher(8);
        publisher.da.mine(vec![]);
        publisher.submit(sigil(1)).unwrap();
        let sent = publisher.flush().await.unwrap();
        let (bid, _, handles) = publisher.watched().remove(0);
        assert_eq!(handles, sent);

        publisher.broadcast(bid, sent[0]);
        assert_eq!(publisher.watched()[0].2, sent);
        let other = publisher.da.publish(b"elsewhere", 0).await.unwrap();
        publisher.broadcast(bid, other);
        assert_eq!(publisher.watched()[0].2, [sent[0], other]);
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
    /// publisher still holds every unconfirmed bundle across an index rebuild.
    #[tokio::test]
    async fn the_queue_and_log_survive_a_restart() {
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-publisher-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
        {
            let mut publisher = Publisher::open(da.clone(), config(2), key(), dir.clone()).unwrap();
            for i in 1..=3 {
                publisher.submit(sigil(i)).unwrap();
            }
            publisher.flush().await.unwrap();
        }
        let mut publisher = Publisher::open(da.clone(), config(2), key(), dir.clone()).unwrap();
        assert_eq!(publisher.pending(), 0);
        assert_eq!(publisher.in_flight_bundles().len(), 2);
        assert!(
            publisher.flush().await.unwrap().is_empty(),
            "still in flight"
        );
        publisher
            .commit_block(0, [1; 32], da.payloads(0).unwrap())
            .unwrap();
        assert!(publisher.flush().await.unwrap().is_empty());
        assert_eq!(
            publisher.replayed_log_events, 0,
            "the index was already up to date with the log"
        );
        let in_flight = publisher.in_flight_bundle();
        drop(publisher);
        // The index is derived: without it the whole log is replayed.
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(dir.join(format!("publisher-index.sqlite{suffix}")));
        }
        let mut publisher = Publisher::open(da.clone(), config(2), key(), dir.clone()).unwrap();
        assert!(publisher.replayed_log_events > 0);
        assert_eq!(publisher.in_flight_bundle(), in_flight);
        assert!(
            publisher.flush().await.unwrap().is_empty(),
            "still in flight"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A nullifier takes another pair while the window still holds an
    /// earlier one, so a bundle in flight can carry a nullifier the window
    /// still holds. After a restart that old occurrence
    /// must not pass for the bundle having landed: it is still in flight,
    /// watched, and published again if the DA layer never got it.
    #[tokio::test]
    async fn a_restart_does_not_take_a_reused_nullifier_for_its_bundle_landing() {
        let dir = std::env::temp_dir().join(format!("shielded-csv-reused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
        // `B` = 2: after two blocks the first is the one about to leave.
        let config = PublisherConfig {
            max_anchor_age: 2,
            uniqueness_window: 2,
            ..config(8)
        };
        let commit = |publisher: &mut Publisher<MemoryDa>, height: u32| {
            let payloads = publisher.da.payloads(height).unwrap();
            publisher
                .commit_block(height, [height as u8; 32], payloads)
                .unwrap()
        };
        let reused = {
            let mut publisher = Publisher::open(da.clone(), config, key(), dir.clone()).unwrap();
            publisher.submit(sigil(1)).unwrap();
            publisher.flush().await.unwrap();
            assert_eq!(commit(&mut publisher, 0).accepted, 1);
            let second = shielded_csv_core::testing::sigil_anchored(2, tip(&publisher));
            publisher.submit(second).unwrap();
            publisher.flush().await.unwrap();
            assert_eq!(commit(&mut publisher, 1).accepted, 1);

            // The same key as sigil(1), over a new state, at the new root.
            let mut seed = [0u8; 32];
            seed[..16].copy_from_slice(&1u128.to_le_bytes());
            let reused = IDSeed(seed)
                .genesis_privkey(&shielded_csv_core::hash::ZERO_DIGEST)
                .sign_account_state(
                    &AccountStateCommitment::dummy(1_000_001),
                    &tip(&publisher),
                    [0; 16],
                );
            assert_eq!(reused.nullifier(), sigil(1).nullifier());
            publisher.submit(reused).unwrap();
            // Signed and logged, then the process dies before the broadcast.
            publisher.next_bundle().unwrap();
            assert!(publisher.in_flight_bundle().is_some());
            reused
        };

        let mut publisher = Publisher::open(da.clone(), config, key(), dir.clone()).unwrap();
        assert!(
            publisher.in_flight_bundle().is_some(),
            "the bundle never reached the DA layer and is still in flight"
        );
        assert_eq!(publisher.flush().await.unwrap().len(), 1, "published again");
        assert_eq!(commit(&mut publisher, 2).accepted, 1);
        let ledger = publisher.validator().lock().unwrap();
        let anchor = ledger.ledger_ref_at(reused.anchor).unwrap();
        let record =
            shielded_csv_core::ledger::sigil_log::SigilRecord::of(&reused, anchor, key().public());
        assert!(ledger.accepted_root(&record).is_some());
        drop(ledger);
        assert!(publisher.in_flight_bundle().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Before it signs a block, a validator checks that its block store
    /// holds the ledger's last block: an empty ledger passes, a restart over
    /// the store that signed passes, as does a store ahead of the ledger (a
    /// block signed and never applied); a store copied before the last
    /// blocks were signed is refused, and the check reserves no leaf.
    #[test]
    fn a_block_store_behind_the_ledger_refuses_to_sequence() {
        use shielded_csv_core::testing::{TEST_SERVICE_LEAVES, validator_key, validator_key_with};
        use shielded_csv_core::validator::Duties;
        let base =
            std::env::temp_dir().join(format!("shielded-csv-block-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (leaves, copy) = (base.join("leaves"), base.join("copy"));
        std::fs::create_dir_all(&leaves).unwrap();
        std::fs::create_dir_all(&copy).unwrap();
        let key = |dir: &Path| {
            let duties = Duties::of(TEST_SERVICE_LEAVES).unwrap();
            let stores =
                crate::validator::duty_stores(dir, &validator_key(5).service_key(), &duties)
                    .unwrap();
            validator_key_with(5, stores)
        };
        let ledger = share(Ledger::<Pruned>::new(LedgerConfig {
            consensus: Consensus::new(4, 8).with_sequencing(Sequencing::Validator),
            validator: Some(validator_key(5).service_key()),
            ..LedgerConfig::new(8)
        }));
        let publisher = |dir: &Path| {
            Publisher::with_ledger(MemoryDa::default(), short(1), None, ledger.clone())
                .sequencing_with(key(dir))
        };
        let mut running = publisher(&leaves);
        assert_eq!(running.check_block_store(), Ok(()), "an empty ledger");
        running.submit(sigil(10)).unwrap();
        running.sequence().unwrap();
        for name in ["roots.leaves", "blocks.leaves", "receipts.leaves"] {
            std::fs::copy(leaves.join(name), copy.join(name)).unwrap();
        }
        for i in 11..13 {
            running.submit(sigil(i)).unwrap();
            running.sequence().unwrap();
        }
        drop(running);

        let restarted = publisher(&leaves);
        assert_eq!(restarted.check_block_store(), Ok(()));
        let (network, root) = {
            let ledger = ledger.lock().unwrap();
            assert_eq!(ledger.history_leaf_count(), 4);
            (ledger.network(), ledger.root())
        };
        restarted
            .validator_key()
            .sign_block_for_testing(&network, 4, &[], &root)
            .unwrap();
        assert_eq!(restarted.check_block_store(), Ok(()), "the store ahead");
        drop(restarted);

        let before = std::fs::read(copy.join("blocks.leaves")).unwrap();
        let rolled_back = publisher(&copy);
        let refused = rolled_back.check_block_store().unwrap_err();
        assert!(refused.contains("no record of block 3"), "{refused}");
        drop(rolled_back);
        assert_eq!(std::fs::read(copy.join("blocks.leaves")).unwrap(), before);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A validator-sequencing publisher over a ledger in `ledger_dir` and
    /// its log in `log_dir`.
    fn sequencing_publisher(
        da: &MemoryDa,
        ledger_dir: &Path,
        log_dir: &Path,
    ) -> Publisher<MemoryDa> {
        use shielded_csv_core::ledger::LedgerConfig;
        use shielded_csv_core::parameters::Consensus;
        use shielded_csv_core::testing::test_validator;
        let ledger = Ledger::open(
            LedgerConfig {
                consensus: Consensus::new(MAX_ANCHOR_AGE, 200)
                    .with_sequencing(Sequencing::Validator),
                validator: Some(test_validator().service_key()),
                ..LedgerConfig::new(200)
            },
            ledger_dir.to_path_buf(),
        )
        .unwrap();
        let mut publisher = Publisher::with_ledger(da.clone(), config(8), None, share(ledger))
            .sequencing_with(test_validator());
        publisher.persist(log_dir).unwrap();
        publisher
    }

    /// Under validator sequencing a block is logged in full before the
    /// ledger checkpoints it: a ledger that lost the block (as after a crash
    /// between the two) gets it back from the log on restart, and the queue
    /// no longer holds its sigils. Blocks not yet posted are posted after
    /// the restart.
    #[tokio::test]
    async fn a_sequenced_block_survives_a_restart() {
        let base =
            std::env::temp_dir().join(format!("shielded-csv-sequencing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (log, ledger_dir, lost) = (base.join("log"), base.join("ledger"), base.join("lost"));
        let da = MemoryDa::default();
        let root = {
            let mut publisher = sequencing_publisher(&da, &ledger_dir, &log);
            publisher.submit(sigil(1)).unwrap();
            publisher.submit(sigil(2)).unwrap();
            let block = publisher.sequence().unwrap();
            assert_eq!(publisher.pending(), 0);
            block.root
        };
        // Reopened over a ledger that never checkpointed the block.
        let publisher = sequencing_publisher(&da, &lost, &log);
        assert_eq!(publisher.validator().lock().unwrap().root(), root);
        assert_eq!(publisher.pending(), 0);
        drop(publisher);
        // Reopened over the ledger that has it: nothing to replay, and the
        // block, never posted, goes out in a batch.
        let mut publisher = sequencing_publisher(&da, &ledger_dir, &log);
        assert_eq!(publisher.validator().lock().unwrap().root(), root);
        assert_eq!(publisher.flush().await.unwrap().len(), 1);
        assert!(publisher.flush().await.unwrap().is_empty(), "in flight");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A validator-sequencing publisher whose ledger is configured with a
    /// genesis deposit, so the ledger builds block 1 itself.
    fn deposit_publisher(
        da: &MemoryDa,
        ledger_dir: &Path,
        log_dir: &Path,
    ) -> io::Result<Publisher<MemoryDa>> {
        use shielded_csv_core::claim::deposit::GenesisDeposit;
        use shielded_csv_core::ledger::LedgerConfig;
        use shielded_csv_core::parameters::Consensus;
        use shielded_csv_core::testing::test_validator;
        let ledger = Ledger::open(
            LedgerConfig {
                consensus: Consensus::new(MAX_ANCHOR_AGE, 200)
                    .with_sequencing(Sequencing::Validator),
                validator: Some(test_validator().service_key()),
                genesis_deposit: Some(GenesisDeposit {
                    recipient: shielded_csv_core::resource::id::Address([7; 32]),
                    amount: shielded_csv_core::resource::value::Value(70),
                }),
                ..LedgerConfig::new(200)
            },
            ledger_dir.to_path_buf(),
        )?;
        let mut publisher = Publisher::with_ledger(da.clone(), config(8), None, share(ledger))
            .sequencing_with(test_validator());
        publisher.persist(log_dir)?;
        Ok(publisher)
    }

    /// Under validator sequencing with a genesis deposit the ledger builds
    /// block 1 itself and the first signed block is block 2, so the log
    /// never holds block 1. A publisher opens beside that block on new
    /// directories, restarts before and after it signs, replays a logged
    /// block its ledger lost, and still refuses a ledger ahead of its log,
    /// a log with a gap, a log holding a block 1 of its own, and a log
    /// whose tip has another root.
    #[tokio::test]
    async fn a_publisher_starts_beside_the_ledger_s_own_block_one() {
        use shielded_csv_core::testing::sigil_anchored;
        let base = std::env::temp_dir().join(format!(
            "shielded-csv-deposit-recovery-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let (log, ledger_dir) = (base.join("log"), base.join("ledger"));
        let da = MemoryDa::default();
        let refused = |result: io::Result<Publisher<MemoryDa>>, expected: &str| {
            let error = result.err().expect("the publisher opened");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
            assert!(error.to_string().contains(expected), "{error}");
        };

        // New, empty directories: block 1 is the ledger's own.
        let publisher = deposit_publisher(&da, &ledger_dir, &log).unwrap();
        let deposit_root = root(&publisher);
        assert_eq!(
            publisher.validator().lock().unwrap().history_leaf_count(),
            2
        );
        assert_eq!(publisher.sequenced_count(), 0);
        assert!(publisher.sequenced_blocks(None, 10).is_empty());
        drop(publisher);
        // Restarted before any block is signed.
        let mut publisher = deposit_publisher(&da, &ledger_dir, &log).unwrap();
        assert_eq!(root(&publisher), deposit_root);
        publisher.submit(sigil(1)).unwrap();
        let second = publisher.sequence().unwrap();
        assert_eq!(second.ordinal, 2);
        assert_eq!(publisher.sequenced_count(), 1);
        assert_eq!(publisher.sequenced_blocks(None, 10)[0].block, second);
        drop(publisher);
        // Logged but not checkpointed: a ledger that lost block 2 (here, a
        // new one) gets it back from the log.
        let lost = base.join("lost");
        let publisher = deposit_publisher(&da, &lost, &log).unwrap();
        assert_eq!(root(&publisher), second.root);
        drop(publisher);
        // Restarted after one: nothing to replay, the block goes out, and
        // the next is block 3.
        let mut publisher = deposit_publisher(&da, &ledger_dir, &log).unwrap();
        assert_eq!(root(&publisher), second.root);
        assert_eq!(publisher.flush().await.unwrap().len(), 1);
        publisher
            .submit(sigil_anchored(2, at(&publisher, second.root)))
            .unwrap();
        let third = publisher.sequence().unwrap();
        assert_eq!(third.ordinal, 3);
        assert_eq!(publisher.sequenced_count(), 2);
        drop(publisher);
        let publisher = deposit_publisher(&da, &ledger_dir, &log).unwrap();
        assert_eq!(root(&publisher), third.root);
        drop(publisher);
        let publisher = deposit_publisher(&da, &base.join("lost-both"), &log).unwrap();
        assert_eq!(root(&publisher), third.root);
        drop(publisher);

        // A ledger ahead of the log beyond its own block: a new log beside
        // the ledger that holds blocks 2 and 3.
        refused(
            deposit_publisher(&da, &ledger_dir, &base.join("empty-log")),
            "publisher log conflicts with ledger history",
        );
        // The version line and the signed blocks of a log, less any block
        // in `dropped`, as a new log in `dir`.
        let signed_only = |from: &Path, dir: &Path, dropped: &[&L2Block]| {
            std::fs::create_dir_all(dir).unwrap();
            let events = std::fs::read_to_string(from.join(LOG_FILE)).unwrap();
            let kept: String = events
                .lines()
                .filter(|line| {
                    line.contains("\"event\":\"version\"")
                        || (line.contains("\"event\":\"sequenced\"")
                            && !dropped
                                .iter()
                                .any(|block| line.contains(&hex::encode(block.encode()))))
                })
                .map(|line| format!("{line}\n"))
                .collect();
            std::fs::write(dir.join(LOG_FILE), kept).unwrap();
        };
        // A gap before a signed block: the log without block 2.
        let only_third = base.join("only-third");
        signed_only(&log, &only_third, &[&second]);
        refused(
            deposit_publisher(&da, &base.join("gap-ledger"), &only_third),
            "publisher log has a gap before a signed block",
        );
        // A log holding a signed block 1, as one from a network without
        // the deposit would: the ledger built block 1 itself.
        let plain_log = base.join("plain-log");
        let mut plain = sequencing_publisher(&da, &base.join("plain-ledger"), &plain_log);
        plain.submit(sigil(1)).unwrap();
        let plain_first = plain.sequence().unwrap();
        assert_eq!(plain_first.ordinal, 1);
        plain.submit(sigil_anchored(5, tip(&plain))).unwrap();
        plain.sequence().unwrap();
        plain.submit(sigil_anchored(6, tip(&plain))).unwrap();
        assert_eq!(plain.sequence().unwrap().ordinal, 3);
        drop(plain);
        refused(
            deposit_publisher(&da, &base.join("beside-plain"), &plain_log),
            "publisher log conflicts with ledger history",
        );
        // A logged tip whose root differs from the ledger's: that log's
        // blocks 2 and 3, beside the ledger whose block 3 is the deposit
        // network's. Block 2's sigil is read over the ledger's root at its
        // count, which it was not signed over.
        let other_tip = base.join("other-tip");
        signed_only(&plain_log, &other_tip, &[&plain_first]);
        refused(
            deposit_publisher(&da, &ledger_dir, &other_tip),
            "invalid sigil signature in a sequenced block of the publisher log",
        );

        // A log of another consensus version beside a ledger holding only
        // its own block 1, as a deploy leaves after rebuilding it, is
        // refused as such; beside one holding signed blocks it is damage.
        let running = deposit_publisher(&da, &base.join("version-ledger"), &base.join("v"))
            .unwrap()
            .consensus_version;
        let other = base.join("other-version");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            other.join(LOG_FILE),
            format!("{{\"event\":\"version\",\"consensus\":{}}}\n", running - 1),
        )
        .unwrap();
        let error = deposit_publisher(&da, &base.join("rebuilt"), &other)
            .err()
            .unwrap();
        assert!(
            error
                .get_ref()
                .is_some_and(|inner| inner.is::<LogOfAnotherVersion>()),
            "{error}"
        );
        refused(deposit_publisher(&da, &ledger_dir, &other), "damaged");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// What the explorer lists under validator sequencing: every block the
    /// validator sequenced, newest first, each with where its batch stands,
    /// paged by ordinal.
    #[tokio::test]
    async fn sequenced_blocks_follow_each_block_to_its_batch_and_back() {
        let base = std::env::temp_dir().join(format!(
            "shielded-csv-sequenced-blocks-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let da = MemoryDa::default();
        // A block before the batch, so a reorganisation below it can drop it.
        da.mine(vec![]);
        let mut publisher = sequencing_publisher(&da, &base.join("ledger"), &base.join("log"));
        assert_eq!(publisher.sequencing(), Sequencing::Validator);
        assert_eq!(publisher.sequenced_count(), 0);
        assert!(publisher.sequenced_blocks(None, 10).is_empty());

        publisher.submit(sigil(1)).unwrap();
        publisher.sequence().unwrap();
        publisher.submit(sigil(2)).unwrap();
        publisher.sequence().unwrap();
        let states = |publisher: &Publisher<MemoryDa>, before, limit| {
            publisher
                .sequenced_blocks(before, limit)
                .into_iter()
                .map(|s| (s.block.ordinal, s.posting))
                .collect::<Vec<_>>()
        };
        assert_eq!(publisher.sequenced_count(), 2);
        assert_eq!(
            states(&publisher, None, 10),
            vec![(2, Posting::Sequenced), (1, Posting::Sequenced)]
        );

        // Both posted in one batch, in flight until it is scanned.
        let sent = publisher.flush().await.unwrap();
        assert_eq!(sent.len(), 1);
        publisher.submit(sigil(3)).unwrap();
        publisher.sequence().unwrap();
        let posted = Posting::Posted {
            handles: sent.clone(),
        };
        assert_eq!(
            states(&publisher, None, 10),
            vec![
                (3, Posting::Sequenced),
                (2, posted.clone()),
                (1, posted.clone())
            ]
        );
        assert_eq!(states(&publisher, Some(2), 10), vec![(1, posted.clone())]);
        assert_eq!(states(&publisher, None, 1), vec![(3, Posting::Sequenced)]);
        assert_eq!(states(&publisher, Some(3), 1), vec![(2, posted.clone())]);

        // Scanned back: landed at the DA block that carried it.
        scan(&mut publisher, sent[0].height);
        let landed = Posting::Landed {
            handles: sent.clone(),
            height: sent[0].height,
        };
        assert_eq!(
            states(&publisher, None, 10),
            vec![(3, Posting::Sequenced), (2, landed.clone()), (1, landed)]
        );
        assert_eq!(publisher.sequenced_count(), 3);

        // A reorganisation that drops the DA block posts the batch again:
        // its blocks are posted once more, under the new transaction too.
        da.reorg(0);
        da.mine(vec![]);
        publisher.reorganised(0);
        let again = publisher.flush().await.unwrap();
        assert_eq!(again.len(), 2, "the lost batch and the new block's");
        let reposted = Posting::Posted {
            handles: vec![sent[0], again[0]],
        };
        assert_eq!(
            states(&publisher, None, 10),
            vec![
                (
                    3,
                    Posting::Posted {
                        handles: vec![again[1]]
                    }
                ),
                (2, reposted.clone()),
                (1, reposted)
            ]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The bound refuses exactly what could not land in time: every one of
    /// the `A` sigils it accepts behind a full queue is ingested.
    #[tokio::test]
    async fn every_sigil_the_bound_accepts_lands() {
        let mut publisher = publisher(1);
        for i in 0..u128::from(MAX_ANCHOR_AGE) {
            publisher.submit(sigil(i)).unwrap();
        }
        assert_eq!(
            publisher.flush().await.unwrap().len(),
            MAX_ANCHOR_AGE as usize
        );
        for height in 0..MAX_ANCHOR_AGE {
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
        let dir = std::env::temp_dir().join(format!(
            "shielded-csv-publisher-forks-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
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
    /// restart between them follows the ledger. Each bundle stays in flight
    /// until checkpointed, and its sigils are removed from an older queue file.
    #[tokio::test]
    async fn a_restart_follows_the_ledger_and_trims_the_queue() {
        let dir = std::env::temp_dir().join(format!(
            "shielded-csv-publisher-crash-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
        {
            let mut publisher = Publisher::open(da.clone(), config(2), key(), dir.clone()).unwrap();
            for i in 1..=3 {
                publisher.submit(sigil(i)).unwrap();
            }
            let queue = std::fs::read(dir.join(QUEUE_FILE)).unwrap();
            publisher.flush().await.unwrap();
            // Crash after logging the landing, with the queue file from
            // before either bundle was signed.
            publisher.note_payloads(0, &da.payloads(0).unwrap());
            std::fs::write(dir.join(QUEUE_FILE), queue).unwrap();
        }
        let mut publisher = Publisher::open(da.clone(), config(2), key(), dir.clone()).unwrap();
        assert_eq!(
            publisher.pending(),
            0,
            "neither bundle returns to the queue"
        );
        assert!(
            publisher.flush().await.unwrap().is_empty(),
            "still in flight"
        );
        let outcome = publisher
            .commit_block(0, [1u8; 32], da.payloads(0).unwrap())
            .unwrap();
        assert_eq!(outcome.accepted, 2);
        assert!(publisher.flush().await.unwrap().is_empty());
        assert_eq!(publisher.in_flight_bundles().len(), 1);

        // Crash on the other side of the checkpoint, before the second
        // bundle's Ingested record reaches the log.
        let second = da.payloads(1).unwrap();
        publisher.note_payloads(1, &second);
        publisher
            .validator()
            .lock()
            .unwrap()
            .commit_block(1, [2; 32], second)
            .unwrap();
        drop(publisher);
        let mut reopened = Publisher::open(da, config(2), key(), dir.clone()).unwrap();
        assert!(reopened.in_flight_bundles().is_empty());
        assert_eq!(reopened.submit(sigil(3)), Err(SubmitError::Landed));
        assert!(reopened.flush().await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A bundle can land with a sigil the ledger refuses, as when the sigil
    /// went stale in the queue. If the process dies between the checkpoint
    /// of that block and the bundle's ingestion event, the logged landing is
    /// what shows the bundle was ingested: left outstanding, its anchor
    /// would expire and hold back every later bundle.
    #[tokio::test]
    async fn a_restart_ingests_a_checkpointed_bundle_with_a_refused_sigil() {
        let dir = std::env::temp_dir().join(format!(
            "shielded-csv-publisher-refused-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
        let config = PublisherConfig {
            max_anchor_age: 2,
            uniqueness_window: 8,
            ..config(2)
        };
        {
            let mut publisher = Publisher::open(da.clone(), config, key(), dir.clone()).unwrap();
            publisher.submit(sigil(1)).unwrap();
            publisher.flush().await.unwrap();
            let first = publisher
                .commit_block(0, [1; 32], da.payloads(0).unwrap())
                .unwrap();
            assert_eq!(first.accepted, 1);
            // Admission would answer the landed pair, so its repeat is
            // queued directly, beside a sigil the ledger accepts.
            publisher.queue.push(sigil(1));
            publisher
                .queue
                .push(shielded_csv_core::testing::sigil_anchored(
                    2,
                    tip(&publisher),
                ));
            assert_eq!(publisher.flush().await.unwrap().len(), 1);
            // The landing is logged and the block checkpointed; the process
            // dies before the ingestion event.
            let second = da.payloads(1).unwrap();
            publisher.note_payloads(1, &second);
            let outcome = publisher
                .validator()
                .lock()
                .unwrap()
                .commit_block(1, [2; 32], second)
                .unwrap();
            assert_eq!(outcome.accepted, 1, "one sigil accepted, one refused");
            assert_eq!(publisher.in_flight_bundles().len(), 1);
        }
        let mut reopened = Publisher::open(da.clone(), config, key(), dir.clone()).unwrap();
        assert!(reopened.in_flight_bundles().is_empty());
        assert!(reopened.watched().is_empty());
        // The refused sigil's genesis anchor is now too old to land. A later
        // bundle publishes all the same.
        let next = shielded_csv_core::testing::sigil_anchored(3, tip(&reopened));
        reopened.submit(next).unwrap();
        assert_eq!(reopened.flush().await.unwrap().len(), 1);
        let third = reopened
            .commit_block(2, [3; 32], da.payloads(2).unwrap())
            .unwrap();
        assert_eq!(third.accepted, 1);
        assert!(reopened.in_flight_bundles().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A crash mid-append leaves a partial last line in the log; the
    /// publisher drops it and opens.
    #[tokio::test]
    async fn a_torn_last_log_line_is_dropped() {
        let dir = std::env::temp_dir().join(format!(
            "shielded-csv-publisher-torn-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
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
        let dir = std::env::temp_dir().join(format!(
            "shielded-csv-publisher-corrupt-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let da = MemoryDa::default();
        let key = shielded_csv_core::testing::test_publisher;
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
        use shielded_csv_core::ledger::accumulator::Window;
        use shielded_csv_core::ledger::accumulator::{Accumulator, NonInclusionAccumulator};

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
                    shielded_csv_core::testing::test_publisher(),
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

            // Every published pair is now in the window.
            for sigil in &sigils {
                assert_eq!(
                    publisher.submit(*sigil),
                    Err(SubmitError::Landed),
                    "a confirmed pair is landed in the window"
                );
            }

            // The scanned publications landed in the window: each
            // nullifier's non-inclusion proof must fail against the live window
            // root, which the signed root's tip history leaf commits to.
            let validator = publisher.validator().lock().unwrap();
            let (window, root) = (validator.window(), validator.root());
            assert_ne!(root.digest(), shielded_csv_core::hash::ZERO_DIGEST);
            let non_inclusion_root = window.smt().get_root();
            for sigil in &sigils {
                let key = sigil.nullifier().0;
                let proof = window.smt().get_non_inclusion_proof(&key);
                assert!(
                    !Window::verify_non_inclusion(&non_inclusion_root, &key, &proof),
                    "spent nullifier must not have a valid non-inclusion proof"
                );
            }

            // A nullifier we never published still proves non-inclusion
            // against the same on-chain-derived root.
            let unseen = sigil(base + 999).nullifier();
            let key = unseen.0;
            let proof = window.smt().get_non_inclusion_proof(&key);
            assert!(
                Window::verify_non_inclusion(&non_inclusion_root, &key, &proof),
                "unseen nullifier must prove non-inclusion"
            );
        }
    }

    #[tokio::test]
    async fn a_rebuilt_ledger_recovers_posted_and_unposted_signed_blocks() {
        use shielded_csv_core::testing::sigil_anchored;
        let base =
            std::env::temp_dir().join(format!("shielded-csv-all-signed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let da = MemoryDa::default();
        let mut publisher = sequencing_publisher(&da, &base.join("ledger"), &base.join("log"));
        publisher.submit(sigil(1)).unwrap();
        let first = publisher.sequence().unwrap();
        publisher.flush().await.unwrap();
        publisher
            .submit(sigil_anchored(2, at(&publisher, first.root)))
            .unwrap();
        let second = publisher.sequence().unwrap();
        drop(publisher);
        let mut recovered = sequencing_publisher(&da, &base.join("rebuilt"), &base.join("log"));
        assert_eq!(root(&recovered), second.root);
        recovered
            .submit(sigil_anchored(3, at(&recovered, second.root)))
            .unwrap();
        assert_eq!(recovered.sequence().unwrap().ordinal, 3);
        drop(recovered);
        // Losing a prefix of the log must refuse a fresh ledger rather
        // than skip the gap and sign ordinal one again.
        let path = base.join("log").join(LOG_FILE);
        let log = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = log
            .lines()
            .filter(|line| {
                matches!(
                    serde_json::from_str::<Event<crate::da::memory::MemoryHandle>>(line),
                    Ok(Event::Sequenced { .. })
                )
            })
            .collect();
        std::fs::write(&path, format!("{}\n", lines[1])).unwrap();
        let mut broken = Publisher::with_ledger(
            da,
            config(8),
            None,
            share(Ledger::<Pruned>::new(LedgerConfig {
                consensus: Consensus::new(MAX_ANCHOR_AGE, 200)
                    .with_sequencing(Sequencing::Validator),
                validator: Some(shielded_csv_core::testing::test_validator().service_key()),
                ..LedgerConfig::new(200)
            })),
        )
        .sequencing_with(shielded_csv_core::testing::test_validator());
        assert_eq!(
            broken.persist(&base.join("log")).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let _ = std::fs::remove_dir_all(base);
    }

    /// A logged block whose signatures were altered so that their aggregate
    /// is unchanged carries the same bundle, root and validator signature,
    /// and posts as the same batch, so the aggregate alone would replay it.
    /// The log is refused for the signatures themselves, which the block
    /// record serves.
    #[tokio::test]
    async fn a_logged_block_with_invalid_signatures_under_a_valid_aggregate_is_refused() {
        use secp256k1::{Scalar, SecretKey, schnorr};
        use shielded_csv_core::claim::sigil::Signature;
        let base =
            std::env::temp_dir().join(format!("shielded-csv-forged-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let da = MemoryDa::default();
        let mut publisher = sequencing_publisher(&da, &base.join("ledger"), &base.join("log"));
        publisher.submit(sigil(1)).unwrap();
        publisher.submit(sigil(2)).unwrap();
        let block = publisher.sequence().unwrap();
        drop(publisher);

        let scalar = |bytes: &[u8]| SecretKey::from_slice(bytes).unwrap();
        let tweak = |key: SecretKey| Scalar::from_be_bytes(key.secret_bytes()).unwrap();
        let shifted = |sigil: &mut Sigil, by: &Scalar| {
            let mut bytes = sigil.sig.0.serialize();
            let response = scalar(&bytes[32..]).add_tweak(by).unwrap();
            bytes[32..].copy_from_slice(&response.secret_bytes());
            sigil.sig = Signature(schnorr::Signature::from_slice(&bytes).unwrap());
        };
        // The aggregate of the batch posting the block on its own.
        let response = |block: &L2Block| {
            scalar(&Batch::from_blocks(std::slice::from_ref(block), &genesis_roots).response)
        };
        // Move the second response, then take what that added to the
        // aggregate back out of the first, whose weight is one.
        let mut forged = block.clone();
        shifted(&mut forged.sigils[1], &Scalar::ONE);
        let excess = response(&forged)
            .add_tweak(&tweak(response(&block).negate()))
            .unwrap();
        shifted(&mut forged.sigils[0], &tweak(excess.negate()));
        assert_eq!(CarriedBlock::from(&forged), CarriedBlock::from(&block));
        assert_eq!(
            Batch::encode_blocks(std::slice::from_ref(&forged), &genesis_roots),
            Batch::encode_blocks(std::slice::from_ref(&block), &genesis_roots)
        );
        assert!(
            Batch::from_blocks(std::slice::from_ref(&forged), &genesis_roots)
                .verify_accounts(&genesis_roots)
        );
        assert!(
            forged
                .sigils
                .iter()
                .all(|sigil| !sigil.verify(&StateRoot::genesis()))
        );

        let dir = base.join("log");
        let log = std::fs::read_to_string(dir.join(LOG_FILE)).unwrap();
        let forged_log = log.replace(&hex::encode(block.encode()), &hex::encode(forged.encode()));
        assert_ne!(forged_log, log);
        std::fs::write(dir.join(LOG_FILE), forged_log).unwrap();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().unwrap() != LOG_FILE {
                std::fs::remove_file(path).unwrap();
            }
        }
        let mut rebuilt = Publisher::with_ledger(
            da,
            config(8),
            None,
            share(Ledger::<Pruned>::new(LedgerConfig {
                consensus: Consensus::new(MAX_ANCHOR_AGE, 200)
                    .with_sequencing(Sequencing::Validator),
                validator: Some(shielded_csv_core::testing::test_validator().service_key()),
                ..LedgerConfig::new(200)
            })),
        )
        .sequencing_with(shielded_csv_core::testing::test_validator());
        let refusal = rebuilt.persist(&dir).unwrap_err();
        assert_eq!(refusal.kind(), io::ErrorKind::InvalidData);
        assert!(refusal.to_string().contains("invalid sigil signature"));
        let _ = std::fs::remove_dir_all(base);
    }

    /// A logged batch carries the logged blocks exactly and their one
    /// aggregate: one whose response is not that aggregate is refused.
    #[tokio::test]
    async fn a_logged_batch_with_another_aggregate_is_refused() {
        let base =
            std::env::temp_dir().join(format!("shielded-csv-forged-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let da = MemoryDa::default();
        let mut publisher = sequencing_publisher(&da, &base.join("ledger"), &base.join("log"));
        publisher.submit(sigil(1)).unwrap();
        publisher.submit(sigil(2)).unwrap();
        publisher.sequence().unwrap();
        publisher.flush().await.unwrap();
        drop(publisher);

        let dir = base.join("log");
        let log = std::fs::read_to_string(dir.join(LOG_FILE)).unwrap();
        let posted = log
            .lines()
            .find_map(
                |line| match serde_json::from_str::<Event<crate::da::memory::MemoryHandle>>(line)
                    .unwrap()
                {
                    Event::Published { bytes } => Some(hex::decode(bytes).unwrap()),
                    _ => None,
                },
            )
            .expect("a logged batch");
        let mut batch = Batch::decode(&posted).unwrap();
        assert!(batch.verify_accounts(&genesis_roots));
        batch.response[0] ^= 1;
        let forged_log = log.replace(&hex::encode(&posted), &hex::encode(batch.encode()));
        assert_ne!(forged_log, log);
        std::fs::write(dir.join(LOG_FILE), forged_log).unwrap();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().unwrap() != LOG_FILE {
                std::fs::remove_file(path).unwrap();
            }
        }
        let mut rebuilt = Publisher::with_ledger(
            da,
            config(8),
            None,
            share(Ledger::<Pruned>::new(LedgerConfig {
                consensus: Consensus::new(MAX_ANCHOR_AGE, 200)
                    .with_sequencing(Sequencing::Validator),
                validator: Some(shielded_csv_core::testing::test_validator().service_key()),
                ..LedgerConfig::new(200)
            })),
        )
        .sequencing_with(shielded_csv_core::testing::test_validator());
        let refusal = rebuilt.persist(&dir).unwrap_err();
        assert_eq!(refusal.kind(), io::ErrorKind::InvalidData);
        assert!(
            refusal
                .to_string()
                .contains("batch missing or conflicting sequenced record"),
            "{refusal}"
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[tokio::test]
    async fn a_ledger_reset_preserves_signed_blocks_and_drops_queued_sigils_the_ledger_holds() {
        use shielded_csv_core::testing::sigil_anchored;
        let base = std::env::temp_dir().join(format!(
            "shielded-csv-deploy-rebuild-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("archive");
        let da = MemoryDa::default();
        let mut publisher = sequencing_publisher(&da, &dir, &dir);
        publisher.submit(sigil(1)).unwrap();
        let first = publisher.sequence().unwrap();
        publisher.flush().await.unwrap();
        let posted = publisher.watched();
        publisher
            .submit(sigil_anchored(2, at(&publisher, first.root)))
            .unwrap();
        let second = publisher.sequence().unwrap();
        let pending = sigil_anchored(3, at(&publisher, second.root));
        publisher.submit(pending).unwrap();
        // Crash after a Sequenced event was synced but before its queue
        // rewrite, over a queue file that was stale already.
        publisher.queue.insert(0, first.sigils[0]);
        publisher.queue.insert(0, second.sigils[0]);
        publisher.save_queue();
        let signed_log = std::fs::read(dir.join(LOG_FILE)).unwrap();
        drop(publisher);
        // Reset the ledger while the node is stopped: every file but the
        // queue, the signed-block log and the DA publication records moves
        // aside, and those three stay in place.
        let backup = base.join("backup");
        std::fs::create_dir_all(&backup).unwrap();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_owned();
            if !matches!(
                name.to_str(),
                Some("queue.bin" | "bundles.jsonl" | "da-publications.json")
            ) {
                std::fs::rename(&path, backup.join(name)).unwrap();
            }
        }
        assert_eq!(std::fs::read(dir.join(LOG_FILE)).unwrap(), signed_log);
        let mut recovered = sequencing_publisher(&da, &dir, &dir);
        assert_eq!(root(&recovered), second.root);
        assert_eq!(recovered.queue, vec![pending]);
        assert_eq!(
            recovered.submit(first.sigils[0]),
            Err(SubmitError::Landed),
            "a sequenced sigil is answered from the ledger at once"
        );
        assert_eq!(
            recovered.watched(),
            posted,
            "repost the original batch bytes and handles"
        );
        let logged = recovered.sequenced_blocks(None, 2);
        assert_eq!(logged[0].block, second);
        assert_eq!(logged[1].block, first);
        let third = recovered.sequence().unwrap();
        assert_eq!(third.ordinal, 3);
        assert_eq!(third.sigils, vec![pending]);
        drop(recovered);
        let reopened = sequencing_publisher(&da, &dir, &dir);
        assert_eq!(root(&reopened), third.root);
        assert!(reopened.queue.is_empty());
        drop(reopened);
        std::fs::remove_dir_all(base).unwrap();
    }

    /// Incompatible caches need no migrations: an index of another format is
    /// rebuilt from the log on startup, and a corrupt one is refused until the
    /// operator removes only the cache. Either way the signed source records
    /// are preserved and recover exactly the same blocks, batch bytes,
    /// broadcast handles and queue.
    #[tokio::test]
    async fn incompatible_index_rebuilds_from_the_retained_log_without_resigning() {
        use shielded_csv_core::testing::{sigil_anchored, test_validator};
        for version in [Some(0), Some(1), Some(2), Some(4), Some(5), Some(99), None] {
            let base = std::env::temp_dir().join(format!(
                "shielded-csv-index-rebuild-{}-{}",
                std::process::id(),
                version.map_or_else(|| "corrupt".to_owned(), |v| v.to_string())
            ));
            let _ = std::fs::remove_dir_all(&base);
            let log_dir = base.join("log");
            let da = MemoryDa::default();
            let mut publisher = sequencing_publisher(&da, &base.join("ledger"), &log_dir);
            publisher.submit(sigil(1)).unwrap();
            let first = publisher.sequence().unwrap();
            let handles = publisher.flush().await.unwrap();
            publisher
                .submit(sigil_anchored(2, at(&publisher, first.root)))
                .unwrap();
            let second = publisher.sequence().unwrap();
            let pending = sigil_anchored(3, at(&publisher, second.root));
            publisher.submit(pending).unwrap();
            let config = publisher.validator.lock().unwrap().config().to_owned();
            let expected_blocks = publisher.sequenced_blocks(None, 10);
            let expected_batches = publisher.watched();
            let carried = publisher.bundle_carried_by(&handles[0]).unwrap();
            let signed_log = std::fs::read(log_dir.join(LOG_FILE)).unwrap();
            let signed_queue = std::fs::read(log_dir.join(QUEUE_FILE)).unwrap();
            drop(publisher);

            let cache = log_dir.join("publisher-index.sqlite");
            if let Some(version) = version {
                let db = rusqlite::Connection::open(&cache).unwrap();
                db.pragma_update(None, "user_version", version).unwrap();
                drop(db);
            } else {
                std::fs::write(&cache, b"corrupt cache").unwrap();
            }
            if version.is_none() {
                let mut refused = Publisher::with_ledger(
                    da.clone(),
                    self::config(8),
                    None,
                    share(Ledger::<Pruned>::new(config)),
                )
                .sequencing_with(test_validator());
                assert!(refused.persist(&log_dir).is_err());
                drop(refused);
                assert_eq!(std::fs::read(&cache).unwrap(), b"corrupt cache");
                assert_eq!(std::fs::read(log_dir.join(LOG_FILE)).unwrap(), signed_log);
                assert_eq!(
                    std::fs::read(log_dir.join(QUEUE_FILE)).unwrap(),
                    signed_queue
                );
                // Explicit operator recovery, with every connection closed:
                // the signed log and queue remain in place while only the
                // derived cache is removed.
                std::fs::remove_file(&cache).unwrap();
            }
            // A fresh ledger must recover from the signed bytes alone.
            let mut recovered = sequencing_publisher(&da, &base.join("recovered-ledger"), &log_dir);
            assert!(recovered.replayed_log_events > 0);
            assert_eq!(root(&recovered), second.root);
            assert_eq!(recovered.queue, vec![pending]);
            assert_eq!(recovered.sequenced_blocks(None, 10), expected_blocks);
            assert_eq!(recovered.watched(), expected_batches);
            assert_eq!(recovered.bundle_carried_by(&handles[0]), Some(carried));
            assert_eq!(std::fs::read(log_dir.join(LOG_FILE)).unwrap(), signed_log);
            assert_eq!(
                std::fs::read(log_dir.join(QUEUE_FILE)).unwrap(),
                signed_queue
            );
            let third = recovered.sequence().unwrap();
            assert_eq!(third.ordinal, 3);
            assert_eq!(third.sigils, vec![pending]);
            assert_eq!(recovered.sequenced_blocks(Some(3), 2)[0].block, second);
            drop(recovered);
            std::fs::remove_dir_all(base).unwrap();
        }
    }

    #[test]
    fn validator_setup_cannot_admit_or_persist_without_its_signing_key() {
        use shielded_csv_core::testing::test_validator;
        let dir = std::env::temp_dir().join(format!(
            "shielded-csv-validator-setup-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let ledger = share(Ledger::<Pruned>::new(LedgerConfig {
            consensus: Consensus::new(8, 8).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(8)
        }));
        let mut publisher = Publisher::with_ledger(MemoryDa::default(), config(2), None, ledger);
        assert!(publisher.validator_key.is_none());
        let refused =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| publisher.submit(sigil(1))));
        assert!(
            refused.is_err(),
            "an incomplete mode must never return a publisher-key receipt"
        );
        assert!(publisher.queue.is_empty());
        assert_eq!(publisher.sequenced_count(), 0);
        assert_eq!(
            publisher.persist(&dir).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(
            !dir.exists(),
            "invalid configuration must not touch durable signed state"
        );
        let mut publisher = publisher.sequencing_with(test_validator());
        let receipt = receipt_of(&publisher, &sigil(1));
        assert_eq!(
            publisher.publisher_pubkey(),
            shielded_csv_core::claim::sigil::PublisherId::from(&test_validator().service_key())
        );
        publisher.persist(&dir).unwrap();
        assert!(publisher.directory.is_some());
        assert_eq!(receipt_of(&publisher, &sigil(1)), receipt);
        let publisher = publisher.sequencing_with(test_validator());
        assert!(
            publisher.directory.is_some(),
            "revalidating the key preserves its active store"
        );
        assert_eq!(receipt_of(&publisher, &sigil(1)), receipt);
        drop(publisher);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn memory_and_disk_modes_produce_identical_roots_receipts_and_signed_bytes() {
        use shielded_csv_core::testing::{sigil_anchored, test_validator};
        // The key and its leaf stores outlive a restart, as its files do.
        fn configured(da: MemoryDa, key: &std::sync::Arc<ValidatorKey>) -> Publisher<MemoryDa> {
            let ledger = share(Ledger::<Pruned>::new(LedgerConfig {
                consensus: Consensus::new(8, 8).with_sequencing(Sequencing::Validator),
                validator: Some(test_validator().service_key()),
                ..LedgerConfig::new(8)
            }));
            Publisher::with_ledger(
                da,
                PublisherConfig {
                    max_bundle_size: 2,
                    max_queue: 100,
                    uniqueness_window: 8,
                    max_anchor_age: 8,
                },
                None,
                ledger,
            )
            .sequencing_with(std::sync::Arc::clone(key))
        }
        let dir = std::env::temp_dir().join(format!(
            "shielded-csv-mode-equivalence-{}",
            std::process::id()
        ));
        let (memory_key, disk_key) = (
            std::sync::Arc::new(test_validator()),
            std::sync::Arc::new(test_validator()),
        );
        let _ = std::fs::remove_dir_all(&dir);
        let memory_da = MemoryDa::default();
        let disk_da = MemoryDa::default();
        let mut memory = configured(memory_da.clone(), &memory_key);
        let mut disk = configured(disk_da.clone(), &disk_key);
        disk.persist(&dir).unwrap();
        for i in 1..=3 {
            assert_eq!(memory.submit(sigil(i)), disk.submit(sigil(i)));
        }
        let first = memory.sequence().unwrap();
        assert_eq!(Some(first.clone()), disk.sequence());
        assert_eq!(memory.flush().await.unwrap(), disk.flush().await.unwrap());
        assert_eq!(
            memory.sequenced_blocks(None, 10),
            disk.sequenced_blocks(None, 10)
        );
        for (da, publisher) in [(&memory_da, &mut memory), (&disk_da, &mut disk)] {
            let payloads = da.payloads(0).unwrap();
            let hash = da.block_hash(0).await.unwrap().unwrap();
            publisher.commit_block(0, hash, payloads).unwrap();
        }
        assert_eq!(
            memory.sequenced_blocks(None, 10),
            disk.sequenced_blocks(None, 10)
        );
        assert_eq!(memory.sequence(), disk.sequence());
        let next = sigil_anchored(4, tip(&memory));
        assert_eq!(memory.submit(next), disk.submit(next));
        // A fresh ledger has no checkpointed DA cursor. Give the memory
        // representation the same reconciliation event as durable recovery.
        memory.record(Event::Reconciled { through: None });
        let expected = memory.sequenced_blocks(None, 10);
        let expected_queue = memory.queue.clone();
        drop(disk);
        let mut reopened = configured(disk_da, &disk_key);
        reopened.persist(&dir).unwrap();
        assert_eq!(reopened.queue, expected_queue);
        assert_eq!(reopened.sequenced_blocks(None, 10), expected);
        assert_eq!(root(&reopened), root(&memory));
        assert_eq!(
            memory.sequence().unwrap().encode(),
            reopened.sequence().unwrap().encode()
        );
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn ephemeral_history_budget_reserves_and_sequences_every_admitted_sigil() {
        use shielded_csv_core::testing::test_validator;
        let da = MemoryDa::default();
        let ledger = share(Ledger::<Pruned>::new(LedgerConfig {
            consensus: Consensus::new(MAX_ANCHOR_AGE, 200).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(200)
        }));
        let mut publisher = Publisher::with_ledger(da.clone(), config(2), None, ledger)
            .sequencing_with(test_validator());
        publisher.history_limit = history_cost(3, 2);
        let first = publisher.submit(sigil(1)).unwrap();
        publisher.submit(sigil(2)).unwrap();
        let third = publisher.submit(sigil(3)).unwrap();
        assert_eq!(
            publisher.submit(sigil(4)),
            Err(SubmitError::PersistenceRequired)
        );
        assert_eq!(publisher.pending(), 3);
        assert_eq!(
            publisher.submit(sigil(1)),
            Ok(first),
            "capacity must not revoke an admitted receipt"
        );
        assert_eq!(publisher.sequence().unwrap().sigils.len(), 2);
        assert_eq!(publisher.pending(), 1);
        assert_eq!(
            publisher.submit(sigil(3)),
            Ok(third),
            "remaining queue still owns its reservation"
        );
        assert_eq!(
            publisher.submit(sigil(4)),
            Err(SubmitError::PersistenceRequired)
        );
        assert_eq!(publisher.sequence().unwrap().sigils, vec![sigil(3)]);
        assert!(publisher.history_bytes <= publisher.history_limit);
        assert!(publisher.queue.is_empty());
        assert_eq!(publisher.sequenced_count(), 2);
        assert_eq!(
            publisher.submit(sigil(1)),
            Err(SubmitError::Landed),
            "the history cap must not hide an already-sequenced publication on retry"
        );
        assert_eq!(
            publisher.submit(sigil(4)),
            Err(SubmitError::PersistenceRequired)
        );
        publisher.flush().await.unwrap();
        scan(&mut publisher, 0);
        assert_eq!(
            publisher.submit(sigil(4)),
            Err(SubmitError::PersistenceRequired),
            "posting is not permission to retain unbounded signed history"
        );
        assert!(
            publisher.index.body_bytes() <= publisher.history_bytes,
            "the budget covers the blocks and the batch that posted them"
        );
    }

    #[tokio::test]
    async fn a_synced_log_tail_recovers_after_the_index_or_ledger_checkpoint_lags() {
        use shielded_csv_core::testing::{sigil_anchored, test_validator};
        let base =
            std::env::temp_dir().join(format!("shielded-csv-index-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let da = MemoryDa::default();
        let mut publisher = sequencing_publisher(&da, &base.join("ledger"), &base.join("log"));
        publisher.submit(sigil(1)).unwrap();
        let first = publisher.sequence().unwrap();
        let cfg = publisher.validator.lock().unwrap().config().to_owned();
        drop(publisher);
        let mut source = Ledger::<Pruned>::new(cfg);
        source.apply_block(&first).unwrap();
        let second = source
            .sequence_block(&[sigil_anchored(2, source.tip())], &test_validator())
            .unwrap()
            .unwrap();
        let path = base.join("log").join(LOG_FILE);
        let event: Event<crate::da::memory::MemoryHandle> = Event::Sequenced {
            block: hex::encode(second.encode()),
        };
        let mut line = serde_json::to_vec(&event).unwrap();
        line.push(b'\n');
        let mut log = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        log.write_all(&line).unwrap();
        log.sync_all().unwrap();
        drop(log);
        // Crash after syncing the audit event, before index commit or ledger
        // checkpoint. Only this event is replayed on warm startup.
        let recovered = sequencing_publisher(&da, &base.join("ledger"), &base.join("log"));
        assert_eq!(recovered.replayed_log_events, 1);
        assert_eq!(root(&recovered), second.root);
        assert_eq!(recovered.sequenced_count(), 2);
        drop(recovered);
        let complete = std::fs::metadata(&path).unwrap().len();
        let mut log = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        log.write_all(b"{\"event\":\"sequenced\"").unwrap();
        log.sync_all().unwrap();
        drop(log);
        let reopened = sequencing_publisher(&da, &base.join("ledger"), &base.join("log"));
        assert_eq!(reopened.replayed_log_events, 0);
        assert_eq!(root(&reopened), second.root);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), complete);
        drop(reopened);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn persistent_pages_and_warm_start_do_not_materialize_historical_bodies() {
        use shielded_csv_core::testing::sigil_anchored;
        let base = std::env::temp_dir().join(format!(
            "shielded-csv-publisher-disk-bounds-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let da = MemoryDa::default();
        let mut publisher = sequencing_publisher(&da, &base.join("ledger"), &base.join("log"));
        for ordinal in 0..10u128 {
            let anchor = tip(&publisher);
            for i in 0..400u128 {
                publisher
                    .queue
                    .push(sigil_anchored(1 + ordinal * 400 + i, anchor));
            }
            // The fixture normally uses small blocks; use a production-sized
            // body so the byte budget, rather than the count, is exercised.
            publisher.config.max_bundle_size = 400;
            publisher.sequence().unwrap();
        }
        let page = publisher.sequenced_blocks(None, 100);
        assert!(page.len() < 10);
        assert!(page.iter().map(|s| s.block.encoded_len()).sum::<usize>() <= MAX_BATCH_BYTES);
        let handles = publisher.flush().await.unwrap();
        assert_eq!(handles.len(), 2, "one flush splits the ten signed blocks");
        let mut ordinals = Vec::new();
        for handle in handles {
            let payloads = da.payloads(handle.height).unwrap();
            assert!(payloads[0].len() <= MAX_BATCH_BYTES);
            ordinals.extend(
                Batch::decode(&payloads[0])
                    .unwrap()
                    .blocks
                    .into_iter()
                    .map(|block| block.ordinal),
            );
        }
        assert_eq!(ordinals, (1..=10).collect::<Vec<_>>());
        assert!(publisher.flush().await.unwrap().is_empty());
        let expected = root(&publisher);
        drop(publisher);
        let reopened = sequencing_publisher(&da, &base.join("ledger"), &base.join("log"));
        assert_eq!(
            reopened.replayed_log_events, 0,
            "normal startup must seek past the committed log prefix"
        );
        assert_eq!(root(&reopened), expected);
        assert_eq!(reopened.sequenced_count(), 10);
        drop(reopened);
        // A missing derived index is reconstructed from a streaming audit-log
        // replay, with the same signed state and no historical bodies in RAM.
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(
                base.join("log")
                    .join(format!("publisher-index.sqlite{suffix}")),
            );
        }
        let rebuilt = sequencing_publisher(&da, &base.join("ledger"), &base.join("log"));
        // The version, ten blocks, and two publications with their broadcasts.
        assert_eq!(rebuilt.replayed_log_events, 15);
        assert_eq!(root(&rebuilt), expected);
        drop(rebuilt);
        std::fs::remove_dir_all(base).unwrap();
    }

    /// A log names the consensus version it is written under from the
    /// first time its directory is opened, in either sequencing mode. A
    /// publisher over an empty ledger refuses a log of another version as
    /// [`LogOfAnotherVersion`], and so one from before the line existed; a
    /// first line that is damaged is not that error, and neither is a log
    /// of another version beside a ledger that holds blocks. Each refusal
    /// leaves the log and the queue as found.
    #[tokio::test]
    async fn a_log_of_another_consensus_version_is_refused_as_such() {
        let base =
            std::env::temp_dir().join(format!("shielded-csv-log-version-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let da = MemoryDa::default();
        let dir = base.join("l1");
        let ledger = base.join("l1-ledger");
        // The ledger a deploy leaves after status 65: rebuilt, at genesis.
        let rebuilt = base.join("l1-rebuilt");
        let mut publisher = l1_publisher(&da, &ledger, &dir).unwrap();
        let running = publisher.consensus_version;
        let version = format!("{{\"event\":\"version\",\"consensus\":{running}}}\n");
        let other = format!("{{\"event\":\"version\",\"consensus\":{}}}\n", running - 1);
        let log = dir.join(LOG_FILE);
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            version,
            "the version is there before any event"
        );
        // So a queue never stands beside a log that names no version: with
        // one sigil admitted and no event yet, another version is told.
        publisher.submit(sigil(1)).unwrap();
        drop(publisher);
        assert!(dir.join(QUEUE_FILE).exists());
        std::fs::write(&log, &other).unwrap();
        let error = l1_publisher(&da, &ledger, &dir).err().unwrap();
        assert!(
            error
                .get_ref()
                .is_some_and(|inner| inner.is::<LogOfAnotherVersion>()),
            "{error}"
        );
        std::fs::write(&log, &version).unwrap();
        let mut publisher = l1_publisher(&da, &ledger, &dir).unwrap();
        publish_and_commit(&mut publisher).await;
        publisher.submit(sigil(2)).unwrap();
        drop(publisher);
        let written = std::fs::read_to_string(&log).unwrap();
        assert!(written.starts_with(&version), "{written}");
        assert_eq!(written.matches("\"version\"").count(), 1);
        drop(l1_publisher(&da, &ledger, &dir).unwrap());
        let queue = std::fs::read(dir.join(QUEUE_FILE)).unwrap();
        assert!(!queue.is_empty());

        let events = written.strip_prefix(&version).unwrap();
        // Only a whole version line naming another version, or a first line
        // that is an event from before the version line, is a log of
        // another version. A version line with no readable version, an
        // unknown event and a line that is not JSON are damage.
        let bid = "ab".repeat(32);
        for (contents, logged) in [
            (format!("{other}{events}"), Some(Some(running - 1))),
            (events.to_string(), Some(None)),
            (format!("not a log line\n{events}"), None),
            (format!("{{\"event\":\"version\"}}\n{events}"), None),
            (
                format!("{{\"event\":\"version\",\"consensus\":null}}\n{events}"),
                None,
            ),
            (
                format!("{{\"event\":\"version\",\"consensus\":\"12\"}}\n{events}"),
                None,
            ),
            (
                format!("{{\"event\":\"version\",\"consensus\":-1}}\n{events}"),
                None,
            ),
            (
                format!("{{\"event\":\"versoin\",\"consensus\":11}}\n{events}"),
                None,
            ),
            (format!("{{\"consensus\":11}}\n{events}"), None),
            // Each event from before the version line, whole: an older log.
            (
                "{\"event\":\"sequenced\",\"block\":\"00\"}\n".into(),
                Some(None),
            ),
            (
                "{\"event\":\"published\",\"bytes\":\"00\"}\n".into(),
                Some(None),
            ),
            (
                format!(
                    "{{\"event\":\"broadcast\",\"bid\":\"{bid}\",\"handle\":{{\"txid\":\"00\"}}}}\n"
                ),
                Some(None),
            ),
            (
                format!("{{\"event\":\"landed\",\"bid\":\"{bid}\",\"height\":3}}\n"),
                Some(None),
            ),
            (
                format!("{{\"event\":\"ingested\",\"bid\":\"{bid}\"}}\n"),
                Some(None),
            ),
            ("{\"event\":\"reorg\",\"fork\":3}\n".into(), Some(None)),
            (
                "{\"event\":\"reconciled\",\"through\":null}\n".into(),
                Some(None),
            ),
            (
                "{\"event\":\"reconciled\",\"through\":3}\n".into(),
                Some(None),
            ),
            // A field beyond the event's own does not make it damage.
            (
                "{\"event\":\"reorg\",\"fork\":3,\"at\":\"2026-11-13\"}\n".into(),
                Some(None),
            ),
            // The same events with a field missing, of another type, or not
            // what the event wrote there: damage.
            ("{\"event\":\"published\"}\n".into(), None),
            ("{\"event\":\"published\",\"bytes\":7}\n".into(), None),
            (
                "{\"event\":\"published\",\"bytes\":\"not hex\"}\n".into(),
                None,
            ),
            ("{\"event\":\"published\",\"bytes\":\"\"}\n".into(), None),
            ("{\"event\":\"sequenced\",\"block\":null}\n".into(), None),
            ("{\"event\":\"reorg\"}\n".into(), None),
            ("{\"event\":\"reorg\",\"fork\":-1}\n".into(), None),
            ("{\"event\":\"reorg\",\"fork\":\"3\"}\n".into(), None),
            ("{\"event\":\"reorg\",\"fork\":4294967296}\n".into(), None),
            ("{\"event\":\"reconciled\"}\n".into(), None),
            (
                "{\"event\":\"reconciled\",\"through\":\"3\"}\n".into(),
                None,
            ),
            (
                format!("{{\"event\":\"landed\",\"bid\":\"{bid}\"}}\n"),
                None,
            ),
            (
                "{\"event\":\"landed\",\"bid\":\"abcd\",\"height\":3}\n".into(),
                None,
            ),
            ("{\"event\":\"ingested\",\"bid\":\"zz\"}\n".into(), None),
            (
                format!("{{\"event\":\"broadcast\",\"bid\":\"{bid}\"}}\n"),
                None,
            ),
            (
                format!("{{\"event\":\"broadcast\",\"bid\":\"{bid}\",\"handle\":null}}\n"),
                None,
            ),
        ] {
            std::fs::write(&log, &contents).unwrap();
            let Err(error) = l1_publisher(&da, &rebuilt, &dir) else {
                panic!("the log was accepted: {contents}");
            };
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            let refusal = error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<LogOfAnotherVersion>());
            assert_eq!(
                refusal,
                logged
                    .map(|logged| LogOfAnotherVersion { logged, running })
                    .as_ref(),
                "{error}"
            );
            if logged.is_none() {
                assert!(error.to_string().contains("is damaged"), "{error}");
            }
            // Beside the ledger that holds the network's block, even a log
            // that reads as another version's is damage: a version change
            // would have refused that ledger first. One flipped digit in
            // the version line must not end a network.
            let error = l1_publisher(&da, &ledger, &dir).err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(
                !error
                    .get_ref()
                    .is_some_and(|inner| inner.is::<LogOfAnotherVersion>()),
                "{error}"
            );
            assert!(error.to_string().contains("damaged"), "{error}");
            assert_eq!(std::fs::read_to_string(&log).unwrap(), contents);
            assert_eq!(std::fs::read(dir.join(QUEUE_FILE)).unwrap(), queue);
        }
        // The log is judged before the queue is read: a queue this version
        // cannot decode does not hide a log of another version, and the
        // index is not touched either.
        std::fs::write(&log, format!("{other}{events}")).unwrap();
        std::fs::write(dir.join(QUEUE_FILE), b"a queue of another wire format").unwrap();
        let index = std::fs::read(dir.join("publisher-index.sqlite")).unwrap();
        let error = l1_publisher(&da, &rebuilt, &dir).err().unwrap();
        assert!(
            error
                .get_ref()
                .is_some_and(|inner| inner.is::<LogOfAnotherVersion>()),
            "{error}"
        );
        assert_eq!(
            std::fs::read(dir.join("publisher-index.sqlite")).unwrap(),
            index
        );

        // A validator-sequenced log starts the same way.
        let mut publisher = sequencing_publisher(&da, &base.join("ledger"), &base.join("l2"));
        publisher.submit(sigil(3)).unwrap();
        publisher.sequence().unwrap();
        drop(publisher);
        let written = std::fs::read_to_string(base.join("l2").join(LOG_FILE)).unwrap();
        assert!(written.starts_with(&version), "{written}");
        std::fs::remove_dir_all(base).unwrap();
    }

    /// A logged block the ledger refuses, as one whose validator signature
    /// does not cover what it holds, stops startup with both possible causes
    /// named, the pinned keys and damage, and the log left as found.
    #[tokio::test]
    async fn a_logged_block_the_ledger_refuses_names_both_causes() {
        use shielded_csv_core::ledger::LedgerConfig;
        use shielded_csv_core::parameters::Consensus;
        use shielded_csv_core::testing::test_validator;
        let base =
            std::env::temp_dir().join(format!("shielded-csv-refused-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let da = MemoryDa::default();
        let mut publisher = sequencing_publisher(&da, &base.join("ledger"), &base.join("log"));
        publisher.submit(sigil(1)).unwrap();
        let mut block = publisher.sequence().unwrap();
        drop(publisher);
        // A block whose validator signature does not cover what it holds.
        block.root = shielded_csv_core::ledger::StateRoot([7; 32]);
        let log = base.join("log").join(LOG_FILE);
        let line = format!(
            "{{\"event\":\"version\",\"consensus\":{}}}\n\
             {{\"event\":\"sequenced\",\"block\":\"{}\"}}\n",
            shielded_csv_core::parameters::CONSENSUS_VERSION,
            hex::encode(block.encode())
        );
        std::fs::write(&log, &line).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(
                base.join("log")
                    .join(format!("publisher-index.sqlite{suffix}")),
            );
        }
        let ledger = Ledger::<Pruned>::open(
            LedgerConfig {
                consensus: Consensus::new(MAX_ANCHOR_AGE, 200)
                    .with_sequencing(Sequencing::Validator),
                validator: Some(test_validator().service_key()),
                ..LedgerConfig::new(200)
            },
            base.join("rebuilt"),
        )
        .unwrap();
        let mut publisher = Publisher::with_ledger(da.clone(), config(8), None, share(ledger))
            .sequencing_with(test_validator());
        let error = publisher.persist(&base.join("log")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let message = error.to_string();
        assert!(message.contains("the ledger refuses a block"), "{message}");
        assert!(message.contains("correct the configuration"), "{message}");
        assert!(message.contains("restore it from a backup"), "{message}");
        assert!(!message.contains("new data directory"), "{message}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), line);
        std::fs::remove_dir_all(base).unwrap();
    }

    /// An L1 publisher over `ledger_dir` with its log in `log_dir`, one sigil
    /// to a bundle.
    fn l1_publisher(
        da: &MemoryDa,
        ledger_dir: &Path,
        log_dir: &Path,
    ) -> io::Result<Publisher<MemoryDa>> {
        let ledger = Ledger::open(
            Publisher::<MemoryDa>::validator_config(config(1)),
            ledger_dir.to_path_buf(),
        )?;
        let mut publisher = Publisher::with_ledger(
            da.clone(),
            config(1),
            shielded_csv_core::testing::test_publisher(),
            share(ledger),
        );
        publisher.persist(log_dir)?;
        Ok(publisher)
    }

    /// A ledger rebuilt to another history keeps the log, whose acceptance
    /// evidence names roots the new ledger lacks. A copy the new ledger
    /// accepts is logged as accepted all the same, both when the scan
    /// ingests it and when a crash after its checkpoint leaves that to
    /// startup.
    #[tokio::test]
    async fn acceptance_under_another_history_is_recorded_again() {
        use shielded_csv_core::testing::sigil_anchored;
        let base =
            std::env::temp_dir().join(format!("shielded-csv-stale-accept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let da = MemoryDa::default();
        let log = base.join("log");
        let mut publisher = l1_publisher(&da, &base.join("ledger"), &log).unwrap();
        let genesis = tip(&publisher);
        for i in 1..=2 {
            publisher.submit(sigil(i)).unwrap();
            assert_eq!(publish_and_commit(&mut publisher).await.accepted, 1);
        }
        drop(publisher);
        let bytes = da.payloads(0).unwrap().remove(0);
        let bid = hash(Untagged, &[&bytes]);
        let filler = bundle(&[sigil_anchored(100, genesis)]);
        let copy = |to: &Path| {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(&log).unwrap() {
                let entry = entry.unwrap();
                std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        };
        let current = |publisher: &Publisher<MemoryDa>| {
            let root = publisher.index.accepted_under(bid).unwrap();
            publisher
                .validator()
                .lock()
                .unwrap()
                .history_leaf_count_of(&root)
                .is_some()
        };

        // The scan ingests the copy.
        let scanned = base.join("log-scanned");
        copy(&scanned);
        let mut publisher = l1_publisher(&da, &base.join("rebuilt"), &scanned).unwrap();
        assert!(
            publisher.index.accepted_under(bid).is_some(),
            "the old evidence"
        );
        assert!(!current(&publisher));
        publisher.commit_block(0, [7; 32], [&filler]).unwrap();
        assert_eq!(
            publisher
                .commit_block(1, [8; 32], [&bytes])
                .unwrap()
                .accepted,
            1
        );
        assert!(current(&publisher));
        drop(publisher);

        // The process dies after the checkpoint of the copy's block.
        let crashed = base.join("log-crashed");
        copy(&crashed);
        let rebuilt = base.join("rebuilt-crashed");
        let mut publisher = l1_publisher(&da, &rebuilt, &crashed).unwrap();
        publisher.commit_block(0, [7; 32], [&filler]).unwrap();
        publisher.note_payloads(1, std::slice::from_ref(&bytes));
        let outcome = publisher
            .validator()
            .lock()
            .unwrap()
            .commit_block(1, [8; 32], [&bytes])
            .unwrap();
        assert_eq!(outcome.accepted, 1);
        drop(publisher);
        let publisher = l1_publisher(&da, &rebuilt, &crashed).unwrap();
        assert!(current(&publisher));
        drop(publisher);
        std::fs::remove_dir_all(base).unwrap();
    }

    /// Flush one bundle and commit the block it landed in.
    async fn publish_and_commit(publisher: &mut Publisher<MemoryDa>) -> BlockOutcome {
        let handles = publisher.flush().await.unwrap();
        assert_eq!(handles.len(), 1);
        let payloads = publisher.da.payloads(handles[0].height).unwrap();
        publisher
            .commit_block(handles[0].height, handles[0].hash, payloads)
            .unwrap()
    }

    /// Bundle signing is deterministic, so the same sigils bundled a second
    /// time are the same bytes. That is the same publication in flight again,
    /// sent in a new transaction, and not a conflict in the log.
    #[tokio::test]
    async fn a_bundle_signed_again_with_the_same_bytes_is_published_again() {
        let base =
            std::env::temp_dir().join(format!("shielded-csv-same-bundle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (log, rebuilt) = (base.join("log"), base.join("rebuilt"));
        let da = MemoryDa::default();
        let mut publisher = l1_publisher(&da, &base.join("ledger"), &log).unwrap();
        for i in 1..=2 {
            publisher.submit(sigil(i)).unwrap();
            assert_eq!(publish_and_commit(&mut publisher).await.accepted, 1);
        }
        drop(publisher);
        // A fresh ledger over the retained log has not seen the first sigil
        // again yet, so it is admitted, then ingested by the rescan.
        let mut publisher = l1_publisher(&da, &rebuilt, &log).unwrap();
        publisher.submit(sigil(1)).unwrap();
        for height in 0..2 {
            let hash = da.block_hash(height).await.unwrap().unwrap();
            publisher
                .commit_block(height, hash, da.payloads(height).unwrap())
                .unwrap();
        }
        assert!(publisher.in_flight_bundle().is_none());
        let first = da.payloads(0).unwrap();
        assert_eq!(publish_and_commit(&mut publisher).await.accepted, 0);
        assert_eq!(da.payloads(2).unwrap(), first, "byte for byte");
        assert!(publisher.in_flight_bundle().is_none());
        assert!(publisher.watched().is_empty());
        assert!(publisher.flush().await.unwrap().is_empty());
        drop(publisher);
        // The repeated record replays, from the index and from the log. The
        // block that carried it again changed nothing in the ledger, which
        // did not checkpoint it: a restart drops that landing and watches the
        // bundle until the block is scanned again.
        for rebuild in [false, true] {
            if rebuild {
                for suffix in ["", "-wal", "-shm"] {
                    let index = format!("publisher-index.sqlite{suffix}");
                    let _ = std::fs::remove_file(log.join(index));
                }
            }
            let mut publisher = l1_publisher(&da, &rebuilt, &log).unwrap();
            assert!(!rebuild || publisher.replayed_log_events > 0);
            assert_eq!(publisher.watched().len(), 1);
            assert!(publisher.flush().await.unwrap().is_empty(), "the DA has it");
            let hash = da.block_hash(2).await.unwrap().unwrap();
            publisher
                .commit_block(2, hash, da.payloads(2).unwrap())
                .unwrap();
            assert!(publisher.watched().is_empty());
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    /// A bundle signed again keeps no landing of its earlier publication. If
    /// the process dies before the new broadcast, a restart must not take the
    /// old landing, below the scan cursor, for this publication's ingestion:
    /// the bundle is still in flight and is sent.
    #[tokio::test]
    async fn a_restart_does_not_take_an_earlier_landing_for_a_bundle_signed_again() {
        let base =
            std::env::temp_dir().join(format!("shielded-csv-resigned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (log, rebuilt) = (base.join("log"), base.join("rebuilt"));
        let da = MemoryDa::default();
        let mut publisher = l1_publisher(&da, &base.join("ledger"), &log).unwrap();
        for i in 1..=2 {
            publisher.submit(sigil(i)).unwrap();
            assert_eq!(publish_and_commit(&mut publisher).await.accepted, 1);
        }
        drop(publisher);
        let mut publisher = l1_publisher(&da, &rebuilt, &log).unwrap();
        publisher.submit(sigil(1)).unwrap();
        for height in 0..2 {
            let hash = da.block_hash(height).await.unwrap().unwrap();
            publisher
                .commit_block(height, hash, da.payloads(height).unwrap())
                .unwrap();
        }
        // Signed and logged, then the process dies before the broadcast.
        publisher.next_bundle().unwrap();
        drop(publisher);
        let mut publisher = l1_publisher(&da, &rebuilt, &log).unwrap();
        assert_eq!(publisher.in_flight_bundles().len(), 1);
        assert_eq!(publisher.flush().await.unwrap().len(), 1, "sent after all");
        // The same holds when the index is rebuilt from the log.
        drop(publisher);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(log.join(format!("publisher-index.sqlite{suffix}")));
        }
        let publisher = l1_publisher(&da, &rebuilt, &log).unwrap();
        assert_eq!(publisher.in_flight_bundles().len(), 1);
        drop(publisher);
        std::fs::remove_dir_all(base).unwrap();
    }

    /// A queue file older than the log holds sigils the ledger ingested long
    /// ago: startup drops them, so a resubmission is answered as landed.
    #[tokio::test]
    async fn a_stale_queue_file_loses_what_the_ledger_already_holds() {
        let base =
            std::env::temp_dir().join(format!("shielded-csv-stale-queue-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let da = MemoryDa::default();
        let mut publisher = l1_publisher(&da, &base, &base).unwrap();
        for i in 1..=3 {
            publisher.submit(sigil(i)).unwrap();
        }
        let stale = std::fs::read(base.join(QUEUE_FILE)).unwrap();
        // Sign two bundles and leave the third sigil queued.
        for height in 0..2 {
            let (_, bytes) = publisher.next_bundle().unwrap();
            publisher
                .commit_block(height, [height as u8; 32], [bytes])
                .unwrap();
        }
        drop(publisher);
        std::fs::write(base.join(QUEUE_FILE), stale).unwrap();
        let mut publisher = l1_publisher(&da, &base, &base).unwrap();
        assert_eq!(publisher.queue, vec![sigil(3)]);
        assert_eq!(publisher.submit(sigil(1)), Err(SubmitError::Landed));
        drop(publisher);
        let reopened = l1_publisher(&da, &base, &base).unwrap();
        assert_eq!(
            reopened.queue,
            vec![sigil(3)],
            "the trimmed queue was saved"
        );
        drop(reopened);
        std::fs::remove_dir_all(base).unwrap();
    }

    /// Under L1 sequencing too, a landing noted beyond the ledger's
    /// checkpoint is cleared by a logged reconciliation on startup, once.
    #[tokio::test]
    async fn an_l1_restart_reconciles_landings_beyond_the_checkpoint() {
        let base =
            std::env::temp_dir().join(format!("shielded-csv-l1-reconcile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let da = MemoryDa::default();
        let mut publisher = l1_publisher(&da, &base, &base).unwrap();
        publisher.submit(sigil(1)).unwrap();
        publisher.flush().await.unwrap();
        // The landing is logged, and the process dies before the checkpoint.
        let landed = publisher.note_payloads(0, &da.payloads(0).unwrap());
        // Also cover the older log order, which marked its single bundle
        // ingested before checkpointing, and knew nothing of what it added.
        publisher.mark_ingested(landed.landed, None);
        assert!(publisher.watched().is_empty());
        drop(publisher);
        let last_event = || {
            let log = std::fs::read_to_string(base.join(LOG_FILE)).unwrap();
            (log.len(), log.lines().last().unwrap().to_owned())
        };
        let mut publisher = l1_publisher(&da, &base, &base).unwrap();
        let (len, event) = last_event();
        assert_eq!(event, r#"{"event":"reconciled","through":null}"#);
        assert_eq!(publisher.watched().len(), 1, "watched until it is scanned");
        assert!(publisher.flush().await.unwrap().is_empty(), "the DA has it");
        drop(publisher);
        let mut publisher = l1_publisher(&da, &base, &base).unwrap();
        assert_eq!(last_event().0, len, "nothing left to reconcile");
        let hash = da.block_hash(0).await.unwrap().unwrap();
        publisher
            .commit_block(0, hash, da.payloads(0).unwrap())
            .unwrap();
        assert!(publisher.watched().is_empty());
        drop(publisher);
        std::fs::remove_dir_all(base).unwrap();
    }

    /// A sequenced block in an L1 publisher's log is another network's
    /// record: startup refuses it and leaves the log as found.
    #[tokio::test]
    async fn an_l1_log_holding_a_sequenced_block_is_refused() {
        let base =
            std::env::temp_dir().join(format!("shielded-csv-l1-sequenced-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let da = MemoryDa::default();
        let mut publisher = l1_publisher(&da, &base, &base).unwrap();
        publisher.submit(sigil(1)).unwrap();
        publisher.flush().await.unwrap();
        drop(publisher);
        let path = base.join(LOG_FILE);
        let mut log = std::fs::read(&path).unwrap();
        log.extend_from_slice(b"{\"event\":\"sequenced\",\"block\":\"00\"}\n");
        std::fs::write(&path, &log).unwrap();
        for _ in 0..2 {
            let Err(error) = l1_publisher(&da, &base, &base) else {
                panic!("an L1 publisher opened a validator's log");
            };
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("sequenced block"), "{error}");
            assert_eq!(std::fs::read(&path).unwrap(), log);
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn explorer_pages_do_not_decode_historical_batches() {
        use shielded_csv_core::testing::sigil_anchored;
        let base =
            std::env::temp_dir().join(format!("shielded-csv-indexed-pages-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let da = MemoryDa::default();
        let mut publisher = sequencing_publisher(&da, &base.join("ledger"), &base.join("log"));
        for i in 1..=20 {
            publisher
                .submit(sigil_anchored(i, tip(&publisher)))
                .unwrap();
            publisher.sequence().unwrap();
            publisher.flush().await.unwrap();
            scan(&mut publisher, i as u32 - 1);
        }
        assert_eq!(publisher.sequenced_count(), 20);
        let page = publisher.sequenced_blocks(Some(3), 2);
        assert_eq!(
            page.iter()
                .map(|entry| entry.block.ordinal)
                .collect::<Vec<_>>(),
            vec![2, 1]
        );
        assert!(
            page.iter()
                .all(|entry| matches!(entry.posting, Posting::Landed { .. }))
        );
        let _ = std::fs::remove_dir_all(base);
    }
}
