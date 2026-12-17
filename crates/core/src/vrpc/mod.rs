//! The vRPC (verifiable RPC): a read-only service that serves clients real
//! non-inclusion and inclusion proofs, each naming the [`StateRoot`] it
//! verifies under.
//!
//! A wallet building a transaction must show its nullifier has not already
//! been spent — a non-inclusion proof against the ledger's sliding
//! window, anchored at the tip leaf of the history tree. The vRPC runs
//! a pruned [`Ledger<Pruned>`]: it scans the DA layer (like the publisher)
//! but keeps no sigil records, so it is cheap to run and can be replicated.
//!
//! # Consensus window `B` vs. retention `B'`
//!
//! There is ONE consensus window `B` ([`VrpcConfig::uniqueness_window`]) — every
//! node expires nullifiers from the window after `B` nullifier-bearing blocks,
//! so all nodes agree on the window root. What distinguishes a vRPC is
//! *retention* `B'` ([`VrpcConfig::retention`]): it keeps exactly the
//! last `B'` nullifier-bearing blocks. A proof is servable while its
//! ingredient blocks remain — sigil inclusion over the whole deque, and
//! lifetime-uniqueness range tiles for every grid window still fully
//! retained, however long ago those windows expired from the live window. See
//! [`RangeNonInclusionResponse`].
//!
//! # Trust
//!
//! A vRPC is *untrusted* and holds no key, so anyone can run one. A response
//! is hash-only: it proves its statement under the root it names and says
//! nothing about whether that root is the ledger's. A client
//! (`shielded_csv_wallet::vrpc::VrpcClient`) has that exact root attested
//! separately, by the validator it pins — see [`crate::validator`].

use std::io;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::archive::ArchiveApi;
use crate::claim::sigil::Nullifier;
use crate::claim::sigil::list::{self, Entry, ListBlock};
use crate::hash::Digest;
use crate::ledger::accumulator::{
    AppendOnlyAccumulator, History, HistoryExtension, Sighting, Window,
};
use crate::ledger::serving::{self, ConsistencyRefusal, WithLedger};
use crate::ledger::{
    Archival, BlockOutcome, Cursor, HistoricalNonInclusion, Ledger, LedgerConfig, NoLanding,
    Pruned, RangeNonInclusion, SharedLedger, SigilInclusion, SigilStore, StateRoot, share,
};
use crate::parameters::Consensus;

/// The most history leaves a consistency proof served to a client spans:
/// the blocks between its two roots. No bound yet.
///
/// The proof carries 32 bytes for each leaf, so its size and what making it
/// reads and hashes grow with the gap, and the genesis root, which everyone
/// knows, is as far from the tip as the history is long. A bound would stop
/// that, and [`root_consistency`] refuses past whatever this is set to, but
/// a wallet has no way to cross a longer gap in steps: it takes one proof
/// from the root it holds to the root it moves to. With a bound, a payment
/// whose publication is more than that many blocks old could not be
/// received at all (the recipient chains the sender's anchor to the tip in
/// one proof), and an account still bound to an old root (one made offline
/// binds the genesis root) could not advance. So this stays unbounded until
/// wallets can catch up in bounded steps, which needs intermediate roots
/// they accept or a proof that does not carry every leaf: wire changes
/// both. What a long proof costs the node meanwhile is bounded by how many
/// are made at once, and it is read under one hold of the ledger and hashed
/// outside it.
pub const MAX_CONSISTENCY_LEAVES: u64 = u64::MAX;

/// Configuration for a [`Vrpc`] service.
#[derive(Debug, Clone, Copy)]
pub struct VrpcConfig {
    /// The *consensus* uniqueness window `B`, in nullifier-bearing DA blocks
    /// — the same value every node runs.
    pub uniqueness_window: u32,
    /// The *consensus* maximum anchor age `A` — the same value every node
    /// runs.
    pub max_anchor_age: u32,
    /// Retention `B'` (`>= B`): how many nullifier-bearing block entries to
    /// retain, independently of consensus. Rebuilding a historical snapshot
    /// needs its entire `B`-block window; `B' = B` is valid but, after pruning,
    /// the retained entries alone can rebuild only the current window.
    pub retention: u32,
}

/// A verifiable-RPC service, generic over its ledger shape: pruned
/// ([`Vrpc`], the common standalone form) or full ([`FullVrpc`], sharing one
/// ledger with an archive — the history tree rides along in the same state).
pub struct VrpcService<S: SigilStore> {
    config: VrpcConfig,
    ledger: SharedLedger<S>,
}

/// The pruned vRPC: window/historical/range queries only (cheap to run,
/// replicable).
pub type Vrpc = VrpcService<Pruned>;

/// A vRPC over a full ledger: serves the same window queries *plus* — via
/// [`ArchiveApi`] — full-history inclusion
/// proofs, from one shared state.
pub type FullVrpc = VrpcService<Archival>;

impl<S: SigilStore> VrpcService<S> {
    /// An in-memory vRPC (loses its window on exit).
    pub fn new(config: VrpcConfig) -> Self {
        Self::with_ledger(config, share(Ledger::new(Self::ledger_config(config))))
    }

    /// [`Self::new`] without the `A <= B` check on `config`. For tests only;
    /// see [`Ledger::new_for_testing`].
    #[cfg(any(test, feature = "testing"))]
    pub fn new_for_testing(config: VrpcConfig) -> Self {
        Self::with_ledger(
            config,
            share(Ledger::new_for_testing(Self::ledger_config(config))),
        )
    }

    /// A vRPC whose window + scan cursor persist to (and reload from) `dir`, so
    /// it resumes after a restart. The window itself is rebuilt from the retained
    /// window on open.
    pub fn open(config: VrpcConfig, dir: PathBuf) -> io::Result<Self> {
        Ok(Self::with_ledger(
            config,
            share(Ledger::open(Self::ledger_config(config), dir)?),
        ))
    }

    /// A vRPC serving from an externally owned (shared) ledger — how the node
    /// runs one ledger under several services. The caller is responsible for
    /// having configured the ledger's window/retention consistently.
    pub fn with_ledger(config: VrpcConfig, ledger: SharedLedger<S>) -> Self {
        Self { config, ledger }
    }

    /// The ledger this vRPC serves from.
    pub fn ledger(&self) -> &SharedLedger<S> {
        &self.ledger
    }

    /// The ledger config a standalone vRPC runs.
    pub fn ledger_config(config: VrpcConfig) -> LedgerConfig {
        // `retention` is the deque bound, taken literally: the vRPC
        // keeps exactly the last B' nullifier-bearing blocks. A proof is
        // servable while its ingredient blocks remain — inclusion reaches the
        // whole deque; a range tile needs its full grid partition, so range
        // reach is B' - B + 1 in the worst grid alignment.
        LedgerConfig {
            consensus: Consensus::new(config.max_anchor_age, config.uniqueness_window),
            ..LedgerConfig::with_retention(config.uniqueness_window, config.retention)
        }
    }

    /// The resume cursor (last ingested DA block), or `None` if it has ingested
    /// nothing yet.
    pub fn cursor(&self) -> Option<Cursor> {
        self.ledger.lock().unwrap().cursor()
    }

