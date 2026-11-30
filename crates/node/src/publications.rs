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
use glass_core::claim::sigil::decode_bundle;
use glass_core::hash::{Digest, Untagged, hash};
use glass_core::ledger::batch::{Batch, CarriedBlock};
use glass_core::ledger::sigil_log::SigilRecord;
use glass_core::ledger::{Ledger, LedgerRef, SigilStore, StateRoot};
use glass_core::parameters::Sequencing;

/// The canonical ledger facts needed to distinguish individual sigil
/// locations from publication of a complete block.
pub trait PublicationLedger {
    fn sequencing(&self) -> Sequencing;
    fn ordinal(&self, _root: &StateRoot) -> Option<u64> {
        None
    }
    /// The one publisher whose sigils count, if the ledger pins one: the
    /// pinned publisher under L1 sequencing, the pinned validator under
    /// validator sequencing, where the validator is the publisher.
    fn publisher(&self) -> Option<glass_core::resource::id::PublicKey> {
        None
    }
    fn accepted_root(&self, record: &SigilRecord) -> Option<StateRoot>;
    /// The ledger behind `root`, if this one had it ([`Ledger::ledger_ref_of`]).
    fn ledger_ref_of(&self, root: &StateRoot) -> Option<LedgerRef>;
    fn complete_block_records(&self, root: &StateRoot, records: &[SigilRecord]) -> bool;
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

    fn publisher(&self) -> Option<glass_core::resource::id::PublicKey> {
        self.config().pinned_publisher()
    }

    fn accepted_root(&self, record: &SigilRecord) -> Option<StateRoot> {
        Ledger::accepted_root(self, record)
    }

    fn ledger_ref_of(&self, root: &StateRoot) -> Option<LedgerRef> {
        Ledger::ledger_ref_of(self, root)
    }

    fn complete_block_records(&self, root: &StateRoot, records: &[SigilRecord]) -> bool {
        Ledger::complete_block_records(self, root, records)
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
    /// Validator-mode batches must match complete canonical L2 blocks first.
    /// Exact replays remain valid carriers without reapplying their blocks.
    pub fn scanned<'a>(
        height: u32,
        block_hash: [u8; 32],
        publications: impl IntoIterator<Item = (String, &'a [u8])>,
        ledger: &(impl PublicationLedger + ?Sized),
    ) -> Vec<Self> {
        let mut blocks: Vec<Self> = Vec::new();
        let mut records_by_root: HashMap<[u8; 32], Vec<SigilRecord>> = HashMap::new();
        for (txid, payload) in publications {
            let records: Vec<(SigilRecord, Option<StateRoot>)> = match ledger.sequencing() {
                Sequencing::L1 => {
                    // As at ingest, the pinned publisher is checked before
                    // the aggregate: another publisher's bundle lands no
                    // sigil, so its account signatures are not worth
                    // verifying.
                    let Some(bundle) = decode_bundle(payload).filter(|bundle| {
                        ledger.publisher().is_none_or(|key| key == bundle.publisher)
                            && bundle.verify()
                    }) else {
                        continue;
                    };
                    bundle
                        .sigils
                        .iter()
                        .filter_map(|sigil| {
                            let anchor = ledger.ledger_ref_of(&StateRoot(sigil.anchor))?;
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
                                let anchor = ledger.ledger_ref_of(&StateRoot(sigil.anchor))?;
                                Some((SigilRecord::published(sigil, anchor, publisher), Some(root)))
                            })
                        })
                        .collect()
                }
            };
            for (record, root) in records {
                let Some(root) = root.or_else(|| ledger.accepted_root(&record)) else {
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
            block.complete = ledger.complete_block_records(&root, &records_by_root[&root.digest()]);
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
    file: Option<File>,
}

/// A shared, cloneable index handle.
///
/// It also carries the scan's rewind guard ([`PublicationIndex::hold_rewinds`]),
/// since the index is what the scan and its readers already share.
#[derive(Clone, Default)]
pub struct PublicationIndex(Arc<Mutex<Inner>>, Arc<tokio::sync::Mutex<()>>);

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
        let mut inner = Inner::default();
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
        inner.file = Some(file);
        Ok(Self(Arc::new(Mutex::new(inner)), Default::default()))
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
    pub fn rewind_to(&self, height: Option<u32>) -> io::Result<()> {
        let mut inner = self.0.lock().unwrap();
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
                    * glass_core::claim::sigil::SIGIL_BYTES
                    + glass_core::ledger::batch::BLOCK_OVERHEAD;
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
            file.write_all(line.as_bytes())?;
            file.sync_data()?;
        }
        Ok(())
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

    fn insert(&mut self, block: PublishedBlock) {
        if !self.seen.insert(publication_id(&block)) {
            return;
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
    use glass_core::ledger::{Archival, LedgerConfig};
    use glass_core::parameters::Consensus;
    use glass_core::testing::{bundle, sigil, test_publisher};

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
        fn ledger_ref_of(&self, root: &StateRoot) -> Option<LedgerRef> {
            (*root == StateRoot::genesis()).then(LedgerRef::genesis)
        }

        fn complete_block_records(&self, root: &StateRoot, records: &[SigilRecord]) -> bool {
            self.0
                .iter()
                .filter(|(_, accepted_root)| accepted_root == root)
                .map(|(record, _)| *record)
                .collect::<Vec<_>>()
                == records
        }

        fn batch_verifies(&self, batch: &Batch) -> bool {
            batch.verify_accounts()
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
            validator: Some(glass_core::testing::test_validator().public()),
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
        changed.anchor = [0x55; 32];
        assert!(!changed.verify(&changed.sig));
        // A record names its anchor's ledger, which this one never had.
        assert_eq!(ledger.ledger_ref_of(&StateRoot(changed.anchor)), None);
        let malformed = bundle(&[changed]);
        assert!(!decode_bundle(&malformed).unwrap().verify());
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
                &glass_core::testing::test_validator(),
            )
            .unwrap();
        let partial =
            Batch::encode_blocks(&[glass_core::testing::rebodied(&block, vec![block.sigils[0]])]);
        assert!(
            PublishedBlock::scanned(
                10,
                [10; 32],
                [("partial".into(), partial.as_slice())],
                &ledger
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
                &ledger
            )
            .is_empty()
        );

        let payload = Batch::encode_blocks(std::slice::from_ref(&block));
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
            .sequence_block(&[sigil(1)], &glass_core::testing::test_validator())
            .unwrap();
        let payload = Batch::encode_blocks(std::slice::from_ref(&block));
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
        use glass_core::ledger::Pruned;
        use glass_core::ledger::batch::Batch;
        use glass_core::testing::{sigil_anchored, test_validator};
        let config = LedgerConfig {
            consensus: Consensus::new(2, 2).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().public()),
            ..LedgerConfig::new(2)
        };
        let mut source = Ledger::<Pruned>::new(config);
        let mut blocks = Vec::new();
        for i in 1..=8 {
            let sigil = sigil_anchored(i, source.root());
            blocks.push(source.sequence_block(&[sigil], &test_validator()).unwrap());
        }
        let payload = Batch::encode_blocks(&blocks);
        let dir = std::env::temp_dir().join(format!("glass-pruned-index-{}", std::process::id()));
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
            let forged = glass_core::testing::rebodied(&blocks[0], vec![sigil(999)]);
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
}
