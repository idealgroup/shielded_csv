//! The historical-window serving tier: materialized snapshots of the window
//! at past history ordinals, and the range prover tiled over them.
//!
//! A window snapshot's content is a pure function of its ordinal, so serving
//! runs through tiers of decreasing speed — the live window (the tip snapshot),
//! a small protected-LRU RAM cache, a disk store of grid-aligned
//! snapshots (archive-only), and last an O(B) rebuild from the retained
//! blocks. Every served tile is authenticated against the recorded history
//! leaf, so a stale or foreign source degrades to a miss, never a wrong proof.
//!
//! A tile is made in two parts, so that a ledger other services are using is
//! not held while a snapshot is loaded or rebuilt. [`tile_source`] is the
//! part that needs the ledger: the tip's tile whole, or a cached snapshot,
//! or what materializing one takes ([`Missing`]: where its file is, or the
//! nullifiers of its window). Materializing ([`Missing::materialise`]) and
//! proving from the snapshot ([`Held::tile`]) need no ledger at all.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::{BlockCommitment, BlockEntry, HistoricalNonInclusion, history_leaf};
use crate::claim::sigil::Nullifier;
use crate::hash::Digest;
use crate::ledger::accumulator::{
    Accumulator, AppendOnlyAccumulator, History, HistoryOpening, NonInclusionAccumulator, Window,
};

/// Subdirectory holding persisted grid snapshots.
pub(super) const SNAPSHOTS_DIR: &str = "snapshots";

/// Disk store of materialized window snapshots, one file per *grid*
/// history ordinal (`ordinal ≡ B−1 (mod B)`, the tile grid of
/// [`range_ordinals`]). Saved as the grid block is appended, when the live window
/// *is* the newest snapshot — persisting costs serialization only, no
/// hashing — and loaded on a RAM-cache miss. A snapshot is the window's
/// nullifiers in accepted order ([`Window::to_snapshot_bytes`]), which a load
/// rebuilds the tree from: about `4/3` of a hash a nullifier, the rebuild
/// tier's work, but for a window the retained blocks no longer hold.
///
/// A snapshot's content is a function of the history up to its ordinal, and
/// a file can outlive the history it was saved for: a block appended and
/// lost in a crash before its checkpoint may be followed, after the restart,
/// by a different block at the same ordinal (a DA reorganisation in between,
/// or a validator sequencing its queue afresh). So [`Self::save`] replaces
/// whatever file is there, and loads are authenticated against the history
/// tree before use ([`Missing::materialise`]): a stale or foreign file degrades to
/// a miss, never a wrong proof, and the rebuild that then serves the tile
/// saves the right one over it.
///
/// The store is append-only and unbounded (like the archival history tree): grid
/// windows are disjoint, so its total size is one copy of the full nullifier
/// history plus tree overhead. That growth is why it is an *archive*
/// capability, enabled by [`LedgerConfig::persist_snapshots`](super::LedgerConfig::persist_snapshots)
/// ([`LedgerConfig::unbounded_retention`](super::LedgerConfig::unbounded_retention) sets it): a vRPC persists nothing
/// here and keeps its serving reach bounded by `retention`.
#[derive(Clone)]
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
        smt: &Window,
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
    /// result against the history tree — the file is not self-certifying.
    fn load(&self, ordinal: u64) -> Option<(u32, Digest, Window)> {
        let bytes = std::fs::read(self.path(ordinal)).ok()?;
        let (height, sigil_root, smt_bytes): (u32, Digest, Vec<u8>) =
            crate::wire::decode_exact(&bytes)?;
        Some((height, sigil_root, Window::from_snapshot_bytes(&smt_bytes)?))
    }
}

/// How many materialized historical windows a ledger keeps in RAM for
/// serving historical/range non-inclusion proofs. Each entry holds up to `B`
/// blocks of nullifiers. Grid-aligned range tiling (see [`range_ordinals`]) means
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
    /// the back. A snapshot is shared with whoever is proving from it, which
    /// they do without the ledger.
    entries: VecDeque<(u64, u32, Digest, Arc<Window>)>,
}