    /// Ingest a scanned DA block, recording its hash and checkpointing to disk
    /// (a no-op for an in-memory vRPC). This is what the scan loop drives.
    pub fn commit_block(
        &mut self,
        height: u32,
        block_hash: [u8; 32],
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> io::Result<BlockOutcome> {
        self.ledger
            .lock()
            .unwrap()
            .commit_block(height, block_hash, payloads)
    }

    /// Pure in-memory ingest (no persistence); used by tests.
    pub fn ingest_block(
        &mut self,
        height: u32,
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> BlockOutcome {
        self.ledger.lock().unwrap().ingest_block(height, payloads)
    }

    /// The consensus uniqueness window `B`.
    pub fn uniqueness_window(&self) -> u32 {
        self.config.uniqueness_window
    }

    /// The consensus maximum anchor age `A`.
    pub fn max_anchor_age(&self) -> u32 {
        self.config.max_anchor_age
    }

    /// The height of the last ingested DA block, or `None`.
    pub fn tip_height(&self) -> Option<u32> {
        self.ledger.lock().unwrap().last_height()
    }

    /// A complete non-inclusion response for `nullifier`, under the current
    /// root.
    pub fn non_inclusion(&self, nullifier: Nullifier) -> NonInclusionResponse {
        let ledger = self.ledger.lock().unwrap();
        NonInclusionResponse {
            nullifier,
            proof: ledger.tip_non_inclusion(&nullifier),
            root: ledger.root(),
            tip_height: ledger.last_height(),
        }
    }

    /// The window leaf holding `nullifier` as of the block at history
    /// `ordinal`, under `end` ([`window_sighting`]).
    pub fn window_sighting(
        &self,
        nullifier: Nullifier,
        ordinal: u64,
        end: StateRoot,
    ) -> Option<SightingResponse> {
        window_sighting(&self.ledger, nullifier, ordinal, end)
    }

    /// `nullifier`'s list entries from history ordinal `first` to the tip
    /// ([`list`]).
    pub fn list(&self, nullifier: Nullifier, first: u64) -> Option<ListResponse> {
        list(&self.ledger, nullifier, first)
    }

    /// Where the pair `entry` first landed under `nullifier` after the
    /// root `after` ([`landing`]).
    pub fn landing(
        &self,
        nullifier: Nullifier,
        entry: Entry,
        after: StateRoot,
    ) -> Result<LandingResponse, NoLanding> {
        landing(&self.ledger, nullifier, entry, after)
    }

    /// A consistency proof between two roots this ledger has had — that `to`
    /// is an append-only extension of `from` — for a client that holds the
    /// two roots (see [`crate::wallet::Wallet::update_ledger_state`]). `None`
    /// if either root is not in this ledger's history or `to` is earlier
    /// than `from`.
    pub fn root_consistency_between(
        &self,
        from: &StateRoot,
        to: &StateRoot,
    ) -> Option<RootConsistencyResponse> {
        self.root_consistency_within(from, to, u64::MAX).ok()
    }

    /// [`Self::root_consistency_between`] over at most `max_leaves` blocks,
    /// saying why not when there is no proof: what a node serves, with
    /// [`MAX_CONSISTENCY_LEAVES`]. The ledger is held to read the proof's
    /// parts and let go before they are hashed.
    pub fn root_consistency_within(
        &self,
        from: &StateRoot,
        to: &StateRoot,
        max_leaves: u64,
    ) -> Result<RootConsistencyResponse, ConsistencyRefusal> {
        root_consistency(&self.ledger, from, to, max_leaves)
    }

    /// A complete *range* non-inclusion response: `nullifier`
    /// was absent from the consensus window across every nullifier-bearing
    /// block from the account anchor root `anchor` to the tip — the
    /// lifetime-uniqueness proof, tiled from window snapshots. `None` if
    /// `anchor` is not in this ledger's history or an older hop has been
    /// pruned beyond this vRPC's retention (the caller falls back to an
    /// archive).
    pub fn range_non_inclusion(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
    ) -> Option<RangeNonInclusionResponse> {
        range_non_inclusion(&self.ledger, nullifier, anchor, None)
    }

    /// [`Self::range_non_inclusion`] of at most `max_tiles` tiles: a range
    /// the tip is more tiles away for ends at an earlier root, the ledger
    /// right after the block of its `max_tiles`-th tile, under which it
    /// verifies, as [`Self::range_non_inclusion_as_of`] to that root would
    /// ([`serving::range_non_inclusion_to_tip`]). The response's root says
    /// where it ended.
    pub fn range_non_inclusion_capped(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
        max_tiles: NonZeroUsize,
    ) -> Option<RangeNonInclusionResponse> {
        range_non_inclusion_to_tip(&self.ledger, nullifier, anchor, Some(max_tiles))
    }

    /// [`Self::range_non_inclusion`] ending at `end` rather than the tip: a
    /// root this ledger has had, under which every tile verifies and whose
    /// newest leaf the range reaches — what a prover fetches after its sigil
    /// landed, to range up to a root within `B` of the landing block. The
    /// response's root is `end`.
    pub fn range_non_inclusion_as_of(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> Option<RangeNonInclusionResponse> {
        range_non_inclusion(&self.ledger, nullifier, anchor, Some(end))
    }

    /// A complete *inclusion* response for `nullifier`, or
    /// `None` if no retained block accepted it (never spent, or beyond `B'` —
    /// the caller falls back to an archive). What a payment recipient checks
    /// (the sender's transition landed), and what an account finalises with.
    pub fn inclusion(&self, nullifier: Nullifier) -> Option<InclusionResponse> {
        recent_inclusion(&self.ledger, nullifier)
    }
}

impl ArchiveApi for FullVrpc {
    fn inclusion(&self, nullifier: Nullifier) -> Option<InclusionResponse> {
        full_inclusion(&self.ledger, nullifier)
    }

    fn range_non_inclusion(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
    ) -> Option<RangeNonInclusionResponse> {
        FullVrpc::range_non_inclusion(self, nullifier, anchor)
    }

    fn range_non_inclusion_as_of(
        &self,
        nullifier: Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> Option<RangeNonInclusionResponse> {
        FullVrpc::range_non_inclusion_as_of(self, nullifier, anchor, end)
    }

    fn root_consistency_between(
        &self,
        from: &StateRoot,
        to: &StateRoot,
    ) -> Option<RootConsistencyResponse> {
        FullVrpc::root_consistency_between(self, from, to)
    }

    fn root_consistency_within(
        &self,
        from: &StateRoot,
        to: &StateRoot,
        max_leaves: u64,
    ) -> Result<RootConsistencyResponse, ConsistencyRefusal> {
        FullVrpc::root_consistency_within(self, from, to, max_leaves)
    }

    fn tip_height(&self) -> Option<u32> {
        FullVrpc::tip_height(self)
    }

    fn ledger_config(&self) -> LedgerConfig {
        *self.ledger.lock().unwrap().config()
    }
}

/// Root-qualified lower bound of an inclusion lookup.
#[derive(Clone, Copy)]
pub enum InclusionStart {
    /// The first block at or after the account anchor.
    At(StateRoot),
    /// The first block strictly after a prepared sigil's exclusion endpoint.
    After(StateRoot),
}

impl InclusionStart {
    pub fn root(self) -> StateRoot {
        match self {
            Self::At(root) | Self::After(root) => root,
        }
    }

    pub fn ordinal<I: SigilStore>(self, ledger: &Ledger<I>) -> Option<u64> {
        let count = ledger.history_leaf_count_of(&self.root().digest())?;
        match self {
            Self::At(_) => count.checked_sub(1),
            Self::After(_) => Some(count),
        }
    }
}

/// First retained occurrence from a known root, even when early occurrences
/// could have been pruned.
pub fn recent_inclusion_from<I: SigilStore>(
    ledger: &impl WithLedger<I>,
    nullifier: Nullifier,
    start: InclusionStart,
) -> Option<InclusionResponse> {
    ledger.with_ledger(|ledger| {
        let located = ledger.recent_nullifier_inclusion_from(&nullifier, start.ordinal(ledger)?)?;
        inclusion_response(ledger, located)
    })
}

/// First occurrence from a known root, using all available sigil history.
pub fn canonical_inclusion_from<I: SigilStore>(
    ledger: &impl WithLedger<I>,
    nullifier: Nullifier,
    start: InclusionStart,
) -> Option<InclusionResponse> {
    ledger.with_ledger(|ledger| {
        let located =
            ledger.canonical_nullifier_inclusion_from(&nullifier, start.ordinal(ledger)?)?;
        inclusion_response(ledger, located)
    })
}

/// The expiry evidence for a sigil anchored at root `anchor` under
/// `nullifier` (`docs/shielded-csv-sigil-mac.md` §10 item 12), `a` the
/// anchor's newest block and `D = a + A` its last admissible block, from
/// the window at `m`, the tip while it is at most `a + B` and block
/// `a + B` after that, under the root right after `m`: the window leaf at
/// `m`, the nullifier's blocks of `(a, D]` entry by entry and of `(D, m]`
/// by segment, and the head they link over, the empty head when that gives
/// the leaf's head and otherwise the link of the nullifier's newest block
/// at or before `a`. The ledger is held to place `m`, as
/// [`serving::window_sighting`] holds it, and again to read the blocks.
/// `None` while the tip is before `D`, if `anchor` is not a root of this
/// history, or once the window at `m`, a block of `(a, m]` or the blocks
/// that give the starting link are out of reach.
pub fn candidate_expiry<I: SigilStore>(
    ledger: &impl WithLedger<I>,
    nullifier: Nullifier,
    anchor: &StateRoot,
) -> Option<CandidateExpiryResponse> {
    let (anchored, deadline, window, at, root, tip_height) = ledger.with_ledger(|ledger| {
        let anchored = InclusionStart::At(*anchor).ordinal(ledger)?;
        let consensus = ledger.config().consensus;
        let deadline = anchored.checked_add(u64::from(consensus.max_anchor_age))?;
        let window = u64::from(consensus.uniqueness_window);
        let at = (ledger.history_leaf_count().checked_sub(1)?).min(anchored.checked_add(window)?);
        (deadline <= at).then_some(())?;
        Some((
            anchored,
            deadline,
            window,
            at,
            ledger.root_after(at)?,
            ledger.last_height(),
        ))
    })?;
    let consistency =
        serving::consistency_between_roots(ledger, &anchor.digest(), &root.digest(), u64::MAX)
            .ok()?;
    let sighting = serving::window_sighting(ledger, &nullifier, at, &root)?;
    let head = head(sighting.sighting(&root.digest(), &nullifier)?);
    let (start, mut blocks) = ledger.with_ledger(|ledger| {
        let blocks = ledger.list_blocks(&nullifier, anchored + 1, at)?;
        if list::extend(&list::EMPTY, &blocks) == head {
            return Some((ExpiryStart::Empty, blocks));
        }
        let (block, _) = ledger.newest_list_block(
            &nullifier,
            (anchored + 1).saturating_sub(window),
            anchored,
        )??;
        let before = block.ordinal.checked_sub(1)?;
        let prev = ledger
            .newest_list_block(&nullifier, block.ordinal.saturating_sub(window), before)?
            .map_or(list::EMPTY, |(_, head)| head);
        let start = ExpiryStart::Before {
            prev,
            block: ListSegment::of(&block),
        };
        Some((start, blocks))
    })?;
    let sealed = blocks.split_off(blocks.partition_point(|block| block.ordinal <= deadline));
    Some(CandidateExpiryResponse {
        nullifier,
        consistency,
        start,
        blocks,
        sealed: sealed.iter().map(ListSegment::of).collect(),
        window: sighting,
        root,
        tip_height,
    })
}

/// The list head a window sighting shows: the empty head when the
/// nullifier is absent.
fn head(sighting: Sighting) -> Digest {
    match sighting {
        Sighting::Absent => list::EMPTY,
        Sighting::Present { head } => head,
    }
}

/// The inclusion response for a located sigil: its record, its path in its
/// block's sigil tree and the block's commitment, under the root the ledger
/// had right after that block.
fn inclusion_response<I: SigilStore>(
    ledger: &Ledger<I>,
    inclusion: SigilInclusion,
) -> Option<InclusionResponse> {
    Some(InclusionResponse {
        root: ledger.root_after(inclusion.block.ordinal)?,
        inclusion,
        tip_height: ledger.last_height(),
    })
}

/// An inclusion response for `nullifier` within the blocks `ledger` retains
/// ([`VrpcService::inclusion`]), under one hold of whatever guards it.
pub fn recent_inclusion<I: SigilStore>(
    ledger: &impl WithLedger<I>,
    nullifier: Nullifier,
) -> Option<InclusionResponse> {
    ledger.with_ledger(|ledger| {
        inclusion_response(ledger, ledger.recent_nullifier_inclusion(&nullifier)?)
    })
}

/// A sighting response: the window leaf holding `nullifier` as of the block
/// at history `ordinal`, its path under `end`
/// ([`serving::window_sighting`], which says how the ledger is held).
/// `None` if `end` is not a root of this history, the block is not in it,
/// or its window is out of reach.
pub fn window_sighting<I: SigilStore>(
    ledger: &impl WithLedger<I>,
    nullifier: Nullifier,
    ordinal: u64,
    end: StateRoot,
) -> Option<SightingResponse> {
    Some(SightingResponse {
        nullifier,
        proof: serving::window_sighting(ledger, &nullifier, ordinal, &end)?,
        root: end,
    })
}

/// A list response: `nullifier`'s list entries in every block from history
/// ordinal `first` to the tip that has any, with the tip's window leaf for
/// it, under the current root (`docs/shielded-csv-sigil-mac.md` §4, §6.3),
/// under one hold of whatever guards the ledger. `None` unless every block
/// from `first` is retained.
pub fn list<I: SigilStore>(
    ledger: &impl WithLedger<I>,
    nullifier: Nullifier,
    first: u64,
) -> Option<ListResponse> {
    ledger.with_ledger(|ledger| {
        let tip = ledger.history_leaf_count() - 1;
        Some(ListResponse {
            nullifier,
            blocks: ledger.list_blocks(&nullifier, first, tip)?,
            tip: ledger.tip_non_inclusion(&nullifier),
            root: ledger.root(),
        })
    })
}

/// A landing response: where the pair `entry` first landed under
/// `nullifier`, as a published sigil, in a block after the root `after`
/// ([`Ledger::landing`]), under the root right after that block, under one
/// hold of whatever guards the ledger. [`NoLanding::Absent`] also while
/// `after` is not a root of this history: the ledger may be behind.
pub fn landing<I: SigilStore>(
    ledger: &impl WithLedger<I>,
    nullifier: Nullifier,
    entry: Entry,
    after: StateRoot,
) -> Result<LandingResponse, NoLanding> {
    ledger.with_ledger(|ledger| {
        let start = (InclusionStart::After(after).ordinal(ledger)).ok_or(NoLanding::Absent)?;
        let (inclusion, rest) = ledger.landing(&nullifier, &entry, start)?;
        Ok(LandingResponse {
            root: (ledger.root_after(inclusion.block.ordinal)).ok_or(NoLanding::NotKept)?,
            inclusion,
            rest,
        })
    })
}

/// An inclusion response for `nullifier` anywhere in the history of an
/// archival `ledger` ([`Archive::inclusion`](crate::archive::Archive::inclusion)),
/// under one hold of whatever guards it: the sigil log's index finds the
/// record, so the hold does not grow with the history.
pub fn full_inclusion(
    ledger: &impl WithLedger<Archival>,
    nullifier: Nullifier,
) -> Option<InclusionResponse> {
    ledger.with_ledger(|ledger| {
        inclusion_response(ledger, ledger.prove_nullifier_inclusion(&nullifier)?)
    })
}

/// A range non-inclusion response for `nullifier` from the anchor root
/// `anchor` to `end`, or to the root `ledger` has when the proof is begun:
/// the response every service gives, from whatever guards its ledger
/// ([`WithLedger`]), which is held only between the tiles' hashing
/// ([`serving::range_non_inclusion`]).
pub fn range_non_inclusion<I: SigilStore>(
    ledger: &impl WithLedger<I>,
    nullifier: Nullifier,
    anchor: &StateRoot,
    end: Option<&StateRoot>,
) -> Option<RangeNonInclusionResponse> {
    let served = serving::range_non_inclusion(ledger, &nullifier, anchor, end)?;
    Some(RangeNonInclusionResponse {
        nullifier,
        range: served.range,
        root: served.root,
        tip_height: served.tip_height,
    })
}

/// [`range_non_inclusion`] to the tip, of at most `max_tiles` tiles if that
/// is given: a range the tip is more tiles away for ends at the root right
/// after the block of its `max_tiles`-th tile
/// ([`serving::range_non_inclusion_to_tip`]).
pub fn range_non_inclusion_to_tip<I: SigilStore>(
    ledger: &impl WithLedger<I>,
    nullifier: Nullifier,
    anchor: &StateRoot,
    max_tiles: Option<NonZeroUsize>,
) -> Option<RangeNonInclusionResponse> {
    let served = serving::range_non_inclusion_to_tip(ledger, &nullifier, anchor, max_tiles)?;
    Some(RangeNonInclusionResponse {
        nullifier,
        range: served.range,
        root: served.root,
        tip_height: served.tip_height,
    })
}

/// A consistency proof between two roots `ledger` has had, over at most
/// `max_leaves` blocks: the response every service gives, from whatever
/// guards its ledger ([`WithLedger`]).
pub fn root_consistency<I: SigilStore>(
    ledger: &impl WithLedger<I>,
    from: &StateRoot,
    to: &StateRoot,
    max_leaves: u64,
) -> Result<RootConsistencyResponse, ConsistencyRefusal> {
    serving::consistency_between_roots(ledger, &from.digest(), &to.digest(), max_leaves)
        .map(|proof| RootConsistencyResponse { proof })
}

/// A non-inclusion proof for a nullifier, bundled with the root it verifies
/// against and the window it covers. Serialised with bincode over the
/// wire (see [`Self::to_bytes`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonInclusionResponse {
    /// The nullifier this proves is absent from the window.
    pub nullifier: Nullifier,
    /// The tip-anchored window tile.
    pub proof: HistoricalNonInclusion,
    /// The root the proof verifies against: the vRPC's tip when it was
    /// served.
    pub root: StateRoot,
    /// The vRPC's last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
}

/// The root a service's ledger has now, and nothing else: what a client asks
/// for when it wants a current root to have attested and to chain its own
/// to, without a proof that grows with the history between them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TipResponse {
    /// The ledger's root when it was served.
    pub root: StateRoot,
    /// The last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
}

/// A consistency proof between two roots the client named — hash-only, and
/// checked by the client against roots it already holds and has verified by
/// other means ([`Wallet::update_ledger_state`](crate::wallet::Wallet::update_ledger_state)),
/// so it carries no signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootConsistencyResponse {
    /// The proof that the later root extends the earlier.
    pub proof: HistoryExtension,
}

impl From<RootConsistencyResponse> for HistoryExtension {
    fn from(response: RootConsistencyResponse) -> Self {
        response.proof
    }
}

impl From<&RootConsistencyResponse> for HistoryExtension {
    fn from(response: &RootConsistencyResponse) -> Self {
        response.proof.clone()
    }
}

impl RootConsistencyResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        crate::wire::encode(self)
    }

    /// Decode; `None` unless `bytes` is exactly one encoded response.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        crate::wire::decode_exact(bytes)
    }
}

