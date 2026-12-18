//! Where scanned publications sit on the DA layer: the transaction that
//! carried each sigil, and the block each ledger root came out of. Wallets
//! link their transfers to a block explorer through it.
//!
//! The scan loop records individual sigil locations and separately verifies
//! whether their carriers contain a complete canonical ledger block. Only
//! complete locations satisfy a root-level lookup, and of several the
//! earliest still on the chain does: confirmation depth is counted from it,
//! so a copy of the carrier in a later block (anyone can post one) changes
//! where a sigil is shown, not how deep its block is. The JSON-lines index also
//! records reorganisation rewinds, so orphaned locations stay invalid after
//! restart. The memory DA supplies synthetic publication handles rather than
//! Bitcoin transaction IDs.
//!
//! Routes (merged into the vRPC and archive routers, JSON):
//! - `GET /publication/{nullifier}` — `{ txid, height, block_hash }` of the
//!   latest transaction carrying the sigil with that nullifier.
//!   With `?root=`, the carrier of that sigil in the ledger block at that
//!   root: the complete block's when one is indexed, else the latest
//!   individually verified carrier under the root.
//! - `GET /publications/{root}` — `{ height, block_hash, txids }` of the
//!   earliest location of the complete canonical ledger block whose
//!   publication root is `root`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::{Path as UrlPath, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use hex::FromHex;
use serde::{Deserialize, Serialize};

use crate::rpc::{parse_nullifier, reading};
use shielded_csv_core::claim::sigil::{PublisherId, decode_bundle};
use shielded_csv_core::hash::{Digest, Untagged, hash};
use shielded_csv_core::ledger::batch::{Batch, CarriedBlock};
use shielded_csv_core::ledger::sigil_log::SigilRecord;
use shielded_csv_core::ledger::{Ledger, LedgerRef, SigilStore, StateRoot};
use shielded_csv_core::parameters::Sequencing;

/// The canonical ledger facts needed to distinguish individual sigil
/// locations from publication of a complete block.
pub trait PublicationLedger {
    fn sequencing(&self) -> Sequencing;
    fn ordinal(&self, _root: &StateRoot) -> Option<u64> {
        None
    }
    /// The one publisher whose sigils count, if the ledger pins one: the
    /// pinned publisher under L1 sequencing, the pinned validator's service
    /// ID under validator sequencing, where the validator is the publisher.
    fn publisher(&self) -> Option<PublisherId> {
        None
    }
    fn accepted_root(&self, record: &SigilRecord) -> Option<StateRoot>;
    /// The ledger at leaf count `n`, if this one reached it
    /// ([`Ledger::ledger_ref_at`]).
    fn ledger_ref_at(&self, n: u64) -> Option<LedgerRef>;
    /// The root after the L1 block whose records are exactly `records`
    /// ([`Ledger::carried_records_root`]).
    fn carried_records_root(&self, records: &[SigilRecord]) -> Option<StateRoot>;
    fn carried_block_root(&self, block: &CarriedBlock) -> Option<StateRoot>;
    /// Whether ingest takes blocks from `batch` ([`Ledger::batch_verifies`]).
    fn batch_verifies(&self, batch: &Batch) -> bool;
}

impl<I: SigilStore> PublicationLedger for Ledger<I> {
    fn ordinal(&self, root: &StateRoot) -> Option<u64> {
        (self.config().consensus.sequencing == Sequencing::Validator)
            .then(|| self.history_leaf_count_of(&root.0)?.checked_sub(1))
            .flatten()
    }
    fn sequencing(&self) -> Sequencing {
        self.config().consensus.sequencing
    }

    fn publisher(&self) -> Option<PublisherId> {
        self.config().pinned_publisher()
    }

    fn accepted_root(&self, record: &SigilRecord) -> Option<StateRoot> {
        Ledger::accepted_root(self, record)
    }

    fn ledger_ref_at(&self, n: u64) -> Option<LedgerRef> {
        Ledger::ledger_ref_at(self, n)
    }

    fn carried_records_root(&self, records: &[SigilRecord]) -> Option<StateRoot> {
        Ledger::carried_records_root(self, records)
    }

    fn carried_block_root(&self, block: &CarriedBlock) -> Option<StateRoot> {
        Ledger::carried_block_root(self, block)
    }

    fn batch_verifies(&self, batch: &Batch) -> bool {
        Ledger::batch_verifies(self, batch)
    }
}

/// Basename of the JSON-lines file the index persists to.
pub const INDEX_FILE: &str = "publications.jsonl";

/// One DA block's publications, keyed by the transaction that carried each.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedBlock {
    /// Stable L2 ordinal, separate from the carrier's position in DA history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<u64>,
    pub height: u32,
    /// The block hash, display hex.
    pub block_hash: String,
    /// The ledger root after this block, hex.
    pub root: String,
    pub txs: Vec<PublishedTx>,
    /// These carriers contain the complete canonical block, not merely
    /// some accepted sigils. Old index entries do not establish completeness.
    #[serde(default)]
    pub complete: bool,
    /// The DA block's median time past, in Unix seconds, on a backend that
    /// dates its blocks ([`crate::da::ScannedBlock::median_time`]): what a
    /// bridge judges a claim after its withdrawal window closed by
    /// ([`PublicationIndex::carrier_time`]). Absent on an undated backend,
    /// and from entries an older node wrote until the scan dates them
    /// ([`PublicationIndex::date_block`]). An older binary, which has no
    /// such field and does not deny unknown ones, skips it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub median_time: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedTx {
    /// The transaction id, display hex.
    pub txid: String,
    /// The nullifiers of the sigils in the transaction's bundle, hex.
    pub nullifiers: Vec<String>,
}

impl PublishedBlock {
    /// Index carriers in this DA block against the node's accepted history.
    /// L1 bundles can relocate individual accepted sigils; complete ordered
    /// coverage is required before the entry certifies the whole block.
    /// Validator-mode batches carry a block only as the ledger applied it,
    /// checked by its body digest ([`Ledger::carried_block_root`]), so
    /// every validator-mode entry is complete: an exact replay is a valid
    /// carrier without reapplying its block, whatever the node retains.
    pub fn scanned<'a>(
        height: u32,
        block_hash: [u8; 32],
        publications: impl IntoIterator<Item = (String, &'a [u8])>,
        ledger: &(impl PublicationLedger + ?Sized),
    ) -> Vec<Self> {
        let mut blocks: Vec<Self> = Vec::new();
        let mut records_by_root: HashMap<[u8; 32], Vec<SigilRecord>> = HashMap::new();
        let mut found: Vec<(String, SigilRecord, Option<StateRoot>)> = Vec::new();
        for (txid, payload) in publications {
            let records: Vec<(SigilRecord, Option<StateRoot>)> = match ledger.sequencing() {
                Sequencing::L1 => {
                    // As at ingest, the pinned publisher is checked before
                    // the aggregate: another publisher's bundle lands no
                    // sigil, so its account signatures are not worth
                    // verifying.
                    let Some(bundle) = decode_bundle(payload).filter(|bundle| {
                        ledger
                            .publisher()
                            .is_none_or(|key| key == PublisherId::from(bundle.publisher))
                            && bundle
                                .verify(&|n| ledger.ledger_ref_at(n).map(|at| StateRoot::of(&at)))
                    }) else {
                        continue;
                    };
                    bundle
                        .sigils
                        .iter()
                        .filter_map(|sigil| {
                            let anchor = ledger.ledger_ref_at(sigil.anchor)?;
                            Some((
                                SigilRecord::published(sigil, anchor, bundle.publisher),
                                None,
                            ))
                        })
                        .collect()
                }
                Sequencing::Validator => {
                    let Some(batch) = Batch::decode(payload) else {
                        continue;
                    };
                    // A root signature alone does not authenticate an arbitrary
                    // supplied body. Check its full canonical contents first.
                    let held: Vec<_> = batch
                        .blocks
                        .iter()
                        .filter_map(|block| Some((block, ledger.carried_block_root(block)?)))
                        .collect();
                    // Ingest takes nothing from a batch that does not verify
                    // whole, so such a payload carries none of its blocks.
                    // The same check decides here, and only for a batch that
                    // holds a block of this ledger.
                    if held.is_empty() || !ledger.batch_verifies(&batch) {
                        continue;
                    }
                    // A block the ledger holds was signed by its pinned
                    // validator, which is the publisher its sigils are
                    // attributed to.
                    let Some(publisher) = ledger.publisher() else {
                        continue;
                    };
                    held.into_iter()
                        .flat_map(|(block, root)| {
                            block.sigils.iter().filter_map(move |sigil| {
                                let anchor = ledger.ledger_ref_at(sigil.anchor)?;
                                Some((SigilRecord::published(sigil, anchor, publisher), Some(root)))
                            })
                        })
                        .collect()
                }
            };
            for (record, root) in records {
                let root = root.or_else(|| ledger.accepted_root(&record));
                found.push((txid.clone(), record, root));
            }
        }
        // The L1 records no retained block accepted are placed whole, as a
        // copy of one block, by its body digest.
        let mut rest: Vec<SigilRecord> = Vec::new();
        for (_, record, root) in &found {
            if root.is_none() && !rest.contains(record) {
                rest.push(*record);
            }
        }
        let carried = ledger.carried_records_root(&rest);
        for (txid, record, root) in found {
            let Some(root) = root.or(carried) else {
                continue;
            };
            let accepted = records_by_root.entry(root.digest()).or_default();
            if !accepted.contains(&record) {
                accepted.push(record);
            }
            let ordinal = ledger.ordinal(&root);
            let root = hex::encode(root.digest());
            let at = match blocks.iter().position(|block| block.root == root) {
                Some(at) => at,
                None => {
                    blocks.push(Self {
                        ordinal,
                        height,
                        block_hash: hex::encode(block_hash),
                        root,
                        txs: Vec::new(),
                        complete: false,
                        median_time: None,
                    });
                    blocks.len() - 1
                }
            };
            let txs = &mut blocks[at].txs;
            let tx = match txs.iter().position(|tx| tx.txid == txid) {
                Some(tx) => tx,
                None => {
                    txs.push(PublishedTx {
                        txid: txid.clone(),
                        nullifiers: Vec::new(),
                    });
                    txs.len() - 1
                }
            };
            let nullifier = hex::encode(record.nullifier.0);
            if !txs[tx].nullifiers.contains(&nullifier) {
                txs[tx].nullifiers.push(nullifier);
            }
        }
        for block in &mut blocks {
            // Keep the latest byte-identical carrier's location when a DA
            // block includes more than one copy of the same accepted sigils.
            let mut unique: Vec<PublishedTx> = Vec::new();
            for tx in block.txs.drain(..).rev() {
                if !unique.iter().any(|later| later.nullifiers == tx.nullifiers) {
                    unique.push(tx);
                }
            }
            unique.reverse();
            block.txs = unique;
            let root = StateRoot(
                hex::decode(&block.root)
                    .expect("root is hex")
                    .try_into()
                    .expect("root is 32 bytes"),
            );
            block.complete = match ledger.sequencing() {
                Sequencing::L1 => {
                    ledger.carried_records_root(&records_by_root[&root.digest()]) == Some(root)
                }
                Sequencing::Validator => true,
            };
        }
        blocks
    }
}

/// `GET /publication/{nullifier}`: the transaction carrying a sigil.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicationLocation {
    pub txid: String,
    pub height: u32,
    pub block_hash: String,
    /// The block's place among the blocks [`recent`](PublicationIndex::recent)
    /// lists, 1 the oldest.
    pub number: usize,
}

/// `GET /publications/{root}`: the earliest verified DA location, among
/// those not orphaned, carrying the complete canonical ledger block whose
/// publication root is `root`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockPublications {
    pub height: u32,
    pub block_hash: String,
    pub txids: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum IndexRecord {
    Publication(PublishedBlock),
    Rewind {
        #[serde(deserialize_with = "rewind_height")]
        rewind_after: Option<u32>,
    },
}

