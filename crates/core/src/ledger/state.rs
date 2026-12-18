//! Every node shape keeps the same [`WindowState`] — the non-inclusion window
//! over the last `B` nullifier-bearing blocks and the history tree over their
//! per-block leaves — so every shape signs an identical
//! [`StateRoot`](super::StateRoot). Shapes differ only in whether they keep
//! the **sigil records** behind those leaves:
//!
//! - [`Pruned`] keeps none beyond the retained blocks (the pruned / vRPC
//!   shape). The retained blocks carry their records, so every shape serves
//!   inclusion within `B'`; past that a pruned node cannot open a block's
//!   sigil tree.
//! - [`Archival`] keeps the [`SigilLog`], so it also serves *full-history*
//!   sigil inclusion proofs ([`Ledger::prove_nullifier_inclusion`](super::Ledger::prove_nullifier_inclusion)).
//!
//! [`SigilStore`] is the type-level split that decides which queries a ledger
//! exposes.

use std::collections::HashMap;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::claim::sigil::Nullifier;
use crate::claim::sigil::list::{self, Entry};
use crate::hash::{Digest, ZERO_DIGEST};
use crate::ledger::accumulator::{Accumulator, AppendOnlyAccumulator, History, Window};
use crate::ledger::history_leaf;
use crate::ledger::sigil_log::{SigilLog, SigilRecord};

/// Subdirectory holding the history tree's files.
const HISTORY_DIR: &str = "history";

/// The window side of a ledger's state: the sliding non-inclusion window and the
/// history tree over the per-block leaves. Every node shape maintains both.
#[derive(Default)]
pub struct WindowState {
    smt: Window,
    history: History,
    /// Every root the history tree has had, by root — what lets a client
    /// address history by root alone. Complete from the moment a ledger is
    /// open: [`Self::truncate_history`], which every open ends its restore
    /// with, indexes the history it keeps, and [`Self::record_history`]
    /// adds each new root. A lookup therefore never computes a root; one
    /// that did would compute every root of the history on the first lookup
    /// after a restart, under the ledger's lock. The index holds one entry
    /// per history leaf, 40 bytes and the map's overhead. Interior
    /// mutability because lookups take `&self`; the ledger is shared behind
    /// one mutex, so this inner lock is uncontended.
    roots: std::sync::Mutex<RootIndex>,
}

/// The roots the history tree has had, keyed by root, and the leaf count the
/// index is complete up to.
#[derive(Default)]
struct RootIndex {
    by_root: HashMap<Digest, u64>,
    indexed: u64,
}

impl WindowState {
    pub(crate) fn check_history_files(dir: &Path, leaves: u64, nodes: u64) -> io::Result<()> {
        History::check_files(&dir.join(HISTORY_DIR), leaves, nodes)
    }