impl SnapshotCache {
    /// The cached snapshot at `ordinal` (with the height and sigil root its
    /// history leaf binds), now the most recently used.
    fn get(&mut self, ordinal: u64) -> Option<(u32, Digest, Arc<Window>)> {
        let i = self.entries.iter().position(|(o, ..)| *o == ordinal)?;
        let entry = self.entries.remove(i).expect("position is in bounds");
        self.entries.push_back(entry);
        let (_, height, sigil_root, snapshot) = self.entries.back()?;
        Some((*height, *sigil_root, snapshot.clone()))
    }

    /// Cache a materialized snapshot, as the most recently used; nothing to
    /// do if another prover cached the same one meanwhile. `tip_ordinal`
    /// (the newest history ordinal) decides which entries count as protected
    /// young blocks.
    pub(super) fn insert(&mut self, tip_ordinal: u64, held: &Held) {
        if self.entries.iter().any(|(o, ..)| *o == held.ordinal) {
            return;
        }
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
        self.entries.push_back((
            held.ordinal,
            held.height,
            held.sigil_root,
            held.snapshot.clone(),
        ));
    }
}

/// The nullifiers of the window as of the retained block at `idx`: what
/// rebuilding its window takes, the O(B) materialization the snapshot cache
/// amortizes. Copied out so the rebuild itself needs no ledger. `None` if
/// the window at that time (the `B` entries ending at `idx`) is no longer
/// fully retained.
fn window_nullifiers(
    blocks: &VecDeque<BlockEntry>,
    deque_start: u64,
    uniqueness_window: u32,
    idx: usize,
) -> Option<Vec<Digest>> {
    let ordinal = deque_start + idx as u64;
    // The window at that time covered ordinals (ordinal-B, ordinal]; all of
    // them must still be retained to rebuild the snapshot.
    let start_ordinal = ordinal.saturating_sub(uniqueness_window as u64 - 1);
    if start_ordinal < deque_start {
        return None;
    }
    let start_idx = (start_ordinal - deque_start) as usize;
    Some(
        blocks
            .iter()
            .skip(start_idx)
            .take(idx - start_idx + 1)
            .flat_map(|entry| entry.records.iter().map(|record| record.nullifier.0))
            .collect(),
    )
}

/// The read-side inputs of the historical/range provers: the retained blocks,
/// the history tree, the live window (which *is* the newest snapshot),
/// the optional disk snapshot store, and the consensus window. Bundled so the
/// tier chain in [`tile_source`] has one signature instead of five.
pub(super) struct ProofContext<'a> {
    pub(super) blocks: &'a VecDeque<BlockEntry>,
    pub(super) history: &'a History,
    pub(super) live_smt: &'a Window,
    pub(super) store: Option<&'a SnapshotStore>,
    pub(super) uniqueness_window: u32,
}

/// A window snapshot with what places it in the history: everything a tile
/// is proved from, none of it the ledger's any more.
pub(super) struct Held {
    ordinal: u64,
    height: u32,
    sigil_root: Digest,
    history_proof: HistoryOpening,
    snapshot: Arc<Window>,
}

impl Held {
    /// The tile: `nullifier` absent from the snapshot's window.
    pub(super) fn tile(self, nullifier: &Nullifier) -> HistoricalNonInclusion {
        let key = Window::key_of(&nullifier.0);
        HistoricalNonInclusion {
            block: BlockCommitment {
                height: self.height,
                ordinal: self.ordinal,
                smt_root: self.snapshot.get_root(),
                sigil_root: self.sigil_root,
                history_proof: self.history_proof,
            },
            smt_proof: self.snapshot.get_non_inclusion_proof(&key),
        }
    }
}