impl NonInclusionResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        crate::wire::encode(self)
    }

    /// Decode a response; `None` unless `bytes` is exactly one bincode-encoded
    /// response with no trailing data.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        crate::wire::decode_exact(bytes)
    }

    /// Verify this response proves `expected_nullifier` absent from the
    /// window as of [`Self::root`]. Hash-only: that the root is one the
    /// ledger had is the caller's to establish. In order:
    ///
    /// 1. the response answers the nullifier the caller asked about (an
    ///    untrusted server must not be able to substitute a proof for a
    ///    *different* nullifier that happens to be absent),
    /// 2. the tile is anchored at the root's **newest** leaf (a snapshot
    ///    from before a spend must not pass under a root after it) and shows
    ///    the nullifier absent from its window.
    pub fn verify(&self, expected_nullifier: &Nullifier) -> bool {
        &self.nullifier == expected_nullifier
            && self.proof.verify_tip(&self.root.digest(), &self.nullifier)
    }
}

/// The window leaf holding a nullifier as of one block, with the root its
/// block verifies under (`docs/shielded-csv-sigil-mac.md` §6.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SightingResponse {
    /// The nullifier asked about.
    pub nullifier: Nullifier,
    /// The block and the window leaf.
    pub proof: HistoricalNonInclusion,
    /// The root the block's history path verifies under.
    pub root: StateRoot,
}

