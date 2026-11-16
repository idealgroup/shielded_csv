//! The historical-window serving tier: materialized snapshots of the window
//! SMT at past history ordinals, and the range prover tiled over them.
//!
//! A window snapshot's content is a pure function of its ordinal, so serving
//! runs through tiers of decreasing speed — the live SMT (the tip snapshot),
//! a small protected-LRU RAM cache, a disk store of grid-aligned
//! snapshots (archive-only), and last an O(B) rebuild from the retained
//! blocks. Every served tile is authenticated against the recorded history
//! leaf, so a stale or foreign source degrades to a miss, never a wrong proof.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::{BlockCommitment, BlockEntry, HistoricalNonInclusion, history_leaf};
use crate::claim::sigil::Nullifier;
use crate::hash::Digest;
use crate::ledger::accumulator::{Accumulator, NonInclusionAccumulator};
use crate::ledger::mmr::MmrAccumulator;
use crate::ledger::smt::{SmtAccumulator, key_of};

/// Subdirectory holding persisted grid snapshots.
pub(super) const SNAPSHOTS_DIR: &str = "snapshots";

/// Disk store of materialized window snapshots, one file per *grid*
/// history ordinal (`ordinal ≡ B−1 (mod B)`, the tile grid of
/// [`prove_range`]). Saved as the grid block is appended, when the live SMT
/// *is* the newest snapshot — persisting costs serialization only, no
/// hashing — and loaded on a RAM-cache miss, which beats an O(B) rebuild by
/// orders of magnitude (each SMT insert is dozens of hashes; a reload hashes
/// nothing).
///
/// A snapshot's content is a function of the history up to its ordinal, and
/// a file can outlive the history it was saved for: a block appended and
/// lost in a crash before its checkpoint may be followed, after the restart,
/// by a different block at the same ordinal (a DA reorganisation in between,
/// or a validator sequencing its queue afresh). So [`Self::save`] replaces
/// whatever file is there, and loads are authenticated against the history
/// MMR before use ([`tile_at_ordinal`]): a stale or foreign file degrades to
/// a miss, never a wrong proof, and the rebuild that then serves the tile
/// saves the right one over it.
///
/// The store is append-only and unbounded (like the archival MMR): grid
/// windows are disjoint, so its total size is one copy of the full nullifier
/// history plus tree overhead. That growth is why it is an *archive*
/// capability, enabled by [`LedgerConfig::persist_snapshots`](super::LedgerConfig::persist_snapshots)
/// ([`LedgerConfig::unbounded_retention`](super::LedgerConfig::unbounded_retention) sets it): a vRPC persists nothing
/// here and keeps its serving reach bounded by `retention`.
pub(super) struct SnapshotStore {
    dir: PathBuf,
}

