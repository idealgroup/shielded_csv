//! The accumulator state a ledger maintains, split along its one axis of
//! variation.
//!
//! Every node shape keeps the same *window* side — the non-inclusion SMT over
//! the last `B` nullifier-bearing blocks and the SMT-history MMR over their
//! roots — so [`WindowState`] is a plain struct every [`Ledger`](super::Ledger)
//! owns. Shapes differ only in how much of the **inclusion** MMR they keep:
//!
//! - [`PeaksOnly`] keeps the peaks, so it maintains the inclusion *root*
//!   without the nodes an inclusion proof would need (the pruned / vRPC shape).
//! - [`Archival`] keeps the whole MMR plus the [`SigilLog`] behind its leaves,
//!   so it serves full-history inclusion proofs.
//!
//! Both produce the same root over the same history, so every shape signs an
//! identical [`StateRoot`](super::StateRoot); only proof *service* differs, and
//! [`InclusionState`] is the type-level split that decides which queries a
//! ledger exposes.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::hash::Digest;
use crate::ledger::accumulator::{Accumulator, RemovableAccumulator};
use crate::ledger::history_leaf;
use crate::ledger::mmr::{MmrAccumulator, PeakMmr};
use crate::ledger::sigil_log::{SigilLog, SigilRecord};
use crate::ledger::smt::{SmtAccumulator, key_of};

/// Subdirectory holding the SMT-history MMR's files.
const HISTORY_DIR: &str = "smt_history";

/// The window side of a ledger's state: the sliding non-inclusion SMT and the
/// MMR of its historical roots. Every node shape maintains both.
#[derive(Default)]
pub struct WindowState {
    smt: SmtAccumulator,
    history: MmrAccumulator,
}

impl WindowState {
    /// Open the disk-backed part (the SMT-history MMR). The SMT is bounded by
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

    /// Record the post-block SMT root for `height` into the SMT-history MMR.
    /// Called once per nullifier-bearing block, after apply + expiry.
    pub fn record_history(&mut self, height: u32) {
        self.history
            .append(history_leaf(height, &self.smt.get_root()));
    }

    /// The SMT-history MMR's `(leaf_count, node_count)`, for the
    /// crash-consistency checkpoint.
    pub fn history_counts(&self) -> (u64, u64) {
        (self.history.leaf_count(), self.history.node_count())
    }

    /// Truncate the SMT-history MMR back to a checkpoint.
    pub fn truncate_history(&mut self, leaves: u64, nodes: u64) {
        self.history.truncate(leaves, nodes);
    }

    /// The live window SMT — the newest snapshot, and what grid-snapshot
    /// persistence reads at commit time.
    pub fn smt(&self) -> &SmtAccumulator {
        &self.smt
    }

    /// The SMT-history MMR, which authenticates historical window roots.
    pub fn history(&self) -> &MmrAccumulator {
        &self.history
    }
}

/// The inclusion side's crash-consistency checkpoint, written to the sidecar
/// atomically with the scan cursor so a crash can never leave the inclusion
/// state ahead of (or behind) the blocks the cursor says were ingested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InclusionCheckpoint {
    /// [`Archival`]: the MMR's `(leaf_count, node_count)`. The MMR and the
    /// sigil log persist themselves as they append, so the checkpoint records
    /// only how far to keep them on reopen.
    Counts { leaves: u64, nodes: u64 },
    /// [`PeaksOnly`]: the peaks themselves. They have no backing files, so the
    /// sidecar carries the whole state.
    Peaks(PeakMmr),
}

/// The inclusion accumulator a node maintains. Implementors decide how much of
/// the MMR they keep, which is what makes full-history inclusion proofs a
/// compile-time capability rather than a runtime `Option`.
pub trait InclusionState: Default + Sized {
    /// Append a newly validated block's sigils. The leaf commits to the whole
    /// sigil *and its publisher* (see
    /// [`inclusion_leaf`](crate::claim::sigil::inclusion_leaf)).
    fn append(&mut self, sigils: &[SigilRecord]);

    /// The inclusion MMR root. Identical across shapes over the same history.
    fn root(&self) -> Digest;

    /// Open the disk-backed parts under `dir`.
    fn open(dir: &Path) -> io::Result<Self>;

    /// This shape's checkpoint, for the sidecar.
    fn checkpoint(&self) -> InclusionCheckpoint;

    /// Restore from a sidecar checkpoint, discarding any appends a crash left
    /// un-checkpointed. `None` means no checkpoint has been written yet —
    /// including a crash during the very first commit, which can leave files
    /// fsync'd but no sidecar — so the state must reset to empty rather than
    /// trust on-disk files that would be re-ingested and double-appended.
    ///
    /// Errors if the checkpoint was written by a *different* shape: the data
    /// directory belongs to a node that maintained a different inclusion
    /// accumulator, and resuming would sign a root that silently disagrees.
    fn restore(&mut self, checkpoint: Option<InclusionCheckpoint>) -> io::Result<()>;
}