impl SightingResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        crate::wire::encode(self)
    }

    /// Decode; `None` unless `bytes` is exactly one encoded response.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        crate::wire::decode_exact(bytes)
    }

    /// What the response shows of `expected_nullifier` in the window as of
    /// its block, the block's ordinal beside it; `None` if it answers
    /// another nullifier or does not verify under [`Self::root`].
    /// Hash-only: that the root is one the ledger had is the caller's to
    /// establish.
    pub fn verify(&self, expected_nullifier: &Nullifier) -> Option<(u64, Sighting)> {
        (&self.nullifier == expected_nullifier)
            .then(|| self.proof.sighting(&self.root.digest(), &self.nullifier))
            .flatten()
            .map(|sighting| (self.proof.block.ordinal, sighting))
    }
}

/// Where a pair `(d, t)` landed under a nullifier: what a landing in
/// `next` reads (`docs/shielded-csv-sigil-mac.md` §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingResponse {
    /// The published sigil's record, its path in its block's sigil tree,
    /// and the block, the newest of [`Self::root`].
    pub inclusion: SigilInclusion,
    /// The segment of the nullifier's entries accepted after this one in
    /// its block; [`list::EMPTY`] when it is the last.
    pub rest: Digest,
    /// The root right after the block.
    pub root: StateRoot,
}

impl LandingResponse {
    /// Whether this shows the pair `entry` under `nullifier` accepted as a
    /// published sigil in the newest block of [`Self::root`]
    /// ([`SigilInclusion::verify`]). Hash-only: that the root is one the
    /// ledger had is the caller's to establish. `rest` is not checked here:
    /// `next` refuses a wrong one.
    pub fn verify(&self, nullifier: &Nullifier, entry: &Entry) -> bool {
        let record = &self.inclusion.record;
        record.publisher.is_some()
            && record.entry() == *entry
            && self.inclusion.verify(&self.root, nullifier)
    }
}

/// A nullifier's list entries block by block from a first block to the
/// tip, with the tip's window leaf, under the root it was served at
/// (`docs/shielded-csv-sigil-mac.md` §4, §6.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListResponse {
    /// The nullifier asked about.
    pub nullifier: Nullifier,
    /// Each block with entries, oldest first.
    pub blocks: Vec<ListBlock>,
    /// The window leaf holding the nullifier at the tip.
    pub tip: HistoricalNonInclusion,
    /// The root the tip is the newest block of.
    pub root: StateRoot,
}

impl ListResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        crate::wire::encode(self)
    }

    /// Decode; `None` unless `bytes` is exactly one encoded response.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        crate::wire::decode_exact(bytes)
    }

    /// Whether the blocks are every entry of `expected_nullifier`'s list
    /// after the head `start`: linked over `start` in increasing ordinal,
    /// they give the head of its leaf at the tip, the newest block of
    /// [`Self::root`]. A `start` of the empty head with no blocks also
    /// matches a tip without the nullifier. Hash-only, as
    /// [`SightingResponse::verify`].
    pub fn verify(&self, expected_nullifier: &Nullifier, start: &Digest) -> bool {
        let ordered = self
            .blocks
            .windows(2)
            .all(|pair| pair[0].ordinal < pair[1].ordinal)
            && self
                .blocks
                .last()
                .is_none_or(|block| block.ordinal <= self.tip.block.ordinal);
        let head = list::extend(start, &self.blocks);
        let sighting = (self.tip.block.newest(&self.root.digest()))
            .then(|| {
                Window::sighting(
                    &self.tip.block.smt_root,
                    &self.nullifier.0,
                    &self.tip.smt_proof,
                )
            })
            .flatten();
        &self.nullifier == expected_nullifier
            && ordered
            && match sighting {
                Some(Sighting::Present { head: tip }) => tip == head,
                Some(Sighting::Absent) => head == list::EMPTY,
                None => false,
            }
    }
}

/// A [`RangeNonInclusion`] bundled with the root it verifies against:
/// `nullifier` was absent from the consensus window across every
/// nullifier-bearing block from the account's anchor to that root — provable
/// however long ago the anchor was, because each tile's historical window root is
/// committed in the root's history tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeNonInclusionResponse {
    /// The nullifier this proves was absent across the range.
    pub nullifier: Nullifier,
    /// The tiled range non-inclusion proof.
    pub range: RangeNonInclusion,
    /// The root the proof verifies against: the tip when the range was
    /// served, or the `end` root a caller asked for.
    pub root: StateRoot,
    /// The vRPC's last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
}

impl RangeNonInclusionResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        crate::wire::encode(self)
    }

    /// Decode a response; `None` unless `bytes` is exactly one bincode-encoded
    /// response with no trailing data.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        crate::wire::decode_exact(bytes)
    }

    /// Verify the range proves `expected_nullifier` absent from the caller's
    /// own anchor root `anchor` up to [`Self::root`], for the caller's own
    /// consensus window `uniqueness_window` (see the soundness precondition on
    /// [`RangeNonInclusion::verify`]). Hash-only: that the root is one the
    /// ledger had is the caller's to establish. The response must answer the
    /// nullifier asked about, and the tiles must cover the range from the
    /// anchor's newest leaf to that root's — so a server can shrink the
    /// range at neither end.
    pub fn verify(
        &self,
        expected_nullifier: &Nullifier,
        anchor: &StateRoot,
        uniqueness_window: u32,
    ) -> bool {
        self.verify_against_root(&self.root, expected_nullifier, anchor, uniqueness_window)
    }

    /// [`Self::verify`] against a `root` the caller holds rather than the
    /// one this response names.
    pub fn verify_against_root(
        &self,
        root: &StateRoot,
        expected_nullifier: &Nullifier,
        anchor: &StateRoot,
        uniqueness_window: u32,
    ) -> bool {
        if &self.nullifier != expected_nullifier {
            return false;
        }
        self.range
            .verify(&root.digest(), &self.nullifier, anchor, uniqueness_window)
    }
}

/// The evidence that a sigil `(d, t)` anchored at a root, under a
/// nullifier, can no longer land ([`candidate_expiry`],
/// `docs/shielded-csv-sigil-mac.md` §10 item 12), `a` the anchor's newest
/// block and `D = a + A` its last admissible block: the nullifier's window
/// leaf at a block `m` of `[D, a + B]` is a gap, or its head is the list
/// linked over a start from no block after `a` through the nullifier's
/// blocks of `(a, m]`, those of `(a, D]` given entry by entry and none of
/// them `(d, t)`. Every opening is under [`Self::root`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateExpiryResponse {
    /// The nullifier asked about.
    pub nullifier: Nullifier,
    /// That `root` extends the anchor: its count places `a`.
    pub consistency: HistoryExtension,
    /// The head the blocks link over.
    pub start: ExpiryStart,
    /// The blocks with entries under the nullifier linked first, oldest
    /// first, entry by entry: every one of `(a, D]`.
    pub blocks: Vec<ListBlock>,
    /// The blocks linked after [`Self::blocks`], oldest first, by segment:
    /// each after `D`.
    pub sealed: Vec<ListSegment>,
    /// The window leaf holding the nullifier as of block `m`.
    pub window: HistoricalNonInclusion,
    /// The root every opening verifies under: the tip's while it is at most
    /// `a + B`.
    pub root: StateRoot,
    /// The service's last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
}

/// One block's link material without its entries: the block's ordinal and
/// its segment under one nullifier (`docs/shielded-csv-sigil-mac.md` §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSegment {
    pub ordinal: u64,
    pub segment: Digest,
}

impl ListSegment {
    pub fn of(block: &ListBlock) -> Self {
        Self {
            ordinal: block.ordinal,
            segment: list::segment(&block.entries),
        }
    }

    /// The head after this block over `prev`.
    fn link(&self, prev: &Digest) -> Digest {
        list::link(prev, &self.segment, self.ordinal)
    }
}

/// The head a [`CandidateExpiryResponse`]'s blocks link over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExpiryStart {
    /// The empty head: the list at `m` began after `a`, or is empty.
    Empty,
    /// The link of `block`, at or before `a`, over the head `prev`.
    Before { prev: Digest, block: ListSegment },
}

impl CandidateExpiryResponse {
    pub fn to_bytes(&self) -> Vec<u8> {
        crate::wire::encode(self)
    }