impl SnapshotStore {
    pub(super) fn open(ledger_dir: &Path) -> io::Result<Self> {
        let dir = ledger_dir.join(SNAPSHOTS_DIR);
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    fn path(&self, ordinal: u64) -> PathBuf {
        self.dir.join(format!("{ordinal:016x}.smt"))
    }

    /// Persist the snapshot at `ordinal`, tagged with the block height and
    /// sigil root its history leaf binds, replacing any file already there:
    /// callers save only what the history at `ordinal` now is, which an
    /// existing file may not be.
    pub(super) fn save(
        &self,
        ordinal: u64,
        height: u32,
        sigil_root: &Digest,
        smt: &SmtAccumulator,
    ) -> io::Result<()> {
        let path = self.path(ordinal);
        let bytes = crate::wire::encode(&(height, *sigil_root, smt.to_snapshot_bytes()));
        // Atomic write: a crash mid-write leaves only the tmp file, so a
        // present final file is always complete.
        let tmp = path.with_extension("tmp");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    }

    /// Load the snapshot at `ordinal` with its recorded height and sigil root,
    /// or `None` if absent or undecodable. The caller must authenticate the
    /// result against the history MMR — the file is not self-certifying.
    fn load(&self, ordinal: u64) -> Option<(u32, Digest, SmtAccumulator)> {
        let bytes = std::fs::read(self.path(ordinal)).ok()?;
        let (height, sigil_root, smt_bytes): (u32, Digest, Vec<u8>) =
            crate::wire::decode_exact(&bytes)?;
        Some((
            height,
            sigil_root,
            SmtAccumulator::from_snapshot_bytes(&smt_bytes)?,
        ))
    }
}

/// How many materialized historical window SMTs a ledger keeps in RAM for
/// serving historical/range non-inclusion proofs. Each entry holds up to `B`
/// blocks of nullifiers. Grid-aligned range tiling (see [`prove_range`]) means
/// every client's range request addresses the same snapshots, so a handful
/// amortize the loads/rebuilds across all requests.
pub(super) const SNAPSHOT_CACHE_ENTRIES: usize = 8;

/// Snapshots within this many ordinals of the tip are protected from
/// eviction: young blocks are the ones active clients hit constantly
/// (confirming recent spends), so a dormant client's scan over old history
/// must not flush them. Strictly less than [`SNAPSHOT_CACHE_ENTRIES`] so old
/// tiles always keep some LRU room.
pub(super) const SNAPSHOT_RECENT_PROTECTED: u64 = 4;

/// Cache of materialized window snapshots, keyed by history ordinal:
/// LRU, except that the newest [`SNAPSHOT_RECENT_PROTECTED`] ordinals are
/// protected from eviction (see there). A snapshot's content is a pure
/// function of its ordinal (the window of the `B` blocks ending there), so a
/// cached entry never goes stale — new blocks only add new ordinals, and
/// crash-recovery truncation happens in [`Ledger::open`](super::Ledger::open), where the cache
/// starts empty. Eviction only costs a rebuild. Lookup is a linear scan; the
/// capacity is a handful.
#[derive(Default)]
pub(super) struct SnapshotCache {
    /// `(ordinal, block height, sigil root, snapshot)`, most recently used at
    /// the back.
    entries: VecDeque<(u64, u32, Digest, SmtAccumulator)>,
}

impl SnapshotCache {
    /// The snapshot at `ordinal` (with the height and sigil root its history
    /// leaf binds), materializing (and caching) via `materialize` on a miss.
    /// `None` if materialization fails (no disk file and the window is pruned
    /// beyond retention); failures are not cached. `tip_ordinal` (the newest
    /// history ordinal) decides which entries count as protected young blocks.
    fn get_or_try_insert(
        &mut self,
        ordinal: u64,
        tip_ordinal: u64,
        materialize: impl FnOnce() -> Option<(u32, Digest, SmtAccumulator)>,
    ) -> Option<(u32, Digest, &SmtAccumulator)> {
        if let Some(i) = self.entries.iter().position(|(o, ..)| *o == ordinal) {
            let entry = self.entries.remove(i).expect("position is in bounds");
            self.entries.push_back(entry);
        } else {
            let (height, sigil_root, snapshot) = materialize()?;
            if self.entries.len() == SNAPSHOT_CACHE_ENTRIES {
                // Evict the least-recently-used entry outside the protected
                // young span; if every entry is young (early history), fall
                // back to plain LRU.
                let evictable = tip_ordinal.saturating_sub(SNAPSHOT_RECENT_PROTECTED);
                let victim = self
                    .entries
                    .iter()
                    .position(|(o, ..)| *o < evictable)
                    .unwrap_or(0);
                self.entries.remove(victim);
            }
            self.entries
                .push_back((ordinal, height, sigil_root, snapshot));
        }
        let (_, height, sigil_root, snapshot) = self.entries.back().expect("entry was just pushed");
        Some((*height, *sigil_root, snapshot))
    }
}

/// Rebuild the window SMT as of the retained block at `idx` — the O(B)
/// materialization the snapshot cache amortizes. `None` if the window at that
/// time (the `B` entries ending at `idx`) is no longer fully retained.
fn rebuild_snapshot(
    blocks: &VecDeque<BlockEntry>,
    deque_start: u64,
    uniqueness_window: u32,
    idx: usize,
) -> Option<SmtAccumulator> {
    let ordinal = deque_start + idx as u64;
    // The window at that time covered ordinals (ordinal-B, ordinal]; all of
    // them must still be retained to rebuild the snapshot.
    let start_ordinal = ordinal.saturating_sub(uniqueness_window as u64 - 1);
    if start_ordinal < deque_start {
        return None;
    }
    let start_idx = (start_ordinal - deque_start) as usize;
    let mut snapshot = SmtAccumulator::new();
    for entry in blocks.iter().skip(start_idx).take(idx - start_idx + 1) {
        snapshot.batch_append(entry.records.iter().map(|record| record.nullifier.0));
    }
    Some(snapshot)
}

/// The read-side inputs of the historical/range provers: the retained blocks,
/// the history MMR, the live window SMT (which *is* the newest snapshot),
/// the optional disk snapshot store, and the consensus window. Bundled so the
/// tier chain in [`tile_at_ordinal`] has one signature instead of five.
pub(super) struct ProofContext<'a> {
    pub(super) blocks: &'a VecDeque<BlockEntry>,
    pub(super) history: &'a MmrAccumulator,
    pub(super) live_smt: &'a SmtAccumulator,
    pub(super) store: Option<&'a SnapshotStore>,
    pub(super) uniqueness_window: u32,
}

