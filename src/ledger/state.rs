//! The accumulator state a ledger maintains, split along its one axis of
//! variation.
//!
//! Every node shape keeps the same [`WindowState`] — the non-inclusion SMT
//! over the last `B` nullifier-bearing blocks and the history MMR over their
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

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::hash::Digest;
use crate::ledger::accumulator::{Accumulator, RemovableAccumulator};
use crate::ledger::history_leaf;
use crate::ledger::mmr::MmrAccumulator;
use crate::ledger::sigil_log::{SigilLog, SigilRecord};
use crate::ledger::smt::{SmtAccumulator, key_of};

/// Subdirectory holding the history MMR's files.
const HISTORY_DIR: &str = "history";

/// The window side of a ledger's state: the sliding non-inclusion SMT and the
/// history MMR over the per-block leaves. Every node shape maintains both.
#[derive(Default)]
pub struct WindowState {
    smt: SmtAccumulator,
    history: MmrAccumulator,
}

impl WindowState {
    /// Open the disk-backed part (the history MMR). The SMT is bounded by
    /// the consensus window and rebuilt from the retained blocks via
    /// [`Self::apply`], so it is never persisted.
    pub fn open(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            smt: SmtAccumulator::new(),
            history: MmrAccumulator::open(&dir.join(HISTORY_DIR))?,
        })
    }

    /// Add nullifiers to the window SMT — a newly validated block's, or the
    /// retained blocks' when rebuilding the window after an open.
    pub fn apply(&mut self, nullifiers: &[Digest]) {
        self.smt.batch_append(nullifiers.iter().copied());
    }

    /// Drop nullifiers whose block aged out of the consensus window.
    pub fn expire(&mut self, nullifiers: &[Digest]) {
        for nullifier in nullifiers {
            self.smt.remove(&key_of(nullifier));
        }
    }

    /// Whether `nullifier` is in the current consensus window.
    pub fn is_spent(&self, nullifier: &Digest) -> bool {
        self.smt.retrieve(&key_of(nullifier)).is_some()
    }

    /// Record the block's history leaf — its height, the post-block SMT root,
    /// and its sigil-tree root — into the history MMR. Called once per
    /// nullifier-bearing block, after apply + expiry.
    pub fn record_history(&mut self, height: u32, sigil_root: &Digest) {
        self.history
            .append(history_leaf(height, &self.smt.get_root(), sigil_root));
    }

    /// The history MMR's `(leaf_count, node_count)`, for the
    /// crash-consistency checkpoint.
    pub fn history_counts(&self) -> (u64, u64) {
        (self.history.leaf_count(), self.history.node_count())
    }

    /// Truncate the history MMR back to a checkpoint.
    pub fn truncate_history(&mut self, leaves: u64, nodes: u64) {
        self.history.truncate(leaves, nodes);
    }

    /// The live window SMT — the newest snapshot, and what grid-snapshot
    /// persistence reads at commit time.
    pub fn smt(&self) -> &SmtAccumulator {
        &self.smt
    }

    /// The history MMR — the ledger accumulator the validator signs.
    pub fn history(&self) -> &MmrAccumulator {
        &self.history
    }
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

/// The sigil records a node keeps behind the history MMR's leaves. Every shape
/// maintains the same accumulators and signs the same root; this axis only
/// decides whether the node can *serve* sigil inclusion proofs, which is a
/// compile-time capability rather than a runtime `Option`.
pub trait SigilStore: Default + Sized {
    /// Record a nullifier-bearing block's accepted sigils, with the height and
    /// post-block SMT root its history leaf binds.
    fn append_block(&mut self, height: u32, smt_root: &Digest, sigils: &[SigilRecord]);

    /// Open the disk-backed parts under `dir`.
    fn open(dir: &Path) -> io::Result<Self>;

    /// This shape's checkpoint, for the sidecar.
    fn checkpoint(&self) -> SigilCheckpoint;

    /// Restore from a sidecar checkpoint, discarding any appends a crash left
    /// un-checkpointed. `None` means no checkpoint has been written yet —
    /// including a crash during the very first commit, which can leave files
    /// fsync'd but no sidecar — so the state must reset to empty rather than
    /// trust on-disk files that would be re-ingested and double-appended.
    /// `history_leaves` is the restored history MMR leaf count the store must
    /// match block-for-block.
    ///
    /// Errors if the checkpoint was written by a *different* shape: switching
    /// shapes over one data directory would silently strand (or fabricate)
    /// sigil records the history MMR commits to.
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
        self.log.truncate(records, blocks);
        // One log block per history leaf, and boundaries that account for
        // every record — anything else is a corrupt or foreign directory whose
        // proofs nobody could open.
        if self.log.blocks() != history_leaves || !self.log.is_consistent() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "sigil log has {} blocks over {} records, but the history MMR has \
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