    /// Open the disk-backed part (the history tree). The window is bounded by
    /// the consensus window and rebuilt from the retained blocks and the
    /// list heads they record ([`window_entries`]), so it is never persisted.
    pub fn open(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            smt: Window::default(),
            history: History::open(&dir.join(HISTORY_DIR))?,
            roots: std::sync::Mutex::default(),
        })
    }

    /// Replace the window with `window`, rebuilt from its blocks'
    /// nullifiers in the order they were accepted, with their list heads
    /// ([`window_of`]): after each block, and after an open.
    pub fn set_window(&mut self, window: Window) {
        self.smt = window;
    }

    /// Grow the window by a block when none leaves it: insert the
    /// nullifiers it does not hold, in order, then set each list head
    /// (`docs/shielded-csv-sigil-mac.md` §4). The window [`window_of`]
    /// rebuilds over the same blocks.
    pub fn grow<'a>(
        &mut self,
        nullifiers: impl IntoIterator<Item = &'a Nullifier>,
        heads: &[(Nullifier, Digest)],
    ) {
        self.smt.insert_all(
            nullifiers
                .into_iter()
                .map(|nullifier| (nullifier.0, nullifier.0)),
        );
        for (nullifier, head) in heads {
            self.smt.set_head(&nullifier.0, head);
        }
    }

    /// Whether `nullifier` is in the current consensus window: it had an
    /// entry in its last `B` blocks.
    pub fn is_spent(&self, nullifier: &Nullifier) -> bool {
        self.smt.retrieve(&nullifier.0).is_some()
    }

    /// Record the block's history leaf — its height, `smt_root`, the
    /// post-block window root, and its sigil-tree root — into the history
    /// tree. Called once per nullifier-bearing block, after the window is
    /// rebuilt.
    pub fn record_history(&mut self, height: u32, smt_root: &Digest, sigil_root: &Digest) {
        self.history
            .append(history_leaf(height, smt_root, sigil_root));
        let mut roots = self.roots.lock().unwrap();
        // Only a complete index is extended here; a lazily built one catches
        // up on its next lookup.
        if roots.indexed + 1 == self.history.leaf_count() {
            roots
                .by_root
                .insert(self.history.get_root(), self.history.leaf_count());
            roots.indexed += 1;
        }
    }

    /// Bring the root index up to the current leaf count: one root computed
    /// per leaf not yet indexed, which is every leaf of the history after a
    /// reopen and none once the index is complete.
    fn index_roots(&self) {
        let mut roots = self.roots.lock().unwrap();
        let tip = self.history.leaf_count();
        for leaves in roots.indexed + 1..=tip {
            let historical = self
                .history
                .get_root_as_of(leaves)
                .expect("a leaf count within the history");
            roots.by_root.insert(historical, leaves);
        }
        roots.indexed = tip;
    }

    /// The leaf count at which the history tree had `root` — the point a
    /// client holding only a root needs to ask for a consistency proof from.
    /// `None` for a root this history never had. A map lookup on an open
    /// ledger, whose index is complete; a state opened without the restore
    /// that completes it ([`Self::truncate_history`]) is indexed here first.
    pub fn leaf_count_of(&self, root: &Digest) -> Option<u64> {
        self.index_roots();
        self.roots.lock().unwrap().by_root.get(root).copied()
    }

    /// The history tree's `(leaf_count, node_count)`, for the
    /// crash-consistency checkpoint.
    pub fn history_counts(&self) -> (u64, u64) {
        (self.history.leaf_count(), self.history.node_count())
    }

    /// Truncate the history tree back to a checkpoint, and index the roots
    /// of the history kept. This is the last step of restoring a ledger
    /// that is being opened, before anything is served from it, so the pass
    /// over the history is made here and not by whoever first asks about a
    /// root.
    pub fn truncate_history(&mut self, leaves: u64, nodes: u64) -> io::Result<()> {
        self.history.truncate(leaves, nodes)?;
        *self.roots.lock().unwrap() = RootIndex::default();
        self.index_roots();
        Ok(())
    }

    /// The live window — the newest snapshot, and what grid-snapshot
    /// persistence reads at commit time.
    pub fn smt(&self) -> &Window {
        &self.smt
    }

    /// The history tree — the ledger accumulator the validator signs.
    pub fn history(&self) -> &History {
        &self.history
    }
}

/// The window over `entries`, each a nullifier and its list head, inserted
/// in the order given.
pub(super) fn window_of(entries: impl IntoIterator<Item = (Digest, Digest)>) -> Window {
    let mut window = Window::default();
    window.insert_all_with_heads(entries.into_iter().map(|(key, head)| (key, key, head)));
    window
}

/// A window's nullifiers with their list heads, in the order it inserts
/// them: what rebuilds it ([`window_of`]).
pub(super) type WindowEntries = Vec<(Digest, Digest)>;

/// The window's entries over consecutive blocks, each given by its accepted
/// records and the list heads it left: every nullifier in the order of its
/// first record, with the head the last of those blocks to link it left,
/// zero if none did (`docs/shielded-csv-sigil-mac.md` §4).
pub(super) fn window_entries<'a>(
    blocks: impl IntoIterator<Item = (&'a [SigilRecord], &'a [(Nullifier, Digest)])>,
) -> WindowEntries {
    let mut entries = Vec::new();
    let mut at: HashMap<Nullifier, usize> = HashMap::new();
    for (records, heads) in blocks {
        for record in records {
            at.entry(record.nullifier).or_insert_with(|| {
                entries.push((record.nullifier.0, ZERO_DIGEST));
                entries.len() - 1
            });
        }
        for (nullifier, head) in heads {
            entries[at[nullifier]].1 = *head;
        }
    }
    entries
}