/// What materializing the snapshot at an ordinal takes, read from the ledger
/// so that the work can be done without it.
pub(super) struct Missing {
    ordinal: u64,
    recorded_leaf: Digest,
    history_proof: HistoryOpening,
    /// The disk store, if the ledger keeps one: where the snapshot is loaded
    /// from, and where a rebuilt grid snapshot is saved.
    store: Option<SnapshotStore>,
    /// The block's height and sigil root with its window's nullifiers, to
    /// rebuild from. Present when there is no store to load from, or when
    /// the store had nothing usable and the ledger was asked again.
    rebuild: Option<(u32, Digest, Vec<Digest>)>,
    /// Whether the ordinal is on the grid, whose snapshots the store keeps.
    grid: bool,
}

/// One at a time for rebuilt snapshots saved from outside the ledger's lock:
/// two provers that rebuilt the same one would otherwise write the same
/// temporary file at once.
static BACKFILL: Mutex<()> = Mutex::new(());

impl Missing {
    /// Whether this holds the window's nullifiers to rebuild from, rather
    /// than a store to look in.
    pub(super) fn rebuilds(&self) -> bool {
        self.rebuild.is_some()
    }

    /// The snapshot, loaded or rebuilt: the work a ledger is not held for.
    /// `None` if the store has no usable file for it; the ledger then says
    /// whether it can still be rebuilt ([`tile_source`] with `rebuild`).
    pub(super) fn materialise(self) -> Option<Held> {
        let (height, sigil_root, snapshot) = match self.rebuild {
            // Rebuild tier: replay the window's nullifiers.
            Some((height, sigil_root, nullifiers)) => {
                let mut snapshot = Window::default();
                snapshot.batch_append(nullifiers);
                // Backfill the store (grid ordinals only), over a file that
                // failed its check if there was one, so this rebuild never
                // happens again; best-effort — a failed write only means the
                // next miss rebuilds too. A save replaces what is there, so
                // only a rebuild that is what the history records is saved.
                if self.grid
                    && let Some(store) = &self.store
                    && history_leaf(height, &snapshot.get_root(), &sigil_root) == self.recorded_leaf
                {
                    let _one_at_a_time = BACKFILL.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = store.save(self.ordinal, height, &sigil_root, &snapshot);
                }
                // Sanity in debug; fails *closed* in release: if a rebuild
                // bug made the root disagree with the recorded leaf, the
                // recomputed history leaf simply won't be the one committed
                // at `ordinal`, so the resulting tile is unverifiable (a
                // liveness failure) rather than a false accept.
                debug_assert_eq!(
                    self.recorded_leaf,
                    history_leaf(height, &snapshot.get_root(), &sigil_root),
                    "materialized snapshot must match the recorded history leaf"
                );
                (height, sigil_root, snapshot)
            }
            // Disk tier: a persisted grid snapshot, accepted only if its
            // claimed (height, sigil root, window root) hash to the
            // consensus-recorded history leaf — a stale or foreign file
            // degrades to a miss, never a wrong snapshot.
            None => self.store.as_ref()?.load(self.ordinal).filter(
                |(height, sigil_root, snapshot)| {
                    history_leaf(*height, &snapshot.get_root(), sigil_root) == self.recorded_leaf
                },
            )?,
        };
        Some(Held {
            ordinal: self.ordinal,
            height,
            sigil_root,
            history_proof: self.history_proof,
            snapshot: Arc::new(snapshot),
        })
    }
}

/// What the ledger has towards the tile at an ordinal.
pub(super) enum TileSource {
    /// The tile itself: the tip's, proved from the live window.
    Tile(HistoricalNonInclusion),
    /// The snapshot, from the cache.
    Snapshot(Held),
    /// No snapshot at hand: what materializing one takes.
    Missing(Missing),
}

