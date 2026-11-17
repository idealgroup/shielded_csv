//! Serving proofs from a ledger other services are using.
//!
//! A node's publisher, validator, vRPC and archive share one ledger behind
//! one lock ([`SharedLedger`]): a proof that held the lock for as long as it
//! takes to make would hold up every submission, scanned block and
//! sequenced block for that long, and some proofs are as long as the
//! history. The functions here take a ledger through [`WithLedger`] and hold
//! it only to read what a proof needs; the hashing is done with the ledger
//! let go.
//!
//! This relies on a ledger's history only ever growing while it is open:
//! what a proof reads under one hold of the lock is still there, unchanged,
//! under the next. Truncation happens in [`Ledger::open`] alone, before the
//! ledger is shared.

use super::mmr::{ConsistencyParts, MmrConsistencyProof};
use super::snapshots::{Held, TileSource, range_ordinals, tile_source};
use super::{
    BlockCommitment, HistoricalNonInclusion, Ledger, RangeNonInclusion, SharedLedger, SigilStore,
    StateRoot,
};
use crate::claim::sigil::Nullifier;
use crate::hash::Digest;

/// Brief access to a ledger: each call is one hold of whatever guards it.
/// A proof served through this never does history-sized work inside a call.
pub trait WithLedger<I: SigilStore> {
    fn with_ledger<R>(&self, read: impl FnOnce(&Ledger<I>) -> R) -> R;
}

/// A ledger its caller already holds: every access is the ledger itself,
/// and a proof is made start to finish under whatever hold that is.
impl<I: SigilStore> WithLedger<I> for Ledger<I> {
    fn with_ledger<R>(&self, read: impl FnOnce(&Ledger<I>) -> R) -> R {
        read(self)
    }
}

/// A node's shared ledger: every access takes its lock and lets it go.
impl<I: SigilStore> WithLedger<I> for SharedLedger<I> {
    fn with_ledger<R>(&self, read: impl FnOnce(&Ledger<I>) -> R) -> R {
        read(&self.lock().unwrap())
    }
}

/// Why no consistency proof between two roots is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsistencyRefusal {
    /// One of the roots is not in this ledger's history, or the second is
    /// earlier than the first.
    NoSuchRoots,
    /// The roots are further apart than one proof may span. A consistency
    /// proof carries a hash for every leaf appended between its roots, so
    /// its size and the work of making it grow with the gap.
    TooLong {
        /// The leaves appended between the two roots.
        leaves: u64,
        /// The most a proof may span.
        max: u64,
    },
}

impl std::fmt::Display for ConsistencyRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSuchRoots => f.write_str(
                "one of the roots is not in this ledger's history, or the second precedes the \
                 first",
            ),
            Self::TooLong { leaves, max } => write!(
                f,
                "the roots are {leaves} blocks apart, and one consistency proof spans at most \
                 {max}",
            ),
        }
    }
}

impl std::error::Error for ConsistencyRefusal {}

impl<I: SigilStore> Ledger<I> {
    /// What a consistency proof between two roots this history has had
    /// takes from the ledger, spanning at most `max_leaves` appended leaves:
    /// two index lookups, one read of the leaves and the paths that place
    /// them, with no hashing ([`ConsistencyParts::into_proof`] does that).
    /// The identity's parts when the roots are the same.
    pub fn history_consistency_parts(
        &self,
        from: &Digest,
        to: &Digest,
        max_leaves: u64,
    ) -> Result<ConsistencyParts, ConsistencyRefusal> {
        let leaves_at = |root| {
            self.history_leaf_count_of(root)
                .ok_or(ConsistencyRefusal::NoSuchRoots)
        };
        let (from_leaves, to_leaves) = (leaves_at(from)?, leaves_at(to)?);
        if from_leaves == to_leaves {
            return Ok(ConsistencyParts::identity());
        }
        let leaves = to_leaves
            .checked_sub(from_leaves)
            .ok_or(ConsistencyRefusal::NoSuchRoots)?;
        if leaves > max_leaves {
            return Err(ConsistencyRefusal::TooLong {
                leaves,
                max: max_leaves,
            });
        }
        self.window
            .history()
            .consistency_parts(from_leaves, to_leaves)
            .ok_or(ConsistencyRefusal::NoSuchRoots)
    }
}