/// The list heads a block at ordinal `n` of accepted `records` leaves: for
/// each nullifier with published sigils in it, in the order of its first,
/// the link of their segment over its head before the block, `prev`
/// (`docs/shielded-csv-sigil-mac.md` §4). The deposit sigil adds no entry.
pub(super) fn block_heads(
    records: &[SigilRecord],
    n: u64,
    prev: impl Fn(&Nullifier) -> Digest,
) -> Vec<(Nullifier, Digest)> {
    let mut lists: Vec<(Nullifier, Vec<Entry>)> = Vec::new();
    let mut at: HashMap<Nullifier, usize> = HashMap::new();
    for record in records.iter().filter(|record| record.publisher.is_some()) {
        let i = *at.entry(record.nullifier).or_insert_with(|| {
            lists.push((record.nullifier, Vec::new()));
            lists.len() - 1
        });
        lists[i].1.push(record.entry());
    }
    lists
        .into_iter()
        .map(|(nullifier, entries)| {
            let head = list::link(&prev(&nullifier), &list::segment(&entries), n);
            (nullifier, head)
        })
        .collect()
}

/// The sigil store's crash-consistency checkpoint, written to the sidecar
/// atomically with the scan cursor so a crash can never leave the log ahead of
/// (or behind) the blocks the cursor says were ingested. Doubles as the shape
/// marker that keeps the two shapes' data directories apart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SigilCheckpoint {
    /// [`Pruned`]: no sigil records kept.
    Pruned,
    /// [`Archival`]: the log's `(records, blocks)` counts. The log persists
    /// itself as it appends, so the checkpoint records only how far to keep it
    /// on reopen.
    Log { records: u64, blocks: u64 },
}

/// The sigil records a node keeps behind the history tree's leaves. Every shape
/// maintains the same accumulators and signs the same root; this axis only
/// decides whether the node can *serve* sigil inclusion proofs, which is a
/// compile-time capability rather than a runtime `Option`.
pub trait SigilStore: Default + Sized {
    /// Record a nullifier-bearing block's accepted sigils, with the height and
    /// post-block window root its history leaf binds.
    fn append_block(&mut self, height: u32, smt_root: &Digest, sigils: &[SigilRecord]);

    /// Whether this shape still keeps the block at `ordinal` once it has
    /// left the retained deque; never, on a shape that keeps no records.
    fn keeps_block(&self, ordinal: u64) -> bool;

    /// Full-history records, when this ledger keeps them.
    fn archival_log(&self) -> Option<&SigilLog> {
        None
    }

    /// Open the disk-backed parts under `dir`.
    fn open(dir: &Path) -> io::Result<Self>;

    /// This shape's checkpoint, for the sidecar.
    fn checkpoint(&self) -> SigilCheckpoint;

    /// Restore from a sidecar checkpoint, discarding any appends a crash left
    /// un-checkpointed. `None` means no checkpoint has been written yet —
    /// including a crash during the very first commit, which can leave files
    /// fsync'd but no sidecar — so the state must reset to empty rather than
    /// trust on-disk files that would be re-ingested and double-appended.
    /// `history_leaves` is the restored history tree leaf count the store must
    /// match block-for-block.
    ///
    /// Errors if the checkpoint was written by a *different* shape: switching
    /// shapes over one data directory would silently strand (or fabricate)
    /// sigil records the history tree commits to.
    fn restore(
        &mut self,
        checkpoint: Option<SigilCheckpoint>,
        history_leaves: u64,
    ) -> io::Result<()>;
}

/// The pruned shape: no sigil records. The accumulators live in
/// [`WindowState`], so this shape still maintains and signs the full
/// [`StateRoot`](super::StateRoot) — it only cannot open a block's sigils
/// once the block leaves the retained deque.
#[derive(Default)]
pub struct Pruned;

impl SigilStore for Pruned {
    fn append_block(&mut self, _height: u32, _smt_root: &Digest, _sigils: &[SigilRecord]) {}

    fn keeps_block(&self, _ordinal: u64) -> bool {
        false
    }

    fn open(_dir: &Path) -> io::Result<Self> {
        Ok(Self)
    }

    fn checkpoint(&self) -> SigilCheckpoint {
        SigilCheckpoint::Pruned
    }