    /// Decode a response; `None` unless `bytes` is exactly one encoded
    /// response with no trailing data.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        crate::wire::decode_exact(bytes)
    }

    /// Whether this shows the sigil with list entry `entry` under
    /// `expected_nullifier`, anchored at `anchor`, expired under the
    /// caller's own `consensus`. Hash-only: that the root is one the ledger
    /// had is the caller's to establish. In order: the root extends the
    /// anchor, which places `a`; the window is opened at a block `m` of
    /// `[D, a + B]`; the start is the empty head or a link at or before
    /// `a`; the blocks' ordinals are in `(a, m]` and increasing, each
    /// sealed one after `D`; no block holds `entry`; and the start linked
    /// through them gives the leaf's head, the empty head for a gap. Sound
    /// while `A ≤ B` (`Consensus::check_bounds`): an entry landed in
    /// `(a, D]` is then within `B` blocks of `m`, so the list did not drop
    /// after it and the head at `m` commits to it, past the start.
    pub fn verify(
        &self,
        expected_nullifier: &Nullifier,
        entry: &Entry,
        anchor: &StateRoot,
        consensus: &Consensus,
    ) -> bool {
        self.verify_against_root(&self.root, expected_nullifier, entry, anchor, consensus)
    }

    /// [`Self::verify`] against a `root` the caller holds rather than the
    /// one this response names.
    pub fn verify_against_root(
        &self,
        root: &StateRoot,
        expected_nullifier: &Nullifier,
        entry: &Entry,
        anchor: &StateRoot,
        consensus: &Consensus,
    ) -> bool {
        let root = root.digest();
        let nullifier = &self.nullifier;
        // The extension binds its older count to `anchor`.
        let Some(anchored) =
            History::verified_extension(&root, &anchor.digest(), &self.consistency)
                .and_then(|_| self.consistency.from.checked_sub(1))
        else {
            return false;
        };
        let (Some(deadline), Some(last)) = (
            anchored.checked_add(u64::from(consensus.max_anchor_age)),
            anchored.checked_add(u64::from(consensus.uniqueness_window)),
        ) else {
            return false;
        };
        // Opened under `root`, so a tip before `D` has none.
        let at = self.window.block.ordinal;
        let Some(sighting) = (deadline..=last)
            .contains(&at)
            .then(|| self.window.sighting(&root, nullifier))
            .flatten()
        else {
            return false;
        };
        let start = match &self.start {
            ExpiryStart::Empty => list::EMPTY,
            ExpiryStart::Before { prev, block } if block.ordinal <= anchored => block.link(prev),
            ExpiryStart::Before { .. } => return false,
        };
        let links: Vec<ListSegment> = (self.blocks.iter().map(ListSegment::of))
            .chain(self.sealed.iter().copied())
            .collect();
        let in_range = links.first().is_none_or(|b| b.ordinal > anchored)
            && links.windows(2).all(|p| p[0].ordinal < p[1].ordinal)
            && links.last().is_none_or(|b| b.ordinal <= at)
            && self.sealed.iter().all(|b| b.ordinal > deadline);
        nullifier == expected_nullifier
            && in_range
            && self.blocks.iter().all(|b| !b.entries.contains(entry))
            && links.iter().fold(start, |head, block| block.link(&head)) == head(sighting)
    }
}

/// Inclusion of the `(sigil, publisher)` tuple that spent a nullifier — the
/// recipient's counterpart to [`NonInclusionResponse`], and the proof an
/// account finalises against: the sender's transition landed on the ledger.
/// Served by a vRPC from its retained blocks (`B'` reach) and by an archive
/// over any gap; one response type, one verification path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InclusionResponse {
    /// The accepted sigil's record, its block-tree path and its block.
    pub inclusion: SigilInclusion,
    /// The root the proof verifies against: the root the ledger had right
    /// after `inclusion.block`, of which the block is the newest leaf
    /// ([`Self::verify`] checks exactly that). An account anchoring at this
    /// root is anchored at the block its sigil landed in.
    pub root: StateRoot,
    /// The server's last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
}

impl InclusionResponse {
    /// Match the signed wallet submission to the compact statement proved on
    /// DA: its pair `(d, t)` ([`SigilInclusion::matches_published`]) and a
    /// valid BIP340 signature by its key over the root of the record's
    /// anchor, the ledger the proof opens at the sigil's count. The leaf
    /// binds no signature, so any valid signature over the same sigil
    /// matches.
    pub fn matches_sigil(&self, sigil: &crate::claim::sigil::Sigil) -> bool {
        self.inclusion.matches_published(&sigil.published())
            && sigil.verify(&StateRoot::of(&self.inclusion.record.anchor))
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        crate::wire::encode(self)
    }

    /// Decode a response; `None` unless `bytes` is exactly one bincode-encoded
    /// response with no trailing data.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        crate::wire::decode_exact(bytes)
    }

    /// Verify this response proves `expected_nullifier` was accepted, under
    /// [`Self::root`] ([`SigilInclusion::verify`]), with the request binding
    /// of [`NonInclusionResponse::verify`].
    pub fn verify(&self, expected_nullifier: &Nullifier) -> bool {
        self.inclusion.verify(&self.root, expected_nullifier)
    }
}

#[cfg(test)]
mod tests {
    use crate::claim::sigil::Sigil;
    use crate::ledger::LedgerRef;

    /// A sigil under the key `k`, of core `core` and tag `t`, anchored at
    /// `anchor`: one nullifier for each `k`.
    fn keyed(k: u8, core: u8, t: u8, anchor: LedgerRef) -> Sigil {
        crate::resource::id::PrivateKey(secp256k1::SecretKey::from_slice(&[k; 32]).unwrap())
            .sign_account_state(
                &crate::claim::sigil::AccountStateCommitment([core; 32]),
                &anchor,
                [t; 16],
            )
    }

    /// A ledger of `B = 4` and anchor age `A` retaining every block, and its
    /// roots, the genesis root first: block `h` is at ordinal `h`.
    struct Chain {
        vrpc: FullVrpc,
        roots: Vec<StateRoot>,
    }

    impl Chain {
        fn new(max_anchor_age: u32) -> Self {
            Self {
                vrpc: FullVrpc::new(VrpcConfig {
                    uniqueness_window: 4,
                    max_anchor_age,
                    retention: 64,
                }),
                roots: vec![StateRoot::genesis()],
            }
        }

        fn consensus(&self) -> Consensus {
            self.vrpc.ledger().lock().unwrap().config().consensus
        }

        /// The next block: one entry `(core, t)` under key 1 for each of
        /// `spam`, and a sigil of another key.
        fn block(&mut self, spam: &[(u8, u8)]) {
            let height = self.roots.len() as u32;
            let anchor = crate::testing::ledger_ref(&self.vrpc, self.roots.last().unwrap());
            let mut sigils: Vec<Sigil> = spam
                .iter()
                .map(|&(core, t)| keyed(1, core, t, anchor))
                .collect();
            sigils.push(crate::testing::sigil_anchored(
                u128::from(height) + 100,
                anchor,
            ));
            let payload = crate::testing::bundle_on(&sigils, &*self.vrpc.ledger().lock().unwrap());
            let accepted = self.vrpc.ingest_block(height, [payload]).accepted;
            assert_eq!(accepted, sigils.len());
            self.roots.push(self.vrpc.ledger().lock().unwrap().root());
        }

        /// The entry of key 1's sigil of core and tag 9 anchored at the
        /// root after block `a`, which never lands.
        fn unlanded(&self, a: usize) -> Entry {
            let anchor = crate::testing::ledger_ref(&self.vrpc, &self.roots[a]);
            let sigil = keyed(1, 9, 9, anchor);
            Entry {
                d: crate::claim::sigil::sigil_digest(&sigil.nullifier().0, &sigil.msg, &anchor),
                t: sigil.t,
            }
        }

        fn nullifier(&self) -> Nullifier {
            keyed(1, 0, 0, LedgerRef::genesis()).nullifier()
        }

        /// The window leaf for key 1 at `ordinal`, under the tip.
        fn sighting(&self, ordinal: u64) -> Option<Sighting> {
            let root = self.vrpc.ledger().lock().unwrap().root();
            window_sighting(self.vrpc.ledger(), self.nullifier(), ordinal, root)?
                .verify(&self.nullifier())
                .map(|(_, sighting)| sighting)
        }
    }

    /// Key 1's blocks with entries among `first..=last`.
    fn list(chain: &Chain, first: u64, last: u64) -> Vec<ListBlock> {
        let ledger = chain.vrpc.ledger().lock().unwrap();
        ledger.list_blocks(&chain.nullifier(), first, last).unwrap()
    }