/// What the ledger has towards the tile at `ordinal`, with its history path
/// generated against the history tree as of `as_of_leaves` leaves, so it verifies
/// under that root rather than only the current one;
/// `ordinal < as_of_leaves <= leaf_count`. Cheap whatever the answer: no
/// snapshot is loaded or rebuilt here.
///
/// A missing snapshot is first sought in the disk store, if there is one;
/// `rebuild` asks for the window's nullifiers instead, for when the store
/// had nothing usable. `None` if the window is then pruned beyond retention.
pub(super) fn tile_source(
    ctx: &ProofContext<'_>,
    cache: &mut SnapshotCache,
    nullifier: &Nullifier,
    ordinal: u64,
    as_of_leaves: u64,
    rebuild: bool,
) -> Option<TileSource> {
    let leaf_count = ctx.history.leaf_count();
    if ordinal >= as_of_leaves || as_of_leaves > leaf_count {
        return None;
    }
    let tip_ordinal = leaf_count - 1;

    // Tip tile: the live window is exactly the newest snapshot — serve it
    // directly. This matters: the tip moves every block, so it can never be
    // pre-persisted, and rebuilding it would put an O(B) cost on every range.
    if ordinal == tip_ordinal {
        let key = Window::key_of(&nullifier.0);
        let entry = ctx.blocks.back()?;
        let smt_root = ctx.live_smt.get_root();
        debug_assert_eq!(
            ctx.history.retrieve(&ordinal),
            Some(history_leaf(entry.height, &smt_root, &entry.sigil_root)),
            "live window must match the recorded tip history leaf"
        );
        return Some(TileSource::Tile(HistoricalNonInclusion {
            block: BlockCommitment {
                height: entry.height,
                ordinal,
                smt_root,
                sigil_root: entry.sigil_root,
                history_proof: ctx
                    .history
                    .get_inclusion_proof_as_of(ordinal, as_of_leaves)?,
            },
            smt_proof: ctx.live_smt.get_non_inclusion_proof(&key),
        }));
    }

    let recorded_leaf = ctx.history.retrieve(&ordinal)?;
    let history_proof = ctx
        .history
        .get_inclusion_proof_as_of(ordinal, as_of_leaves)?;
    if let Some((height, sigil_root, snapshot)) = cache.get(ordinal) {
        return Some(TileSource::Snapshot(Held {
            ordinal,
            height,
            sigil_root,
            history_proof,
            snapshot,
        }));
    }
    // The store keeps grid snapshots only: off the grid there is no file to
    // look for.
    let grid = (ordinal + 1).is_multiple_of(ctx.uniqueness_window as u64);
    let rebuild = if rebuild || ctx.store.is_none() || !grid {
        // Rebuild tier: the retained deque, retention permitting.
        let deque_start = leaf_count - ctx.blocks.len() as u64;
        let idx = usize::try_from(ordinal.checked_sub(deque_start)?).ok()?;
        let entry = ctx.blocks.get(idx)?;
        let nullifiers = window_nullifiers(ctx.blocks, deque_start, ctx.uniqueness_window, idx)?;
        Some((entry.height, entry.sigil_root, nullifiers))
    } else {
        None
    };
    Some(TileSource::Missing(Missing {
        ordinal,
        recorded_leaf,
        history_proof,
        store: ctx.store.cloned(),
        rebuild,
        grid,
    }))
}

/// The history ordinals whose tiles make a
/// [`RangeNonInclusion`](super::RangeNonInclusion) over the range from
/// `anchor` to the newest leaf of the history as of `as_of_leaves` leaves,
/// of which the history has `leaf_count` now — one window tile per `B`-block
/// hop, spaced so the windows tile the range with no gap. `None` if the
/// range is empty/invalid.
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
pub(super) fn range_ordinals(
    anchor: u64,
    as_of_leaves: u64,
    leaf_count: u64,
    uniqueness_window: u32,
) -> Option<Vec<u64>> {
    let tip = as_of_leaves.checked_sub(1)?;
    if anchor > tip || as_of_leaves > leaf_count {
        return None;
    }
    let b = uniqueness_window as u64;

    let mut ordinals = Vec::new();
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
        ordinals.push(target);
        if target == tip {
            break;
        }
        o += b;
    }
    Some(ordinals)
}