/// Basename of the JSON-lines file, beside [`INDEX_FILE`], that keeps the
/// dates the scan learnt after their index entries were written undated
/// ([`PublicationIndex::date_block`]). Kept apart from the index so the
/// index stays readable by an older binary (one a failed upgrade rolls
/// back to), which ignores this file; an index entry's own optional
/// `median_time` is a field such a binary skips. Created by the first
/// date, so a node with nothing to date has none.
pub const DATES_FILE: &str = "publication-dates.jsonl";

/// A line of [`DATES_FILE`]: the median time past of the DA block at
/// `height` with hash `block_hash` (as index entries name it). A block's
/// median time past is fixed by its hash, so a date holds whatever the
/// index has rewound and scanned again since: the file only grows, and an
/// entry of that block, indexed again undated, takes it.
#[derive(Serialize, Deserialize)]
struct BlockDate {
    height: u32,
    block_hash: String,
    median_time: u64,
}

fn rewind_height<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<u32>, D::Error> {
    Option::<u32>::deserialize(value)
}

#[derive(Default)]
struct Inner {
    blocks: Vec<PublishedBlock>,
    /// Local idempotence keys, not protocol commitments.
    seen: HashSet<Digest>,
    /// Root hex → the earliest entry, by DA height, still indexed that
    /// carries the complete canonical block: what confirmation depth is
    /// counted from. Neither a later copy of the carrier nor an individual
    /// sigil relocation replaces it; only a rewind removes it.
    by_root: HashMap<String, usize>,
    /// L2 ordinal → the same earliest complete entry.
    by_ordinal: BTreeMap<u64, usize>,
    /// Nullifier hex → (block, tx) indices; the latest publication wins.
    by_nullifier: HashMap<String, (usize, usize)>,
    /// (Root hex, nullifier hex) → (block, tx) indices of the latest carrier
    /// of that sigil under that root, whether or not its entry is complete:
    /// where a root-qualified lookup shows a sigil whose block has no
    /// complete entry.
    by_root_nullifier: HashMap<(String, String), (usize, usize)>,
    /// Nullifier hex → every root under which a sigil under it was
    /// accepted, as the scan verified against the ledger: each use of the
    /// key, which consensus allows again after `B` blocks, kept whatever the
    /// ledger's retention. DA rewinds remove carriers but preserve these
    /// acceptance roots. Readers check them against the current ledger.
    accepted_under: HashMap<String, HashSet<Digest>>,
    /// The blocks that hold a bundle landing there now, in order: block
    /// `landed[i]` is number `i + 1`. Kept as blocks are inserted, so a
    /// listing reads only its page.
    landed: Vec<usize>,
    file: Option<LineLog>,
    /// Block hash → median time past, from [`DATES_FILE`]: what an entry
    /// indexed undated is dated by ([`Inner::insert`]).
    dates: HashMap<String, u64>,
    /// Where [`DATES_FILE`] lives, for a persisted index.
    dir: Option<PathBuf>,
    /// [`DATES_FILE`], once opened for appending.
    dates_file: Option<LineLog>,
}

/// An append-only JSON-lines file of which only whole, synced lines count.
///
/// A write can fail after putting part of its line in the file (a full
/// disk, an I/O error), and a sync after the whole of it. The caller then
/// takes the line as not written, and may append it again: written after
/// the fragment, it would join it on one line that no load parses, and a
/// line that is not the file's last is corruption, not a torn write
/// ([`PublicationIndex::open`], [`read_dates`]). So the file is cut back
/// to the end of its last committed line before the next line goes in,
/// right after the failure and, if that cut fails too, before the next
/// append; until the cut is made nothing more is appended. The file is
/// opened to append, so each write lands at its end, wherever that is.
struct LineLog {
    file: File,
    /// The length of the file through its last line written and synced.
    committed: u64,
    /// A failed append may have left bytes past [`Self::committed`].
    dirty: bool,
    /// Bytes of the next line after which its write fails, for tests.
    #[cfg(test)]
    fail_after: Option<usize>,
}

impl LineLog {
    /// `file`, opened to append, holding only whole lines.
    fn new(file: File) -> io::Result<Self> {
        Ok(Self {
            committed: file.metadata()?.len(),
            file,
            dirty: false,
            #[cfg(test)]
            fail_after: None,
        })
    }

    /// Append `line` (ending in a newline) and sync it; on failure cut the
    /// file back to its last committed line.
    fn append(&mut self, line: &[u8]) -> io::Result<()> {
        if self.dirty {
            self.file.set_len(self.committed)?;
            self.file.sync_data()?;
            self.dirty = false;
        }
        match self.write(line).and_then(|()| self.file.sync_data()) {
            Ok(()) => {
                self.committed += line.len() as u64;
                Ok(())
            }
            Err(error) => {
                self.dirty = true;
                if self
                    .file
                    .set_len(self.committed)
                    .and_then(|()| self.file.sync_data())
                    .is_ok()
                {
                    self.dirty = false;
                }
                Err(error)
            }
        }
    }

    fn write(&mut self, line: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        if let Some(after) = self.fail_after.take() {
            self.file.write_all(&line[..after.min(line.len())])?;
            return Err(io::Error::other("simulated failure mid-line"));
        }
        self.file.write_all(line)
    }
}

/// A shared, cloneable index handle.
///
/// It also carries the scan's rewind guard ([`PublicationIndex::hold_rewinds`])
/// and how far the scan has caught up ([`PublicationIndex::caught_up_by`]),
/// since the index is what the scan and its readers already share.
#[derive(Clone, Default)]
pub struct PublicationIndex(
    Arc<Mutex<Inner>>,
    Arc<tokio::sync::Mutex<()>>,
    Arc<ScanFront>,
);

/// How far the scan feeding the ledger has read the DA chain, on the branch
/// it follows now: not logged, learnt anew by each run's scan, and
/// forgotten above a fork when the scan rewinds
/// ([`PublicationIndex::rewind_to`]).
#[derive(Default)]
struct ScanFront {
    /// A scan feeds the ledger: until it has caught up, the ledger may lack
    /// blocks the DA chain carries.
    tracked: std::sync::atomic::AtomicBool,
    /// The scan's backend dates its blocks
    /// ([`crate::da::NullifierDa::dates_blocks`]): being at its tip is
    /// then not enough, the tip must be dated late enough too.
    dated: std::sync::atomic::AtomicBool,
    /// A bridge judges claims by their carriers' dates
    /// ([`PublicationIndex::want_dates`]).
    wanted: std::sync::atomic::AtomicBool,
    marks: Mutex<FrontMarks>,
}

#[derive(Default)]
struct FrontMarks {
    /// The latest Unix second at which the DA chain's tip, as it then
    /// stood, was on the ledger with nothing held back; 0 for none yet.
    caught_up_at: u64,
    /// The median time past of the newest dated blocks on this branch that
    /// this run's scan put on the ledger, or found already there (the
    /// saved cursor's block), by DA height: at most [`DATES_KEPT`], as many
    /// as a rewind can reach back over. Each entry of the index keeps its
    /// own block's time; these are only what freshness and rewinds need.
    dated: BTreeMap<u32, u64>,
    /// The newest median time past among [`Self::dated`], kept as blocks
    /// are dated and recomputed only on a rewind: median time past never
    /// decreases along a chain, so it is the branch's newest too.
    newest: u64,
    /// [`Self::newest`] when the scan was last caught up
    /// ([`Self::caught_up_at`]): every block of this branch up to one so
    /// dated was then on the ledger, nothing held back.
    dated_through: u64,
}

/// How many of the newest dated DA blocks the scan's marks keep
/// ([`FrontMarks::dated`]): one more than the deepest reorganisation the
/// node repairs ([`shielded_csv_core::ledger::SCAN_TRAIL_LEN`]), so a rewind still
/// finds the newest date below its fork. A rewind below all of them forgets
/// the dates, and the replacement branch shows its own.
const DATES_KEPT: usize = shielded_csv_core::ledger::SCAN_TRAIL_LEN + 1;

impl FrontMarks {
    fn date(&mut self, height: u32, time: u64) {
        self.dated.insert(height, time);
        while self.dated.len() > DATES_KEPT {
            self.dated.pop_first();
        }
        self.newest = self.newest.max(time);
    }

    fn rewind_to(&mut self, height: Option<u32>) {
        match height {
            Some(height) => drop(self.dated.split_off(&(height.saturating_add(1)))),
            None => self.dated.clear(),
        }
        self.newest = self.dated.values().copied().max().unwrap_or(0);
        self.caught_up_at = 0;
        self.dated_through = 0;
    }
}

impl std::fmt::Debug for PublicationIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublicationIndex").finish_non_exhaustive()
    }
}