/// The peaks of the full-history inclusion MMR: its root without the nodes
/// behind it.
///
/// Appending needs only the O(log n) peak digests, so a pruned node maintains
/// the inclusion *root* — the spec has every full node commit to it — while
/// inclusion proof service stays with [`Archival`], whose nodes a Merkle path
/// needs.
#[derive(Default)]
pub struct PeaksOnly(PeakMmr);

impl InclusionState for PeaksOnly {
    fn append(&mut self, sigils: &[SigilRecord]) {
        self.0
            .batch_append(sigils.iter().map(SigilRecord::inclusion_leaf));
    }

    fn root(&self) -> Digest {
        self.0.get_root()
    }

    fn open(_dir: &Path) -> io::Result<Self> {
        // The peaks have no files of their own: they cannot be rebuilt from the
        // retained blocks, which reach only `retention_blocks` back, so they
        // come straight from the sidecar checkpoint in `restore`.
        Ok(Self::default())
    }

    fn checkpoint(&self) -> InclusionCheckpoint {
        InclusionCheckpoint::Peaks(self.0.clone())
    }

    fn restore(&mut self, checkpoint: Option<InclusionCheckpoint>) -> io::Result<()> {
        match checkpoint {
            Some(InclusionCheckpoint::Peaks(peaks)) => self.0 = peaks,
            // Nothing checkpointed yet: `open` already left the peaks empty.
            None => {}
            Some(InclusionCheckpoint::Counts { .. }) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "this data directory was checkpointed by a node keeping the full inclusion \
                     MMR, but is being reopened as a pruned node; the pruned shape cannot \
                     reconstruct the peaks from those files — reopen it as an archival node, or \
                     re-sync into a fresh directory",
                ));
            }
        }
        Ok(())
    }
}

/// The full-history inclusion MMR with the [`SigilLog`] holding its leaves'
/// preimages, so a served inclusion proof carries the commitment, signature,
/// and publisher a verifier recomputes the leaf from.
#[derive(Default)]
pub struct Archival {
    mmr: MmrAccumulator,
    sigils: SigilLog,
}

impl Archival {
    /// The inclusion MMR, whose leaves are sigil commitments.
    pub fn mmr(&self) -> &MmrAccumulator {
        &self.mmr
    }

    /// The preimages of `mmr`'s leaves, in the same order.
    pub fn sigils(&self) -> &SigilLog {
        &self.sigils
    }
}

impl InclusionState for Archival {
    fn append(&mut self, sigils: &[SigilRecord]) {
        self.mmr
            .batch_append(sigils.iter().map(SigilRecord::inclusion_leaf));
        self.sigils.extend(sigils);
        debug_assert_eq!(
            self.mmr.leaf_count(),
            self.sigils.len(),
            "the sigil log must stay in step with the MMR's leaves"
        );
    }

    fn root(&self) -> Digest {
        self.mmr.get_root()
    }

    fn open(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            mmr: MmrAccumulator::open(dir)?,
            sigils: SigilLog::open(dir)?,
        })
    }

    fn checkpoint(&self) -> InclusionCheckpoint {
        InclusionCheckpoint::Counts {
            leaves: self.mmr.leaf_count(),
            nodes: self.mmr.node_count(),
        }
    }

    fn restore(&mut self, checkpoint: Option<InclusionCheckpoint>) -> io::Result<()> {
        let (leaves, nodes) = match checkpoint {
            Some(InclusionCheckpoint::Counts { leaves, nodes }) => (leaves, nodes),
            None => (0, 0),
            Some(InclusionCheckpoint::Peaks(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "this data directory was checkpointed by a pruned node, which keeps only the \
                     inclusion MMR's peaks; an archival node cannot recover the nodes behind them \
                     — re-sync from the DA layer into a fresh directory",
                ));
            }
        };
        self.mmr.truncate(leaves, nodes);
        // The log is indexed by MMR leaf index, so it rolls back with it —
        // otherwise a crash-recovered node would answer inclusion queries from
        // sigils whose leaves it just discarded.
        self.sigils.truncate(leaves);
        // They can still diverge on a data directory written before the MMR
        // leaf bound the whole sigil (its leaves were bare nullifiers and there
        // was no log at all) — refuse it loudly rather than serve inclusion
        // proofs whose leaves nobody can reopen.
        let (mmr_leaves, sigils) = (self.mmr.leaf_count(), self.sigils.len());
        if mmr_leaves != sigils {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "inclusion MMR has {mmr_leaves} leaves but the sigil log has {sigils} \
                     records; this data directory predates sigil-bound MMR leaves and cannot \
                     be resumed — re-sync from the DA layer into a fresh directory",
                ),
            ));
        }
        Ok(())
    }
}