/// [`range_ordinals`]' plan as arithmetic: how many tiles it has and which
/// ordinal each is, in constant time whatever the range's length, for a
/// caller that needs one of them and not the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RangeGrid {
    /// The first tile's ordinal: the tip's, or the smallest grid ordinal
    /// covering the anchor.
    first: u64,
    tip: u64,
    uniqueness_window: u64,
    len: u64,
}

impl RangeGrid {
    /// The plan [`range_ordinals`] makes for these arguments; `None` where
    /// it makes none.
    pub(super) fn new(
        anchor: u64,
        as_of_leaves: u64,
        leaf_count: u64,
        uniqueness_window: u32,
    ) -> Option<Self> {
        let tip = as_of_leaves.checked_sub(1)?;
        if anchor > tip || as_of_leaves > leaf_count || uniqueness_window == 0 {
            return None;
        }
        let b = u64::from(uniqueness_window);
        // As in `range_ordinals`: the tip alone when its window covers the
        // anchor, else grid ordinals `b` apart from the one covering the
        // anchor (below the tip, as `anchor + b <= tip`), then the tip.
        let (first, len) = if anchor.checked_add(b).is_none_or(|end| end > tip) {
            (tip, 1)
        } else {
            let first = anchor + (b - 1 - anchor % b);
            (first, (tip - first).div_ceil(b) + 1)
        };
        Some(Self {
            first,
            tip,
            uniqueness_window: b,
            len,
        })
    }

    /// How many tiles the plan has.
    pub(super) fn len(&self) -> u64 {
        self.len
    }

    /// The ordinal of the plan's `index`-th tile, from 0; `None` past its
    /// last.
    pub(super) fn get(&self, index: u64) -> Option<u64> {
        if index >= self.len {
            None
        } else if index == self.len - 1 {
            Some(self.tip)
        } else {
            // Short of the tip, so it does not overflow.
            Some(self.first + index * self.uniqueness_window)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The grid agrees with the list [`range_ordinals`] builds, in length
    /// and tile for tile, over anchors on and off the grid, tips near and
    /// far, windows of several sizes and every index to past the end; and
    /// makes no plan where the list has none.
    #[test]
    fn the_range_grid_agrees_with_the_ordinals_it_stands_for() {
        for window in [1u32, 2, 3, 4, 7] {
            for leaves in 0..40u64 {
                for anchor in 0..=leaves + 1 {
                    for leaf_count in [leaves.saturating_sub(1), leaves, leaves + 1] {
                        let list = range_ordinals(anchor, leaves, leaf_count, window);
                        let grid = RangeGrid::new(anchor, leaves, leaf_count, window);
                        let at = format!("anchor {anchor}, {leaves} leaves, window {window}");
                        let Some(list) = list else {
                            assert_eq!(grid, None, "{at}");
                            continue;
                        };
                        let grid = grid.expect("a plan");
                        assert_eq!(grid.len(), list.len() as u64, "{at}");
                        for index in 0..list.len() as u64 + 3 {
                            assert_eq!(
                                grid.get(index),
                                list.get(index as usize).copied(),
                                "{at}, tile {index}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// A plan over a history of any length is made without walking it,
    /// near the top of the ordinal range too.
    #[test]
    fn the_range_grid_of_a_long_range_is_made_at_once() {
        let grid = RangeGrid::new(0, u64::MAX, u64::MAX, 200).unwrap();
        let tip = u64::MAX - 1;
        assert_eq!(grid.get(0), Some(199));
        assert_eq!(grid.len(), (tip - 199).div_ceil(200) + 1);
        assert_eq!(grid.get(grid.len() - 1), Some(tip));
        let before = grid.get(grid.len() - 2).unwrap();
        assert_eq!(before, 199 + (grid.len() - 2) * 200);
        assert!(before < tip && tip - before <= 200);
        // An anchor whose window passes the largest ordinal is the tip's.
        let near = RangeGrid::new(u64::MAX - 3, u64::MAX, u64::MAX, 200).unwrap();
        assert_eq!((near.len(), near.get(0)), (1, Some(tip)));
    }
}