/// A consistency proof between two roots `ledger` has had, spanning at most
/// `max_leaves` appended leaves: read under one hold of the ledger, hashed
/// after it.
pub fn consistency_between_roots<I: SigilStore>(
    ledger: &impl WithLedger<I>,
    from: &Digest,
    to: &Digest,
    max_leaves: u64,
) -> Result<MmrConsistencyProof, ConsistencyRefusal> {
    let parts =
        ledger.with_ledger(|ledger| ledger.history_consistency_parts(from, to, max_leaves))?;
    Ok(parts.into_proof())
}

/// A range non-inclusion proof as served: with the root it ends at and
/// verifies under, and the ledger's last DA height when it was begun.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedRange {
    pub range: RangeNonInclusion,
    pub root: StateRoot,
    pub tip_height: Option<u32>,
}

/// What a range proof settles when it is begun, in one hold of the ledger:
/// where it starts and ends, the tiles it will take, and the tip's tile if
/// the range ends at the tip.
struct RangePlan {
    anchor_block: BlockCommitment,
    end: StateRoot,
    as_of_leaves: u64,
    tip_height: Option<u32>,
    /// The history ordinal of each tile, oldest first.
    ordinals: Vec<u64>,
    /// The last tile, proved from the live window while the range's end was
    /// still the tip. A block landing while the earlier tiles are made
    /// would otherwise turn it into a window to rebuild.
    last: Option<HistoricalNonInclusion>,
}

impl<I: SigilStore> Ledger<I> {
    fn range_plan(
        &self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        end: Option<&StateRoot>,
    ) -> Option<RangePlan> {
        let end = end.copied().unwrap_or_else(|| self.root());
        let anchor_leaves = self.history_leaf_count_of(&anchor.digest())?;
        let as_of_leaves = self.history_leaf_count_of(&end.digest())?;
        if as_of_leaves < anchor_leaves {
            return None;
        }
        let start = anchor_leaves.checked_sub(1)?;
        let anchor_block = self.retained_block_commitment(start)?;
        let leaf_count = self.history_leaf_count();
        let ordinals = range_ordinals(
            start,
            as_of_leaves,
            leaf_count,
            self.config.consensus.uniqueness_window,
        )?;
        let last = match ordinals.last() {
            Some(&tip) if tip + 1 == leaf_count => {
                match self.tile_source(nullifier, tip, as_of_leaves, false)? {
                    TileSource::Tile(tile) => Some(tile),
                    _ => None,
                }
            }
            _ => None,
        };
        Some(RangePlan {
            anchor_block,
            end,
            as_of_leaves,
            tip_height: self.last_height(),
            ordinals,
            last,
        })
    }

    /// What this ledger has towards the tile at `ordinal` of a range ending
    /// at the root of `as_of_leaves` leaves ([`tile_source`]).
    fn tile_source(
        &self,
        nullifier: &Nullifier,
        ordinal: u64,
        as_of_leaves: u64,
        rebuild: bool,
    ) -> Option<TileSource> {
        tile_source(
            &self.proof_context(),
            &mut self.snapshots.lock().unwrap(),
            nullifier,
            ordinal,
            as_of_leaves,
            rebuild,
        )
    }

    /// Keep a snapshot materialized outside the ledger in its cache, for the
    /// next range that needs it.
    fn keep_snapshot(&self, held: &Held) {
        let tip_ordinal = self.history_leaf_count().saturating_sub(1);
        self.snapshots.lock().unwrap().insert(tip_ordinal, held);
    }
}