    fn restore(
        &mut self,
        checkpoint: Option<SigilCheckpoint>,
        _history_leaves: u64,
    ) -> io::Result<()> {
        match checkpoint {
            None | Some(SigilCheckpoint::Pruned) => Ok(()),
            Some(SigilCheckpoint::Log { .. }) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "this data directory was checkpointed by a node keeping the sigil log, but is \
                 being reopened as a pruned node; resuming would stop advancing the log while \
                 history moves on — reopen it as an archival node, or re-sync into a fresh \
                 directory",
            )),
        }
    }
}

/// The archival shape: the [`SigilLog`] holding every block's accepted sigils,
/// so a served inclusion proof carries the record a verifier recomputes the
/// block-tree leaf from.
#[derive(Default)]
pub struct Archival {
    log: SigilLog,
}

impl Archival {
    /// The block-structured record log.
    pub fn log(&self) -> &SigilLog {
        &self.log
    }
}

impl SigilStore for Archival {
    fn append_block(&mut self, height: u32, smt_root: &Digest, sigils: &[SigilRecord]) {
        self.log.push_block(height, smt_root, sigils);
    }

    fn keeps_block(&self, ordinal: u64) -> bool {
        self.log.block_meta(ordinal).is_some()
    }

    fn archival_log(&self) -> Option<&SigilLog> {
        Some(&self.log)
    }

    fn open(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            log: SigilLog::open(dir)?,
        })
    }

    fn checkpoint(&self) -> SigilCheckpoint {
        SigilCheckpoint::Log {
            records: self.log.len(),
            blocks: self.log.blocks(),
        }
    }

    fn restore(
        &mut self,
        checkpoint: Option<SigilCheckpoint>,
        history_leaves: u64,
    ) -> io::Result<()> {
        let (records, blocks) = match checkpoint {
            Some(SigilCheckpoint::Log { records, blocks }) => (records, blocks),
            None => (0, 0),
            Some(SigilCheckpoint::Pruned) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "this data directory was checkpointed by a pruned node, which keeps no sigil \
                     records; an archival node cannot recover the blocks behind the history it \
                     signs — re-sync from the DA layer into a fresh directory",
                ));
            }
        };
        if blocks != history_leaves {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "sigil checkpoint block count differs from the history tree; \
                 this data directory cannot be resumed — re-sync into a fresh directory",
            ));
        }
        self.log.validate_checkpoint(records, blocks)?;
        self.log.truncate(records, blocks)?;
        // One log block per history leaf, and boundaries that account for
        // every record — anything else is a corrupt or foreign directory whose
        // proofs nobody could open.
        if self.log.blocks() != history_leaves || !self.log.is_consistent() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "sigil log has {} blocks over {} records, but the history tree has \
                     {history_leaves} leaves; this data directory cannot be resumed — re-sync \
                     from the DA layer into a fresh directory",
                    self.log.blocks(),
                    self.log.len(),
                ),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reopened history is indexed by its restore, so no lookup computes
    /// a root: the first one after a restart is a map lookup like any other,
    /// where it used to compute the root at every leaf count while holding
    /// the ledger's lock.
    #[test]
    fn a_reopened_history_is_indexed_before_any_lookup() {
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-root-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let leaves = 37u64;
        let (roots, counts) = {
            let mut window = WindowState::open(&dir).unwrap();
            let roots: Vec<Digest> = (0..leaves)
                .map(|height| {
                    window.record_history(height as u32, &[height as u8; 32], &[height as u8; 32]);
                    window.history().get_root()
                })
                .collect();
            (roots, window.history_counts())
        };
        // As `Ledger::open` restores it: one append past the checkpoint,
        // which the restore discards.
        let mut window = WindowState::open(&dir).unwrap();
        window.record_history(99, &[99; 32], &[99; 32]);
        let discarded = window.history().get_root();
        window.truncate_history(counts.0, counts.1).unwrap();
        {
            let index = window.roots.lock().unwrap();
            assert_eq!(index.indexed, leaves, "indexed without a lookup");
            assert_eq!(index.by_root.len() as u64, leaves);
        }
        for (count, root) in (1..).zip(&roots) {
            assert_eq!(window.leaf_count_of(root), Some(count));
        }
        assert_eq!(window.leaf_count_of(&discarded), None);
        // New roots are indexed as they are recorded.
        window.record_history(100, &[100; 32], &[100; 32]);
        assert_eq!(window.roots.lock().unwrap().indexed, leaves + 1);
        assert_eq!(
            window.leaf_count_of(&window.history().get_root()),
            Some(leaves + 1)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