    /// An unlanded sigil anchored at block 2, `A = 2` and `B = 4`, with spam
    /// under its nullifier before the anchor, in its admissible range
    /// `(2, 4]` and after it, expires: the list from the link of block 2
    /// holds no `(d, t)` of it in `(2, 4]`. The evidence exists once the tip
    /// reaches `D = 4`, is opened at the tip up to `a + B = 6` and at 6
    /// after that, and each tamper is refused
    /// (`docs/shielded-csv-sigil-mac.md` §10 item 12).
    #[test]
    fn an_unlanded_sigil_with_spam_under_its_nullifier_expires_and_tampers_are_refused() {
        let mut chain = Chain::new(2);
        chain.block(&[(1, 1)]);
        chain.block(&[(6, 6)]);
        let a = 2;
        chain.block(&[(2, 2), (3, 3)]);
        let nullifier = chain.nullifier();
        let consensus = chain.consensus();
        let anchor = chain.roots[a];
        let entry = chain.unlanded(a);
        // The tip is before `D`: no evidence yet.
        assert!(candidate_expiry(chain.vrpc.ledger(), nullifier, &anchor).is_none());
        chain.block(&[]);
        chain.block(&[(4, 4)]);
        let honest = candidate_expiry(chain.vrpc.ledger(), nullifier, &anchor).unwrap();
        let blocks = list(&chain, 1, 5);
        let [one, two, three, five] = [0, 1, 2, 3].map(|i| blocks[i].clone());
        assert_eq!(honest.root, chain.roots[5]);
        assert_eq!(honest.window.block.ordinal, 5);
        let start = ExpiryStart::Before {
            prev: list::extend(&list::EMPTY, std::slice::from_ref(&one)),
            block: ListSegment::of(&two),
        };
        assert_eq!(honest.start, start);
        assert_eq!(honest.blocks, std::slice::from_ref(&three));
        assert_eq!(honest.sealed, [ListSegment::of(&five)]);
        assert!(honest.verify(&nullifier, &entry, &anchor, &consensus));
        assert_eq!(
            CandidateExpiryResponse::from_bytes(&honest.to_bytes()).as_ref(),
            Some(&honest)
        );
        let refused = |evidence: &CandidateExpiryResponse| {
            !evidence.verify(&nullifier, &entry, &anchor, &consensus)
        };

        // A landed entry is not expired, and the evidence is for its anchor.
        let landed = three.entries[1];
        assert!(!honest.verify(&nullifier, &landed, &anchor, &consensus));
        assert!(!honest.verify(&nullifier, &entry, &chain.roots[3], &consensus));
        // A block after `D` may be opened too.
        let mut opened = honest.clone();
        opened.blocks.push(five.clone());
        opened.sealed.clear();
        assert!(opened.verify(&nullifier, &entry, &anchor, &consensus));

        let mut dropped = honest.clone();
        dropped.blocks[0].entries.pop();
        assert!(refused(&dropped), "an entry dropped from a block");
        let mut skipped = honest.clone();
        skipped.blocks.clear();
        assert!(refused(&skipped), "a block skipped");
        let mut empty = honest.clone();
        empty.start = ExpiryStart::Empty;
        assert!(refused(&empty), "the empty head where the list went on");
        // Each of the following links to the leaf's head.
        let mut hidden = honest.clone();
        hidden.start = ExpiryStart::Before {
            prev: list::extend(&list::EMPTY, &[one.clone(), two.clone()]),
            block: ListSegment::of(&three),
        };
        hidden.blocks.clear();
        assert!(refused(&hidden), "a start after the anchor");
        let mut early = honest.clone();
        early.start = ExpiryStart::Before {
            prev: list::EMPTY,
            block: ListSegment::of(&one),
        };
        early.blocks = vec![two.clone(), three.clone()];
        assert!(refused(&early), "a block at or before the anchor");
        let mut sealed = honest.clone();
        sealed.blocks.clear();
        sealed.sealed.insert(0, ListSegment::of(&three));
        assert!(refused(&sealed), "a block of (a, D] by its segment alone");
        let mut before = honest.clone();
        before.window =
            serving::window_sighting(chain.vrpc.ledger(), &nullifier, 3, &honest.root).unwrap();
        before.sealed.clear();
        assert!(refused(&before), "the window at a block before D");
        // Out of order, and so not the list either.
        let mut swapped = honest.clone();
        swapped.blocks = vec![five.clone(), three.clone()];
        swapped.sealed.clear();
        assert!(refused(&swapped), "blocks out of order");

        // Up to `a + B` the window is the tip's; past it, the one at `a + B`.
        chain.block(&[(5, 5)]);
        let at_last = candidate_expiry(chain.vrpc.ledger(), nullifier, &anchor).unwrap();
        assert_eq!(at_last.window.block.ordinal, 6);
        assert!(at_last.verify(&nullifier, &entry, &anchor, &consensus));
        chain.block(&[(7, 7)]);
        let past = candidate_expiry(chain.vrpc.ledger(), nullifier, &anchor).unwrap();
        assert_eq!((past.root, past.window.block.ordinal), (chain.roots[6], 6));
        assert!(past.verify(&nullifier, &entry, &anchor, &consensus));
        let root = chain.roots[7];
        let mut late = past.clone();
        late.window = serving::window_sighting(chain.vrpc.ledger(), &nullifier, 7, &root).unwrap();
        late.consistency = serving::consistency_between_roots(
            chain.vrpc.ledger(),
            &anchor.digest(),
            &root.digest(),
            u64::MAX,
        )
        .unwrap();
        late.root = root;
        late.sealed.push(ListSegment::of(&list(&chain, 7, 7)[0]));
        assert!(refused(&late), "the window after a + B");
    }

    /// The list restarts inside the admissible range: an entry at block 2
    /// is in the window at the anchor's block 3 and leaves it at block
    /// `2 + B = 6`, and spam at `D = 7` starts a new list from the empty
    /// head. The evidence links from the empty head; linked from block 2
    /// it is refused (`docs/shielded-csv-sigil-mac.md` §10 item 12).
    #[test]
    fn a_list_restarted_inside_the_range_expires_from_the_empty_head() {
        let mut chain = Chain::new(4);
        chain.block(&[]);
        chain.block(&[(1, 1)]);
        for _ in 3..=6 {
            chain.block(&[]);
        }
        chain.block(&[(2, 2)]);
        let a = 3;
        let (nullifier, anchor, entry) = (chain.nullifier(), chain.roots[a], chain.unlanded(a));
        let consensus = chain.consensus();
        assert!(matches!(chain.sighting(3), Some(Sighting::Present { .. })));
        assert_eq!(chain.sighting(6), Some(Sighting::Absent));
        let honest = candidate_expiry(chain.vrpc.ledger(), nullifier, &anchor).unwrap();
        assert_eq!(honest.start, ExpiryStart::Empty);
        assert!(honest.verify(&nullifier, &entry, &anchor, &consensus));
        let mut from = honest.clone();
        from.start = ExpiryStart::Before {
            prev: list::EMPTY,
            block: ListSegment::of(&list(&chain, 2, 2)[0]),
        };
        assert!(!from.verify(&nullifier, &entry, &anchor, &consensus));
    }

    /// The window keeps an entry for `B` blocks: one at block `e` is in it
    /// at `e + B - 1` and gone at `e + B`. With `A = B` and the only entry
    /// in range at the first admissible block `a + 1`, the leaf is still
    /// present at `D = a + B`, and the evidence holds that entry.
    #[test]
    fn an_entry_at_the_first_admissible_block_is_in_the_window_at_d() {
        let mut chain = Chain::new(4);
        chain.block(&[]);
        chain.block(&[]);
        let a = 2;
        chain.block(&[(1, 1)]);
        for _ in 4..=7 {
            chain.block(&[]);
        }
        let (nullifier, anchor, entry) = (chain.nullifier(), chain.roots[a], chain.unlanded(a));
        let consensus = chain.consensus();
        assert!(matches!(chain.sighting(6), Some(Sighting::Present { .. })));
        assert_eq!(chain.sighting(7), Some(Sighting::Absent));
        let honest = candidate_expiry(chain.vrpc.ledger(), nullifier, &anchor).unwrap();
        assert_eq!(honest.root, chain.roots[6]);
        assert_eq!(honest.start, ExpiryStart::Empty);
        assert_eq!(honest.blocks.len(), 1);
        assert!(honest.verify(&nullifier, &entry, &anchor, &consensus));
        let landed = honest.blocks[0].entries[0];
        assert!(!honest.verify(&nullifier, &landed, &anchor, &consensus));
    }

    /// A pruned vRPC retaining exactly `B` blocks serves the evidence from
    /// its tip while the tip is in `[D, a + B]`, here with the nullifier in
    /// no window, and not once block `a + 1` has left retention.
    #[test]
    fn a_pruned_vrpc_serves_expiry_while_its_tip_is_within_a_window_of_the_anchor() {
        use crate::testing::{bundle, sigil_anchored};

        let mut service = Vrpc::new(VrpcConfig {
            uniqueness_window: 2,
            max_anchor_age: 1,
            retention: 2,
        });
        let consensus = service.ledger().lock().unwrap().config().consensus;
        let filler = |service: &mut Vrpc, height: u32| {
            let tip = service.ledger().lock().unwrap().tip();
            let sigil = sigil_anchored(u128::from(height) + 100, tip);
            assert_eq!(service.ingest_block(height, [bundle(&[sigil])]).accepted, 1);
            service.ledger().lock().unwrap().root()
        };
        filler(&mut service, 1);
        let end = filler(&mut service, 2);
        let candidate = sigil_anchored(7, service.ledger().lock().unwrap().tip());
        let nullifier = candidate.nullifier();
        let entry = Entry {
            d: [7; 32],
            t: candidate.t,
        };
        for (height, ordinal) in [(3, 3), (4, 4)] {
            let tip = filler(&mut service, height);
            let expiry = candidate_expiry(service.ledger(), nullifier, &end).unwrap();
            assert_eq!(expiry.root, tip);
            assert_eq!(expiry.window.block.ordinal, ordinal);
            assert_eq!(expiry.start, ExpiryStart::Empty);
            assert!(expiry.verify(&nullifier, &entry, &end, &consensus));
        }
        filler(&mut service, 5);
        assert!(candidate_expiry(service.ledger(), nullifier, &end).is_none());
    }

    #[test]
    fn a_candidate_stays_locatable_when_only_its_lookup_start_was_pruned() {
        use crate::testing::{bundle, sigil_anchored};

        let mut service = Vrpc::new(VrpcConfig {
            uniqueness_window: 2,
            max_anchor_age: 2,
            retention: 2,
        });
        let end = service.ledger().lock().unwrap().root();
        let at_end = service.ledger().lock().unwrap().tip();
        let candidate = sigil_anchored(1, at_end);
        assert_eq!(
            service
                .ingest_block(1, [bundle(&[sigil_anchored(2, at_end)])])
                .accepted,
            1
        );
        assert_eq!(service.ingest_block(2, [bundle(&[candidate])]).accepted, 1);
        let published = service.ledger().lock().unwrap().root();
        let at_published = service.ledger().lock().unwrap().tip();
        assert_eq!(
            service
                .ingest_block(3, [bundle(&[sigil_anchored(3, at_published)])])
                .accepted,
            1
        );

        let ledger = service.ledger().lock().unwrap();
        let start = InclusionStart::After(end);
        assert_eq!(start.ordinal(&ledger), Some(1));
        assert_eq!(ledger.first_retained_ordinal(), 2);
        assert!(ledger.first_retained_ordinal() > 1);
        let result = recent_inclusion_from(&*ledger, candidate.nullifier(), start).unwrap();
        assert_eq!(result.root, published);
        assert!(result.matches_sigil(&candidate));
        assert_eq!(
            canonical_inclusion_from(&*ledger, candidate.nullifier(), start),
            Some(result),
        );
    }