/// A [`RangeNonInclusion`] for `nullifier` from the account anchor root
/// `anchor` to the newest leaf of `end`, or of the ledger's root when the
/// proof is begun if `end` is `None`: what [`Ledger::range_non_inclusion`]
/// documents, and `None` when it is.
///
/// The ledger is held once to settle the range and then once or twice per
/// tile, each time only to read: a path in the history, a cached snapshot,
/// or what materializing a snapshot takes. Loading or rebuilding the
/// snapshot, and proving from it, are done between holds. A range from an
/// old root has a tile for every `B` blocks since, so it is as long as the
/// history; this is what keeps it from holding everything else up for as
/// long. Blocks that land meanwhile change nothing: every tile's path is
/// under `end`, and a snapshot is a function of its ordinal.
pub fn range_non_inclusion<I: SigilStore>(
    ledger: &impl WithLedger<I>,
    nullifier: &Nullifier,
    anchor: &StateRoot,
    end: Option<&StateRoot>,
) -> Option<ServedRange> {
    let mut plan = ledger.with_ledger(|ledger| ledger.range_plan(nullifier, anchor, end))?;
    let as_of_leaves = plan.as_of_leaves;
    let mut tiles = Vec::with_capacity(plan.ordinals.len());
    let last = plan.ordinals.len() - 1;
    for (i, &ordinal) in plan.ordinals.iter().enumerate() {
        if i == last
            && let Some(tile) = plan.last.take()
        {
            tiles.push(tile);
            break;
        }
        let mut rebuild = false;
        let tile = loop {
            let source = ledger.with_ledger(|ledger| {
                ledger.tile_source(nullifier, ordinal, as_of_leaves, rebuild)
            })?;
            match source {
                TileSource::Tile(tile) => break tile,
                TileSource::Snapshot(held) => break held.tile(nullifier),
                TileSource::Missing(missing) => match missing.materialise() {
                    Some(held) => {
                        ledger.with_ledger(|ledger| ledger.keep_snapshot(&held));
                        break held.tile(nullifier);
                    }
                    // The store had nothing usable: rebuild, if the ledger
                    // still retains the window.
                    None if !rebuild => rebuild = true,
                    None => return None,
                },
            }
        };
        tiles.push(tile);
    }
    Some(ServedRange {
        range: RangeNonInclusion {
            anchor_block: plan.anchor_block,
            tiles,
        },
        root: plan.end,
        tip_height: plan.tip_height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::mmr::MmrAccumulator;
    use crate::ledger::{Archival, LedgerConfig, StateRoot, share};
    use crate::testing::{bundle, sigil};

    /// An archival ledger of `blocks` blocks, in memory or under `dir`, with
    /// every root it has had, the genesis root first.
    fn ledger(blocks: u128, dir: Option<std::path::PathBuf>) -> (Ledger<Archival>, Vec<StateRoot>) {
        let config = LedgerConfig::unbounded_retention(4);
        let mut ledger = match dir {
            Some(dir) => Ledger::open_for_testing(config, dir).unwrap(),
            None => Ledger::new_for_testing(config),
        };
        let mut roots = vec![ledger.root()];
        for i in 1..=blocks {
            ledger
                .commit_block(i as u32, [i as u8; 32], [bundle(&[sigil(i)])])
                .unwrap();
            roots.push(ledger.root());
        }
        (ledger, roots)
    }

    /// A consistency proof spans at most the leaves its caller allows, and
    /// one past that is refused with both lengths, not made: the work and
    /// the proof are as long as the gap, and the genesis root, which anyone
    /// can name, is as far from the tip as the history is long. Within the
    /// bound the proof is the one the ledger makes whole, from memory and
    /// from disk.
    #[test]
    fn a_consistency_proof_spans_no_more_than_its_bound() {
        let dir = std::env::temp_dir().join(format!("glass-serving-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for dir in [None, Some(dir.clone())] {
            let (ledger, roots) = ledger(9, dir);
            let (genesis, tip) = (roots[0].digest(), roots[9].digest());
            assert_eq!(
                consistency_between_roots(&ledger, &genesis, &tip, 8),
                Err(ConsistencyRefusal::TooLong { leaves: 9, max: 8 })
            );
            let whole = ledger.history_consistency_proof(1, 10).unwrap();
            let served = consistency_between_roots(&ledger, &genesis, &tip, 9).unwrap();
            assert_eq!(served, whole);
            assert!(MmrAccumulator::verify_consistency(&tip, &genesis, &served));
            // A shorter gap fits a bound the whole history does not.
            let mid = roots[5].digest();
            let served = consistency_between_roots(&ledger, &mid, &tip, 4).unwrap();
            assert!(MmrAccumulator::verify_consistency(&tip, &mid, &served));
            // The same root twice is the identity whatever the bound; roots
            // out of order or unknown are no range at all.
            assert_eq!(
                consistency_between_roots(&ledger, &tip, &tip, 0),
                Ok(MmrConsistencyProof::identity())
            );
            for (from, to) in [(tip, genesis), ([7; 32], tip), (genesis, [7; 32])] {
                assert_eq!(
                    consistency_between_roots(&ledger, &from, &to, u64::MAX),
                    Err(ConsistencyRefusal::NoSuchRoots)
                );
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A shared ledger is held to read a proof's parts and not while they
    /// are hashed: the parts come out of one access, and the proof is made
    /// from them with the lock free for a block to land.
    #[test]
    fn a_consistency_proof_is_hashed_with_the_ledger_let_go() {
        let (ledger, roots) = ledger(6, None);
        let shared = share(ledger);
        let (genesis, tip) = (roots[0].digest(), roots[6].digest());
        let parts = shared
            .with_ledger(|ledger| ledger.history_consistency_parts(&genesis, &tip, u64::MAX))
            .unwrap();
        // The ledger moves on before the proof is finished.
        shared
            .try_lock()
            .expect("free while the proof is unfinished")
            .commit_block(7, [7; 32], [bundle(&[sigil(7)])])
            .unwrap();
        let proof = parts.into_proof();
        assert!(MmrAccumulator::verify_consistency(&tip, &genesis, &proof));
        assert_eq!(
            consistency_between_roots(&shared, &genesis, &tip, u64::MAX),
            Ok(proof)
        );
    }
    /// A shared ledger on which another service lands a block before every
    /// access a proof makes: what a busy node looks like to a prover, made
    /// certain. It counts the accesses.
    struct Busy {
        ledger: SharedLedger<Archival>,
        next: std::cell::Cell<u128>,
        accesses: std::cell::Cell<u32>,
    }

    impl Busy {
        fn new(ledger: Ledger<Archival>, blocks: u128) -> Self {
            Self {
                ledger: share(ledger),
                next: std::cell::Cell::new(blocks + 1),
                accesses: std::cell::Cell::new(0),
            }
        }
    }

    impl WithLedger<Archival> for Busy {
        fn with_ledger<R>(&self, read: impl FnOnce(&Ledger<Archival>) -> R) -> R {
            let i = self.next.replace(self.next.get() + 1);
            let mut ledger = self
                .ledger
                .try_lock()
                .expect("the prover is not holding the ledger");
            let landed = ledger
                .commit_block(i as u32, [i as u8; 32], [bundle(&[sigil(i)])])
                .unwrap();
            assert_eq!(landed.accepted, 1);
            self.accesses.set(self.accesses.get() + 1);
            read(&ledger)
        }
    }

    /// A range proof over many windows holds the ledger only to read: a
    /// block lands between every two of its accesses, as it could not if
    /// the proof were made under one hold, and the proof is still the one a
    /// quiet ledger makes for the same roots. With an end root named and
    /// with the tip the proof began at.
    #[test]
    fn a_range_proof_lets_the_ledger_go_between_its_tiles() {
        let fresh = sigil(10_000).nullifier();
        for to_tip in [false, true] {
            let (ledger, roots) = ledger(30, None);
            let named = roots[30];
            let busy = Busy::new(ledger, 30);
            let genesis = StateRoot::genesis();
            let end = (!to_tip).then_some(&named);
            let served = range_non_inclusion(&busy, &fresh, &genesis, end).unwrap();

            let ledger = busy.ledger.lock().unwrap();
            let tiles = served.range.tiles.len() as u32;
            assert!(tiles >= 8, "one tile per window of 4 blocks: {tiles}");
            // The plan, then each tile's read, and for each snapshot that
            // had to be made, its keeping: every one of them with a block
            // landed before it.
            assert!(busy.accesses.get() >= tiles, "{}", busy.accesses.get());
            assert_eq!(
                ledger.history_leaf_count(),
                31 + u64::from(busy.accesses.get())
            );
            if to_tip {
                // The tip when the proof began: one block had landed.
                assert_eq!(
                    ledger.history_leaf_count_of(&served.root.digest()),
                    Some(32)
                );
            } else {
                assert_eq!(served.root, named);
            }
            assert!(
                served
                    .range
                    .verify(&served.root.digest(), &fresh, &genesis, 4)
            );
            assert_eq!(
                ledger.range_non_inclusion(&fresh, &genesis, &served.root),
                Some(served.range)
            );
        }
    }

    /// A snapshot the ledger does not have at hand is not made while the
    /// ledger is held: the ledger gives what making it takes, the making
    /// needs no ledger, and what was made is kept for the next proof. From
    /// the retained blocks in memory; from the snapshot file on disk, and
    /// from the retained blocks again when the file is no use.
    #[test]
    fn a_missing_snapshot_is_made_without_the_ledger() {
        let dir = std::env::temp_dir().join(format!("glass-serving-tiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fresh = sigil(10_000).nullifier();
        for dir in [None, Some(dir.clone())] {
            let on_disk = dir.is_some();
            let (ledger, roots) = ledger(12, dir.clone());
            let leaves = ledger.history_leaf_count();
            // Ordinal 7 closes the second window of four on the grid.
            let source = |rebuild| ledger.tile_source(&fresh, 7, leaves, rebuild).unwrap();
            let TileSource::Missing(missing) = source(false) else {
                panic!("nothing has been proved from this ledger yet");
            };
            let held = missing.materialise().expect("a retained or saved window");
            ledger.keep_snapshot(&held);
            let made = held.tile(&fresh);
            assert!(made.verify(&roots[12].digest(), &fresh));
            let TileSource::Snapshot(kept) = source(false) else {
                panic!("the snapshot made is kept");
            };
            assert_eq!(kept.tile(&fresh), made);
            // The tip's tile is the ledger's own, whole.
            assert!(matches!(
                ledger.tile_source(&fresh, leaves - 1, leaves, false),
                Some(TileSource::Tile(_))
            ));
            if on_disk {
                // Ordinal 3's file says nothing usable: there is nothing to
                // load, and the ledger is asked for the window instead.
                let file = dir.as_ref().unwrap().join("snapshots/0000000000000003.smt");
                std::fs::write(&file, b"not a snapshot").unwrap();
                let source = |rebuild| ledger.tile_source(&fresh, 3, leaves, rebuild).unwrap();
                let TileSource::Missing(missing) = source(false) else {
                    panic!("ordinal 3 is not cached");
                };
                assert!(missing.materialise().is_none());
                let TileSource::Missing(missing) = source(true) else {
                    panic!("ordinal 3 is still not cached");
                };
                let rebuilt = missing.materialise().expect("the window is retained");
                assert!(rebuilt.tile(&fresh).verify(&roots[12].digest(), &fresh));
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Range proofs made on one thread while blocks land on another all
    /// verify: the snapshot cache and the history are shared between them
    /// with no hold longer than a read.
    #[test]
    fn range_proofs_verify_while_blocks_land() {
        let (ledger, _) = ledger(20, None);
        let shared = share(ledger);
        let fresh = sigil(10_000).nullifier();
        let genesis = StateRoot::genesis();
        let prover = {
            let shared = shared.clone();
            std::thread::spawn(move || {
                for _ in 0..40 {
                    let served = range_non_inclusion(&shared, &fresh, &genesis, None).unwrap();
                    assert!(
                        served
                            .range
                            .verify(&served.root.digest(), &fresh, &genesis, 4)
                    );
                }
            })
        };
        for i in 21..=60u128 {
            shared
                .lock()
                .unwrap()
                .commit_block(i as u32, [i as u8; 32], [bundle(&[sigil(i)])])
                .unwrap();
        }
        prover.join().unwrap();
    }
}