/// The tile at `ordinal`, with its history path generated against the MMR
/// as of `as_of_leaves` leaves, so it verifies under that root rather than
/// only the current one; `ordinal < as_of_leaves <= leaf_count`.
pub(super) fn tile_at_ordinal(
    ctx: &ProofContext<'_>,
    cache: &mut SnapshotCache,
    nullifier: &Nullifier,
    ordinal: u64,
    as_of_leaves: u64,
) -> Option<HistoricalNonInclusion> {
    let leaf_count = ctx.history.leaf_count();
    if ordinal >= as_of_leaves || as_of_leaves > leaf_count {
        return None;
    }
    let tip_ordinal = leaf_count - 1;
    let key = key_of(&nullifier.0);

    // Tip tile: the live SMT is exactly the newest snapshot — serve it
    // directly. This matters: the tip moves every block, so it can never be
    // pre-persisted, and rebuilding it would put an O(B) cost on every range.
    if ordinal == tip_ordinal {
        let entry = ctx.blocks.back()?;
        let smt_root = ctx.live_smt.get_root();
        debug_assert_eq!(
            ctx.history.retrieve(&ordinal),
            Some(history_leaf(entry.height, &smt_root, &entry.sigil_root)),
            "live SMT must match the recorded tip history leaf"
        );
        return Some(HistoricalNonInclusion {
            block: BlockCommitment {
                height: entry.height,
                ordinal,
                smt_root,
                sigil_root: entry.sigil_root,
                history_proof: ctx.history.inclusion_proof_as_of(ordinal, as_of_leaves)?,
            },
            smt_proof: ctx.live_smt.get_non_inclusion_proof(&key).compile(&key),
        });
    }

    let recorded_leaf = ctx.history.retrieve(&ordinal)?;
    let deque_start = leaf_count - ctx.blocks.len() as u64;
    let (height, sigil_root, snapshot) = cache.get_or_try_insert(ordinal, tip_ordinal, || {
        // Disk tier: a persisted grid snapshot, accepted only if its claimed
        // (height, sigil root, SMT root) hash to the consensus-recorded
        // history leaf — a stale or foreign file degrades to a miss, never a
        // wrong snapshot.
        if let Some((height, sigil_root, snapshot)) =
            ctx.store.and_then(|store| store.load(ordinal))
            && history_leaf(height, &snapshot.get_root(), &sigil_root) == recorded_leaf
        {
            return Some((height, sigil_root, snapshot));
        }
        // Rebuild tier: replay the retained deque, retention permitting.
        let idx = usize::try_from(ordinal.checked_sub(deque_start)?).ok()?;
        let entry = ctx.blocks.get(idx)?;
        let snapshot = rebuild_snapshot(ctx.blocks, deque_start, ctx.uniqueness_window, idx)?;
        // Backfill the store (grid ordinals only), over a file that failed
        // the check above if there was one, so this rebuild never happens
        // again; best-effort — a failed write only means the next miss
        // rebuilds too.
        if (ordinal + 1).is_multiple_of(ctx.uniqueness_window as u64)
            && let Some(store) = ctx.store
        {
            let _ = store.save(ordinal, entry.height, &entry.sigil_root, &snapshot);
        }
        Some((entry.height, entry.sigil_root, snapshot))
    })?;
    let smt_root = snapshot.get_root();
    // Sanity in debug; fails *closed* in release: if a rebuild bug made
    // `smt_root` disagree with the recorded leaf, the recomputed history leaf
    // simply won't be the one committed at `ordinal`, so the resulting tile is
    // unverifiable (a liveness failure) rather than a false accept. (The disk
    // tier is already checked against `recorded_leaf` above, even in release.)
    debug_assert_eq!(
        recorded_leaf,
        history_leaf(height, &smt_root, &sigil_root),
        "materialized snapshot must match the recorded history leaf"
    );
    Some(HistoricalNonInclusion {
        block: BlockCommitment {
            height,
            ordinal,
            smt_root,
            sigil_root,
            history_proof: ctx.history.inclusion_proof_as_of(ordinal, as_of_leaves)?,
        },
        smt_proof: snapshot.get_non_inclusion_proof(&key).compile(&key),
    })
}