    #[test]
    fn bounded_candidate_lookup_skips_old_occurrences_and_proves_expiry_before_a_late_one() {
        use crate::testing::{bundle, sigil_anchored};

        let config = VrpcConfig {
            uniqueness_window: 4,
            max_anchor_age: 2,
            retention: 12,
        };
        let mut service = FullVrpc::new(config);
        let land = |service: &mut FullVrpc, height, key| {
            let tip = service.ledger().lock().unwrap().tip();
            let outcome = service.ingest_block(height, [bundle(&[sigil_anchored(key, tip)])]);
            assert_eq!(outcome.accepted, 1);
            service.ledger().lock().unwrap().root()
        };
        let old = land(&mut service, 1, 5);
        for height in 2..5 {
            land(&mut service, height, u128::from(height) + 100);
        }
        let endpoint = land(&mut service, 5, 105);
        let nullifier = sigil_anchored(5, LedgerRef::genesis()).nullifier();
        let inclusive =
            canonical_inclusion_from(service.ledger(), nullifier, InclusionStart::At(old))
                .expect("account lookup includes the account anchor's block");
        assert_eq!(inclusive.inclusion.block.ordinal, 1);
        assert!(
            canonical_inclusion_from(service.ledger(), nullifier, InclusionStart::After(old))
                .is_none()
        );
        assert!(
            recent_inclusion_from(service.ledger(), nullifier, InclusionStart::After(endpoint))
                .is_none()
        );
        service.ingest_block(6, [b"unrelated"]);
        land(&mut service, 7, 107);
        land(&mut service, 8, 108);
        let tip = land(&mut service, 9, 5);
        let (recent, archive) = (
            recent_inclusion_from(service.ledger(), nullifier, InclusionStart::After(endpoint))
                .unwrap(),
            canonical_inclusion_from(service.ledger(), nullifier, InclusionStart::After(endpoint))
                .unwrap(),
        );
        assert_eq!(recent, archive);
        assert_eq!(archive.inclusion.block.ordinal, 8);
        assert_eq!(archive.inclusion.block.height, 9);
        let expiry = candidate_expiry(service.ledger(), nullifier, &endpoint).unwrap();
        // The late landing is after `D = 7`, within `a + B = 9` of the
        // tip: by its segment, in the tip's window.
        assert_eq!(expiry.root, tip);
        assert_eq!(expiry.window.block.ordinal, 8);
        assert_eq!(
            expiry.sealed.iter().map(|b| b.ordinal).collect::<Vec<_>>(),
            [8]
        );
        let entry = Entry {
            d: [5; 32],
            t: sigil_anchored(5, LedgerRef::genesis()).t,
        };
        let consensus = service.ledger().lock().unwrap().config().consensus;
        assert!(expiry.verify(&nullifier, &entry, &endpoint, &consensus));

        for height in 10..25 {
            land(&mut service, height, u128::from(height) + 100);
        }
        let start = InclusionStart::After(endpoint);
        assert!(recent_inclusion_from(service.ledger(), nullifier, start).is_none());
        assert_eq!(
            canonical_inclusion_from(service.ledger(), nullifier, start)
                .unwrap()
                .root,
            archive.root
        );
    }

    /// Receiving a payment chains the sender's anchor to the tip in one
    /// consistency proof, and a wallet cannot cross a gap in steps, so a
    /// bound on served proofs would expire every payment older than it.
    /// Lower this only together with a catch-up path for wallets.
    #[test]
    fn served_consistency_proofs_refuse_no_gap() {
        assert_eq!(super::MAX_CONSISTENCY_LEAVES, u64::MAX);
    }

    use super::*;
    use crate::testing::{bundle, sigil};

    fn vrpc(uniqueness_window: u32, retention: u32) -> Vrpc {
        Vrpc::new_for_testing(VrpcConfig {
            uniqueness_window,
            max_anchor_age: crate::parameters::MAX_ANCHOR_AGE,
            retention,
        })
    }