impl PublicationIndex {
    /// An index persisted to `<dir>/publications.jsonl`, loading whatever
    /// the file already holds.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let path: PathBuf = dir.join(INDEX_FILE);
        std::fs::create_dir_all(dir)?;
        let mut inner = Inner {
            dates: read_dates(dir)?,
            dir: Some(dir.to_path_buf()),
            ..Inner::default()
        };
        let existed = path.exists();
        let mut truncate_to = None;
        let existing = match File::open(&path) {
            Ok(file) => Some(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(file) = existing {
            let mut reader = BufReader::new(file);
            let mut complete = 0u64;
            loop {
                let mut line = Vec::new();
                let read = reader.read_until(b'\n', &mut line)?;
                if read == 0 {
                    break;
                }
                // Every committed event has a newline. A crash can leave
                // only its final event incomplete; earlier corruption is
                // still an error rather than silently discarded history.
                if line.last() != Some(&b'\n') {
                    truncate_to = Some(complete);
                    break;
                }
                let record = serde_json::from_slice(&line)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                match record {
                    IndexRecord::Publication(block) => inner.insert(block),
                    IndexRecord::Rewind { rewind_after } => inner.rewind_to(rewind_after),
                }
                complete += read as u64;
            }
        }
        let file = OpenOptions::new().append(true).create(true).open(&path)?;
        if let Some(complete) = truncate_to {
            file.set_len(complete)?;
            file.sync_data()?;
        }
        if !existed {
            file.sync_data()?;
            sync_dir(dir)?;
        }
        inner.file = Some(LineLog::new(file)?);
        Ok(Self(
            Arc::new(Mutex::new(inner)),
            Default::default(),
            Default::default(),
        ))
    }

    /// Say that a scan of the DA chain feeds the ledger: from now on
    /// [`Self::caught_up_by`] waits for it to catch up, and, if its backend
    /// dates its blocks (`dated`), for a block dated late enough too
    /// ([`Self::scanned_median_time`]).
    pub fn track_scan(&self, dated: bool) {
        use std::sync::atomic::Ordering;
        self.2.dated.store(dated, Ordering::SeqCst);
        self.2.tracked.store(true, Ordering::SeqCst);
    }

    /// Whether a scan feeds the ledger from a backend that dates its
    /// blocks ([`Self::track_scan`]): a claim after a withdrawal window's
    /// close is then judged by the median time past of its own carrier
    /// ([`Self::carrier_time`]).
    pub fn dates_blocks(&self) -> bool {
        use std::sync::atomic::Ordering;
        self.2.tracked.load(Ordering::SeqCst) && self.2.dated.load(Ordering::SeqCst)
    }

    /// Say that a bridge judges claims by when their carriers were
    /// published ([`Self::carrier_time`]): only then does the node read
    /// again the headers of the blocks of entries left undated
    /// ([`Self::undated_carriers`]).
    pub fn want_dates(&self) {
        self.2
            .wanted
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether a bridge asked for dated carriers ([`Self::want_dates`]).
    pub fn wants_dates(&self) -> bool {
        self.2.wanted.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Say that the DA block at `height` on the branch the scan follows,
    /// whose median time past is `time` (Unix seconds), is on the ledger,
    /// and so every block of that branch before it.
    pub fn scanned_median_time(&self, height: u32, time: u64) {
        self.2.marks.lock().unwrap().date(height, time);
    }

    /// Whether the scan knows the median time past of the block at
    /// `height` on its branch ([`Self::scanned_median_time`]).
    pub fn dated_at(&self, height: u32) -> bool {
        self.2.marks.lock().unwrap().dated.contains_key(&height)
    }

    /// Say that every block the DA chain carried at Unix second `at` is on
    /// the ledger: the scan read the chain to its tip as it stood then, with
    /// nothing deferred. Every dated block of the branch it read is then on
    /// the ledger too.
    pub fn mark_caught_up(&self, at: u64) {
        let mut marks = self.2.marks.lock().unwrap();
        marks.caught_up_at = marks.caught_up_at.max(at);
        marks.dated_through = marks.dated_through.max(marks.newest);
    }

    /// Whether the ledger holds every block the DA chain carried at Unix
    /// second `at`, or later: the scan caught up with the tip as it stood
    /// then, on the branch it follows now. Always so for a ledger no scan
    /// feeds (one fed blocks directly).
    ///
    /// Reaching the tip a backend reports says only that the ledger has
    /// what that backend has: a lagging replica reports a valid prefix of
    /// the chain as its tip. So on a backend that dates its blocks the
    /// scan must also have been caught up holding a block of this branch
    /// whose median time past is at `at` or later, which a replica stuck
    /// before `at` cannot show. Median time past never decreases along a
    /// chain, so every block of the branch dated before `at` is then on the
    /// ledger ([`crate::da::ScannedBlock::median_time`]). After a restart
    /// that evidence comes with the saved cursor's block, dated again as
    /// the scan starts, or with the first block scanned. A rewind forgets
    /// it ([`Self::rewind_to`]): the replacement branch must show its own.
    /// A backend that does not date its blocks (the in-memory one, which
    /// cannot lag) is taken at its word.
    pub fn caught_up_by(&self, at: u64) -> bool {
        use std::sync::atomic::Ordering;
        let front = &self.2;
        if !front.tracked.load(Ordering::SeqCst) {
            return true;
        }
        let marks = front.marks.lock().unwrap();
        marks.caught_up_at >= at
            && (!front.dated.load(Ordering::SeqCst) || marks.dated_through >= at)
    }

    /// The median time past of the earliest DA block still indexed (so on
    /// the branch the scan follows now: a rewind drops the abandoned
    /// branch's entries) that carries the complete canonical ledger block
    /// at `root` ([`Self::publications_at`]), and, given `nullifier`, that
    /// sigil within it. `None` when no such carrier is indexed;
    /// `Some(None)` when it is, but undated (an undated backend's, or an
    /// entry an older node wrote that the scan has not dated yet:
    /// [`Self::date_block`]).
    ///
    /// Median time past never decreases along a chain, so the earliest
    /// carrier has the earliest time. A ledger block is placed by the DA
    /// block its scan found it complete in: a validator block held back for
    /// its predecessor by the DA block it was replayed from, one a
    /// validator appended itself only once its batch is scanned.
    pub fn carrier_time(
        &self,
        root: &StateRoot,
        nullifier: Option<&[u8; 32]>,
    ) -> Option<Option<u64>> {
        let inner = self.0.lock().unwrap();
        let &at = inner.by_root.get(&hex::encode(root.digest()))?;
        let block = &inner.blocks[at];
        if let Some(nullifier) = nullifier {
            let nullifier = hex::encode(nullifier);
            block
                .txs
                .iter()
                .find(|tx| tx.nullifiers.contains(&nullifier))?;
        }
        Some(block.median_time)
    }

    /// The DA blocks, as (height, hash), holding a complete entry with no
    /// median time past: written by an older node, or recovered from a scan
    /// journal it wrote. On a backend that dates its blocks the scan reads
    /// them again to date them ([`Self::date_block`]); until then a claim
    /// they carry is not judged ([`Self::carrier_time`]).
    pub fn undated_carriers(&self) -> Vec<(u32, String)> {
        let inner = self.0.lock().unwrap();
        let mut undated: Vec<_> = inner
            .blocks
            .iter()
            .filter(|block| block.complete && block.median_time.is_none())
            .map(|block| (block.height, block.block_hash.clone()))
            .collect();
        undated.sort();
        undated.dedup();
        undated
    }

    /// Whether an entry of the DA block at `height` with hash `block_hash`
    /// still holds no median time past ([`Self::undated_carriers`]): not
    /// once it is dated, or rewound.
    pub fn is_undated(&self, height: u32, block_hash: &str) -> bool {
        self.0.lock().unwrap().is_undated(height, block_hash)
    }

    /// Give every entry of the DA block at `height` with hash `block_hash`
    /// that holds no median time past `time`, and keep the date in
    /// [`DATES_FILE`], not in the index, which an older binary must still
    /// read. Nothing is kept when no entry is so dated (the block was
    /// rewound meanwhile, or already dated).
    pub fn date_block(&self, height: u32, block_hash: &str, time: u64) -> io::Result<()> {
        let mut inner = self.0.lock().unwrap();
        if !inner.is_undated(height, block_hash) {
            return Ok(());
        }
        inner.append_date(&BlockDate {
            height,
            block_hash: block_hash.to_string(),
            median_time: time,
        })?;
        inner.dates.insert(block_hash.to_string(), time);
        inner.date_block(height, block_hash, time);
        Ok(())
    }

    /// Hold off reorganisation rewinds while held. The scan holds it across
    /// a rewind's two steps, the index's and then the scan trail's, which
    /// take different locks: between them the index has lost the abandoned
    /// blocks' carriers while the trail still counts the abandoned blocks.
    /// It releases it before anything that waits on the DA layer, since a
    /// holder waiting here holds up its own payout passes.
    /// A reader that turns depth into something durable (the bridge
    /// recording a payout) holds it from reading the depth to writing what
    /// it decided, so no rewind is half done while it reads or lands while
    /// it writes. Ordinary commits only add depth, and are not held off.
    pub async fn hold_rewinds(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.1.clone().lock_owned().await
    }

    /// Record a committed block, appending it to the file when persisted.
    pub fn record(&self, block: PublishedBlock) -> io::Result<()> {
        let mut inner = self.0.lock().unwrap();
        if inner.seen.contains(&publication_id(&block)) {
            return Ok(());
        }
        inner.append(&IndexRecord::Publication(block.clone()))?;
        inner.insert(block);
        Ok(())
    }

    /// Forget locations in orphaned DA blocks before the scan trail is
    /// rewound. An orphaned complete block must not satisfy confirmation depth.
    pub fn rewind_after(&self, height: u32) -> io::Result<()> {
        self.rewind_to(Some(height))
    }

    /// Discard index writes beyond the durable scan cursor on recovery.
    /// `None` means no scan was checkpointed, including possible height-zero
    /// index writes, so every location must be replayed.
    ///
    /// It also forgets what the scan learnt of the blocks above `height`
    /// ([`Self::caught_up_by`]): what it next says comes from the branch
    /// it reads from here. A reader that must see the two agree holds the
    /// rewind guard ([`Self::hold_rewinds`]).
    pub fn rewind_to(&self, height: Option<u32>) -> io::Result<()> {
        let mut inner = self.0.lock().unwrap();
        self.2.marks.lock().unwrap().rewind_to(height);
        if !inner
            .blocks
            .iter()
            .any(|block| height.is_none_or(|height| block.height > height))
        {
            return Ok(());
        }
        inner.append(&IndexRecord::Rewind {
            rewind_after: height,
        })?;
        inner.rewind_to(height);
        Ok(())
    }

    /// The transaction carrying the sigil with this nullifier: the latest
    /// one scanned, so a re-land or a copy moves it. A display location, not
    /// depth evidence ([`publication_in_block`](Self::publication_in_block)).
    pub fn publication(&self, nullifier: &[u8; 32]) -> Option<PublicationLocation> {
        let inner = self.0.lock().unwrap();
        let &(b, t) = inner.by_nullifier.get(&hex::encode(nullifier))?;
        let block = &inner.blocks[b];
        Some(PublicationLocation {
            txid: block.txs[t].txid.clone(),
            height: block.height,
            block_hash: block.block_hash.clone(),
            number: inner.landed.partition_point(|&landed| landed <= b),
        })
    }

    /// The hashes of the DA blocks the index holds the transaction `txid`
    /// (display hex) in, as the index keeps them, newest first: where a node
    /// without a transaction index finds it once it is confirmed.
    pub fn carrier_blocks(&self, txid: &str) -> Vec<String> {
        let inner = self.0.lock().unwrap();
        let mut hashes: Vec<String> = Vec::new();
        for block in inner.blocks.iter().rev() {
            if block.txs.iter().any(|tx| tx.txid == txid) && !hashes.contains(&block.block_hash) {
                hashes.push(block.block_hash.clone());
            }
        }
        hashes
    }

    /// Every ledger root under which a sigil with this nullifier was
    /// accepted, as indexed: one per use of the key. The caller orders them
    /// by the ledger's history, which is what decides which use came first.
    pub fn accepted_under(&self, nullifier: &[u8; 32]) -> Vec<StateRoot> {
        let inner = self.0.lock().unwrap();
        inner
            .accepted_under
            .get(&hex::encode(nullifier))
            .into_iter()
            .flatten()
            .map(|&root| StateRoot(root))
            .collect()
    }

    /// The earliest DA block still indexed that carries the complete
    /// canonical ledger block at `root`: the location confirmation depth is
    /// counted from, which a later copy of the carrier cannot move forward.
    /// Partial sigil relocations do not establish this fact.
    pub fn publications_at(&self, root: &StateRoot) -> Option<BlockPublications> {
        let inner = self.0.lock().unwrap();
        let &at = inner.by_root.get(&hex::encode(root.digest()))?;
        let block = &inner.blocks[at];
        Some(BlockPublications {
            height: block.height,
            block_hash: block.block_hash.clone(),
            txids: block.txs.iter().map(|tx| tx.txid.clone()).collect(),
        })
    }

    /// The exact sigil's carrier within the earliest verified complete
    /// block ([`publications_at`](Self::publications_at)). This avoids using
    /// another sigil's transaction, or a later copy, as withdrawal depth
    /// evidence.
    pub fn publication_in_block(
        &self,
        root: &StateRoot,
        nullifier: &[u8; 32],
    ) -> Option<PublicationLocation> {
        let inner = self.0.lock().unwrap();
        let &at = inner.by_root.get(&hex::encode(root.digest()))?;
        let block = &inner.blocks[at];
        let nullifier = hex::encode(nullifier);
        let tx = block
            .txs
            .iter()
            .find(|tx| tx.nullifiers.contains(&nullifier))?;
        Some(PublicationLocation {
            txid: tx.txid.clone(),
            height: block.height,
            block_hash: block.block_hash.clone(),
            number: inner.landed.partition_point(|&landed| landed <= at),
        })
    }

    /// Where to show the sigil with this nullifier that landed in the
    /// ledger block at `root`: its carrier in the complete block when one is
    /// indexed ([`publication_in_block`](Self::publication_in_block)), else
    /// the latest carrier scanned for it under that root. Each carrier is
    /// verified against the accepted record on its own, so one of a block's
    /// several carriers that a reorganisation brought back without the
    /// others is still where that sigil is. A display location only: an
    /// incomplete block is not depth evidence.
    pub fn publication_under_root(
        &self,
        root: &StateRoot,
        nullifier: &[u8; 32],
    ) -> Option<PublicationLocation> {
        if let Some(location) = self.publication_in_block(root, nullifier) {
            return Some(location);
        }
        let inner = self.0.lock().unwrap();
        let key = (hex::encode(root.digest()), hex::encode(nullifier));
        let &(b, t) = inner.by_root_nullifier.get(&key)?;
        let block = &inner.blocks[b];
        Some(PublicationLocation {
            txid: block.txs[t].txid.clone(),
            height: block.height,
            block_hash: block.block_hash.clone(),
            number: inner.landed.partition_point(|&landed| landed <= b),
        })
    }

    /// The recorded blocks, newest first: those numbered below `before`
    /// when given, at most `limit`. Paged by number, not height: a DA block
    /// can hold several, one per ledger root. A transaction is listed where
    /// its bundle lands now, so one whose sigils a later block carried again
    /// (a re-land or a copy) is left out, and so is a block left with none.
    pub fn recent(&self, before: Option<usize>, limit: usize) -> Vec<PublishedBlock> {
        self.recent_numbered(before, limit)
            .into_iter()
            .map(|(_, block)| block)
            .collect()
    }

    /// [`recent`](Self::recent), each block with its number among all the
    /// blocks it lists, 1 the oldest, counted under the same lock.
    pub fn recent_numbered(
        &self,
        before: Option<usize>,
        limit: usize,
    ) -> Vec<(usize, PublishedBlock)> {
        let inner = self.0.lock().unwrap();
        let end = before.map_or(inner.landed.len(), |before| {
            before.saturating_sub(1).min(inner.landed.len())
        });
        inner.landed[..end]
            .iter()
            .enumerate()
            .rev()
            .take(limit)
            .map(|(i, &b)| {
                let number = i + 1;
                let block = &inner.blocks[b];
                let txs: Vec<_> = (0..block.txs.len())
                    .filter(|&t| inner.lands_at(b, t))
                    .map(|t| block.txs[t].clone())
                    .collect();
                (
                    number,
                    PublishedBlock {
                        complete: block.complete && txs.len() == block.txs.len(),
                        txs,
                        ..block.clone()
                    },
                )
            })
            .collect()
    }

    /// Canonical L2 ordinals, independent of DA replay order. Bound the cloned
    /// metadata before leaving the index lock, as well as the requested count.
    pub fn recent_l2(&self, before: Option<u64>, limit: usize) -> Vec<(u64, PublishedBlock)> {
        use std::ops::Bound::{Excluded, Unbounded};
        let inner = self.0.lock().unwrap();
        let mut bytes = 0;
        inner
            .by_ordinal
            .range((Unbounded, before.map_or(Unbounded, Excluded)))
            .rev()
            .take(limit)
            .take_while(|(_, b)| {
                let block = &inner.blocks[**b];
                let size = block
                    .txs
                    .iter()
                    .map(|tx| tx.nullifiers.len())
                    .sum::<usize>()
                    * shielded_csv_core::claim::sigil::SIGIL_BYTES
                    + shielded_csv_core::ledger::batch::BLOCK_OVERHEAD;
                let fits = bytes == 0 || bytes + size <= crate::publisher::MAX_BATCH_BYTES;
                bytes += size;
                fits
            })
            .map(|(&ordinal, &b)| (ordinal, inner.blocks[b].clone()))
            .collect()
    }

    pub fn l2_block_count(&self) -> usize {
        self.0.lock().unwrap().by_ordinal.len()
    }

    /// How many blocks [`recent`](Self::recent) lists in all: the blocks
    /// that carry a bundle landing there now.
    pub fn landed_blocks(&self) -> usize {
        self.0.lock().unwrap().landed.len()
    }

    /// The JSON routes over this index, to merge into a service's router.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/publication/{nullifier}", get(publication))
            .route("/publications/{root}", get(publications_at))
            .with_state(self.clone())
    }
}

impl Inner {
    fn append(&mut self, record: &IndexRecord) -> io::Result<()> {
        if let Some(file) = &mut self.file {
            let mut line = serde_json::to_string(record)?;
            line.push('\n');
            file.append(line.as_bytes())?;
        }
        Ok(())
    }

    /// Append `date` to [`DATES_FILE`], creating it the first time, and
    /// sync it. Nothing for an index kept in memory.
    fn append_date(&mut self, date: &BlockDate) -> io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        if self.dates_file.is_none() {
            let path = dir.join(DATES_FILE);
            let existed = path.exists();
            let file = OpenOptions::new().append(true).create(true).open(&path)?;
            if !existed {
                file.sync_data()?;
                sync_dir(dir)?;
            }
            self.dates_file = Some(LineLog::new(file)?);
        }
        let file = self.dates_file.as_mut().expect("opened above");
        let mut line = serde_json::to_string(date)?;
        line.push('\n');
        file.append(line.as_bytes())
    }

    fn is_undated(&self, height: u32, block_hash: &str) -> bool {
        self.blocks.iter().any(|block| {
            block.height == height && block.block_hash == block_hash && block.median_time.is_none()
        })
    }

    fn rewind_to(&mut self, height: Option<u32>) {
        let retained: Vec<_> = self
            .blocks
            .drain(..)
            .filter(|block| height.is_some_and(|height| block.height <= height))
            .collect();
        self.by_root.clear();
        self.by_ordinal.clear();
        self.by_nullifier.clear();
        self.by_root_nullifier.clear();
        self.landed.clear();
        self.seen.clear();
        for block in retained {
            self.insert(block);
        }
    }

    /// Date the entries of the DA block at `height` with hash `block_hash`
    /// that hold no median time past ([`PublicationIndex::date_block`]).
    /// Each dated entry is also marked seen as written dated, so a record of
    /// it scanned again with its time is not a second entry.
    fn date_block(&mut self, height: u32, block_hash: &str, time: u64) {
        for b in 0..self.blocks.len() {
            let block = &mut self.blocks[b];
            if block.height == height
                && block.block_hash == block_hash
                && block.median_time.is_none()
            {
                block.median_time = Some(time);
                let id = publication_id(&self.blocks[b]);
                self.seen.insert(id);
            }
        }
    }

    /// Whether transaction `t` of block `b` is where its bundle lands now.
    fn lands_at(&self, b: usize, t: usize) -> bool {
        self.blocks[b].txs[t]
            .nullifiers
            .iter()
            .all(|n| self.by_nullifier.get(n) == Some(&(b, t)))
    }

    /// Whether block `b` holds a bundle that lands there now.
    fn lands(&self, b: usize) -> bool {
        (0..self.blocks[b].txs.len()).any(|t| self.lands_at(b, t))
    }

    fn insert(&mut self, mut block: PublishedBlock) {
        if !self.seen.insert(publication_id(&block)) {
            return;
        }
        // Indexed undated (by an older node, or from its journal) after
        // the scan dated its block: dated as it is, and not a second entry
        // of one indexed with that date.
        if block.median_time.is_none()
            && let Some(&time) = self.dates.get(&block.block_hash)
        {
            block.median_time = Some(time);
            if !self.seen.insert(publication_id(&block)) {
                return;
            }
        }
        let b = self.blocks.len();
        self.blocks.push(block);
        let block = &self.blocks[b];
        if block.complete {
            // The earliest location still indexed is the evidence: a copy of
            // the carrier in a later DA block, which anyone can post, must
            // not make the block look younger. Rewinds re-insert what they
            // retain, so the next location takes over once this one is
            // orphaned. A newer record of the same DA block has the same
            // depth and replaces the older one.
            let earlier =
                |at: Option<&usize>| at.is_some_and(|&at| self.blocks[at].height < block.height);
            if !earlier(self.by_root.get(&block.root)) {
                self.by_root.insert(block.root.clone(), b);
            }
            if let Some(ordinal) = block.ordinal
                && !earlier(self.by_ordinal.get(&ordinal))
            {
                self.by_ordinal.insert(ordinal, b);
            }
        }
        // Earlier blocks a bundle here lands again, which may no longer hold
        // one that lands there.
        let mut relanded = Vec::new();
        let acceptance_root = Digest::from_hex(&block.root).ok();
        for (t, tx) in block.txs.iter().enumerate() {
            // Individual locations follow the latest carrier and move
            // independently of the complete-block evidence in by_root.
            for nullifier in &tx.nullifiers {
                self.by_root_nullifier
                    .insert((block.root.clone(), nullifier.clone()), (b, t));
                if let Some(root) = acceptance_root {
                    self.accepted_under
                        .entry(nullifier.clone())
                        .or_default()
                        .insert(root);
                }
                if let Some((earlier, _)) = self.by_nullifier.insert(nullifier.clone(), (b, t))
                    && earlier < b
                {
                    relanded.push(earlier);
                }
            }
        }
        for earlier in relanded {
            if !self.lands(earlier)
                && let Ok(at) = self.landed.binary_search(&earlier)
            {
                self.landed.remove(at);
            }
        }
        if self.lands(b) {
            self.landed.push(b);
        }
    }
}

/// The dates [`DATES_FILE`] in `dir` holds, by block hash; none if there is
/// no such file. As with the index, a crash can leave only the last line
/// incomplete: it is cut off, and earlier corruption is an error.
fn read_dates(dir: &Path) -> io::Result<HashMap<String, u64>> {
    let path = dir.join(DATES_FILE);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::new(file);
    let mut dates = HashMap::new();
    let mut complete = 0u64;
    loop {
        let mut line = Vec::new();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(dates);
        }
        if line.last() != Some(&b'\n') {
            let file = OpenOptions::new().write(true).open(&path)?;
            file.set_len(complete)?;
            file.sync_data()?;
            return Ok(dates);
        }
        let date: BlockDate = serde_json::from_slice(&line)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        dates.insert(date.block_hash, date.median_time);
        complete += read as u64;
    }
}