/// Assemble the tiles of a [`RangeNonInclusion`](super::RangeNonInclusion)
/// proving `nullifier` absent over the ordinal range from `anchor` to the
/// newest leaf of the history as of `as_of_leaves` leaves — one window tile
/// per `B`-block hop, spaced so the windows tile the range with no gap, each
/// with its history path under that root. `None` if the range is
/// empty/invalid, or if an older hop is out of reach (no persisted grid
/// snapshot and pruned beyond retention — the caller falls back to an
/// archive).
///
/// A range the tip tile alone covers (anchor within `B` of the tip) is a
/// single tip tile. Deeper tiles sit on a fixed grid — ordinals `≡ B-1
/// (mod B)`, i.e. exact-`B` partitions of history — plus one final tile at
/// the tip. The verifier only
/// requires ≤ `B` spacing, which the grid satisfies for *any* anchor (every
/// `B`-wide interval contains exactly one grid point), so anchoring tiles to
/// the grid instead of the request's anchor makes every client's range address
/// the *same* snapshots — served from the [`SnapshotCache`] / the
/// [`SnapshotStore`] instead of per-request O(B) rebuilds.
pub(super) fn prove_range(
    ctx: &ProofContext<'_>,
    cache: &mut SnapshotCache,
    nullifier: &Nullifier,
    anchor: u64,
    as_of_leaves: u64,
) -> Option<Vec<HistoricalNonInclusion>> {
    let tip = as_of_leaves.checked_sub(1)?;
    if anchor > tip || as_of_leaves > ctx.history.leaf_count() {
        return None;
    }
    let b = ctx.uniqueness_window as u64;

    let mut tiles = Vec::new();
    // The tip tile covers [tip-B+1, tip]; when the anchor lies inside, it
    // alone tiles the range — no snapshot materialized, no grid blocks
    // touched. The common case: active accounts anchor within the window.
    // Otherwise start at the smallest grid ordinal covering the anchor
    // (≤ anchor + B - 1, so its window [o-B+1, o] contains the anchor), then
    // advance by exactly `B` while short of the tip; the final tile is the
    // tip itself.
    let mut o = if anchor + b > tip {
        tip
    } else {
        anchor + (b - 1 - anchor % b)
    };
    loop {
        let target = o.min(tip);
        tiles.push(tile_at_ordinal(
            ctx,
            cache,
            nullifier,
            target,
            as_of_leaves,
        )?);
        if target == tip {
            break;
        }
        o += b;
    }
    Some(tiles)
}