    /// A landing names the published leaf a pair was accepted as and
    /// `rest`: the leaf's head is the block's, an entry first in its block
    /// links it over the head before, and each entry over its `rest` is the
    /// `rest` of the one before, so the block's whole segment is reproduced
    /// in order. A pair never accepted, or accepted before the root asked
    /// after, is absent; one asked after a root whose next block a pruned
    /// ledger no longer keeps is not kept.
    #[test]
    fn a_landing_opens_the_head_and_the_segment_of_its_block() {
        let mut vrpc = vrpc(4, 8);
        let key =
            crate::resource::id::PrivateKey(secp256k1::SecretKey::from_slice(&[3; 32]).unwrap());
        let mac = |t: u8| {
            key.sign_account_state(
                &crate::claim::sigil::AccountStateCommitment([1; 32]),
                &LedgerRef::genesis(),
                [t; 16],
            )
        };
        let nullifier = mac(1).nullifier();
        let genesis = StateRoot::genesis();
        vrpc.ingest_block(1, [bundle(&[mac(1), mac(2), mac(3)])]);
        let first = vrpc.ledger().lock().unwrap().root();
        vrpc.ingest_block(2, [bundle(&[sigil(1)])]);
        vrpc.ingest_block(3, [bundle(&[mac(4)])]);
        let root = vrpc.ledger().lock().unwrap().root();
        let head_at = |ordinal: u64| match vrpc
            .window_sighting(nullifier, ordinal, root)
            .unwrap()
            .verify(&nullifier)
        {
            Some((_, Sighting::Present { head })) => head,
            Some((_, Sighting::Absent)) => list::EMPTY,
            None => panic!("a sighting under the root it names"),
        };
        let blocks = vrpc.list(nullifier, 1).unwrap().blocks;
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].entries.len(), 3);
        for block in &blocks {
            let n = block.ordinal;
            let mut segment = list::segment(&block.entries);
            for (at, entry) in block.entries.iter().enumerate() {
                let landing = vrpc.landing(nullifier, *entry, genesis).unwrap();
                assert!(landing.verify(&nullifier, entry));
                assert!(!landing.verify(&sigil(1).nullifier(), entry));
                assert_eq!(landing.inclusion.block.ordinal, n);
                assert_eq!(entry.over(&landing.rest), segment);
                segment = landing.rest;
                assert_eq!(landing.inclusion.record.head, head_at(n));
                if at == 0 {
                    assert_eq!(
                        list::link(&head_at(n - 1), &entry.over(&landing.rest), n),
                        head_at(n)
                    );
                }
            }
            assert_eq!(segment, list::EMPTY);
        }
        let stranger = list::Entry {
            d: [9; 32],
            t: [9; 16],
        };
        assert_eq!(
            vrpc.landing(nullifier, stranger, genesis),
            Err(NoLanding::Absent)
        );
        assert_eq!(
            vrpc.landing(nullifier, blocks[0].entries[0], first),
            Err(NoLanding::Absent)
        );
        assert!(vrpc.landing(nullifier, blocks[1].entries[0], first).is_ok());
        // Retaining two blocks, block 1 has left: after the genesis root
        // nothing is told, after block 1's root the three blocks are kept.
        let mut pruned = self::vrpc(2, 2);
        for (height, sigils) in [
            (1, [mac(1)]),
            (2, [sigil(1)]),
            (3, [mac(4)]),
            (4, [sigil(2)]),
        ] {
            pruned.ingest_block(height, [bundle(&sigils)]);
        }
        let kept = pruned.ledger().lock().unwrap().root_after(2).unwrap();
        assert_eq!(
            pruned.landing(nullifier, blocks[1].entries[0], genesis),
            Err(NoLanding::NotKept)
        );
        assert!(
            pruned
                .landing(nullifier, blocks[1].entries[0], kept)
                .is_ok()
        );
        assert_eq!(
            pruned.landing(nullifier, stranger, kept),
            Err(NoLanding::Absent)
        );
    }

    /// A list response links to the tip's head from the head the client
    /// starts at, and from no other; a sighting response reads each block's
    /// window under the root it names, and survives the wire.
    #[test]
    fn list_and_sighting_responses_verify_against_the_window() {
        let mut vrpc = vrpc(4, 8);
        let key =
            crate::resource::id::PrivateKey(secp256k1::SecretKey::from_slice(&[3; 32]).unwrap());
        let mac = |t: u8| {
            key.sign_account_state(
                &crate::claim::sigil::AccountStateCommitment([1; 32]),
                &LedgerRef::genesis(),
                [t; 16],
            )
        };
        let nullifier = mac(1).nullifier();
        vrpc.ingest_block(1, [bundle(&[mac(1), mac(2)])]);
        vrpc.ingest_block(2, [bundle(&[sigil(1)])]);
        vrpc.ingest_block(3, [bundle(&[mac(3)])]);
        let list = vrpc.list(nullifier, 1).unwrap();
        assert_eq!(list.blocks.len(), 2);
        let list = ListResponse::from_bytes(&list.to_bytes()).unwrap();
        assert!(list.verify(&nullifier, &list::EMPTY));
        assert!(!list.verify(&nullifier, &[1; 32]));
        assert!(!list.verify(&sigil(1).nullifier(), &list::EMPTY));
        let later = vrpc.list(nullifier, 2).unwrap();
        let head = list::extend(&list::EMPTY, &list.blocks[..1]);
        assert!(later.verify(&nullifier, &head));
        assert!(!later.verify(&nullifier, &list::EMPTY));

        let root = vrpc.ledger().lock().unwrap().root();
        let at = |ordinal| {
            let response = vrpc.window_sighting(nullifier, ordinal, root).unwrap();
            SightingResponse::from_bytes(&response.to_bytes())
                .unwrap()
                .verify(&nullifier)
        };
        assert_eq!(at(0), Some((0, Sighting::Absent)));
        assert_eq!(at(1), Some((1, Sighting::Present { head })));
        assert_eq!(at(2), Some((2, Sighting::Present { head })));
        let tip = list::extend(&list::EMPTY, &list.blocks);
        assert_eq!(at(3), Some((3, Sighting::Present { head: tip })));
        assert!(vrpc.window_sighting(nullifier, 4, root).is_none());
    }

    /// The wire bytes of an inclusion response, pinned by length and digest:
    /// a wallet sends and persists it, and nothing else pins it. Most of the
    /// length is the fixed-depth paths (`docs/consensus.md`), whatever the
    /// ledger holds.
    #[test]
    fn the_inclusion_response_encoding_is_pinned() {
        let mut vrpc = vrpc(4, 8);
        vrpc.ingest_block(1, [bundle(&[sigil(1), sigil(2)])]);
        let bytes = vrpc.inclusion(sigil(2).nullifier()).unwrap().to_bytes();
        assert_eq!(
            (
                bytes.len(),
                hex::encode(crate::hash::hash(crate::hash::Untagged, &[&bytes]))
            ),
            (
                2587,
                "97d1046f68ab7f99abef4d0cd631fbd8535679d6fd2c29b852812837e14e19c1".to_string()
            )
        );
    }

    #[test]
    fn serves_verifiable_non_inclusion_over_the_configured_window() {
        let mut vrpc = vrpc(4, 8);
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);

        // An unseen nullifier proves non-inclusion, and the response
        // verifies under its root across a wire round-trip.
        let response = vrpc.non_inclusion(sigil(2).nullifier());
        let wire = NonInclusionResponse::from_bytes(&response.to_bytes()).unwrap();
        assert!(wire.verify(&sigil(2).nullifier()));

        // A nullifier in the window must NOT prove non-inclusion.
        let spent = vrpc.non_inclusion(sigil(1).nullifier());
        assert!(!spent.verify(&sigil(1).nullifier()));

        // A response is worthless re-purposed as an answer for a different
        // nullifier (an untrusted server must not substitute a proof for
        // another nullifier), or under any other root.
        assert!(!response.verify(&sigil(3).nullifier()));
        let mut moved = response.clone();
        moved.root = StateRoot::genesis();
        assert!(!moved.verify(&sigil(2).nullifier()));
    }

    #[test]
    fn serves_range_non_inclusion_and_binds_its_terms() {
        // B = 2, generous retention. Six nullifier-bearing blocks.
        let mut vrpc = vrpc(2, 100);
        for i in 1..=6u128 {
            vrpc.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let fresh = sigil(99).nullifier();
        let empty = StateRoot::genesis();

        // A fresh nullifier's range from the start of history to the tip
        // verifies across a wire round-trip, for the caller's own known
        // window B = 2.
        let response = vrpc.range_non_inclusion(fresh, &empty).unwrap();
        let wire = RangeNonInclusionResponse::from_bytes(&response.to_bytes()).unwrap();
        assert!(wire.verify(&fresh, &empty, 2));

        // It is bound to every term the caller holds: the nullifier, the
        // anchor root (a range served for another anchor fails under this
        // one), and the root; the window B is the caller's own, never
        // read off the wire. The tip is the root's own newest leaf, so a
        // range stopping short fails too.
        assert!(!wire.verify(&sigil(98).nullifier(), &empty, 2));
        assert!(!wire.verify(&fresh, &StateRoot([5u8; 32]), 2));
        let mut moved = wire.clone();
        moved.root = empty;
        assert!(!moved.verify(&fresh, &empty, 2));
        let mut short = wire.clone();
        short.range.tiles.pop();
        assert!(!short.verify(&fresh, &empty, 2));

        // A nullifier spent within the range does not get a valid range proof.
        let spent = sigil(3).nullifier();
        let spent_range = vrpc.range_non_inclusion(spent, &empty).unwrap();
        assert!(!spent_range.verify(&spent, &empty, 2));
    }

    #[test]
    fn range_non_inclusion_falls_back_to_the_archive_beyond_retention() {
        use crate::archive::Archive;

        // A vRPC (B = 2, retention B' = 4) and an archive ingest the same
        // blocks, so a client can use either.
        let mut vrpc = vrpc(2, 4);
        let mut archive = Archive::new_for_testing(2);
        for i in 1..=10u128 {
            vrpc.ingest_block(i as u32, [bundle(&[sigil(i)])]);
            archive.ingest_block(i as u32, [bundle(&[sigil(i)])]);
        }
        let fresh = sigil(99).nullifier();
        let empty = StateRoot::genesis();

        // The anchor is older than the vRPC retains, so the vRPC cannot tile it…
        assert!(vrpc.range_non_inclusion(fresh, &empty).is_none());
        // …but the archive tiles the whole gap, under the same root.
        let response = archive.range_non_inclusion(fresh, &empty).unwrap();
        assert!(response.verify(&fresh, &empty, 2));
        assert_eq!(response.root, vrpc.non_inclusion(fresh).root);
    }

    #[test]
    fn serves_verifiable_inclusion_for_spent_nullifiers() {
        let mut vrpc = vrpc(2, 4);
        // Unspent: nothing to prove.
        assert!(vrpc.inclusion(sigil(1).nullifier()).is_none());

        // Spent: the response verifies across a wire round-trip.
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);
        let response = vrpc.inclusion(sigil(1).nullifier()).unwrap();
        let wire = InclusionResponse::from_bytes(&response.to_bytes()).unwrap();
        assert!(wire.verify(&sigil(1).nullifier()));

        // Expiring out of the B=2 window changes nothing: the retained
        // blocks still hold the record, so inclusion serves through B'.
        vrpc.ingest_block(2, [bundle(&[sigil(2)])]);
        vrpc.ingest_block(3, [bundle(&[sigil(3)])]);
        let later = vrpc.inclusion(sigil(1).nullifier()).unwrap();
        assert!(later.verify(&sigil(1).nullifier()));
        // However far the tip has moved, the proof is served under the root
        // the ledger had right after the sigil's block — the block is that
        // root's newest leaf — and the same proof under the tip root fails.
        assert_eq!(later.root, wire.root);
        let mut at_tip = later.clone();
        at_tip.root = vrpc.non_inclusion(Nullifier::RESERVED).root;
        assert_ne!(at_tip.root, wire.root);
        assert!(!at_tip.verify(&sigil(1).nullifier()));

        // Past retention B' = 4 the record is gone: the caller falls back
        // to an archive.
        vrpc.ingest_block(4, [bundle(&[sigil(4)])]);
        vrpc.ingest_block(5, [bundle(&[sigil(5)])]);
        assert!(vrpc.inclusion(sigil(1).nullifier()).is_none());
    }

    #[test]
    fn full_vrpc_serves_window_and_history_from_one_ledger() {
        use crate::archive::ArchiveApi;

        let mut vrpc: FullVrpc = FullVrpc::new_for_testing(VrpcConfig {
            uniqueness_window: 2,
            max_anchor_age: crate::parameters::MAX_ANCHOR_AGE,
            retention: 4,
        });
        let nullifier = sigil(1).nullifier();

        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);

        // Window side: spent, so no non-inclusion, and inclusion serves.
        assert!(!vrpc.non_inclusion(nullifier).verify(&nullifier));
        assert!(vrpc.inclusion(nullifier).unwrap().verify(&nullifier));
        // History side (the history tree, via the archive API) — same ledger, same ingest.
        assert!(
            ArchiveApi::inclusion(&vrpc, nullifier)
                .unwrap()
                .verify(&nullifier)
        );

        // Two more blocks expire the spend from the B=2 window: the window
        // truthfully forgets it (non-inclusion verifies), while the retained
        // blocks keep serving its inclusion.
        vrpc.ingest_block(2, [bundle(&[sigil(2)])]);
        vrpc.ingest_block(3, [bundle(&[sigil(3)])]);
        assert!(vrpc.non_inclusion(nullifier).verify(&nullifier));
        assert!(vrpc.inclusion(nullifier).unwrap().verify(&nullifier));

        // Past retention B' = 4 the vRPC's reach ends; the SAME service
        // still proves the full history through its sigil log.
        vrpc.ingest_block(4, [bundle(&[sigil(4)])]);
        vrpc.ingest_block(5, [bundle(&[sigil(5)])]);
        assert!(vrpc.inclusion(nullifier).is_none());
        assert!(
            ArchiveApi::inclusion(&vrpc, nullifier)
                .unwrap()
                .verify(&nullifier)
        );
    }
}