fn publication_id(block: &PublishedBlock) -> Digest {
    hash(
        Untagged,
        &[&serde_json::to_vec(block).expect("publication metadata serialises")],
    )
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[derive(Deserialize)]
struct PublicationQuery {
    root: Option<String>,
}

async fn publication(
    State(index): State<PublicationIndex>,
    UrlPath(nullifier): UrlPath<String>,
    Query(query): Query<PublicationQuery>,
) -> impl IntoResponse {
    let nullifier = match parse_nullifier(&nullifier) {
        Ok(nullifier) => nullifier,
        Err(response) => return response,
    };
    let root = match query.root.as_deref().map(parse_nullifier) {
        Some(Ok(root)) => Some(StateRoot(root)),
        Some(Err(response)) => return response,
        None => None,
    };
    // The scan holds the index while it syncs a record to disk, so the
    // index is read off the async runtime, as the ledger is.
    let location = reading(move || match root {
        Some(root) => index.publication_under_root(&root, &nullifier),
        None => index.publication(&nullifier),
    })
    .await;
    match location {
        Some(location) => Json(location).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "no publication carries this nullifier",
        )
            .into_response(),
    }
}

async fn publications_at(
    State(index): State<PublicationIndex>,
    UrlPath(root): UrlPath<String>,
) -> impl IntoResponse {
    let root = match parse_nullifier(&root) {
        Ok(root) => StateRoot(root),
        Err(response) => return response,
    };
    match reading(move || index.publications_at(&root)).await {
        Some(block) => Json(block).into_response(),
        None => (StatusCode::NOT_FOUND, "no indexed block produced this root").into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shielded_csv_core::ledger::{Archival, LedgerConfig};
    use shielded_csv_core::parameters::Consensus;
    use shielded_csv_core::testing::{bundle, sigil, test_publisher};

    struct TestLedger(Vec<(SigilRecord, StateRoot)>);

    impl TestLedger {
        fn new(entries: &[(u128, u8)]) -> Self {
            Self(
                entries
                    .iter()
                    .map(|&(i, root)| {
                        (
                            SigilRecord::of(
                                &sigil(i),
                                LedgerRef::genesis(),
                                test_publisher().public(),
                            ),
                            StateRoot([root; 32]),
                        )
                    })
                    .collect(),
            )
        }
    }

    impl PublicationLedger for TestLedger {
        fn sequencing(&self) -> Sequencing {
            Sequencing::L1
        }

        fn accepted_root(&self, record: &SigilRecord) -> Option<StateRoot> {
            self.0
                .iter()
                .find(|(accepted, _)| accepted == record)
                .map(|(_, root)| *root)
        }

        /// Its sigils are anchored at genesis.
        fn ledger_ref_at(&self, n: u64) -> Option<LedgerRef> {
            (n == LedgerRef::genesis().n).then(LedgerRef::genesis)
        }

        fn carried_records_root(&self, records: &[SigilRecord]) -> Option<StateRoot> {
            let (_, root) = self
                .0
                .iter()
                .find(|(record, _)| Some(record) == records.first())?;
            (self
                .0
                .iter()
                .filter(|(_, at)| at == root)
                .map(|(record, _)| *record))
            .eq(records.iter().copied())
            .then_some(*root)
        }

        fn batch_verifies(&self, batch: &Batch) -> bool {
            batch.verify_accounts(&|n| self.ledger_ref_at(n).map(|at| StateRoot::of(&at)))
        }

        fn carried_block_root(&self, _: &CarriedBlock) -> Option<StateRoot> {
            None
        }
    }

    /// A block whose one transaction carries a bundle of `sigil(height)`,
    /// accepted under `root`.
    fn block(height: u32, root: u8) -> PublishedBlock {
        let payload = bundle(&[sigil(height as u128)]);
        let mut indexed = PublishedBlock::scanned(
            height,
            [height as u8; 32],
            [(format!("{height:064x}"), payload.as_slice())],
            &TestLedger::new(&[(height as u128, root)]),
        );
        indexed.pop().unwrap()
    }

    /// What the scan learnt of a branch goes with it: a rewind forgets the
    /// catch-up and the dates above the fork, so the replacement branch
    /// must show its own. A claim's carrier is dated by its own entry, and
    /// a rewound carrier is no carrier: only the current branch counts.
    #[test]
    fn a_rewind_forgets_the_scan_evidence_and_the_abandoned_carriers() {
        let index = PublicationIndex::default();
        index.track_scan(true);
        assert!(index.dates_blocks());
        let dated = |height, root, median_time| PublishedBlock {
            median_time,
            ..block(height, root)
        };
        index.record(dated(1, 1, None)).unwrap();
        index.record(dated(2, 2, Some(90))).unwrap();
        index.record(dated(3, 3, Some(100))).unwrap();
        assert!(index.0.lock().unwrap().blocks.iter().all(|b| b.complete));
        index.scanned_median_time(3, 100);
        assert!(!index.caught_up_by(100), "not caught up yet");
        index.mark_caught_up(200);
        assert!(index.caught_up_by(100));
        assert!(!index.caught_up_by(101), "nothing dated that late");
        let root = |r: u8| StateRoot([r; 32]);
        assert_eq!(index.carrier_time(&root(2), None), Some(Some(90)));
        assert_eq!(index.carrier_time(&root(3), None), Some(Some(100)));
        assert_eq!(index.carrier_time(&root(1), None), Some(None), "undated");
        assert_eq!(index.carrier_time(&root(9), None), None, "not carried");
        let mine = sigil(2).nullifier().0;
        assert_eq!(index.carrier_time(&root(2), Some(&mine)), Some(Some(90)));
        assert_eq!(
            index.carrier_time(&root(3), Some(&mine)),
            None,
            "not its sigil"
        );

        index.rewind_after(2).unwrap();
        assert_eq!(index.carrier_time(&root(3), None), None, "abandoned");
        assert!(!index.caught_up_by(100), "the late block was abandoned");
        assert!(!index.dated_at(3));
        index.mark_caught_up(300);
        assert!(!index.caught_up_by(100), "the new branch is not late yet");
        index.scanned_median_time(3, 120);
        index.mark_caught_up(300);
        assert!(index.caught_up_by(100));
    }

    /// The scan's dates are bounded: only the newest [`DATES_KEPT`] are
    /// kept, however many blocks it dates, and the newest time is kept as
    /// they come and recomputed on a rewind: from what is left below the
    /// fork, or none when the rewind reaches below all of them.
    #[test]
    fn the_scan_dates_stay_bounded_and_rewind() {
        let index = PublicationIndex::default();
        index.track_scan(true);
        for height in 0..10_000u32 {
            index.scanned_median_time(height, 1_000 + u64::from(height));
        }
        let marks = |index: &PublicationIndex| {
            let marks = index.2.marks.lock().unwrap();
            (
                marks.dated.len(),
                marks.dated.keys().next().copied(),
                marks.newest,
            )
        };
        assert_eq!(
            marks(&index),
            (DATES_KEPT, Some(10_000 - DATES_KEPT as u32), 10_999)
        );
        index.mark_caught_up(20_000);
        assert!(index.caught_up_by(10_999));
        assert!(!index.caught_up_by(11_000));

        // A rewind within the kept dates: the newest left below the fork.
        index.rewind_after(9_990).unwrap();
        assert_eq!(marks(&index).2, 10_990);
        assert!(!index.caught_up_by(1), "the catch-up is forgotten");
        index.mark_caught_up(20_000);
        assert!(index.caught_up_by(10_990) && !index.caught_up_by(10_991));
        // One below all of them: none is known until the branch shows one.
        index.rewind_after(9_000).unwrap();
        assert_eq!(marks(&index), (0, None, 0));
        index.mark_caught_up(20_000);
        assert!(!index.caught_up_by(1_000));
        index.scanned_median_time(9_001, 10_001);
        index.mark_caught_up(20_000);
        assert!(index.caught_up_by(10_001));
    }

    /// A write that fails partway through its line leaves no fragment for
    /// the retry to be appended after: the file is cut back to its last
    /// whole line, so the retry's line is whole and the reopen reads every
    /// line, dates and index alike.
    #[test]
    fn a_line_cut_off_by_a_failed_write_is_removed_before_the_retry() {
        let dir = std::env::temp_dir().join(format!("torn-append-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hash = |h: u8| hex::encode([h; 32]);
        let index = PublicationIndex::open(&dir).unwrap();
        index.record(block(1, 1)).unwrap();
        index.record(block(2, 2)).unwrap();
        index.date_block(1, &hash(1), 40).unwrap();
        let size = |file| std::fs::metadata(dir.join(file)).unwrap().len();
        let (index_size, dates_size) = (size(INDEX_FILE), size(DATES_FILE));

        // A date's write fails ten bytes in: not kept, and nothing left.
        let fail = |index: &PublicationIndex, dates: bool| {
            let mut inner = index.0.lock().unwrap();
            let log = if dates {
                inner.dates_file.as_mut()
            } else {
                inner.file.as_mut()
            };
            log.unwrap().fail_after = Some(10);
        };
        fail(&index, true);
        assert!(index.date_block(2, &hash(2), 45).is_err());
        assert_eq!(size(DATES_FILE), dates_size, "the fragment is cut off");
        assert!(index.is_undated(2, &hash(2)));
        // The retry, as the dating task makes it.
        index.date_block(2, &hash(2), 45).unwrap();

        // So does an index record's, and its retry goes in whole.
        fail(&index, false);
        assert!(index.record(block(3, 3)).is_err());
        assert_eq!(size(INDEX_FILE), index_size, "the fragment is cut off");
        index.record(block(3, 3)).unwrap();
        drop(index);

        let reopened = PublicationIndex::open(&dir).unwrap();
        assert_eq!(reopened.0.lock().unwrap().blocks.len(), 3);
        assert!(reopened.undated_carriers().iter().all(|(h, _)| *h == 3));
        assert_eq!(
            reopened.carrier_time(&StateRoot([2; 32]), None),
            Some(Some(45))
        );
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An entry written undated (by an older node) is listed for the scan
    /// to date, and dated in place: kept in [`DATES_FILE`], so the date
    /// survives a reopen, and not a second entry. The index itself is not
    /// written to. A block rewound meanwhile is not dated; one rewound and
    /// indexed undated again takes its date.
    #[test]
    fn an_undated_entry_is_dated_in_place_and_kept() {
        let dir = std::env::temp_dir().join(format!("dated-carrier-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = PublicationIndex::open(&dir).unwrap();
        index.record(block(1, 1)).unwrap();
        index.record(block(2, 2)).unwrap();
        index
            .record(PublishedBlock {
                median_time: Some(50),
                ..block(3, 3)
            })
            .unwrap();
        assert!(!dir.join(DATES_FILE).exists(), "made by the first date");
        let index_size = || std::fs::metadata(dir.join(INDEX_FILE)).unwrap().len();
        let dates_size = || std::fs::metadata(dir.join(DATES_FILE)).unwrap().len();
        let written = index_size();
        let hash = |h: u8| hex::encode([h; 32]);
        assert_eq!(index.undated_carriers(), vec![(1, hash(1)), (2, hash(2))]);
        index.date_block(1, &hash(1), 40).unwrap();
        // Another block's hash at that height dates nothing.
        index.date_block(2, &hash(9), 45).unwrap();
        assert_eq!(index.undated_carriers(), vec![(2, hash(2))]);
        assert!(!index.is_undated(1, &hash(1)) && index.is_undated(2, &hash(2)));
        assert_eq!(index_size(), written, "the index is not written to");
        assert_eq!(
            index.carrier_time(&StateRoot([1; 32]), None),
            Some(Some(40))
        );
        // Scanned again with its time: the same entry.
        index
            .record(PublishedBlock {
                median_time: Some(40),
                ..block(1, 1)
            })
            .unwrap();
        assert_eq!(index.0.lock().unwrap().blocks.len(), 3);
        drop(index);

        let reopened = PublicationIndex::open(&dir).unwrap();
        assert_eq!(reopened.0.lock().unwrap().blocks.len(), 3);
        assert_eq!(
            reopened.carrier_time(&StateRoot([1; 32]), None),
            Some(Some(40))
        );
        assert_eq!(reopened.undated_carriers(), vec![(2, hash(2))]);
        // Rewound and indexed undated again, as an older node would: the
        // block's date still holds.
        reopened.rewind_after(0).unwrap();
        reopened.record(block(1, 1)).unwrap();
        assert_eq!(
            reopened.carrier_time(&StateRoot([1; 32]), None),
            Some(Some(40))
        );
        let size = dates_size();
        reopened.date_block(2, &hash(2), 45).unwrap();
        assert_eq!(dates_size(), size, "nothing to date, nothing kept");
        drop(reopened);
        // A torn last date is cut off, as an index line would be.
        let mut torn = std::fs::read(dir.join(DATES_FILE)).unwrap();
        torn.extend_from_slice(b"{\"height\":2,");
        std::fs::write(dir.join(DATES_FILE), &torn).unwrap();
        let reopened = PublicationIndex::open(&dir).unwrap();
        assert_eq!(dates_size(), size);
        assert_eq!(
            reopened.carrier_time(&StateRoot([1; 32]), None),
            Some(Some(40))
        );
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The index stays readable by the binary before dated entries (main
    /// at 9e54fd80c), which a failed upgrade rolls back to on the same data
    /// directory: every line this build writes, a dated entry, an entry
    /// dated afterwards and a rewind included, parses as that binary's
    /// record types, copied here verbatim (`old`). Its `PublishedBlock` has
    /// no `deny_unknown_fields`, so it skips `median_time`; dates learnt
    /// afterwards go to [`DATES_FILE`], which it never opens. A record
    /// kind it does not know would not parse: the check that one fails
    /// shows the copy is strict enough to tell.
    #[test]
    fn the_index_stays_readable_by_the_previous_binary() {
        mod old {
            use serde::{Deserialize, Serialize};

            #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
            pub struct PublishedBlock {
                #[serde(default, skip_serializing_if = "Option::is_none")]
                pub ordinal: Option<u64>,
                pub height: u32,
                pub block_hash: String,
                pub root: String,
                pub txs: Vec<PublishedTx>,
                #[serde(default)]
                pub complete: bool,
            }

            #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
            pub struct PublishedTx {
                pub txid: String,
                pub nullifiers: Vec<String>,
            }

            #[derive(Serialize, Deserialize)]
            #[serde(untagged)]
            pub enum IndexRecord {
                Publication(PublishedBlock),
                Rewind {
                    #[serde(deserialize_with = "rewind_height")]
                    rewind_after: Option<u32>,
                },
            }

            fn rewind_height<'de, D: serde::Deserializer<'de>>(
                value: D,
            ) -> Result<Option<u32>, D::Error> {
                Option::<u32>::deserialize(value)
            }
        }

        let dir = std::env::temp_dir().join(format!("old-readable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = PublicationIndex::open(&dir).unwrap();
        index.record(block(1, 1)).unwrap();
        index
            .record(PublishedBlock {
                median_time: Some(50),
                ..block(2, 2)
            })
            .unwrap();
        index.date_block(1, &hex::encode([1u8; 32]), 40).unwrap();
        index.rewind_after(1).unwrap();
        drop(index);
        let written = std::fs::read_to_string(dir.join(INDEX_FILE)).unwrap();
        assert!(written.contains("\"median_time\":50"));
        assert_eq!(written.lines().count(), 3);
        let mut kinds = Vec::new();
        for line in written.lines() {
            match serde_json::from_str::<old::IndexRecord>(line).unwrap() {
                old::IndexRecord::Publication(block) => kinds.push(block.height),
                old::IndexRecord::Rewind { rewind_after } => {
                    assert_eq!(rewind_after, Some(1));
                    kinds.push(u32::MAX);
                }
            }
        }
        assert_eq!(kinds, vec![1, 2, u32::MAX]);
        assert!(dir.join(DATES_FILE).exists());
        // The form the dates once took in the index, which that binary
        // refused.
        assert!(
            serde_json::from_str::<old::IndexRecord>(
                r#"{"dated":1,"block_hash":"00","median_time":40}"#
            )
            .is_err()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The explorer's listing: newest first, paged by number, and a
    /// bundle a later block carried again is listed only there.
    #[test]
    fn recent_lists_where_bundles_land_now() {
        let index = PublicationIndex::default();
        for height in 1..=3 {
            index.record(block(height, height as u8)).unwrap();
        }
        let heights =
            |blocks: Vec<PublishedBlock>| blocks.iter().map(|b| b.height).collect::<Vec<_>>();
        assert_eq!(heights(index.recent(None, 10)), vec![3, 2, 1]);
        assert_eq!(heights(index.recent(None, 2)), vec![3, 2]);
        assert_eq!(heights(index.recent(Some(3), 10)), vec![2, 1]);

        // Block 2's bundle re-landed at height 4: listed there, not at 2.
        let mut again = block(2, 2);
        again.height = 4;
        again.block_hash = hex::encode([4u8; 32]);
        index.record(again).unwrap();
        assert_eq!(heights(index.recent(None, 10)), vec![4, 3, 1]);
    }

    /// One DA block indexed under two roots (bundles re-landed after a
    /// reorganisation beside one accepted there) is two entries at one
    /// height: a page boundary between them skips neither.
    #[test]
    fn pages_split_blocks_at_one_height() {
        let index = PublicationIndex::default();
        index.record(block(1, 0xa1)).unwrap();
        let payload = [bundle(&[sigil(2)]), bundle(&[sigil(3)])];
        let siblings = PublishedBlock::scanned(
            2,
            [2u8; 32],
            [2, 3].map(|tx| (format!("{tx:064x}"), payload[tx - 2].as_slice())),
            &TestLedger::new(&[(2, 0xa1), (3, 0xa2)]),
        );
        assert_eq!(siblings.len(), 2);
        for sibling in siblings {
            index.record(sibling).unwrap();
        }

        let numbered = index.recent_numbered(None, 1);
        assert_eq!(numbered.len(), 1);
        let (number, newest) = &numbered[0];
        assert_eq!((*number, newest.height), (3, 2));
        let rest = index.recent_numbered(Some(*number), 10);
        assert_eq!(
            rest.iter().map(|(n, b)| (*n, b.height)).collect::<Vec<_>>(),
            vec![(2, 2), (1, 1)]
        );
        assert_ne!(rest[0].1.root, newest.root);
    }

    #[test]
    fn indexes_nullifiers_and_roots() {
        let index = PublicationIndex::default();
        let first = block(1, 0xa1);
        index.record(first.clone()).unwrap();
        index.record(block(2, 0xa2)).unwrap();

        let nullifier = hex::decode(&first.txs[0].nullifiers[0]).unwrap();
        let location = index.publication(nullifier.as_slice().try_into().unwrap());
        assert_eq!(
            location,
            Some(PublicationLocation {
                txid: format!("{:064x}", 1),
                height: 1,
                block_hash: hex::encode([1u8; 32]),
                number: 1,
            })
        );
        assert_eq!(
            index.publications_at(&StateRoot([0xa2; 32])),
            Some(BlockPublications {
                height: 2,
                block_hash: hex::encode([2u8; 32]),
                txids: vec![format!("{:064x}", 2)],
            })
        );
        assert_eq!(index.publication(&[0u8; 32]), None);
        assert_eq!(index.publications_at(&StateRoot([0; 32])), None);
    }

    /// Individual locations can move while complete-block evidence keeps
    /// pointing to carriers known to contain every committed sigil.
    #[test]
    fn partial_relocations_do_not_replace_complete_block_evidence() {
        let index = PublicationIndex::default();
        let mut carried = block(1, 0xa1);
        carried.txs.extend(block(2, 0xa1).txs);
        index.record(carried).unwrap();
        let mut partial = block(3, 0xa1);
        partial.complete = false;
        index.record(partial).unwrap();
        let mut partial = block(2, 0xa1);
        partial.complete = false;
        index.record(partial).unwrap();

        assert_eq!(
            index.publications_at(&StateRoot([0xa1; 32])),
            Some(BlockPublications {
                height: 1,
                block_hash: hex::encode([1u8; 32]),
                txids: [1, 2].map(|tx| format!("{tx:064x}")).to_vec(),
            })
        );
    }

    /// A reorganisation can bring back one carrier of a block that took
    /// several. The block is then no depth evidence, but the carrier that
    /// did come back is still where its sigil is shown.
    #[test]
    fn a_partly_restored_block_still_locates_its_verified_carrier() {
        let index = PublicationIndex::default();
        let mut carried = block(1, 0xa1);
        carried.txs.extend(block(2, 0xa1).txs);
        index.record(carried).unwrap();
        let root = StateRoot([0xa1; 32]);
        let (restored, missing) = (sigil(1).nullifier().0, sigil(2).nullifier().0);
        let shown = |nullifier| {
            index
                .publication_under_root(&root, nullifier)
                .map(|location| (location.height, location.txid))
        };
        assert_eq!(shown(&restored), Some((1, format!("{:064x}", 1))));

        index.rewind_after(0).unwrap();
        assert_eq!(shown(&restored), None);
        let mut partial = block(1, 0xa1);
        partial.height = 4;
        partial.block_hash = hex::encode([4u8; 32]);
        partial.complete = false;
        index.record(partial).unwrap();

        assert_eq!(index.publications_at(&root), None);
        assert_eq!(index.publication_in_block(&root, &restored), None);
        assert_eq!(shown(&restored), Some((4, format!("{:064x}", 1))));
        assert_eq!(shown(&missing), None);
        assert_eq!(
            index.publication_under_root(&StateRoot([0xb2; 32]), &restored),
            None
        );
    }

    /// An exact copy of a complete block's carrier in a later DA block moves
    /// the sigil's own location, which follows the latest carrier, but not
    /// the root's: that is the depth evidence a bridge counts confirmations
    /// from, and anyone can post a copy.
    #[test]
    fn a_replayed_carrier_does_not_move_the_complete_block_evidence() {
        let dir = std::env::temp_dir().join(format!("replayed-carrier-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = PublicationIndex::open(&dir).unwrap();
        index.record(block(1, 0xa1)).unwrap();
        let payload = bundle(&[sigil(1)]);
        let copies = PublishedBlock::scanned(
            5,
            [5u8; 32],
            [5, 6].map(|tx| (format!("{tx:064x}"), payload.as_slice())),
            &TestLedger::new(&[(1, 0xa1)]),
        );
        for copy in copies {
            assert!(copy.complete);
            index.record(copy).unwrap();
        }

        let root = StateRoot([0xa1; 32]);
        let nullifier = sigil(1).nullifier().0;
        let first = BlockPublications {
            height: 1,
            block_hash: hex::encode([1u8; 32]),
            txids: vec![format!("{:064x}", 1)],
        };
        let check = |index: &PublicationIndex| {
            assert_eq!(index.publications_at(&root), Some(first.clone()));
            let evidence = index.publication_in_block(&root, &nullifier).unwrap();
            assert_eq!((evidence.height, &evidence.txid), (1, &first.txids[0]));
            // Two copies in one DA block are one location: the later one.
            let latest = index.publication(&nullifier).unwrap();
            assert_eq!((latest.height, latest.txid), (5, format!("{:064x}", 6)));
        };
        check(&index);
        drop(index);
        check(&PublicationIndex::open(&dir).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Once a reorganisation orphans the earliest complete location, the
    /// next one still on the chain is the evidence, and a block rescanned
    /// below it takes over again.
    #[test]
    fn a_rewind_falls_back_to_the_next_complete_location() {
        let dir = std::env::temp_dir().join(format!("replay-rewind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = PublicationIndex::open(&dir).unwrap();
        let at = |height: u32| {
            let mut copy = block(1, 0xa1);
            copy.height = height;
            copy.block_hash = hex::encode([height as u8; 32]);
            copy
        };
        index.record(at(3)).unwrap();
        index.record(at(5)).unwrap();
        index.record(at(8)).unwrap();
        let root = StateRoot([0xa1; 32]);
        let height = |index: &PublicationIndex| index.publications_at(&root).map(|b| b.height);
        assert_eq!(height(&index), Some(3));

        // Heights 4 and up are orphaned; the copy at 3 survives.
        index.rewind_after(3).unwrap();
        assert_eq!(height(&index), Some(3));
        index.record(at(6)).unwrap();
        assert_eq!(height(&index), Some(3));

        // The earliest is orphaned too: the rescan's first copy is next.
        index.rewind_after(2).unwrap();
        assert_eq!(height(&index), None);
        index.record(at(7)).unwrap();
        index.record(at(4)).unwrap();
        assert_eq!(height(&index), Some(4), "the lowest height, in any order");
        drop(index);
        assert_eq!(height(&PublicationIndex::open(&dir).unwrap()), Some(4));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A transaction is found in every block the index holds it in, newest
    /// first, and in none a rewind took out.
    #[test]
    fn a_carrier_is_found_in_the_blocks_it_was_scanned_in() {
        let index = PublicationIndex::default();
        let at = |height: u32| {
            let mut copy = block(1, 0xa1);
            copy.height = height;
            copy.block_hash = hex::encode([height as u8; 32]);
            copy
        };
        index.record(at(3)).unwrap();
        index.record(at(5)).unwrap();
        let txid = format!("{:064x}", 1);
        let hashes = |heights: &[u8]| -> Vec<String> {
            heights.iter().map(|h| hex::encode([*h; 32])).collect()
        };
        assert_eq!(index.carrier_blocks(&txid), hashes(&[5, 3]));
        assert_eq!(index.carrier_blocks(&format!("{:064x}", 2)), hashes(&[]));
        index.rewind_after(3).unwrap();
        assert_eq!(index.carrier_blocks(&txid), hashes(&[3]));
    }

    /// The numbering a listing reads is kept as blocks are recorded, a
    /// re-land renumbering the blocks after the one it empties, and a
    /// reload rebuilds it the same.
    #[test]
    fn numbering_follows_re_lands_and_survives_a_reload() {
        let dir = std::env::temp_dir().join(format!("numbering-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = PublicationIndex::open(&dir).unwrap();
        for height in 1..=3 {
            index.record(block(height, height as u8)).unwrap();
        }
        let mut again = block(2, 2);
        again.height = 4;
        index.record(again).unwrap();
        index.record(block(5, 5)).unwrap();
        let numbered = |index: &PublicationIndex| {
            index
                .recent_numbered(None, 10)
                .into_iter()
                .map(|(number, block)| (number, block.height))
                .collect::<Vec<_>>()
        };
        let listed = vec![(4, 5), (3, 4), (2, 3), (1, 1)];
        assert_eq!(numbered(&index), listed);
        assert_eq!(index.landed_blocks(), 4);
        assert_eq!(
            index.publication(&sigil(2).nullifier().0).unwrap().number,
            3
        );
        drop(index);

        let reloaded = PublicationIndex::open(&dir).unwrap();
        assert_eq!(numbered(&reloaded), listed);
        assert_eq!(reloaded.landed_blocks(), 4);
        assert_eq!(
            reloaded
                .recent_numbered(Some(3), 1)
                .into_iter()
                .map(|(number, block)| (number, block.height))
                .collect::<Vec<_>>(),
            vec![(2, 3)]
        );
        assert_eq!(
            reloaded
                .publication(&sigil(5).nullifier().0)
                .unwrap()
                .number,
            4
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reloads_from_disk() {
        let dir = std::env::temp_dir().join(format!("publications-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = PublicationIndex::open(&dir).unwrap();
        index.record(block(1, 0xa1)).unwrap();
        index.record(block(2, 0xa2)).unwrap();
        drop(index);

        let reloaded = PublicationIndex::open(&dir).unwrap();
        assert_eq!(
            reloaded
                .publications_at(&StateRoot([0xa1; 32]))
                .unwrap()
                .height,
            1
        );
        assert_eq!(
            reloaded
                .publications_at(&StateRoot([0xa2; 32]))
                .unwrap()
                .height,
            2
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn ledger(sequencing: Sequencing) -> Ledger<Archival> {
        Ledger::new(LedgerConfig {
            consensus: Consensus::new(8, 8).with_sequencing(sequencing),
            publisher: Some(test_publisher().public()),
            validator: Some(shielded_csv_core::testing::test_validator().service_key()),
            ..LedgerConfig::new(8)
        })
    }

    #[test]
    fn a_publisher_signature_cannot_relocate_a_sigil_with_an_invalid_anchor_signature() {
        let mut ledger = ledger(Sequencing::L1);
        let valid = sigil(1);
        let original = bundle(std::slice::from_ref(&valid));
        ledger.ingest_block(1, [&original]);
        let root = ledger.root();
        let mut changed = valid;
        // Named at a later count, the sigil is read over the root there,
        // which it was not signed over.
        changed.anchor = ledger.history_leaf_count();
        assert!(!changed.verify(&StateRoot::of(
            &ledger.ledger_ref_at(changed.anchor).unwrap()
        )));
        let malformed = bundle(&[changed]);
        assert!(!decode_bundle(&malformed).unwrap().verify(&ledger));
        assert!(
            PublishedBlock::scanned(
                2,
                [2; 32],
                [("changed-anchor".into(), malformed.as_slice())],
                &ledger,
            )
            .is_empty()
        );

        let index = PublicationIndex::default();
        for indexed in PublishedBlock::scanned(
            3,
            [3; 32],
            [("original".into(), original.as_slice())],
            &ledger,
        ) {
            index.record(indexed).unwrap();
        }
        assert_eq!(index.publications_at(&root).unwrap().txids, ["original"]);
        assert_eq!(index.publication(&valid.nullifier().0).unwrap().height, 3);
    }

    #[test]
    fn a_partial_l1_carrier_preserves_its_sigil_location_without_certifying_the_block() {
        let mut ledger = ledger(Sequencing::L1);
        let complete = bundle(&[sigil(1), sigil(2)]);
        ledger.ingest_block(1, [&complete]);
        let root = ledger.root();
        let partial = bundle(&[sigil(1)]);
        let index = PublicationIndex::default();
        let indexed = PublishedBlock::scanned(
            2,
            [2; 32],
            [("partial".into(), partial.as_slice())],
            &ledger,
        );
        assert_eq!(indexed.len(), 1);
        assert!(!indexed[0].complete);
        index.record(indexed[0].clone()).unwrap();
        assert_eq!(
            index.publication(&sigil(1).nullifier().0).unwrap().txid,
            "partial"
        );
        assert!(index.publication(&sigil(2).nullifier().0).is_none());
        assert!(index.publications_at(&root).is_none());
        assert!(
            index
                .publication_in_block(&root, &sigil(1).nullifier().0)
                .is_none()
        );

        for indexed in PublishedBlock::scanned(
            3,
            [3; 32],
            [("complete".into(), complete.as_slice())],
            &ledger,
        ) {
            assert!(indexed.complete);
            index.record(indexed).unwrap();
        }
        assert_eq!(
            index.publications_at(&root).unwrap().txids,
            vec!["complete"]
        );
        for indexed in PublishedBlock::scanned(
            4,
            [4; 32],
            [("partial-again".into(), partial.as_slice())],
            &ledger,
        ) {
            index.record(indexed).unwrap();
        }
        assert_eq!(
            index.publication(&sigil(1).nullifier().0).unwrap().txid,
            "partial-again"
        );
        assert_eq!(index.publications_at(&root).unwrap().height, 3);
        assert_eq!(
            index
                .publication_in_block(&root, &sigil(2).nullifier().0)
                .unwrap()
                .txid,
            "complete"
        );
    }

    #[test]
    fn a_reorganisation_removes_complete_locations_durably() {
        let dir = std::env::temp_dir().join(format!("publication-rewind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ledger = ledger(Sequencing::L1);
        let payload = bundle(&[sigil(1)]);
        ledger.ingest_block(1, [&payload]);
        let root = ledger.root();
        let index = PublicationIndex::open(&dir).unwrap();
        for indexed in PublishedBlock::scanned(
            10,
            [10; 32],
            [("orphaned".into(), payload.as_slice())],
            &ledger,
        ) {
            index.record(indexed).unwrap();
        }
        assert!(index.publications_at(&root).is_some());
        index.rewind_after(9).unwrap();
        assert!(index.publications_at(&root).is_none());
        assert!(index.publication(&sigil(1).nullifier().0).is_none());
        drop(index);
        let index = PublicationIndex::open(&dir).unwrap();
        assert!(index.publications_at(&root).is_none());
        for indexed in PublishedBlock::scanned(
            11,
            [11; 32],
            [("relocated".into(), payload.as_slice())],
            &ledger,
        ) {
            index.record(indexed).unwrap();
        }
        assert_eq!(index.publications_at(&root).unwrap().height, 11);
        drop(index);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_a_complete_canonical_l2_block_establishes_an_l1_location() {
        let mut ledger = ledger(Sequencing::Validator);
        let block = ledger
            .sequence_block(
                &[sigil(1), sigil(2)],
                &shielded_csv_core::testing::test_validator(),
            )
            .unwrap()
            .unwrap();
        let partial = Batch::encode_blocks(
            &[shielded_csv_core::testing::rebodied(
                &block,
                vec![block.sigils[0]],
            )],
            &ledger,
        );
        assert!(
            PublishedBlock::scanned(
                10,
                [10; 32],
                [("partial".into(), partial.as_slice())],
                &ledger,
            )
            .is_empty()
        );
        // L1 bundles are not a publication format under validator sequencing.
        let wrong_format = bundle(&block.sigils);
        assert!(
            PublishedBlock::scanned(
                10,
                [10; 32],
                [("bundle".into(), wrong_format.as_slice())],
                &ledger,
            )
            .is_empty()
        );

        let payload = Batch::encode_blocks(std::slice::from_ref(&block), &ledger);
        // The canonical block under a bad aggregate: ingest takes nothing
        // from that batch, so it is no carrier of the block.
        let mut bad = Batch::decode(&payload).unwrap();
        bad.response[0] ^= 1;
        assert_eq!(
            ledger.carried_block_root(&bad.blocks[0]),
            Some(block.root),
            "the block itself matches; only the aggregate is wrong"
        );
        let bad = bad.encode();
        assert!(
            PublishedBlock::scanned(10, [10; 32], [("bad".into(), bad.as_slice())], &ledger)
                .is_empty()
        );
        let index = PublicationIndex::default();
        for indexed in PublishedBlock::scanned(
            11,
            [11; 32],
            [("canonical".into(), payload.as_slice())],
            &ledger,
        ) {
            assert!(indexed.complete);
            index.record(indexed).unwrap();
        }
        assert_eq!(
            index.publications_at(&block.root).unwrap().txids,
            vec!["canonical"]
        );
        assert_eq!(
            index
                .publication_in_block(&block.root, &sigil(2).nullifier().0)
                .unwrap()
                .txid,
            "canonical"
        );
        // A replay changes no ledger state and is a valid complete carrier,
        // but the earliest one stays the block's location: only the sigil's
        // own lookup follows the copy.
        assert_eq!(ledger.ingest_block(12, [&payload]).accepted, 0);
        for indexed in PublishedBlock::scanned(
            12,
            [12; 32],
            [("replayed".into(), payload.as_slice())],
            &ledger,
        ) {
            assert!(indexed.complete);
            index.record(indexed).unwrap();
        }
        assert_eq!(index.publications_at(&block.root).unwrap().height, 11);
        assert_eq!(
            index
                .publication_in_block(&block.root, &sigil(2).nullifier().0)
                .unwrap()
                .txid,
            "canonical"
        );
        assert_eq!(
            index.publication(&sigil(2).nullifier().0).unwrap().txid,
            "replayed"
        );
    }

    #[test]
    fn a_reorganisation_removes_complete_validator_locations_durably() {
        let dir = std::env::temp_dir().join(format!(
            "publication-rewind-validator-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ledger = ledger(Sequencing::Validator);
        let block = ledger
            .sequence_block(&[sigil(1)], &shielded_csv_core::testing::test_validator())
            .unwrap()
            .unwrap();
        let payload = Batch::encode_blocks(std::slice::from_ref(&block), &ledger);
        let index = PublicationIndex::open(&dir).unwrap();
        for indexed in PublishedBlock::scanned(
            10,
            [10; 32],
            [("orphaned".into(), payload.as_slice())],
            &ledger,
        ) {
            index.record(indexed).unwrap();
        }
        assert!(index.publications_at(&block.root).is_some());
        index.rewind_after(9).unwrap();
        assert!(index.publications_at(&block.root).is_none());
        assert!(index.publication(&sigil(1).nullifier().0).is_none());
        drop(index);
        let index = PublicationIndex::open(&dir).unwrap();
        assert!(index.publications_at(&block.root).is_none());
        for indexed in PublishedBlock::scanned(
            11,
            [11; 32],
            [("relocated".into(), payload.as_slice())],
            &ledger,
        ) {
            index.record(indexed).unwrap();
        }
        assert_eq!(index.publications_at(&block.root).unwrap().height, 11);
        drop(index);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn old_index_entries_do_not_claim_complete_block_evidence() {
        let mut json = serde_json::to_value(block(1, 1)).unwrap();
        json.as_object_mut().unwrap().remove("complete");
        let old: PublishedBlock = serde_json::from_value(json).unwrap();
        assert!(!old.complete);
        let index = PublicationIndex::default();
        index.record(old).unwrap();
        assert!(index.publication(&sigil(1).nullifier().0).is_some());
        assert!(index.publications_at(&StateRoot([1; 32])).is_none());
    }

    #[test]
    fn exact_record_recovery_is_idempotent_across_reopen() {
        let dir =
            std::env::temp_dir().join(format!("publication-idempotence-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = block(1, 1);
        let index = PublicationIndex::open(&dir).unwrap();
        index.record(first.clone()).unwrap();
        let size = std::fs::metadata(dir.join(INDEX_FILE)).unwrap().len();
        index.record(first.clone()).unwrap();
        assert_eq!(std::fs::metadata(dir.join(INDEX_FILE)).unwrap().len(), size);
        drop(index);
        let index = PublicationIndex::open(&dir).unwrap();
        index.record(first.clone()).unwrap();
        assert_eq!(std::fs::metadata(dir.join(INDEX_FILE)).unwrap().len(), size);
        assert_eq!(index.landed_blocks(), 1);
        index.rewind_after(0).unwrap();
        assert!(index.publications_at(&StateRoot([1; 32])).is_none());
        index.record(first).unwrap();
        assert_eq!(
            index.publications_at(&StateRoot([1; 32])).unwrap().height,
            1
        );
        drop(index);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reopen_discards_only_a_truncated_final_record() {
        let dir = std::env::temp_dir().join(format!("publication-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = PublicationIndex::open(&dir).unwrap();
        index.record(block(1, 1)).unwrap();
        drop(index);
        let path = dir.join(INDEX_FILE);
        let complete_size = std::fs::metadata(&path).unwrap().len();
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"height\":2,\"root\":").unwrap();
        file.sync_data().unwrap();
        drop(file);
        let index = PublicationIndex::open(&dir).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), complete_size);
        assert!(index.publications_at(&StateRoot([1; 32])).is_some());
        index.record(block(2, 2)).unwrap();
        drop(index);
        let index = PublicationIndex::open(&dir).unwrap();
        assert!(index.publications_at(&StateRoot([1; 32])).is_some());
        assert!(index.publications_at(&StateRoot([2; 32])).is_some());
        drop(index);
        // A newline means an earlier event claimed to be complete. Corruption
        // there must not silently erase already-committed index history.
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"not-json\n")
            .unwrap();
        assert!(
            matches!(PublicationIndex::open(&dir), Err(error) if error.kind() == io::ErrorKind::InvalidData)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_empty_scan_checkpoint_clears_height_zero_locations_durably() {
        let dir = std::env::temp_dir().join(format!("publication-zero-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = PublicationIndex::open(&dir).unwrap();
        let mut zero = block(1, 1);
        zero.height = 0;
        index.record(zero).unwrap();
        assert!(index.publications_at(&StateRoot([1; 32])).is_some());
        index.rewind_to(None).unwrap();
        assert!(index.publications_at(&StateRoot([1; 32])).is_none());
        assert!(index.publication(&sigil(1).nullifier().0).is_none());
        drop(index);
        let index = PublicationIndex::open(&dir).unwrap();
        assert_eq!(index.landed_blocks(), 0);
        assert!(index.publications_at(&StateRoot([1; 32])).is_none());
        assert_eq!(
            index.accepted_under(&sigil(1).nullifier().0),
            vec![StateRoot([1; 32])]
        );
        drop(index);
        std::fs::remove_dir_all(dir).unwrap();
        // A rewind event requires its explicit key, even when its value is
        // null; malformed complete JSON cannot silently clear the index.
        assert!(serde_json::from_str::<IndexRecord>("{}").is_err());
    }
    #[test]
    fn pruned_catch_up_indexes_every_block_beyond_retention_and_after_reopen() {
        use shielded_csv_core::ledger::Pruned;
        use shielded_csv_core::ledger::batch::Batch;
        use shielded_csv_core::testing::{sigil_anchored, test_validator};
        let config = LedgerConfig {
            consensus: Consensus::new(2, 2).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(2)
        };
        let mut source = Ledger::<Pruned>::new(config);
        let mut blocks = Vec::new();
        for i in 1..=8 {
            let sigil = sigil_anchored(i, source.tip());
            blocks.push(
                source
                    .sequence_block(&[sigil], &test_validator())
                    .unwrap()
                    .unwrap(),
            );
        }
        let payload = Batch::encode_blocks(&blocks, &source);
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-pruned-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ledger = Ledger::<Pruned>::open(config, dir.clone()).unwrap();
        ledger.commit_block(9, [9; 32], [&payload]).unwrap();
        for pass in 0..2 {
            let index = PublicationIndex::default();
            for entry in
                PublishedBlock::scanned(9, [9; 32], [("tx".into(), payload.as_slice())], &ledger)
            {
                index.record(entry).unwrap();
            }
            for block in &blocks {
                assert!(
                    index.publication(&block.sigils[0].nullifier().0).is_some(),
                    "pass {pass}, ordinal {}",
                    block.ordinal
                );
                assert!(index.publications_at(&block.root).is_some());
            }
            let forged = shielded_csv_core::testing::rebodied(&blocks[0], vec![sigil(999)]);
            assert_eq!(ledger.carried_block_root(&(&forged).into()), None);
            drop(ledger);
            ledger = Ledger::<Pruned>::open(config, dir.clone()).unwrap();
        }
        drop(ledger);
        // A missing committed opening must refuse rather than manufacture it.
        std::fs::remove_file(dir.join("history-openings")).unwrap();
        assert!(Ledger::<Pruned>::open(config, dir.clone()).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Validator-sequenced blocks 1..=`n`, one sigil each, under the ledger
    /// config the tests below share: a window and retention of 2.
    fn sequenced(
        n: u128,
    ) -> (
        LedgerConfig,
        Vec<shielded_csv_core::ledger::batch::L2Block>,
        Ledger<shielded_csv_core::ledger::Pruned>,
    ) {
        use shielded_csv_core::ledger::Pruned;
        use shielded_csv_core::testing::{sigil_anchored, test_validator};
        let config = LedgerConfig {
            consensus: Consensus::new(2, 2).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(2)
        };
        let mut source = Ledger::<Pruned>::new(config);
        let blocks = (1..=n)
            .map(|i| {
                let sigil = sigil_anchored(i, source.tip());
                (source.sequence_block(&[sigil], &test_validator()))
                    .unwrap()
                    .unwrap()
            })
            .collect();
        (config, blocks, source)
    }

    /// Index what `payloads` at `height` carry into `index`, against `ledger`.
    fn scan_into(
        index: &PublicationIndex,
        height: u32,
        payloads: &[Vec<u8>],
        ledger: &impl PublicationLedger,
    ) {
        for entry in PublishedBlock::scanned(
            height,
            [height as u8; 32],
            (payloads.iter().enumerate()).map(|(at, payload)| (format!("tx{at}"), &payload[..])),
            ledger,
        ) {
            assert!(entry.complete);
            index.record(entry).unwrap();
        }
    }

    #[test]
    fn a_catch_up_larger_than_retention_is_indexed_whole() {
        use shielded_csv_core::ledger::Pruned;
        let (config, blocks, source) = sequenced(6);
        let payloads = [
            Batch::encode_blocks(&blocks[..3], &source),
            Batch::encode_blocks(&blocks[3..], &source),
        ];
        let mut ledger = Ledger::<Pruned>::new(config);
        ledger.ingest_block(9, &payloads);
        let index = PublicationIndex::default();
        scan_into(&index, 9, &payloads, &ledger);
        for (i, block) in blocks.iter().enumerate() {
            let at = index.publications_at(&block.root).unwrap();
            assert_eq!(at.txids, vec![format!("tx{}", i / 3)]);
        }
    }

    /// A copy of a batch in a later DA block relocates every block it
    /// carries, on a pruned node as on an archive: each is confirmed by its
    /// body digest, past retention too, and the earliest location stays
    /// the block's.
    #[test]
    fn a_pruned_node_confirms_a_repost_of_a_block_past_retention() {
        use shielded_csv_core::ledger::Pruned;
        let (config, blocks, source) = sequenced(4);
        let payload = [Batch::encode_blocks(&blocks, &source)];
        fn scan_both<I: SigilStore>(
            mut ledger: Ledger<I>,
            payload: &[Vec<u8>],
        ) -> PublicationIndex {
            let index = PublicationIndex::default();
            for height in [9, 10] {
                ledger.ingest_block(height, payload);
                scan_into(&index, height, payload, &ledger);
            }
            index
        }
        let pruned = scan_both(Ledger::<Pruned>::new(config), &payload);
        let archival = scan_both(Ledger::<Archival>::new(config), &payload);
        for block in &blocks {
            let nullifier = block.sigils[0].nullifier().0;
            for index in [&pruned, &archival] {
                assert_eq!(index.publication(&nullifier).unwrap().height, 10);
                assert_eq!(index.publications_at(&block.root).unwrap().height, 9);
            }
        }
    }

    /// A reorganisation orphans a batch past a pruned node's retention, and
    /// the batch is posted again on the new branch: every block it carries
    /// gets the new location.
    #[test]
    fn a_repost_after_a_reorganisation_relocates_blocks_past_retention() {
        use shielded_csv_core::ledger::Pruned;
        let (config, blocks, source) = sequenced(4);
        let payload = [Batch::encode_blocks(&blocks, &source)];
        let mut ledger = Ledger::<Pruned>::new(config);
        let index = PublicationIndex::default();
        ledger.ingest_block(9, &payload);
        scan_into(&index, 9, &payload, &ledger);
        index.rewind_to(Some(8)).unwrap();
        for block in &blocks {
            assert!(index.publications_at(&block.root).is_none());
        }
        ledger.ingest_block(10, &payload);
        scan_into(&index, 10, &payload, &ledger);
        for block in &blocks {
            assert_eq!(index.publications_at(&block.root).unwrap().height, 10);
            let nullifier = block.sigils[0].nullifier().0;
            assert_eq!(index.publication(&nullifier).unwrap().height, 10);
        }
    }

    /// The validator's own pruned node applies its blocks when it sequences
    /// them; when their batch lands, after more than its retention of
    /// blocks, it indexes every one.
    #[test]
    fn a_pruned_validator_indexes_a_late_batch_of_more_than_retention() {
        use shielded_csv_core::ledger::Pruned;
        use shielded_csv_core::testing::{sigil_anchored, test_validator};
        let (config, _, _) = sequenced(0);
        let mut validator = Ledger::<Pruned>::new(config);
        let blocks: Vec<_> = (1..=5)
            .map(|i| {
                let sigil = sigil_anchored(i, validator.tip());
                (validator.sequence_block(&[sigil], &test_validator()))
                    .unwrap()
                    .unwrap()
            })
            .collect();
        let payload = [Batch::encode_blocks(&blocks, &validator)];
        assert_eq!(validator.ingest_block(9, &payload).accepted, 0);
        let index = PublicationIndex::default();
        scan_into(&index, 9, &payload, &validator);
        for block in &blocks {
            assert_eq!(index.publications_at(&block.root).unwrap().height, 9);
        }
    }

    /// An L1 block past a node's retention is confirmed complete by an exact
    /// posted copy, its sigils in their order, however they are bundled,
    /// and not by a copy with a sigil removed, added, reordered, changed or
    /// attributed to another publisher: on a pruned node as on an archive.
    #[test]
    fn an_l1_block_past_retention_is_complete_only_in_an_exact_copy() {
        use shielded_csv_core::claim::sigil::{AccountStateCommitment, encode_bundle};
        use shielded_csv_core::ledger::Pruned;
        use shielded_csv_core::resource::id::IDSeed;
        use shielded_csv_core::testing::{publisher_key, sigil_anchored};
        fn check<I: SigilStore>(mut ledger: Ledger<I>) {
            let mut first = [sigil(1), sigil(2)];
            // In the bundle's publication order.
            if decode_bundle(&bundle(&first)).unwrap().sigils[0] != first[0].published() {
                first.swap(0, 1);
            }
            ledger.ingest_block(1, [bundle(&first)]);
            let root = hex::encode(ledger.root().digest());
            for i in 3..6 {
                let next = sigil_anchored(i, ledger.tip());
                ledger.ingest_block(i as u32, [bundle(&[next])]);
            }
            assert!(ledger.first_retained_ordinal() > 1);
            let complete = |payloads: &[Vec<u8>]| {
                PublishedBlock::scanned(
                    9,
                    [9; 32],
                    (payloads.iter().enumerate()).map(|(at, p)| (format!("tx{at}"), &p[..])),
                    &ledger,
                )
                .iter()
                .any(|entry| entry.complete && entry.root == root)
            };
            let mut seed = [0; 32];
            seed[0] = 2;
            let tagged = IDSeed(seed).genesis_privkey(&[0; 32]).sign_account_state(
                &AccountStateCommitment::dummy(2),
                &LedgerRef::genesis(),
                [7; 16],
            );
            assert!(complete(&[bundle(&first)]));
            assert!(complete(&[bundle(&first[..1]), bundle(&first[1..])]));
            assert!(!complete(&[bundle(&first[..1])]));
            assert!(!complete(&[bundle(&[first[0], first[1], sigil(7)])]));
            assert!(!complete(&[bundle(&first[1..]), bundle(&first[..1])]));
            let changed = first.map(|s| {
                if s.nullifier() == tagged.nullifier() {
                    tagged
                } else {
                    s
                }
            });
            assert!(decode_bundle(&bundle(&changed)).unwrap().verify(&ledger));
            assert!(!complete(&[bundle(&changed)]));
            let other = encode_bundle(&publisher_key(1).sign(first.to_vec(), &ledger));
            assert!(!complete(&[other]));
        }
        let config = LedgerConfig {
            consensus: Consensus::new(2, 2),
            ..LedgerConfig::new(2)
        };
        check(Ledger::<Pruned>::new(config));
        check(Ledger::<Archival>::new(config));
    }
}
