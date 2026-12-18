//! The ledger: consumes DA blocks, validates sigils, and maintains the
//! consensus accumulator. A *full node* is a service that runs one of these.
//!
//! The one accumulator is the **history tree** ([`WindowState`]): one leaf per
//! nullifier-bearing block, committing that block's height, its post-block
//! window root, and the root of its per-block sigil tree
//! ([`history_leaf`]). It therefore transitively commits to every accepted
//! sigil *and* every historical window root, and [`StateRoot`] — what the
//! validator signs — is its root bound to its leaf count,
//! `H_LEDGER(root ‖ N)`; the pair itself is a [`LedgerRef`], what a proven
//! object names a ledger by. Every shape maintains it; ledgers
//! differ only in their [`SigilStore`], so sigil inclusion proofs are a
//! compile-time capability rather than a runtime `Option`:
//!
//! - [`Pruned`]: no sigil records (the pruned / vRPC shape). Serves window,
//!   historical, and range queries.
//! - [`Archival`]: the block-structured sigil log behind the history leaves —
//!   a full node / validator, and (with unbounded retention) an archive. Adds
//!   [`Ledger::prove_nullifier_inclusion`].
//!
//! # Consensus rules applied per block
//!
//! For each publication in a DA block, [`Ledger::ingest_block`]:
//!
//! 1. parses the payload as a bundle of wire-encoded
//!    [`Sigil`](crate::claim::sigil::Sigil)s (malformed payloads are rejected
//!    whole),
//! 2. checks the sigil signature,
//! 3. accepts every distinct pair `(d, t)` under a nullifier and suppresses
//!    an exact repeat of one accepted in blocks `(n − B, n]`, earlier in the
//!    block included; the MAC is not checked
//!    (`docs/shielded-csv-sigil-mac.md` §4, [`Ledger::is_repeat`]),
//! 4. appends accepted sigils to the accumulators, and
//! 5. if the block accepted at least one sigil, links each nullifier's
//!    entries in it onto that nullifier's list ([`state::block_heads`]) and
//!    rebuilds the window over the last `B` blocks
//!    ([`LedgerConfig::consensus`]): a nullifier with no entry in them
//!    leaves it, and its next entry starts from the empty head.
//!
//! The window counts nullifier-bearing blocks, not heights: blocks without
//! accepted nullifiers never occupy (or expire) a window slot, so DA heights
//! may gap freely — the scanner only reports blocks carrying publications —
//! and quiet periods never leave the window stale.

pub mod accumulator;
pub mod batch;
mod block_log;
pub mod serving;
pub mod sigil_log;
mod snapshots;
pub mod state;
mod store;
pub mod tree;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::claim::deposit::GenesisDeposit;
use crate::claim::sigil::Nullifier;
use crate::claim::sigil::PublisherId;
use crate::claim::sigil::Sigil;
use crate::claim::sigil::list::{self, Entry, ListBlock, Tag};
use crate::claim::sigil::{
    AnchorRoots, Bundle, PublishedSigil, decode_bundle, publication_order, strictly_ordered,
};
use crate::hash::Digest;
use crate::ledger::accumulator::{
    Accumulator, AppendOnlyAccumulator, BlockSigils, History, HistoryExtension, HistoryOpening,
    InclusionAccumulator, NonInclusionAccumulator, Sighting, SigilOpening, Window, WindowSighting,
};
use crate::ledger::batch::{Batch, CarriedBlock, L2Block};
use crate::ledger::block_log::{BlockLog, BlockLogCheckpoint};
use crate::ledger::sigil_log::SigilRecord;
use crate::ledger::snapshots::{ProofContext, SnapshotCache, SnapshotStore};
use crate::parameters::{Consensus, InvalidWindowBounds, MAX_ANCHOR_AGE, NetworkId, Sequencing};
use crate::resource::id::PublicKey;
use crate::validator::{DutyError, ValidatorKey};
use crate::xmss;

pub use crate::ledger::state::{Archival, Pruned, SigilCheckpoint, SigilStore, WindowState};

#[derive(Debug, Clone, Copy)]
pub struct LedgerConfig {
    /// The consensus this ledger runs; every node runs the same one.
    ///
    /// Its uniqueness window `B`: a sigil's pair `(d, t)` is admitted into
    /// nullifier-bearing block `n` only if its nullifier has not had it in
    /// blocks `(n − B, n]`, and a nullifier with no entry in them leaves the
    /// window (`docs/shielded-csv-sigil-mac.md` §4). Blocks without accepted
    /// sigils do not occupy a window slot. The window always expires after `B` blocks, so all
    /// nodes agree on the window root. Whether the ledger keeps sigil records is
    /// chosen at the type level by its [`SigilStore`] parameter; the
    /// accumulators `B` governs are maintained by every shape.
    ///
    /// Its maximum anchor age `A`: a sigil is accepted only if its anchor is
    /// among the last `A` roots of this history. The constructors default it
    /// to [`MAX_ANCHOR_AGE`].
    pub consensus: Consensus,
    /// The DA txid marker the node scans for (hex, as configured), opaque
    /// here. Nodes scanning different markers see different transactions and
    /// diverge, so like the consensus it is part of a data directory's
    /// identity; the constructors leave it empty.
    pub marker: &'static str,
    /// Use the unbound identity shared by in-process test fixtures.
    pub unbound_for_testing: bool,
    /// Explicit first DA height to replay, inclusive. `Some(0)` replays from
    /// DA genesis; `None` lets a fresh node seed its cursor at the current tip.
    /// Nodes replaying a network's history must agree on its starting height.
    /// The setting is immutable for a data directory, including the distinction
    /// between `None` and `Some(0)`; changing it requires a fresh directory.
    /// The constructors default to `None`.
    pub scan_start_height: Option<u32>,
    /// How many nullifier-bearing block entries to *retain* (`>= B`).
    /// Retention does not affect consensus: entries past `B` are already
    /// expired from the window, but keeping them lets the node rebuild the
    /// window as of a recent historical block and serve non-inclusion
    /// proofs against historical roots (what a vRPC does over `B'`).
    pub retention: u32,
    /// Whether a disk-backed ledger persists grid window snapshots (see
    /// `SnapshotStore`) — an *archive* capability: the store grows without
    /// bound and lets grid tiles be served over any gap. `false` (the
    /// default) keeps a vRPC's serving reach bounded by `retention`
    /// and its disk footprint bounded by the retained block log.
    pub persist_snapshots: bool,
    /// Under L1 sequencing, the one publisher whose bundles count, in the
    /// permissioned iteration; a bundle signed by any other key is rejected
    /// whole. `None` accepts every validly signed bundle, which only tests
    /// rely on. Ignored under [`Sequencing::Validator`], where the publisher
    /// is the validator ([`Self::pinned_publisher`]).
    pub publisher: Option<PublicKey>,
    /// The validator's service key, under [`Sequencing::Validator`]: what a
    /// carried block's signature verifies under, what a ledger that
    /// sequences blocks itself signs with, and whose service ID the ledger
    /// leaves attribute every sigil to. Unused under L1 sequencing.
    pub validator: Option<xmss::PublicKey>,
    /// The network's genesis deposit, if it has one: the deposit sigil that
    /// leads block 1 ([`Ledger::block_one_deposit`]). Consensus
    /// configuration outside the network identity ([`GenesisDeposit`]);
    /// every node of a network configures the same one.
    pub genesis_deposit: Option<GenesisDeposit>,
}

impl LedgerConfig {
    /// A consensus-only config: retain exactly the window. `A` is the
    /// default [`MAX_ANCHOR_AGE`]; for a window below it, set `consensus` to
    /// a pair that passes [`Consensus::check_bounds`] before building a ledger.
    ///
    /// # Panics
    /// If `uniqueness_window == 0` (a degenerate window; the window expiry and range
    /// arithmetic assume `B >= 1`).
    pub const fn new(uniqueness_window: u32) -> Self {
        assert!(uniqueness_window >= 1, "consensus window B must be >= 1");
        Self {
            consensus: Consensus::new(MAX_ANCHOR_AGE, uniqueness_window),
            marker: "",
            unbound_for_testing: true,
            scan_start_height: None,
            retention: uniqueness_window,
            persist_snapshots: false,
            publisher: None,
            validator: None,
            genesis_deposit: None,
        }
    }

    /// Retain `retention` (clamped to at least the window) of history
    /// beyond consensus, for serving historical non-inclusion proofs.
    ///
    /// # Panics
    /// If `uniqueness_window == 0` (see [`LedgerConfig::new`]).
    pub fn with_retention(uniqueness_window: u32, retention: u32) -> Self {
        assert!(uniqueness_window >= 1, "consensus window B must be >= 1");
        Self {
            consensus: Consensus::new(MAX_ANCHOR_AGE, uniqueness_window),
            marker: "",
            unbound_for_testing: true,
            scan_start_height: None,
            retention: retention.max(uniqueness_window),
            persist_snapshots: false,
            publisher: None,
            validator: None,
            genesis_deposit: None,
        }
    }

    /// Retain *all* history (an archive: every history checkpoint and
    /// window entry is kept, so non-inclusion is provable over any gap), and —
    /// when disk-backed — persist grid window snapshots so historical/range
    /// tiles are served without O(B) rebuilds. The window deque grows without
    /// bound — demo-grade; a production archive would page it to disk.
    pub fn unbounded_retention(uniqueness_window: u32) -> Self {
        Self {
            persist_snapshots: true,
            ..Self::with_retention(uniqueness_window, u32::MAX)
        }
    }

    /// The publisher this ledger attributes its sigils to: the pinned
    /// [`Self::publisher`] under L1 sequencing, and the pinned validator
    /// under validator sequencing, where the validator is the publisher.
    pub fn pinned_publisher(&self) -> Option<PublisherId> {
        match self.consensus.sequencing {
            Sequencing::L1 => self.publisher.map(PublisherId::from),
            Sequencing::Validator => self.validator.as_ref().map(PublisherId::from),
        }
    }

    /// Derive the network identity from the consensus, DA marker and pinned
    /// keys. In-process fixtures can use the unbound identity.
    pub fn network(&self) -> NetworkId {
        if self.unbound_for_testing {
            NetworkId::unbound()
        } else {
            NetworkId::derive(
                &self.consensus,
                self.marker,
                self.publisher.as_ref(),
                self.validator.as_ref(),
            )
        }
    }

    /// Require `1 <= A <= B <= retention`: the consensus pair's bounds
    /// ([`Consensus::check_bounds`]) and a retention covering the window,
    /// since expiry reads each block leaving the window back from the
    /// retained blocks. Retention is local to a node, not consensus.
    pub fn check_bounds(&self) -> Result<(), InvalidLedgerBounds> {
        self.consensus
            .check_bounds()
            .map_err(InvalidLedgerBounds::Window)?;
        if self.retention < self.consensus.uniqueness_window {
            return Err(InvalidLedgerBounds::Retention {
                retention: self.retention,
                uniqueness_window: self.consensus.uniqueness_window,
            });
        }
        Ok(())
    }
}

/// A [`LedgerConfig`] outside `1 <= A <= B <= retention`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidLedgerBounds {
    /// The consensus pair is outside `1 <= A <= B`.
    Window(InvalidWindowBounds),
    /// The retention is below the uniqueness window.
    Retention {
        retention: u32,
        uniqueness_window: u32,
    },
}

impl std::fmt::Display for InvalidLedgerBounds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Window(error) => error.fmt(f),
            Self::Retention {
                retention,
                uniqueness_window,
            } => write!(
                f,
                "retention {retention} is below the uniqueness window {uniqueness_window}: a \
                 ledger reads each block leaving the window back from the retained blocks"
            ),
        }
    }
}

impl std::error::Error for InvalidLedgerBounds {}

/// Commitment to a node's ledger state: the history tree's root bound to its
/// leaf count, `H_LEDGER(root ‖ N)` ([`bound_root`](tree::bound_root)), whose
/// leaves commit each nullifier-bearing block's height, window root, and
/// sigil-tree root ([`history_leaf`]). Every node shape maintains the same
/// history tree and signs an identical `StateRoot` over the same history.
/// Append-only, so any older root is provably a prefix of it
/// ([`HistoryExtension`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateRoot(pub Digest);

impl StateRoot {
    /// The all-zero digest, which is no ledger's root: every history starts
    /// at its network's [`Self::genesis_of`], and a history root is a SHA3
    /// digest. It marks a [`Coin`](crate::claim::coin::Coin) not yet timed.
    pub fn empty() -> Self {
        Self(crate::hash::ZERO_DIGEST)
    }

    /// The root `network`'s ledger starts from: the history tree holding only
    /// its genesis leaf ([`genesis_leaf`]). A constant of the network, so a
    /// wallet configured for it binds the root offline and is anchored in
    /// that network's history from birth: every later root proves itself an
    /// append-only extension of this one, and no other network has it.
    pub fn genesis_of(network: &NetworkId) -> Self {
        Self::of(&LedgerRef::genesis_of(network))
    }

    /// The genesis root of the unbound identity ([`NetworkId::unbound`]):
    /// where unbound test ledgers start.
    #[cfg(any(test, feature = "testing"))]
    pub fn genesis() -> Self {
        Self::of(&LedgerRef::genesis())
    }

    /// The signed form of the ledger `at` names.
    pub fn of(at: &LedgerRef) -> Self {
        Self(tree::bound_root(&at.root, at.n))
    }

    /// The 32-byte root digest — e.g. a sigil's anchor (see
    /// [`crate::claim::sigil::Sigil::anchor`]) or the accumulator an account
    /// ID binds.
    pub fn digest(&self) -> Digest {
        self.0
    }
}

/// A ledger as a proven object holds it: the history tree's raw root and its
/// leaf count `N`, the block at `N − 1` its newest. Its signed form is
/// [`StateRoot::of`] it; a ledger opens one of its own roots to the pair
/// ([`Ledger::ledger_ref_of`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LedgerRef {
    /// The history tree's root.
    pub root: Digest,
    /// Its leaf count.
    pub n: u64,
}

impl LedgerRef {
    /// The ledger of [`StateRoot::genesis_of`] `network`.
    pub fn genesis_of(network: &NetworkId) -> Self {
        let mut history = History::default();
        history.append(genesis_leaf(network));
        let (root, n) = history.reference_at(1).expect("one leaf");
        Self { root, n }
    }

    /// The ledger of [`StateRoot::genesis`].
    #[cfg(any(test, feature = "testing"))]
    pub fn genesis() -> Self {
        static GENESIS: std::sync::OnceLock<LedgerRef> = std::sync::OnceLock::new();
        *GENESIS.get_or_init(|| Self::genesis_of(&NetworkId::unbound()))
    }
}

/// Per-block ingestion summary.
#[derive(Debug)]
pub struct BlockOutcome {
    pub height: u32,
    /// Sigils accepted and appended to the accumulators.
    pub accepted: usize,
    /// Sigils rejected (bad signature, repeated pair) plus malformed or
    /// unverifiable-bundle payloads (counted once each).
    pub rejected: usize,
    /// The distinct publishers whose bundles contributed an accepted sigil, in
    /// first-seen order — cryptographically attributed, since every bundle's
    /// signature was checked under the key it names.
    pub publishers: Vec<PublisherId>,
    pub root: StateRoot,
}

/// The history leaf for one nullifier-bearing block, the proven record
///
/// ```text
/// leaf = H_BLOCK(smt_root ‖ sigil_root ‖ height as u64)   // bytes 0–31, 32–63, 64–71
/// ```
///
/// (`docs/morps.md` §3).
///
/// `height` names the block, `smt_root` is the window after it (what
/// historical non-inclusion verifies against), and `sigil_root` is the root of
/// the block's sigil tree ([`BlockSigils`]) — so the one leaf commits both the
/// block's window state and every sigil it accepted. **This preimage and its
/// ordering are consensus format.**
///
/// `height` is the block's own (nullifier-bearing) height: blocks without
/// accepted sigils leave no leaf, so it can lag the last ingested DA height.
pub fn history_leaf(height: u32, smt_root: &Digest, sigil_root: &Digest) -> Digest {
    crate::hash::hash(
        crate::hash::kind::BLOCK,
        &[smt_root, sigil_root, &u64::from(height).to_le_bytes()],
    )
}

/// The history tree's first leaf, at ordinal 0: a synthetic block at height
/// 0 with the empty window and no sigils, whose sigil-root field holds the
/// network's identity instead,
///
/// ```text
/// genesis_leaf = history_leaf(0, empty window root, network)
/// ```
///
/// It gives every root a newest leaf and every account a real block to
/// anchor at, so no proof ever has an empty root to verify under. And since
/// every later root commits to this leaf, it makes each root, each account
/// identity bound to one and each proof under one particular to the network:
/// two networks have no root in common. The leaf stays an ordinary history
/// leaf, opened by an ordinary [`BlockCommitment`]; no block's sigil root
/// can equal the identity, the two being hashes under different tags.
/// **Consensus format.**
pub fn genesis_leaf(network: &NetworkId) -> Digest {
    history_leaf(0, &Window::default().get_root(), &network.0)
}

/// One nullifier-bearing block's history leaf, opened for a verifier: the
/// leaf's preimage plus the history-tree path binding it at `ordinal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockCommitment {
    /// The block's DA height; 0 for the genesis block.
    pub height: u32,
    /// The block's 0-based leaf index in the history tree — its position among
    /// all nullifier-bearing blocks, bound by `history_proof` (see
    /// [`InclusionAccumulator::verify_inclusion_at`]).
    pub ordinal: u64,
    /// The window root after this block (post-apply, post-expiry).
    pub smt_root: Digest,
    /// The root of the block's sigil tree ([`BlockSigils`]). The genesis
    /// block has no sigils, and this field of it is the network's identity
    /// ([`genesis_leaf`]).
    pub sigil_root: Digest,
    /// Inclusion of the history leaf at `ordinal`.
    pub history_proof: HistoryOpening,
}

impl BlockCommitment {
    /// The history leaf this opens.
    pub fn leaf(&self) -> Digest {
        history_leaf(self.height, &self.smt_root, &self.sigil_root)
    }

    /// Verify the leaf sits at `ordinal` under the signed `history_root`.
    pub fn verify(&self, history_root: &Digest) -> bool {
        History::verify_inclusion_at(
            history_root,
            &self.leaf(),
            self.ordinal,
            &self.history_proof,
        )
    }

    /// Verify, additionally requiring this block to be the **newest** history
    /// leaf under `history_root` — what binds a current-window statement to
    /// the signed root's present, so a stale snapshot cannot pose as current.
    pub fn newest(&self, history_root: &Digest) -> bool {
        History::verify_tip_inclusion(
            history_root,
            &self.leaf(),
            self.ordinal,
            &self.history_proof,
        )
    }

    /// The ledger this block is the newest of, read off its opening under
    /// any later one ([`tree::Path::newest`]): where an Exclude step whose
    /// last tile is this block moves the anchor.
    ///
    /// Use [`Self::verify`] or [`Self::newest`] to authenticate the opening
    /// under its history root before deriving the ledger.
    pub fn ledger(&self) -> LedgerRef {
        LedgerRef {
            root: self.history_proof.path.newest().root(&self.leaf()),
            n: self.ordinal + 1,
        }
    }
}

/// A sigil's inclusion in the ledger: its record, the record's path in its
/// block's sigil tree and the block's commitment at its history ordinal — so
/// it attests *which transition* landed, *who submitted it*, and *in which
/// block*. It names no root: what it verifies under is its holder's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SigilInclusion {
    /// The block-tree leaf's preimage.
    pub record: SigilRecord,
    /// Path from the record's leaf to `block.sigil_root`.
    pub block_proof: SigilOpening,
    /// The accepting block, authenticated at its history ordinal.
    pub block: BlockCommitment,
}

impl SigilInclusion {
    /// Whether this proves `nullifier` was accepted in the newest block of
    /// `root`. Hash-only. The block-tree path is checked against the leaf
    /// recomputed from the whole record, so a genuine path cannot be paired
    /// with a different commitment, anchor, tag, head or publisher; the
    /// block's history leaf is checked as the newest leaf at its claimed
    /// ordinal, so the block cannot be relocated in history or the proof
    /// served under a later root.
    pub fn verify(&self, root: &StateRoot, nullifier: &Nullifier) -> bool {
        &self.record.nullifier == nullifier && self.opens(root)
    }

    /// Whether the record's leaf is in the newest block of `root`: what
    /// [`Self::verify`] checks beside the nullifier.
    pub fn opens(&self, root: &StateRoot) -> bool {
        BlockSigils::verify_inclusion(
            &self.block.sigil_root,
            &self.record.inclusion_leaf(),
            &self.block_proof,
        ) && self.block.newest(&root.digest())
    }

    /// Whether the accepted transition is `sigil`'s: the same key,
    /// commitment, anchor and tag, so the same pair `(d, t)`. No signature
    /// is read.
    pub fn matches_published(&self, sigil: &PublishedSigil) -> bool {
        self.record.nullifier == sigil.nullifier()
            && self.record.commitment == sigil.msg
            && self.record.anchor.n == sigil.anchor
            && self.record.t == sigil.t
    }
}

/// Why a ledger shows no landing of a pair ([`Ledger::landing`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoLanding {
    /// No block from the start that this ledger holds accepted it: it has
    /// not landed, or not yet as far as this ledger reaches.
    Absent,
    /// A block from the start has left this ledger: one that keeps it may
    /// show the pair there.
    NotKept,
}

/// Parse a DA payload as a publisher-signed [`Bundle`]. A payload is rejected
/// **whole** — as one unit, exactly like an undecodable one — if it is
/// malformed (bad encoding, trailing bytes), carries no sigils, its
/// signature or account aggregate does not verify, the latter over the
/// roots `roots` has at its sigils' counts, under the publisher key it
/// names, or that key is not the pinned `publisher` (when one is pinned). A
/// sigil anchored at a count `roots` has no root at fails the aggregate.
///
/// The DA layer is open, so anyone can write a bundle to it; pinning the
/// permissioned publisher is what keeps everyone else's bundles from landing
/// sigils or advancing the ledger.
fn parse_bundle(
    data: &[u8],
    publisher: Option<&PublicKey>,
    roots: &impl AnchorRoots,
) -> Option<Bundle> {
    let bundle = decode_bundle(data)?;
    (publisher.is_none_or(|key| *key == bundle.publisher) && bundle.verify(roots)).then_some(bundle)
}

/// A scanned DA block: its height and hash. The newest is the scan cursor;
/// the last [`SCAN_TRAIL_LEN`] form the scan trail a reorganisation is
/// detected and located against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub height: u32,
    pub block_hash: [u8; 32],
}

/// How many scanned DA blocks the scan trail keeps: the deepest DA
/// reorganisation a node repairs on its own. The ledger never rolls back, so
/// a repair only rescans from the fork point.
pub const SCAN_TRAIL_LEN: usize = 25;

/// Basename of the bincode sidecar holding a node's cursor and checkpoints.
/// The history tree, the sigil log, and the retained blocks live in their own files
/// (see [`History`] and `BlockLog`).
const SIDECAR_FILE: &str = "state.bin";

/// The sidecar's on-disk format version. [`Sidecar::load`] refuses any other
/// value, so a data directory written by an incompatible version fails with a
/// clear error instead of a decode artifact. Format 25 keys the window, the
/// sigil log and the grid snapshots by nullifier digest, and records the
/// genesis deposit. Format 26 records a consensus that names its proof
/// system. Format 27 keeps each sigil's tag and each block's list heads.
/// Format 28 records the 49-byte validator key and the 32-byte publisher ID.
/// Format 29 keeps each sigil record's head in place of its nonce.
/// Format 30 keeps each block's body digest in its history opening.
/// Format 31 keeps each sigil's tag in 16 bytes.
const SIDECAR_FORMAT: u32 = 31;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ReplayPoint {
    from_height: u32,
    /// Kept separately from the short scan trail, which may age past it.
    predecessor: Option<Cursor>,
}

/// The old live chain stays independently authenticated while the scan cursor
/// visits an older deferred source. Its bounded trail detects forks crossed by
/// replay; the source predecessor supplies a conservative earlier fork point.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReplayChain {
    trail: VecDeque<Cursor>,
    predecessor: Option<Cursor>,
    context: VecDeque<Cursor>,
}

/// Bytes of one history opening: `height_le32 ‖ smt_root ‖ sigil_root ‖
/// body`, `body` the [`SigilRecord::block_digest`] of the block's records;
/// zero for genesis.
const OPENING_BYTES: usize = 100;

enum LeafOpenings {
    Memory(Vec<[u8; OPENING_BYTES]>),
    Disk(store::FileStore<OPENING_BYTES>),
}
impl LeafOpenings {
    fn append(&mut self, height: u32, smt: Digest, sigils: Digest, body: Digest) {
        let mut bytes = [0; OPENING_BYTES];
        bytes[..4].copy_from_slice(&height.to_le_bytes());
        bytes[4..36].copy_from_slice(&smt);
        bytes[36..68].copy_from_slice(&sigils);
        bytes[68..].copy_from_slice(&body);
        match self {
            Self::Memory(items) => items.push(bytes),
            Self::Disk(file) => file
                .write_at(file.count(), &[bytes])
                .expect("persist history opening"),
        }
    }
    fn record(&self, ordinal: u64) -> Option<[u8; OPENING_BYTES]> {
        match self {
            Self::Memory(items) => items.get(usize::try_from(ordinal).ok()?).copied(),
            Self::Disk(file) => file.read_at(ordinal).ok()?,
        }
    }
    fn get(&self, ordinal: u64) -> Option<(u32, Digest, Digest)> {
        let bytes = self.record(ordinal)?;
        Some((
            u32::from_le_bytes(bytes[..4].try_into().ok()?),
            bytes[4..36].try_into().ok()?,
            bytes[36..68].try_into().ok()?,
        ))
    }
    /// The body digest of the block at `ordinal`, as it was applied.
    fn body(&self, ordinal: u64) -> Option<Digest> {
        self.record(ordinal)?[68..].try_into().ok()
    }
}

/// One retained nullifier-bearing block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BlockEntry {
    height: u32,
    /// The block's sigil-tree root (a [`history_leaf`] component).
    sigil_root: Digest,
    /// The post-block window root (the other [`history_leaf`] component),
    /// so a retained block can open its history leaf when served.
    smt_root: Digest,
    /// The block's accepted sigils, in tree-leaf order. Retention of the full
    /// records is what lets any shape serve inclusion proofs within `B'`.
    records: Vec<SigilRecord>,
    /// The list heads the block left ([`state::block_heads`]): with the
    /// records, what rebuilds a window that ends in retained blocks.
    heads: Vec<(Nullifier, Digest)>,
}

impl BlockEntry {
    /// The block as [`state::window_entries`] reads it.
    fn window_part(&self) -> (&[SigilRecord], &[(Nullifier, Digest)]) {
        (&self.records, &self.heads)
    }
}

/// Which retained blocks hold each nullifier: its history ordinals, oldest
/// first (a nullifier may be spent again once its last occurrence leaves the
/// window, and retention reaches further back than the window). It makes
/// looking a nullifier up in the retained blocks cost one hash lookup, hit
/// or miss, where reading every retained record would hold the ledger for
/// as long as retention is deep. Derived from the retained blocks and kept
/// in memory only: built when a ledger opens, never written. Only a ledger
/// without a sigil log keeps one: a log already indexes every nullifier it
/// holds, the retained ones among them, and an archive retains its whole
/// history, so a second index there would double that memory for nothing.
#[derive(Default)]
struct RetainedIndex(HashMap<Nullifier, Vec<u64>>);

impl RetainedIndex {
    /// The index of `blocks`, the first of them at history ordinal `first`.
    fn of(blocks: &VecDeque<BlockEntry>, first: u64) -> Self {
        let mut index = Self::default();
        for (ordinal, entry) in (first..).zip(blocks) {
            index.retain(ordinal, &entry.records);
        }
        index
    }

    /// Record the block at `ordinal`, newer than every block recorded.
    fn retain(&mut self, ordinal: u64, records: &[SigilRecord]) {
        for record in records {
            let ordinals = self.0.entry(record.nullifier).or_default();
            if ordinals.last() != Some(&ordinal) {
                ordinals.push(ordinal);
            }
        }
    }

    /// Forget the block at `ordinal`, the oldest recorded.
    fn release(&mut self, ordinal: u64, records: &[SigilRecord]) {
        for record in records {
            if let Some(ordinals) = self.0.get_mut(&record.nullifier) {
                if ordinals.first() == Some(&ordinal) {
                    ordinals.remove(0);
                }
                if ordinals.is_empty() {
                    self.0.remove(&record.nullifier);
                }
            }
        }
    }

    /// The first retained block at or after ordinal `start` that holds
    /// `nullifier`.
    fn first_from(&self, nullifier: &Nullifier, start: u64) -> Option<u64> {
        let ordinals = self.0.get(nullifier)?;
        let at = ordinals.partition_point(|ordinal| *ordinal < start);
        ordinals.get(at).copied()
    }
}

/// Where each nullifier of the window sits in its blocks: the history
/// ordinal of each block and the index of each of its records there,
/// oldest first. Admission and [`Ledger::is_repeat`] read a nullifier's own
/// records through it, not every record of the window. Derived from the
/// window's blocks and kept in memory only: built when a ledger opens,
/// entered as a block is appended and left as it leaves the window.
#[derive(Default)]
struct LiveIndex(HashMap<Nullifier, Vec<(u64, usize)>>);

impl LiveIndex {
    /// The index of `blocks`, the first of them at history ordinal `first`.
    fn of<'a>(blocks: impl IntoIterator<Item = &'a BlockEntry>, first: u64) -> Self {
        let mut index = Self::default();
        for (ordinal, entry) in (first..).zip(blocks) {
            index.enter(ordinal, &entry.records);
        }
        index
    }

    /// Record the block at `ordinal`, newer than every block recorded.
    fn enter(&mut self, ordinal: u64, records: &[SigilRecord]) {
        for (at, record) in records.iter().enumerate() {
            self.0
                .entry(record.nullifier)
                .or_default()
                .push((ordinal, at));
        }
    }

    /// Forget the block at `ordinal`, the oldest recorded.
    fn leave(&mut self, ordinal: u64, records: &[SigilRecord]) {
        for record in records {
            let places = self
                .0
                .get_mut(&record.nullifier)
                .expect("an entered record");
            debug_assert_eq!(places.first().map(|(at, _)| *at), Some(ordinal));
            places.remove(0);
            if places.is_empty() {
                self.0.remove(&record.nullifier);
            }
        }
    }
}

/// On-disk checkpoint of the state outside the append-only files: the scan
/// cursor, and how far to keep each of those files on reopen.
#[derive(Serialize, Deserialize)]
struct Sidecar {
    /// Always [`SIDECAR_FORMAT`]; first field so version checking never
    /// depends on the rest of the layout.
    format: u32,
    /// The retained blocks' crash-consistency checkpoint (see [`BlockLog`]),
    /// from which the window is rebuilt.
    block_log: BlockLogCheckpoint,
    last_height: Option<u32>,
    trail: VecDeque<Cursor>,
    /// The sigil store's crash-consistency checkpoint (see
    /// [`SigilCheckpoint`]). Living in the sidecar keeps it atomic with the
    /// cursor: a crash between an append and a checkpoint reopens at the old
    /// log state *and* the old cursor, so re-ingesting the block cannot
    /// double-append. `None` only in a freshly defaulted (never saved) sidecar.
    sigils: Option<SigilCheckpoint>,
    /// Same crash-consistency checkpoint for the history tree.
    history_counts: Option<(u64, u64)>,
    /// The consensus this checkpoint was written under. The window deque and
    /// the recorded history leaves are only meaningful for that `B`, and `A`
    /// and the version decided which sigils were accepted; reopening under
    /// another would silently diverge from consensus, so [`Ledger::open`]
    /// rejects a mismatch. `None` only in a freshly defaulted (never saved)
    /// sidecar.
    consensus: Option<Consensus>,
    /// The DA marker this checkpoint was written under
    /// ([`LedgerConfig::marker`]); [`Ledger::open`] rejects a mismatch.
    /// Meaningful only once `consensus` is set.
    marker: String,
    /// The identity of the network this checkpoint was written under
    /// ([`LedgerConfig::network`]): its genesis leaf is the history's first,
    /// so [`Ledger::open`] rejects a mismatch. `None` only in a freshly
    /// defaulted (never saved) sidecar.
    network: Option<NetworkId>,
    /// The immutable DA bootstrap policy, saved even before the first scanned
    /// block. `None` seeds a fresh node at the tip; the saved scan cursor then
    /// determines its restart position. `Some(height)` requests historical
    /// replay from that height, including genesis at `Some(0)`.
    scan_start_height: Option<u32>,
    /// The pinned publisher this checkpoint was written under
    /// ([`LedgerConfig::publisher`]). It decides which bundles count, so a
    /// history built under one publisher reopened under another would keep
    /// blocks the configured one would never accept; [`Ledger::open`] rejects
    /// a mismatch. Meaningful only once `consensus` is set.
    publisher: Option<PublisherId>,
    /// The pinned validator this checkpoint was written under
    /// ([`LedgerConfig::validator`]); [`Ledger::open`] rejects a mismatch.
    validator: Option<xmss::PublicKey>,
    /// The genesis deposit this checkpoint was written under
    /// ([`LedgerConfig::genesis_deposit`]); [`Ledger::open`] rejects a
    /// mismatch.
    genesis_deposit: Option<GenesisDeposit>,
    deferred_from: Option<ReplayPoint>,
    replay_start: Option<ReplayPoint>,
    replay_until: Option<u32>,
    replay_chain: Option<ReplayChain>,
}

impl Default for Sidecar {
    fn default() -> Self {
        Self {
            format: SIDECAR_FORMAT,
            block_log: BlockLogCheckpoint::default(),
            last_height: None,
            trail: VecDeque::new(),
            sigils: None,
            history_counts: None,
            consensus: None,
            marker: String::new(),
            network: None,
            scan_start_height: None,
            publisher: None,
            validator: None,
            genesis_deposit: None,
            deferred_from: None,
            replay_start: None,
            replay_until: None,
            replay_chain: None,
        }
    }
}

impl Sidecar {
    fn load(dir: &Path) -> io::Result<Self> {
        let bytes = match std::fs::read(dir.join(SIDECAR_FILE)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let incompatible = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ledger sidecar at {} is not format {SIDECAR_FORMAT} — written by an \
                     incompatible version of this software; re-sync into a fresh directory",
                    dir.display(),
                ),
            )
        };
        let (sidecar, _) = crate::wire::decode_prefix::<Self>(&bytes).ok_or_else(incompatible)?;
        if sidecar.format != SIDECAR_FORMAT {
            return Err(incompatible());
        }
        Ok(sidecar)
    }

    fn save(&self, dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let bytes = bincode::serde::encode_to_vec(self, bincode::config::standard())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        // Atomic replace: write a temp file, fsync, then rename.
        let tmp = dir.join(format!("{SIDECAR_FILE}.tmp"));
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, dir.join(SIDECAR_FILE))?;
        sync_dir(dir)
    }
}

/// Whether `dir` holds a ledger checkpoint: whether [`Ledger::open`] on it
/// would resume a ledger ([`Ledger::has_checkpoint`]) rather than start a
/// new one. It reads the sidecar alone and writes nothing, so a caller can
/// decide before opening, which creates the directory and its files. A
/// sidecar of another format is refused as [`Ledger::open`] refuses it.
///
/// The answer can be out of date by the time the caller opens: a caller
/// that decided to resume opens with [`Ledger::open_resuming`], which
/// requires the checkpoint from its own read of the sidecar.
pub fn checkpoint_exists(dir: &Path) -> io::Result<bool> {
    Ok(Sidecar::load(dir)?.consensus.is_some())
}

/// The error inside the [`io::ErrorKind::NotFound`] that
/// [`Ledger::open_resuming`] (and [`crate::archive::Archive::open_resuming`])
/// fails with when the directory holds no checkpoint: no sidecar, or one
/// never checkpointed. Nothing was created or written.
#[derive(Debug)]
pub struct MissingCheckpoint {
    /// The ledger directory.
    pub dir: PathBuf,
}

impl std::fmt::Display for MissingCheckpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ledger at {} has no checkpoint to resume; nothing was created",
            self.dir.display()
        )
    }
}

impl std::error::Error for MissingCheckpoint {}

impl MissingCheckpoint {
    /// Whether `error` is a [`Ledger::open_resuming`] that found no
    /// checkpoint.
    pub fn is(error: &io::Error) -> bool {
        error.get_ref().is_some_and(|inner| inner.is::<Self>())
    }
}

/// Whether an open may start a new ledger in a directory without a
/// checkpoint ([`Ledger::open`]) or must resume one
/// ([`Ledger::open_resuming`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenMode {
    MayStart,
    Resume,
}

/// Sync a directory, so a file renamed into it survives a crash: syncing the
/// file alone persists its contents, not the directory entry pointing at it.
/// Unix only; elsewhere a directory cannot be opened as a file.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// A ledger shared between co-located services (e.g. the node's publisher,
/// vRPC, and archive all reading/committing one instance). Guarded by a
/// blocking mutex: critical sections are short and never held across awaits.
pub type SharedLedger<I> = std::sync::Arc<std::sync::Mutex<Ledger<I>>>;

/// Wrap a ledger for sharing.
pub fn share<I: SigilStore>(ledger: Ledger<I>) -> SharedLedger<I> {
    std::sync::Arc::new(std::sync::Mutex::new(ledger))
}

/// A ledger: the block-ingesting state machine. Every shape maintains the same
/// [`WindowState`]; the generic [`SigilStore`] decides whether it keeps sigil
/// records, and therefore which queries it exposes. This is the shared core
/// every service role runs — the publisher/vRPC/archive are views and query
/// surfaces over one of these.
pub struct Ledger<I: SigilStore> {
    config: LedgerConfig,
    /// The network's identity ([`LedgerConfig::network`]), derived once.
    network: NetworkId,
    /// The accumulators every shape maintains.
    window: WindowState,
    openings: LeafOpenings,
    /// The sigil records, in whichever shape this node keeps.
    sigils: I,
    /// Retained nullifier-bearing blocks, oldest first. An entry is expired
    /// *from the window* once it slides past the consensus window
    /// (`config.consensus.uniqueness_window`) but stays retained here up to
    /// `config.retention` entries, for rebuilding historical windows.
    blocks: VecDeque<BlockEntry>,
    /// Where each nullifier sits in `blocks`; `None` on a ledger whose sigil
    /// log answers that ([`Self::first_retained_holding`]).
    retained: Option<RetainedIndex>,
    /// Where each nullifier sits in the window's blocks.
    live: LiveIndex,
    /// How many front entries of `blocks` are already expired from the window
    /// (they are retention-only history).
    expired_prefix: usize,

    last_height: Option<u32>,
    /// Hash of the block at `last_height`, for reorg detection on resume.
    trail: VecDeque<Cursor>,
    /// Whether a scan boundary or ledger state has been checkpointed. A
    /// checkpoint may deliberately have no cursor when scanning starts at 0.
    /// On reopen the sidecar's saved consensus supplies this fact.
    checkpointed: bool,
    /// Data directory for persistence; `None` for an in-memory node.
    dir: Option<PathBuf>,
    /// The retained blocks on disk; `None` for an in-memory node.
    block_log: Option<BlockLog>,
    /// Materialized historical windows for historical/range proofs (see
    /// [`SnapshotCache`]). Interior mutability because the query surface takes
    /// `&self`; the ledger itself is shared behind [`SharedLedger`]'s mutex,
    /// so this inner lock is uncontended.
    snapshots: std::sync::Mutex<SnapshotCache>,
    /// Grid snapshot files (see [`SnapshotStore`]); `None` for an in-memory
    /// node.
    snapshot_store: Option<SnapshotStore>,
    /// The first failure to save a grid snapshot since the last commit or
    /// checkpoint, which reports it: blocks are appended where no I/O error
    /// can be returned.
    snapshot_error: Option<io::Error>,
    /// Earliest DA source to revisit after predecessor progress. Bodies are
    /// never accepted from an ephemeral cache: restart cannot change selection.
    deferred_from: Option<ReplayPoint>,
    /// Persisted until the first block of a replay is read. In particular,
    /// a crash while rewound before DA height zero must not seed at the tip.
    replay_start: Option<ReplayPoint>,
    /// Finish a pass through its old live tip before starting another pass.
    replay_until: Option<u32>,
    replay_chain: Option<ReplayChain>,
    replay_ready: bool,
}

impl<I: SigilStore> Ledger<I> {
    /// An empty in-memory ledger at the genesis root.
    ///
    /// # Panics
    /// If `config` is outside `1 <= A <= B <= retention` (see
    /// [`LedgerConfig::check_bounds`]).
    pub fn new(config: LedgerConfig) -> Self {
        if let Err(error) = config.check_bounds() {
            panic!("{error}");
        }
        Self::new_unchecked(config)
    }

    /// [`Self::new`] without the `A <= B` check, for fixtures that keep the
    /// default `A` with a small `B` (so genesis-anchored sigils stay fresh)
    /// or that isolate window expiry from anchor freshness. Never for a
    /// running network.
    ///
    /// # Panics
    /// If `retention < B`: the ledger cannot expire its window without it.
    #[cfg(any(test, feature = "testing"))]
    pub fn new_for_testing(config: LedgerConfig) -> Self {
        Self::new_unchecked(config)
    }

    fn new_unchecked(config: LedgerConfig) -> Self {
        assert!(
            config.retention >= config.consensus.uniqueness_window,
            "retention must cover at least the consensus window"
        );
        let sigils = I::default();
        let mut ledger = Self {
            config,
            network: config.network(),
            window: WindowState::default(),
            openings: LeafOpenings::Memory(Vec::new()),
            retained: sigils.archival_log().is_none().then(RetainedIndex::default),
            sigils,
            blocks: VecDeque::new(),
            live: LiveIndex::default(),
            expired_prefix: 0,
            last_height: None,
            trail: VecDeque::new(),
            checkpointed: false,
            dir: None,
            block_log: None,
            snapshots: std::sync::Mutex::default(),
            snapshot_store: None,
            snapshot_error: None,
            deferred_from: None,
            replay_start: None,
            replay_until: None,
            replay_chain: None,
            replay_ready: false,
        };
        ledger.seed_genesis();
        ledger
    }

    /// Record the genesis leaf as the history's first block, if the history
    /// is still empty: ordinal 0, height 0, no sigils, the empty window, and
    /// the network's identity where a block has its sigil root
    /// ([`genesis_leaf`]). Retained like any block, so the tile and block
    /// commitment under the genesis root can be served, and logged like any
    /// block, so an archival log stays one block per history leaf.
    ///
    /// Under validator sequencing a genesis deposit's block 1 follows at
    /// once, the deposit alone, at ordinal and height 1; under L1
    /// sequencing it leads the first DA block scanned
    /// ([`Self::block_one_deposit`]).
    fn seed_genesis(&mut self) {
        if self.window.history().leaf_count() > 0 {
            return;
        }
        let sigil_root = self.network.0;
        let smt_root = self.window.smt().get_root();
        self.blocks.push_back(BlockEntry {
            height: 0,
            sigil_root,
            smt_root,
            records: Vec::new(),
            heads: Vec::new(),
        });
        self.openings
            .append(0, smt_root, sigil_root, crate::hash::ZERO_DIGEST);
        self.window.record_history(0, &smt_root, &sigil_root);
        self.sigils.append_block(0, &smt_root, &[]);
        debug_assert_eq!(self.root(), StateRoot::genesis_of(&self.network));
        if self.config.consensus.sequencing == Sequencing::Validator
            && let Some(record) = self.block_one_deposit()
        {
            let mut records = vec![record];
            let built = self.build_block(&mut records);
            self.append_block(1, built, records);
        }
    }

    /// The genesis deposit's sigil, anchored at the genesis ledger
    /// ([`GenesisDeposit::record`]), while the next block is block 1: every
    /// node builds it from its configuration, so no block carries it
    /// (`docs/consensus.md`). Under L1 sequencing it leads the first DA
    /// block the ledger scans, sigils or none, so block 1 is wherever the
    /// network started: at the tip a node first scanned from, or at the
    /// `scan_start_height` a node joining the network is given.
    fn block_one_deposit(&self) -> Option<SigilRecord> {
        let deposit = self.config.genesis_deposit?;
        (self.history_leaf_count() == 1).then(|| deposit.record(&self.network))
    }

    /// Open a disk-backed node under `dir`, reloading persisted state (the
    /// history tree, sigil log, and retained blocks from their own files, cut
    /// back to the sidecar's checkpoints, plus the cursor from the sidecar)
    /// and rebuilding the sliding window. Later [`Ledger::commit_block`]
    /// calls checkpoint back to `dir`. Reused by any service that owns a full
    /// node (the publisher today, a standalone full-node binary later).
    ///
    /// A `config` outside `1 <= A <= B <= retention` is refused with
    /// `InvalidInput` before `dir` is read.
    ///
    /// A directory without a checkpoint starts a new ledger, at the genesis
    /// root; [`Self::open_resuming`] refuses one instead.
    pub fn open(config: LedgerConfig, dir: PathBuf) -> io::Result<Self> {
        Self::open_checked(config, dir, OpenMode::MayStart)
    }

    /// [`Self::open`] for a caller that decided to resume the ledger in
    /// `dir`: the checkpoint is required by the same read of the sidecar the
    /// ledger resumes from, so a directory that lost it after the decision
    /// (or never had one) cannot start a new ledger instead. Without one it
    /// fails, before creating or writing anything, with
    /// [`io::ErrorKind::NotFound`] around a [`MissingCheckpoint`].
    pub fn open_resuming(config: LedgerConfig, dir: PathBuf) -> io::Result<Self> {
        Self::open_checked(config, dir, OpenMode::Resume)
    }

    fn open_checked(config: LedgerConfig, dir: PathBuf, mode: OpenMode) -> io::Result<Self> {
        config
            .check_bounds()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        Self::open_unchecked(config, dir, mode)
    }

    /// Disk-backed counterpart of [`Self::new_for_testing`].
    #[cfg(any(test, feature = "testing"))]
    pub fn open_for_testing(config: LedgerConfig, dir: PathBuf) -> io::Result<Self> {
        Self::open_unchecked(config, dir, OpenMode::MayStart)
    }

    fn open_unchecked(config: LedgerConfig, dir: PathBuf, mode: OpenMode) -> io::Result<Self> {
        assert!(
            config.retention >= config.consensus.uniqueness_window,
            "retention must cover at least the consensus window"
        );
        let mut sidecar = Sidecar::load(&dir)?;
        // The one read that decides whether this open resumes: `checkpointed`
        // below is the same fact. Nothing has been created or written yet.
        if mode == OpenMode::Resume && sidecar.consensus.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                MissingCheckpoint { dir },
            ));
        }
        if let Some(saved) = sidecar.consensus
            && let Err(mismatch) = config.consensus.same_as(&saved)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ledger at {} was checkpointed under consensus {} but is being reopened \
                     under {}; the history holds the sigils the old consensus accepted — re-sync \
                     into a fresh directory",
                    dir.display(),
                    mismatch.theirs,
                    mismatch.ours,
                ),
            ));
        }
        if sidecar.consensus.is_some() && sidecar.marker != config.marker {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ledger at {} was checkpointed scanning DA marker `{}` but is being reopened \
                     with marker `{}`; the history holds the transactions the old marker matched \
                     — re-sync into a fresh directory",
                    dir.display(),
                    sidecar.marker,
                    config.marker,
                ),
            ));
        }
        if sidecar.consensus.is_some() && sidecar.scan_start_height != config.scan_start_height {
            let describe = |height: Option<u32>| {
                height.map_or_else(
                    || "tip bootstrap".to_string(),
                    |height| format!("DA height {height}"),
                )
            };
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ledger at {} was checkpointed scanning from {} but is being \
                     reopened from {}; the histories may include different publications — \
                     re-sync into a fresh directory",
                    dir.display(),
                    describe(sidecar.scan_start_height),
                    describe(config.scan_start_height),
                ),
            ));
        }
        if sidecar.consensus.is_some() && sidecar.publisher != config.pinned_publisher() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ledger at {} was checkpointed under another pinned publisher than the one \
                     configured; the history would keep bundles the configured publisher never \
                     signed — re-sync into a fresh directory",
                    dir.display(),
                ),
            ));
        }
        if sidecar.consensus.is_some() && sidecar.validator != config.validator {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ledger at {} was checkpointed under another pinned validator than the one \
                     configured; the history would keep blocks the configured validator never \
                     signed — re-sync into a fresh directory",
                    dir.display(),
                ),
            ));
        }
        if sidecar.consensus.is_some() && sidecar.genesis_deposit != config.genesis_deposit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ledger at {} was checkpointed under another genesis deposit than the one \
                     configured; its block 1 pays the old one — re-sync into a fresh directory",
                    dir.display(),
                ),
            ));
        }
        // Last of the identity checks: the consensus, marker and pinned keys
        // above are all part of the identity and each has its own message.
        if sidecar
            .network
            .is_some_and(|saved| saved != config.network())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ledger at {} was checkpointed under a different network identity than the one \
                     configured; its history starts from that network's genesis root — re-sync \
                     into a fresh directory",
                    dir.display(),
                ),
            ));
        }
        let (history_leaves, history_nodes) = sidecar.history_counts.unwrap_or((0, 0));
        WindowState::check_history_files(&dir, history_leaves, history_nodes)?;
        if let Some(SigilCheckpoint::Log { records, blocks }) = sidecar.sigils.as_ref() {
            if *blocks != history_leaves {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "sigil checkpoint block count differs from the history tree; \
                     this data directory cannot be resumed — re-sync into a fresh directory",
                ));
            }
            sigil_log::SigilLog::check_files(&dir, *records, *blocks)?;
        }
        store::FileStore::<OPENING_BYTES>::check_file_prefix(
            &dir.join("history-openings"),
            history_leaves,
        )?;
        std::fs::create_dir_all(&dir)?;
        let openings = store::FileStore::<OPENING_BYTES>::open(&dir.join("history-openings"))?;
        openings.truncate(history_leaves)?;
        let mut window = WindowState::open(&dir)?;
        let mut sigils = I::open(&dir)?;
        // Crash-consistency: roll the accumulators back to the last checkpoint
        // so an append that outran its cursor is discarded before we resume
        // (the same block is then re-ingested cleanly). A missing checkpoint
        // means none has been written yet — including a crash during the very
        // first commit_block, which can leave files fsync'd but no sidecar — so
        // reset to empty rather than trusting on-disk files, which would
        // otherwise be re-ingested and double-appended.
        window.truncate_history(history_leaves, history_nodes)?;
        sigils.restore(sidecar.sigils.take(), history_leaves)?;
        let (block_log, blocks) = BlockLog::open(&dir, sidecar.block_log, history_leaves)?;
        // Only the last `uniqueness_window` retained entries are live in the
        // window; older retained entries are history for rebuilding past
        // windows.
        let expired_prefix = blocks
            .len()
            .saturating_sub(config.consensus.uniqueness_window as usize);
        window.set_window(state::window_of(state::window_entries(
            blocks
                .iter()
                .skip(expired_prefix)
                .map(BlockEntry::window_part),
        )));
        let mut ledger = Self {
            config,
            network: config.network(),
            window,
            openings: LeafOpenings::Disk(openings),
            retained: sigils
                .archival_log()
                .is_none()
                .then(|| RetainedIndex::of(&blocks, history_leaves - blocks.len() as u64)),
            live: LiveIndex::of(
                blocks.iter().skip(expired_prefix),
                history_leaves - (blocks.len() - expired_prefix) as u64,
            ),
            sigils,
            blocks,
            expired_prefix,
            last_height: sidecar.last_height,
            trail: sidecar.trail,
            checkpointed: sidecar.consensus.is_some(),
            snapshot_store: config
                .persist_snapshots
                .then(|| SnapshotStore::open(&dir))
                .transpose()?,
            snapshot_error: None,
            dir: Some(dir),
            block_log: Some(block_log),
            snapshots: std::sync::Mutex::default(),
            deferred_from: sidecar.deferred_from,
            replay_start: sidecar.replay_start,
            replay_until: sidecar.replay_until,
            replay_chain: sidecar.replay_chain,
            replay_ready: sidecar.deferred_from.is_some(),
        };
        // A directory with no checkpoint yet starts its history here.
        ledger.seed_genesis();
        Ok(ledger)
    }

    /// The last scanned block as a resume cursor (height + block hash), or
    /// `None` if none has been recorded. Only [`Ledger::commit_block`] and
    /// [`Ledger::start_trail`] record one; a bare [`Ledger::ingest_block`]
    /// (the in-memory test path) leaves no cursor rather than fabricating a
    /// zero hash that reorg detection would take for a real one.
    pub fn cursor(&self) -> Option<Cursor> {
        self.trail.back().copied()
    }

    /// Whether a scan boundary or ledger state has been checkpointed. An
    /// initialized scan from height 0 has no predecessor cursor, so a missing
    /// [`Self::cursor`] alone does not mean a fresh bootstrap is needed.
    pub fn has_checkpoint(&self) -> bool {
        self.checkpointed
    }

    /// The scan trail: the last [`SCAN_TRAIL_LEN`] scanned blocks, oldest
    /// first.
    pub fn trail(&self) -> &VecDeque<Cursor> {
        &self.trail
    }

    /// Checkpoint the known DA predecessors of the first block to scan,
    /// oldest first, so the initial scans have a reorganisation anchor.
    /// An empty `start` still persists the configured network identity and
    /// scan boundary before any publication is read. A no-op once the scan
    /// boundary is checkpointed or the trail has an entry.
    pub fn start_trail(&mut self, start: &[Cursor]) -> io::Result<()> {
        if self.checkpointed || !self.trail.is_empty() {
            return Ok(());
        }
        self.trail.extend(start);
        self.checkpoint()
    }

    /// Forget the scanned blocks above `height`, the fork point of a DA
    /// reorganisation, and checkpoint. Only the trail moves: the ledger keeps
    /// every block it ingested, and rescanning from `height + 1` re-presents
    /// bundles it already holds, which changes nothing.
    pub fn rewind_trail(&mut self, height: u32) -> io::Result<()> {
        self.trail.retain(|scanned| scanned.height <= height);
        self.replay_start = None;
        self.replay_until = None;
        self.replay_chain = None;
        if self
            .deferred_from
            .is_some_and(|point| point.from_height > height)
        {
            self.deferred_from = None;
        }
        self.replay_ready = self.deferred_from.is_some();
        self.checkpoint()
    }

    /// Original chain anchors that must remain on DA while a historical
    /// replay is in progress, oldest first. The live cursor alone is behind
    /// these locations and cannot notice a reorg above itself.
    pub fn replay_chain_trail(&self) -> Vec<Cursor> {
        let Some(chain) = &self.replay_chain else {
            return Vec::new();
        };
        let mut points: Vec<_> = chain
            .trail
            .iter()
            .chain(chain.context.iter())
            .copied()
            .chain(chain.predecessor)
            .collect();
        points.sort_unstable_by_key(|point| point.height);
        points.dedup_by_key(|point| point.height);
        points
    }

    /// Reconcile a reorg of the saved live chain without skipping the older
    /// replay source. The caller invalidates publisher/index landings first.
    /// Already accepted ledger history remains append-only.
    pub fn reconcile_replay_reorg(&mut self, fork: Cursor, tip: u32) -> io::Result<u32> {
        let Some(chain) = &mut self.replay_chain else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no historical replay is active",
            ));
        };
        chain.trail.retain(|point| point.height <= fork.height);
        chain.context.retain(|point| point.height <= fork.height);
        if chain
            .trail
            .back()
            .is_none_or(|point| point.height != fork.height)
        {
            chain.trail.push_back(fork);
        }
        if chain
            .predecessor
            .is_some_and(|point| point.height > fork.height)
        {
            chain.predecessor = Some(fork);
        }
        // If replay is still below the fork, retain its current cursor. If it
        // crossed the fork, rewind to the last known old-chain point instead.
        if self
            .cursor()
            .is_some_and(|point| point.height > fork.height)
        {
            self.trail.retain(|point| point.height <= fork.height);
            if self
                .trail
                .back()
                .is_none_or(|point| point.height != fork.height)
            {
                self.trail.push_back(fork);
            }
        }
        let from = match self.cursor() {
            Some(cursor) => cursor
                .height
                .checked_add(1)
                .ok_or_else(|| io::Error::other("the DA height is exhausted"))?,
            None => self.replay_start.map_or(0, |point| point.from_height),
        };
        let until = self.replay_until.unwrap_or(tip).min(tip);
        self.replay_start = self
            .cursor()
            .is_none_or(|cursor| cursor.height < until)
            .then_some(ReplayPoint {
                from_height: from,
                predecessor: self.cursor(),
            });
        self.replay_until = Some(until);
        if self
            .deferred_from
            .is_some_and(|point| point.from_height > fork.height)
        {
            self.deferred_from = None;
        }
        self.replay_ready = self.deferred_from.is_some();
        self.last_height = self.cursor().map(|point| point.height);
        self.checkpoint()?;
        Ok(from)
    }

    /// The ordinal of the network's first validator-signed block: 1, or 2
    /// when a genesis deposit is configured under validator sequencing, as
    /// every node then builds the deposit's block 1 itself
    /// (`seed_genesis`).
    pub fn first_signed_ordinal(&self) -> u64 {
        if self.config.consensus.sequencing == Sequencing::Validator
            && self.config.genesis_deposit.is_some()
        {
            2
        } else {
            1
        }
    }

    /// A future signed block was seen, but the network's first signed block
    /// ([`Self::first_signed_ordinal`]) is absent: the history still holds
    /// only what the ledger built itself. At the DA tip this diagnoses an
    /// incomplete bootstrap origin/source.
    pub fn missing_bootstrap_block(&self) -> bool {
        self.config.consensus.sequencing == Sequencing::Validator
            && self.history_leaf_count() == self.first_signed_ordinal()
            && self.deferred_from.is_some()
    }

    /// Whether startup must recover deferred DA data rather than choose a
    /// new scan starting point, including a replay starting at height zero.
    pub fn has_replay(&self) -> bool {
        self.replay_start.is_some() || self.replay_until.is_some() || self.replay_ready
    }

    /// The lowest DA height a replay of deferred data, due, under way or
    /// still to come, scans from again: the scan reads that block once more
    /// however far past it the cursor is.
    pub fn replay_height(&self) -> Option<u32> {
        (self.replay_start.iter().chain(&self.deferred_from))
            .map(|point| point.from_height)
            .min()
    }

    /// Whether DA data already scanned is still held back: a future block
    /// waits for a missing predecessor, or a replay of deferred data is due
    /// or under way. Until this clears, the history may not yet hold every
    /// block the scanned DA chain carries.
    pub fn holds_deferred_blocks(&self) -> bool {
        self.deferred_from.is_some() || self.has_replay()
    }

    /// Restore bounded predecessor context fetched from DA, without
    /// changing the saved cursor or any consensus state. No disk layout changes.
    pub fn restore_scan_trail(&mut self, trail: &[Cursor]) -> io::Result<()> {
        if trail.len() > SCAN_TRAIL_LEN
            || trail.last().copied() != self.cursor()
            || trail
                .windows(2)
                .any(|pair| pair[0].height.checked_add(1) != Some(pair[1].height))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "replay trail does not end at the saved cursor",
            ));
        }
        if let Some(chain) = &mut self.replay_chain
            && chain
                .predecessor
                .is_some_and(|point| trail.last().is_some_and(|last| last.height <= point.height))
        {
            // Keep the original predecessor context, not hashes collected
            // later after replay may already have crossed a replacement fork.
            chain.context = trail.iter().copied().collect();
        }
        self.trail = trail.iter().copied().collect();
        self.checkpoint()
    }

    /// Start or resume a DA replay after ledger progress made deferred data
    /// checkable. Only the scan trail moves; accepted L2 history is retained.
    /// The saved predecessor does not expire with the short reorg trail.
    pub fn replay_from(&mut self) -> io::Result<Option<u32>> {
        if let Some(start) = self.replay_start {
            return Ok(Some(start.from_height));
        }
        let completed_pass = if let Some(until) = self.replay_until {
            if self.cursor().is_none_or(|cursor| cursor.height < until) {
                return Ok(None);
            }
            self.replay_until = None;
            self.replay_chain = None;
            true
        } else {
            false
        };
        if !self.replay_ready {
            if completed_pass {
                self.checkpoint()?;
            }
            return Ok(None);
        }
        self.replay_ready = false;
        let Some(start) = self.deferred_from.take() else {
            if completed_pass {
                self.checkpoint()?;
            }
            return Ok(None);
        };
        self.replay_chain = Some(ReplayChain {
            trail: self.trail.clone(),
            predecessor: start.predecessor,
            context: VecDeque::new(),
        });
        self.replay_until = Some(self.cursor().map_or(start.from_height, |cursor| {
            cursor.height.max(start.from_height)
        }));
        self.trail.retain(|cursor| {
            start
                .predecessor
                .is_some_and(|last| cursor.height <= last.height)
        });
        if self.trail.is_empty() {
            self.trail.extend(start.predecessor);
        }
        self.last_height = start.predecessor.map(|cursor| cursor.height);
        self.replay_start = Some(start);
        self.checkpoint()?;
        Ok(Some(start.from_height))
    }

    /// Ingest a block and, for a disk-backed node, record its hash and
    /// checkpoint to disk. This is the persistence-aware entry point services
    /// should drive; [`Ledger::ingest_block`] is the pure in-memory core.
    ///
    /// A block that accepted nothing changes only the scan trail, so it is
    /// checkpointed once per [`SCAN_TRAIL_LEN`] heights rather than every
    /// time: a checkpoint is small but still a synced file replace, and a
    /// crash only costs a restart rescanning the blocks since, which
    /// re-present nothing the unchanged ledger has not already refused.
    pub fn commit_block(
        &mut self,
        height: u32,
        block_hash: [u8; 32],
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> io::Result<BlockOutcome> {
        if let Some(start) = self.replay_start
            && height != start.from_height
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("DA replay must resume at height {}", start.from_height),
            ));
        }
        let replay_changed = self.replay_start.take().is_some();
        let deferred_before = self.deferred_from;
        let outcome = self.ingest_block(height, payloads);
        self.snapshot_saved()?;
        self.trail.push_back(Cursor { height, block_hash });
        if self.trail.len() > SCAN_TRAIL_LEN {
            self.trail.pop_front();
        }
        if outcome.accepted > 0
            || replay_changed
            || deferred_before != self.deferred_from
            || height.is_multiple_of(SCAN_TRAIL_LEN as u32)
        {
            self.checkpoint()?;
        }
        Ok(outcome)
    }

    /// Persist the newest window snapshot if it sits on the tile grid (see
    /// [`SnapshotStore`]): right after a block is appended the live window *is*
    /// the snapshot at the just-recorded tip ordinal, so saving costs
    /// serialization only. [`Self::append_block`] calls this for every
    /// block, since one DA block may append several under validator
    /// sequencing and the validator appends between DA blocks. The file may
    /// reach disk before the block's checkpoint: a crash then leaves a file
    /// that fails authentication if another block takes the ordinal, and the
    /// save for that block replaces it. A no-op for in-memory nodes.
    fn persist_grid_snapshot(&self) -> io::Result<()> {
        let Some(store) = &self.snapshot_store else {
            return Ok(());
        };
        let (leaves, _) = self.window.history_counts();
        // `leaves` history leaves means tip ordinal `leaves - 1`; on-grid ⇔
        // `(leaves - 1) ≡ B-1 (mod B)` ⇔ `leaves % B == 0`.
        if leaves == 0 || leaves % self.config.consensus.uniqueness_window as u64 != 0 {
            return Ok(());
        }
        let entry = self
            .blocks
            .back()
            .expect("a recorded history leaf implies a retained window entry");
        store.save(
            leaves - 1,
            entry.height,
            &entry.sigil_root,
            self.window.smt(),
        )
    }

    /// The failure, if any, to save a grid snapshot for a block appended
    /// since this was last asked.
    fn snapshot_saved(&mut self) -> io::Result<()> {
        self.snapshot_error.take().map_or(Ok(()), Err)
    }

    /// Checkpoint the state: append newly
    /// retained blocks to the block log (or rewrite it, see [`BlockLog`]),
    /// then save the sidecar with the cursor and every file's checkpoint. The
    /// history tree and sigil log persist themselves as they append. For an
    /// in-memory node, record only that its scan boundary is initialized.
    /// Fails if a grid snapshot of a block appended since the last
    /// checkpoint could not be saved.
    pub fn checkpoint(&mut self) -> io::Result<()> {
        self.snapshot_saved()?;
        let (Some(dir), Some(log)) = (&self.dir, &mut self.block_log) else {
            self.checkpointed = true;
            return Ok(());
        };
        let start = self.window.history().leaf_count() - self.blocks.len() as u64;
        let superseded = log.sync(&self.blocks, start)?;
        self.sidecar().save(dir)?;
        self.checkpointed = true;
        if let Some(path) = superseded {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }

    /// The sidecar for a disk-backed ledger whose block log is synced.
    fn sidecar(&self) -> Sidecar {
        let start = self.window.history().leaf_count() - self.blocks.len() as u64;
        Sidecar {
            format: SIDECAR_FORMAT,
            block_log: self
                .block_log
                .as_ref()
                .expect("a disk-backed ledger has a block log")
                .checkpoint(start),
            last_height: self.last_height,
            trail: self.trail.clone(),
            sigils: Some(self.sigils.checkpoint()),
            history_counts: Some(self.window.history_counts()),
            consensus: Some(self.config.consensus),
            marker: self.config.marker.to_string(),
            network: Some(self.network),
            scan_start_height: self.config.scan_start_height,
            publisher: self.config.pinned_publisher(),
            validator: self.config.validator,
            genesis_deposit: self.config.genesis_deposit,
            deferred_from: self.deferred_from,
            replay_start: self.replay_start,
            replay_until: self.replay_until,
            replay_chain: self.replay_chain.clone(),
        }
    }

    pub fn config(&self) -> &LedgerConfig {
        &self.config
    }

    /// The identity of the network this ledger is one node of: what its
    /// genesis leaf commits and its validator's signatures are made under.
    pub fn network(&self) -> NetworkId {
        self.network
    }

    /// The accumulators (window + history tree), which every shape has.
    pub fn window(&self) -> &WindowState {
        &self.window
    }

    /// The sigil records, in this node's shape.
    pub fn sigils(&self) -> &I {
        &self.sigils
    }

    pub fn root(&self) -> StateRoot {
        StateRoot(self.window.history().get_root())
    }

    /// The ledger as it stands: the history tree's root and leaf count, of
    /// which [`Self::root`] is the signed form.
    pub fn tip(&self) -> LedgerRef {
        self.ledger_ref_at(self.history_leaf_count())
            .expect("the history holds its genesis leaf")
    }

    /// The ledger at leaf count `n`, root and count, whatever its age;
    /// `None` for count 0, the history before its genesis leaf, and past
    /// the tip. Every node shape keeps the whole history tree, so a pruned
    /// node answers for every count up to its tip.
    pub fn ledger_ref_at(&self, n: u64) -> Option<LedgerRef> {
        if n == 0 {
            return None;
        }
        let (root, n) = self.window.history().reference_at(n)?;
        Some(LedgerRef { root, n })
    }

    /// Whether a sigil anchored at leaf count `n` would be accepted into
    /// the next block, as far as its anchor goes: `n` is one of the last
    /// `A` counts of this history, the current one included, the rule
    /// [`Self::ingest_block`] applies, so a publisher can refuse a sigil no
    /// block will take. A `false` for a count at or below the tip stays
    /// `false` for every later block, since roots only age.
    pub fn anchor_is_fresh(&self, n: u64) -> bool {
        let tip = self.history_leaf_count();
        let earliest = tip
            .saturating_sub(u64::from(self.config.consensus.max_anchor_age).saturating_sub(1))
            .max(1);
        (earliest..=tip).contains(&n)
    }

    /// The blocks of the window that stay in it when the next block is
    /// appended: the window holds the last `B` blocks, and a candidate block
    /// `n` is checked against `(n − B, n]`, which the oldest block of a full
    /// window is no longer in.
    fn staying_blocks(&self) -> impl Iterator<Item = &BlockEntry> + Clone {
        let leaving = usize::from(self.leaving_block().is_some());
        self.blocks.iter().skip(self.expired_prefix + leaving)
    }

    /// The oldest block of a full window, which the next block pushes out,
    /// with its history ordinal; `None` while the window is not full.
    fn leaving_block(&self) -> Option<(u64, &BlockEntry)> {
        let live = self.blocks.len() - self.expired_prefix;
        (live >= self.config.consensus.uniqueness_window as usize).then(|| {
            let first = self.history_leaf_count() - self.blocks.len() as u64;
            (
                first + self.expired_prefix as u64,
                &self.blocks[self.expired_prefix],
            )
        })
    }

    /// `nullifier`'s records in the blocks that stay in the window when the
    /// next block is appended ([`Self::staying_blocks`]), oldest first, read
    /// through the [`LiveIndex`].
    fn staying_records(&self, nullifier: &Nullifier) -> impl Iterator<Item = &SigilRecord> {
        let first = self.history_leaf_count() - self.blocks.len() as u64;
        let staying =
            first + self.expired_prefix as u64 + u64::from(self.leaving_block().is_some());
        self.live
            .0
            .get(nullifier)
            .into_iter()
            .flatten()
            .filter(move |(ordinal, _)| *ordinal >= staying)
            .map(move |&(ordinal, at)| &self.blocks[(ordinal - first) as usize].records[at])
    }

    /// How many nullifiers the window holds once the next block pushes out
    /// the leaving block, before that block's own: those with a record in a
    /// block that stays. A nullifier whose last record is in the leaving
    /// block leaves.
    fn staying_keys(&self) -> usize {
        let leaving = self.leaving_block().map_or(0, |(ordinal, entry)| {
            (0..entry.records.len())
                .filter(|&at| {
                    self.live.0[&entry.records[at].nullifier].last() == Some(&(ordinal, at))
                })
                .count()
        });
        self.window.smt().len() - leaving
    }

    /// Whether the next nullifier-bearing block would suppress `sigil` as a
    /// repeat: a block that stays in the window accepted its pair `(d, t)`
    /// under its nullifier (`docs/shielded-csv-sigil-mac.md` §4). The rule
    /// [`Self::ingest_block`] applies, for a publisher to refuse ahead of
    /// time.
    pub fn is_repeat(&self, sigil: &PublishedSigil) -> bool {
        self.staying_records(&sigil.nullifier()).any(|record| {
            record.publisher.is_some()
                && record.commitment == sigil.msg
                && record.t == sigil.t
                && record.anchor.n == sigil.anchor
        })
    }

    /// The root this ledger had right after the block at history `ordinal`
    /// — the root a publication proof for a sigil in that block is served
    /// under, so that an account anchoring at it is anchored at the block.
    /// `None` if there is no such block.
    pub fn root_after(&self, ordinal: u64) -> Option<StateRoot> {
        self.window
            .history()
            .get_root_as_of(ordinal.checked_add(1)?)
            .map(StateRoot)
    }

    /// The root this ledger had right after the retained block that accepted
    /// exactly `record`, or `None` if no retained block did. A rescanned
    /// bundle is the ledger's own only if its sigils pass this: a different
    /// sigil under an accepted nullifier is not. A record of a publisher other
    /// than the pinned one was never accepted, and is refused without
    /// scanning the retained blocks.
    pub fn accepted_root(&self, record: &SigilRecord) -> Option<StateRoot> {
        if self
            .config
            .pinned_publisher()
            .is_some_and(|key| Some(key) != record.publisher)
        {
            return None;
        }
        let deque_start = self.history_leaf_count() - self.blocks.len() as u64;
        let idx = self
            .blocks
            .iter()
            .position(|entry| entry.records.iter().any(|kept| kept.same_sigil(record)))?;
        self.root_after(deque_start + idx as u64)
    }

    /// Whether a retained block with a history ordinal in `first..=last`
    /// accepted exactly `record`: [`Self::accepted_root`] for a caller that
    /// knows where the sigil can have landed, reading the records of those
    /// blocks only and proving nothing. A sigil anchored at the root with
    /// leaf count `c` can only be in blocks `c..c + A`. Blocks of the range
    /// that are not retained are not looked at.
    pub fn accepted_between(&self, record: &SigilRecord, first: u64, last: u64) -> bool {
        if self
            .config
            .pinned_publisher()
            .is_some_and(|key| Some(key) != record.publisher)
        {
            return false;
        }
        // Narrowed to the retained blocks before anything is converted:
        // on a 32-bit target a wide range does not fit `usize`, while the
        // blocks it names always do.
        let retained = self.first_retained_ordinal();
        let first = first.max(retained);
        let last = last.min(self.history_leaf_count() - 1);
        if first > last {
            return false;
        }
        self.blocks
            .iter()
            .skip((first - retained) as usize)
            .take((last - first + 1) as usize)
            .any(|entry| entry.records.iter().any(|kept| kept.same_sigil(record)))
    }

    /// Whether it is certain that no block with a history ordinal in
    /// `first..=last` accepted any of `records`: every block of the range
    /// is retained and none holds one of them. `false` when a record is
    /// found, and also when part of the range is no longer retained, where
    /// a record cannot be ruled out.
    pub fn accepted_none_between(&self, records: &[SigilRecord], first: u64, last: u64) -> bool {
        let retained = self.first_retained_ordinal();
        let last = last.min(self.history_leaf_count() - 1);
        if first < retained {
            return false;
        }
        if first > last {
            return true;
        }
        let nullifiers: HashSet<Nullifier> = records.iter().map(|r| r.nullifier).collect();
        !self
            .blocks
            .iter()
            .skip((first - retained) as usize)
            .take((last - first + 1) as usize)
            .flat_map(|entry| &entry.records)
            .any(|kept| {
                nullifiers.contains(&kept.nullifier)
                    && records.iter().any(|record| kept.same_sigil(record))
            })
    }

    /// The root after the block whose accepted records are exactly
    /// `records`, in leaf order: the one, among the ordinals every
    /// record's anchor was fresh at, whose opening kept their
    /// [`SigilRecord::block_digest`]. Reads no record of the block, so it
    /// finds a block past retention. `None` for no records.
    pub fn carried_records_root(&self, records: &[SigilRecord]) -> Option<StateRoot> {
        let anchors = records.iter().map(|record| record.anchor.n);
        let first = anchors.clone().max()?.max(1);
        let last = anchors.min()? + u64::from(self.config.consensus.max_anchor_age) - 1;
        let body = SigilRecord::block_digest(records);
        (first..=last.min(self.history_leaf_count() - 1))
            .find(|&ordinal| self.openings.body(ordinal) == Some(body))
            .and_then(|ordinal| self.root_after(ordinal))
    }

    /// The records of the block at history `ordinal`, heads set: from the
    /// retained blocks, else from the sigil log; `None` for a block neither
    /// keeps.
    fn kept_block_records(&self, ordinal: u64) -> Option<Vec<SigilRecord>> {
        match ordinal.checked_sub(self.first_retained_ordinal()) {
            Some(at) => Some(self.blocks.get(usize::try_from(at).ok()?)?.records.clone()),
            None => self.sigils.archival_log()?.block_records(ordinal),
        }
    }

    pub fn last_height(&self) -> Option<u32> {
        self.last_height
    }

    /// Validate and ingest one DA block's publications.
    ///
    /// `payloads` are the recovered annex payloads of the block (e.g.
    /// `Publication::data` from the Mutinynet scanner). Under L1 sequencing
    /// each is a bundle of wire-encoded sigils, and the accepted ones form
    /// one ledger block. Under validator sequencing each is a [`Batch`] of
    /// validator-sequenced blocks: a batch whose aggregate does not verify
    /// is rejected whole, and the blocks of one that does are replayed in
    /// order.
    ///
    /// The scan loop presents every DA block, with or without publications,
    /// and heights may skip in direct callers. Only blocks that contribute at least one accepted
    /// nullifier occupy a slot in the uniqueness window; see
    /// the consensus `B` ([`LedgerConfig::consensus`]).
    ///
    /// `height` normally increases, but after a DA reorganisation the scanner
    /// rescans from the fork point: the ledger is never rolled back, and a
    /// block it scans again only re-presents bundles it already holds.
    pub fn ingest_block(
        &mut self,
        height: u32,
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> BlockOutcome {
        if self.config.consensus.sequencing == Sequencing::Validator {
            return self.ingest_batches(height, payloads);
        }
        let mut candidates = Vec::new();
        let mut malformed = 0usize;
        for payload in payloads {
            // An unsigned, mis-signed, or malformed bundle is rejected whole —
            // its sigils are never attributable, so none of them are accepted.
            let Some(bundle) = parse_bundle(payload.as_ref(), self.config.publisher.as_ref(), self)
            else {
                malformed += 1;
                continue;
            };
            candidates.extend(
                bundle
                    .sigils
                    .into_iter()
                    .map(|sigil| (sigil, PublisherId::from(bundle.publisher))),
            );
        }
        let accepted = self.accept(&candidates, |sigil| *sigil);
        let accepted_count = accepted.records.len();
        let mut records: Vec<_> = self
            .block_one_deposit()
            .into_iter()
            .chain(accepted.records)
            .collect();
        if !records.is_empty() {
            let built = self.build_block(&mut records);
            self.append_block(height, built, records);
        }
        self.last_height = Some(height);

        BlockOutcome {
            height,
            accepted: accepted_count,
            rejected: malformed + accepted.rejected,
            publishers: accepted.publishers,
            root: self.root(),
        }
    }

    /// The candidates the next block would accept, in order, under the
    /// state-dependent rules, after its caller authenticates each candidate
    /// individually or with a bundle's or batch's aggregate: a nullifier
    /// not reserved, a fresh anchor, and a pair `(d, t)` its nullifier has
    /// not had in the blocks that stay in the window or earlier in this one
    /// (`docs/shielded-csv-sigil-mac.md` §4), while the block's sigil tree,
    /// the window and the history have room ([`Self::room`]). Computed
    /// against the history as it stands entering the block.
    fn accept<S: Copy>(
        &self,
        candidates: &[(S, PublisherId)],
        published: impl Fn(&S) -> PublishedSigil,
    ) -> Accepted<S> {
        // The nullifiers and pairs this block takes; the staying blocks'
        // are read through the live index.
        let mut pairs: HashSet<Pair> = HashSet::new();
        // Block 1's deposit leads the block: it fills a leaf and its
        // nullifier holds a window key. It adds no pair, so a published
        // sigil under that nullifier is admitted as any other is
        // (`docs/shielded-csv-sigil-mac.md` §4).
        let deposit = self.block_one_deposit().map(|record| record.nullifier);
        let mut keys: HashSet<Nullifier> = deposit.into_iter().collect();
        let (sigil_room, key_room) = self.room(self.staying_keys() + keys.len());
        let sigil_room = sigil_room.saturating_sub(usize::from(deposit.is_some()));
        let mut new_keys = 0;
        let mut accepted = Accepted {
            records: Vec::new(),
            sigils: Vec::new(),
            publishers: Vec::new(),
            rejected: 0,
        };
        for (original, publisher) in candidates {
            let sigil = published(original);
            let nullifier = sigil.nullifier();
            let anchor = (self.anchor_is_fresh(sigil.anchor))
                .then(|| self.ledger_ref_at(sigil.anchor))
                .flatten();
            let record = anchor.map(|anchor| SigilRecord::published(&sigil, anchor, *publisher));
            let new_key =
                self.staying_records(&nullifier).next().is_none() && !keys.contains(&nullifier);
            // The reserved nullifier, which clients query roots with, can
            // never be spent.
            let valid = nullifier != Nullifier::RESERVED
                && accepted.records.len() < sigil_room
                && (!new_key || new_keys < key_room);
            let repeat = |record: &SigilRecord| {
                self.staying_records(&nullifier)
                    .any(|staying| pair(staying) == pair(record))
            };
            match record {
                Some(record)
                    if valid
                        && !repeat(&record)
                        && pairs.insert(pair(&record).expect("published")) =>
                {
                    keys.insert(nullifier);
                    new_keys += usize::from(new_key);
                    accepted.records.push(record);
                    accepted.sigils.push(*original);
                    if !accepted.publishers.contains(publisher) {
                        accepted.publishers.push(*publisher);
                    }
                }
                _ => accepted.rejected += 1,
            }
        }
        accepted
    }

    /// How many sigils the next block may accept, its sigil tree's leaves,
    /// and how many new nullifiers, the window's capacity less the `staying`
    /// it holds; none once the history is full. **Consensus rule**: a sigil
    /// past them is refused, and a nullifier the window holds takes no new
    /// position.
    fn room(&self, staying: usize) -> (usize, usize) {
        let history = 1u64 << (2 * crate::parameters::LEDGER_DEPTH);
        if self.history_leaf_count() + 1 >= history {
            return (0, 0);
        }
        (
            1usize << (2 * crate::parameters::SIGIL_DEPTH),
            Window::CAPACITY.saturating_sub(staying),
        )
    }

    /// Append one nullifier-bearing block of accepted `records`, its history
    /// leaf at `height`. Its window, list heads and sigil root are `built`
    /// ([`Self::build_block`]); its opening keeps the records'
    /// [`SigilRecord::block_digest`].
    fn append_block(&mut self, height: u32, built: BuiltBlock, records: Vec<SigilRecord>) {
        debug_assert!(!records.is_empty(), "only nullifier-bearing blocks append");
        let BuiltBlock {
            window,
            heads,
            smt_root,
            sigil_root,
        } = built;
        let ordinal = self.history_leaf_count();
        if let Some(retained) = &mut self.retained {
            retained.retain(ordinal, &records);
        }
        self.live.enter(ordinal, &records);
        match window {
            NextWindow::Grown => self
                .window
                .grow(records.iter().map(|record| &record.nullifier), &heads),
            NextWindow::Rebuilt(window) => self.window.set_window(window),
        }
        self.blocks.push_back(BlockEntry {
            height,
            sigil_root,
            // Final only after expiry below; patched before the leaf is
            // recorded.
            smt_root: crate::hash::ZERO_DIGEST,
            records: records.clone(),
            heads,
        });
        // Consensus expiry: entries sliding past B leave the window (but stay
        // retained in the deque, marked by `expired_prefix`).
        while self.blocks.len() - self.expired_prefix
            > self.config.consensus.uniqueness_window as usize
        {
            let leaving = &self.blocks[self.expired_prefix];
            self.live.leave(
                ordinal + 1 + self.expired_prefix as u64 - self.blocks.len() as u64,
                &leaving.records,
            );
            self.expired_prefix += 1;
        }
        // Retention: drop history-only entries beyond `retention`.
        while self.blocks.len() > self.config.retention as usize {
            // The new block is in `blocks` and its leaf is not recorded yet.
            let oldest = self.history_leaf_count() + 1 - self.blocks.len() as u64;
            let dropped = self.blocks.pop_front().expect("blocks is non-empty");
            if let Some(retained) = &mut self.retained {
                retained.release(oldest, &dropped.records);
            }
            self.expired_prefix -= 1;
        }
        debug_assert_eq!(self.window.smt().get_root(), smt_root);
        self.blocks.back_mut().expect("just pushed").smt_root = smt_root;
        let body = SigilRecord::block_digest(&records);
        self.openings.append(height, smt_root, sigil_root, body);
        self.window.record_history(height, &smt_root, &sigil_root);
        self.sigils.append_block(height, &smt_root, &records);
        // The live window is this block's snapshot only until the next append,
        // and several can follow before anything commits.
        if let Err(error) = self.persist_grid_snapshot() {
            self.snapshot_error.get_or_insert(error);
        }
        // A formerly deferred body may now be the next block. Re-read its
        // public DA source; no ephemeral body cache chooses the alternative.
        self.replay_ready |= self.deferred_from.is_some();
    }

    /// The window, list heads and sigil root appending `records` makes,
    /// built without changing the ledger, and each published record's head
    /// set to its nullifier's: each nullifier's entries are
    /// linked onto its head in the window before the block, and the window
    /// holds its last `B` blocks, this one included
    /// (`docs/shielded-csv-sigil-mac.md` §4). It grows by the block, its
    /// root previewed from the changed leaves alone, or, when a block
    /// leaves it, is rebuilt: the keys are laid out by first occurrence, so
    /// the leaving block's keys leave or move.
    fn build_block(&self, records: &mut [SigilRecord]) -> BuiltBlock {
        let heads = state::block_heads(records, self.history_leaf_count(), |nullifier| {
            self.window.smt().head(&nullifier.0)
        });
        let head_of: HashMap<Nullifier, Digest> = heads.iter().copied().collect();
        for record in records
            .iter_mut()
            .filter(|record| record.publisher.is_some())
        {
            record.head = head_of[&record.nullifier];
        }
        let records = &*records;
        let (window, smt_root) = if self.leaving_block().is_none() {
            let root = self.window.smt().root_after(
                records.iter().map(|record| record.nullifier.0),
                heads.iter().map(|(nullifier, head)| (nullifier.0, *head)),
            );
            (NextWindow::Grown, root)
        } else {
            let window = state::window_of(state::window_entries(
                self.staying_blocks()
                    .map(BlockEntry::window_part)
                    .chain([(records, &heads[..])]),
            ));
            let root = window.get_root();
            (NextWindow::Rebuilt(window), root)
        };
        let mut sigils = BlockSigils::default();
        sigils.batch_append(records.iter().map(SigilRecord::inclusion_leaf));
        BuiltBlock {
            window,
            heads,
            smt_root,
            sigil_root: sigils.get_root(),
        }
    }

    /// Checks available without the predecessor state, which are all a
    /// block ahead of the ledger gets before it is deferred. They include
    /// the validator's signature over the block ([`CarriedBlock::signed_by`]):
    /// these sigils, reaching this root, at this ordinal of this network. The ordinal a batch
    /// states is then the validator's word, not the poster's. Without that,
    /// anyone could copy a block off the DA layer into a batch under an
    /// ordinal the ledger never reaches, and it would be deferred for ever,
    /// forcing a replay from its height after every later block. Whether
    /// the root is the one the block produces can only be checked by
    /// applying it ([`Self::apply_carried_block`]).
    ///
    /// The validator's signature is the only one over a block: the
    /// validator is the publisher. The body is checked for its size and
    /// order, not for its sigils' account signatures: those are checked
    /// once per batch ([`Batch::verify_accounts`]) or, for a logged block,
    /// sigil by sigil ([`Self::apply_block`]).
    fn check_block_header(&self, block: &CarriedBlock) -> Result<(), BlockViolation> {
        let refuse = |why: &str| BlockViolation::Refused(format!("block {}: {why}", block.ordinal));
        if self.config.consensus.sequencing != Sequencing::Validator
            || block.ordinal == 0
            || u32::try_from(block.ordinal).is_err()
        {
            return Err(refuse("not an admissible validator-sequenced block number"));
        }
        let Some(validator) = self.config.validator else {
            return Err(refuse("no validator is pinned to check it against"));
        };
        if !block.signed_by(&validator, &self.network) {
            return Err(refuse("the pinned validator did not sign it as this block"));
        }
        if block.sigils.len() > batch::MAX_BLOCK_SIGILS || !strictly_ordered(&block.sigils) {
            return Err(refuse("its body is empty, oversized or out of order"));
        }
        Ok(())
    }

    /// Whether `batch` is one this ledger takes blocks from: the pinned
    /// validator signed every block in it ([`Self::check_block_header`]),
    /// and its aggregate is of valid signatures by every sigil in it, over
    /// this ledger's roots and the batch's own ([`Batch::verify_accounts`]).
    ///
    /// The headers come first, all of them, including those of blocks the
    /// ledger already holds. The aggregate costs two point multiplications
    /// for every sigil of the batch and anyone can post a batch, so it is
    /// computed only over sigils the pinned validator put in a block. One
    /// block that fails its header therefore rejects the batch whole; the
    /// validator's own batch still carries the others.
    pub fn batch_verifies(&self, batch: &Batch) -> bool {
        batch
            .blocks
            .iter()
            .all(|block| self.check_block_header(block).is_ok())
            && batch.verify_accounts(self)
    }

    /// Under validator sequencing, order `sigils` into the next ledger
    /// block and sign it with `key` (its network, ordinal, body and root):
    /// the validator's side of [`Self::apply_block`]. The validator is the
    /// publisher, so the ledger leaves attribute the sigils to its service
    /// ID. The sigils the rules accept, in publication order (by anchor,
    /// then nullifier), form the block; `Ok(None)` if none does. The block's
    /// height, the height component of its history leaf, is its ordinal:
    /// under this mode the ledger's clock is its own block count, not the
    /// DA layer's.
    ///
    /// The block is signed before it is appended, and appended in memory
    /// only once signed: a refusal ([`ValidatorKey::sign_block`]) leaves the
    /// ledger as it was. The caller records the block durably and then
    /// [`checkpoint`](Self::checkpoint)s while still holding the ledger, so
    /// no service shows a root that a crash could take back; the signer
    /// signs only that block at its ordinal, after a restart too (#318,
    /// "Signing state").
    ///
    /// # Panics
    /// Under L1 sequencing, or if `key` is not the pinned validator.
    pub fn sequence_block(
        &mut self,
        sigils: &[Sigil],
        key: &ValidatorKey,
    ) -> Result<Option<L2Block>, DutyError> {
        assert_eq!(
            self.config.consensus.sequencing,
            Sequencing::Validator,
            "only a validator-sequenced ledger sequences blocks"
        );
        assert_eq!(
            self.config.validator,
            Some(key.service_key()),
            "blocks are signed by the pinned validator"
        );
        let publisher = PublisherId::from(&key.service_key());
        let mut candidates: Vec<(Sigil, PublisherId)> = sigils
            .iter()
            .filter(|sigil| {
                (self.root_at(sigil.anchor)).is_some_and(|anchor| sigil.verify(&anchor))
            })
            .map(|sigil| (*sigil, publisher))
            .collect();
        candidates.sort_by_key(|(sigil, _)| publication_order(sigil));
        let mut accepted = self.accept(&candidates, Sigil::published);
        if accepted.records.is_empty() {
            return Ok(None);
        }
        let ordinal = self.history_leaf_count();
        let built = self.build_block(&mut accepted.records);
        let leaf = history_leaf(block_height(ordinal), &built.smt_root, &built.sigil_root);
        let root = StateRoot(
            self.window
                .history()
                .frontier()
                .append(&leaf)
                .expect("the history has room")
                .root(),
        );
        let published: Vec<_> = accepted.sigils.iter().map(Sigil::published).collect();
        let signature = key.sign_block(&self.network, ordinal, &published, &root)?;
        self.append_block(block_height(ordinal), built, accepted.records);
        debug_assert_eq!(self.root(), root, "the root signed is the root appended");
        Ok(Some(L2Block {
            ordinal,
            sigils: accepted.sigils,
            root,
            signature,
        }))
    }

    /// Under validator sequencing, append the validator-sequenced `block`
    /// from a record holding its full signatures, such as the publisher's
    /// own log. Every sigil's own BIP340 signature is checked first, standing
    /// in for the aggregate of the batch that carries the block on the DA
    /// layer; then the block counts as a batched block does under ingest:
    /// only if it is the next one, the pinned validator signed it as this
    /// block, the rules accept every sigil in it, and appending it produces
    /// the root the validator signed.
    pub fn apply_block(&mut self, block: &L2Block) -> Result<(), BlockViolation> {
        if !block.verify_accounts(self) {
            return Err(BlockViolation::Refused(format!(
                "block {}: a sigil's signature does not verify",
                block.ordinal
            )));
        }
        self.apply_carried_block(&CarriedBlock::from(block))
    }

    /// Under validator sequencing, append the validator-sequenced `block`,
    /// which must be the next one. It counts only if the pinned validator
    /// signed it as this block, the rules accept every sigil in it, and
    /// appending it produces the root the validator signed. Its sigils are
    /// attributed to the validator, which is the publisher.
    ///
    /// **It does not check the sigils' account signatures**, which a
    /// carried block does not hold: the caller has, either with the
    /// aggregate of the batch the block came in ([`Batch::verify_accounts`],
    /// as [`Self::ingest_block`] does) or sigil by sigil
    /// ([`Self::apply_block`]). Hence private.
    ///
    /// All checks run against staged state before any live accumulator or
    /// append-only file changes.
    fn apply_carried_block(&mut self, block: &CarriedBlock) -> Result<(), BlockViolation> {
        let refuse = |why: &str| BlockViolation::Refused(format!("block {}: {why}", block.ordinal));
        if block.ordinal != self.history_leaf_count() {
            return Err(refuse("not the next block"));
        }
        self.check_block_header(block)?;
        let publisher = self
            .config
            .pinned_publisher()
            .expect("a block passes its header check only under a pinned validator");
        let candidates: Vec<_> = block
            .sigils
            .iter()
            .map(|sigil| (*sigil, publisher))
            .collect();
        let mut accepted = self.accept(&candidates, |sigil| *sigil);
        if accepted.rejected > 0 || accepted.records.is_empty() {
            return Err(refuse("the rules reject a sigil in it"));
        }
        let built = self.build_block(&mut accepted.records);
        let leaf = history_leaf(
            block_height(block.ordinal),
            &built.smt_root,
            &built.sigil_root,
        );
        let next = self.window.history().frontier().append(&leaf);
        if StateRoot(next.expect("the history has room").root()) != block.root {
            return Err(BlockViolation::WrongRoot(format!(
                "block {}: its body does not produce the root the validator signed",
                block.ordinal
            )));
        }
        self.append_block(block_height(block.ordinal), built, accepted.records);
        Ok(())
    }

    /// Record the durable DA source only. A candidate is considered when the
    /// scan visits its payload, never ahead of another candidate from a cache.
    fn defer_block(&mut self, height: u32, _block: CarriedBlock) {
        if self
            .deferred_from
            .is_none_or(|point| height < point.from_height)
        {
            self.deferred_from = Some(ReplayPoint {
                from_height: height,
                predecessor: self.cursor().filter(|cursor| cursor.height < height),
            });
        }
    }

    /// Process eligible blocks in payload order; replay deferred sources only
    /// after the complete DA block. Persistent state alone chooses the chain.
    ///
    /// A batch is authenticated whole or not at all
    /// ([`Self::batch_verifies`]): every block's header must pass, and then
    /// the one aggregate, before any block is applied or deferred. A batch
    /// that fails is rejected with every sigil it carries counted as
    /// rejected. Past that, each block stands alone: one the rules reject or
    /// that produces another root is rejected by itself, and the blocks
    /// applied before it stay. A batch of blocks the
    /// ledger already holds is not checked, since nothing is taken from it.
    /// The aggregate reads the root at each sigil's count from this ledger
    /// or the batch's earlier blocks. A batch whose first block is ahead of
    /// the ledger with a sigil anchored at a count neither has a root at
    /// yet is deferred on its headers alone, and checked whole when the
    /// replay re-reads its payload from the DA layer.
    fn ingest_batches(
        &mut self,
        height: u32,
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> BlockOutcome {
        let mut outcome = BlockOutcome {
            height,
            accepted: 0,
            rejected: 0,
            publishers: Vec::new(),
            root: self.root(),
        };
        for payload in payloads {
            let Some(batch) = Batch::decode(payload.as_ref()) else {
                outcome.rejected += 1;
                continue;
            };
            // A batch of blocks the ledger already holds has nothing to
            // take, so it is not checked at all.
            if batch
                .blocks
                .iter()
                .all(|block| block.ordinal < self.history_leaf_count())
            {
                continue;
            }
            // A batch whose first block is ahead of the ledger may carry
            // sigils anchored at counts this ledger has no root at yet: its
            // aggregate then waits for the replay that re-reads it, and its
            // headers are checked now.
            let ahead = batch.blocks[0].ordinal > self.history_leaf_count();
            let verifies = if ahead && !batch.has_anchor_roots(self) {
                (batch.blocks.iter()).all(|block| self.check_block_header(block).is_ok())
            } else {
                self.batch_verifies(&batch)
            };
            if !verifies {
                outcome.rejected += batch.sigils().count();
                continue;
            }
            // The batch verified, which is what `apply_carried_block`
            // requires of its caller.
            for block in batch.blocks {
                if block.ordinal < self.history_leaf_count() {
                    continue;
                }
                if block.ordinal > self.history_leaf_count() {
                    self.defer_block(height, block);
                    continue;
                }
                match self.apply_carried_block(&block) {
                    Ok(()) => note_applied(&mut outcome, &block, self.config.pinned_publisher()),
                    Err(_) => outcome.rejected += block.sigils.len(),
                }
            }
        }
        self.last_height = Some(height);
        outcome.root = self.root();
        outcome
    }
}

fn note_applied(outcome: &mut BlockOutcome, block: &CarriedBlock, publisher: Option<PublisherId>) {
    outcome.accepted += block.sigils.len();
    if let Some(publisher) = publisher
        && !outcome.publishers.contains(&publisher)
    {
        outcome.publishers.push(publisher);
    }
}

/// A block's window and sigil root, built before it is appended
/// ([`Ledger::build_block`]).
struct BuiltBlock {
    window: NextWindow,
    heads: Vec<(Nullifier, Digest)>,
    smt_root: Digest,
    sigil_root: Digest,
}

/// The window once a block is appended.
enum NextWindow {
    /// No block leaves it: it grows by the block ([`WindowState::grow`]).
    Grown,
    /// A block leaves it: rebuilt from the blocks that stay and this one.
    Rebuilt(Window),
}

/// A published sigil's pair `(d, t)` under its nullifier, as its record's
/// fields: what admission suppresses a repeat of.
type Pair = (Nullifier, Digest, LedgerRef, Tag);

/// The pair of a published sigil's record; `None` for the deposit sigil.
fn pair(record: &SigilRecord) -> Option<Pair> {
    record.publisher.map(|_| {
        (
            record.nullifier,
            record.commitment.0,
            record.anchor,
            record.t,
        )
    })
}

/// The candidates a block accepts: see [`Ledger::accept`].
struct Accepted<S> {
    records: Vec<SigilRecord>,
    sigils: Vec<S>,
    publishers: Vec<PublisherId>,
    rejected: usize,
}

/// Under validator sequencing a block's height is its ordinal, which the
/// history leaf stores as a `u32` height like a DA height under L1
/// sequencing. The ledger would take more than 4 billion blocks to overflow.
fn block_height(ordinal: u64) -> u32 {
    u32::try_from(ordinal).expect("block ordinals fit the history leaf's height")
}

/// Why [`Ledger::apply_block`] (or ingest) did not take a validator-sequenced
/// block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockViolation {
    /// Refused before anything changed.
    Refused(String),
    /// The supplied body would not reproduce its signed root. Nothing has
    /// changed; this is an ordinary rejection of unauthenticated contents.
    WrongRoot(String),
}

impl std::fmt::Display for BlockViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlockViolation::Refused(why) | BlockViolation::WrongRoot(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for BlockViolation {}

/// A historical non-inclusion proof: `nullifier` was absent from the
/// consensus window *as of* the nullifier-bearing block in `block`. The
/// snapshot's window root is authenticated by the block's history leaf, whose
/// root the validator signs as the current [`StateRoot`] — so old proofs
/// verify against the *current* signed root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoricalNonInclusion {
    /// The window snapshot, authenticated against the history tree.
    /// [`RangeNonInclusion`] uses its `ordinal` to check that a range's tiles
    /// overlap with no gap.
    pub block: BlockCommitment,
    /// The window leaf holding the nullifier under `block.smt_root`
    /// ([`Window::sighting`]); [`Self::verify`] reads it as absence.
    pub smt_proof: WindowSighting,
}

impl HistoricalNonInclusion {
    /// Verify against the (signed) current `history_root`: the snapshot root
    /// is genuine for its height at its ordinal, and the nullifier is absent
    /// from it.
    pub fn verify(&self, history_root: &Digest, nullifier: &Nullifier) -> bool {
        self.block.verify(history_root) && self.verify_smt(nullifier)
    }

    /// As [`Self::verify`], but the snapshot must be the **newest** history
    /// leaf — the current-window statement "unspent *now*". Without the tip
    /// bind, a snapshot from before a recent spend would pass as current.
    pub fn verify_tip(&self, history_root: &Digest, nullifier: &Nullifier) -> bool {
        self.block.newest(history_root) && self.verify_smt(nullifier)
    }

    /// What the proof shows of `nullifier` in the window as of `block`, if
    /// that block is genuine under `history_root`: absent, or present with
    /// its list head (`docs/shielded-csv-sigil-mac.md` §6.2).
    pub fn sighting(&self, history_root: &Digest, nullifier: &Nullifier) -> Option<Sighting> {
        if !self.block.verify(history_root) {
            return None;
        }
        Window::sighting(&self.block.smt_root, &nullifier.0, &self.smt_proof)
    }

    fn verify_smt(&self, nullifier: &Nullifier) -> bool {
        Window::verify_non_inclusion(&self.block.smt_root, &nullifier.0, &self.smt_proof)
    }
}

/// A range non-inclusion proof: `nullifier` was absent from the consensus
/// window across *every* nullifier-bearing block from an account's anchor up
/// to the tip — the lifetime-uniqueness statement, composed from overlapping
/// window snapshots ("tiles").
///
/// A window as of ordinal `o` covers ordinals `[o-B+1, o]`, so tiles spaced at
/// most `B` apart cover a contiguous range with no gap (see
/// [`RangeNonInclusion::verify`]). This is the unbounded-`Vec` (demo) form of
/// the spec's range proof; the eventual PCD folds the tiles into one
/// fixed-size recursive proof.
///
/// Both ends of the range are roots, and each is located in history by a
/// proof rather than by a number: the anchor by `anchor_block`, the newest
/// leaf of the anchor root, and the tip by the last tile, the newest leaf of
/// the root the tiles verify under. Every root has a newest leaf — the
/// genesis leaf at the least — so every range has both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeNonInclusion {
    /// The block the account's anchor root was taken right after — that
    /// root's newest leaf, which fixes the first ordinal the range must
    /// cover.
    pub anchor_block: BlockCommitment,
    /// The window tiles, oldest first; the last is the tip tile.
    pub tiles: Vec<HistoricalNonInclusion>,
}

impl RangeNonInclusion {
    /// Verify the tiles prove `nullifier` absent across every ordinal from
    /// `anchor`'s newest leaf to `history_root`'s, for consensus window
    /// `uniqueness_window` (`B`). In order: `anchor_block` is `anchor`'s newest
    /// leaf; every tile verifies against
    /// `history_root` for `nullifier`; the first tile's window reaches back to
    /// the anchor block; consecutive tiles advance by at most `B` (overlap —
    /// no block skipped); and the last tile is `history_root`'s newest leaf.
    ///
    /// # Precondition (soundness)
    ///
    /// `uniqueness_window` **must be the protocol's `B`**, held by the caller as a
    /// consensus rule rather than taken from wire data: an window root does not
    /// reveal how many blocks it aggregated, so a `B` larger than consensus
    /// accepts a gapped range. A smaller one only over-rejects.
    ///
    /// `anchor` **must be a prefix of `history_root`**. `anchor_block` is
    /// opened under `anchor` alone, and its ordinal is then used as an
    /// ordinal of `history_root`'s history; nothing here links the two
    /// roots. A caller has to hold that fact about its two roots, as an
    /// account holds its anchor a prefix of its ledger state.
    pub fn verify(
        &self,
        history_root: &Digest,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        uniqueness_window: u32,
    ) -> bool {
        if !self.anchor_block.newest(&anchor.digest()) {
            return false;
        }
        tiles_cover(
            &self.tiles,
            history_root,
            nullifier,
            self.anchor_block.ordinal,
            uniqueness_window,
        )
    }

    /// The last ordinal the range covers — the newest leaf of the root it
    /// verifies under. Meaningful only alongside a passing [`Self::verify`].
    pub fn tip_ordinal(&self) -> Option<u64> {
        self.tiles.last().map(|tile| tile.block.ordinal)
    }
}

/// Whether `tiles` prove `nullifier` absent across every ordinal from
/// `start` to `history_root`'s newest leaf, for consensus window
/// `uniqueness_window` (`B`, under the precondition of
/// [`RangeNonInclusion::verify`]): every tile verifies against
/// `history_root`, the first tile's window reaches back to `start`,
/// consecutive tiles advance by at most `B`, and the last tile is
/// `history_root`'s newest leaf. `start` is the caller's to authenticate.
pub fn tiles_cover(
    tiles: &[HistoricalNonInclusion],
    history_root: &Digest,
    nullifier: &Nullifier,
    start: u64,
    uniqueness_window: u32,
) -> bool {
    let Some(last) = tiles.last() else {
        return false;
    };
    let b = uniqueness_window as u64;
    let mut prev: Option<u64> = None;
    for tile in tiles {
        if !tile.verify(history_root, nullifier) {
            return false;
        }
        let o = tile.block.ordinal;
        // Every `ordinal` is an attacker-controlled wire field;
        // `saturating_add` keeps the bounds honest without overflowing on
        // adversarial values (which would panic under overflow-checks and
        // merely wrap otherwise).
        match prev {
            // First tile must cover the first block: start ∈ [o-B+1, o].
            None => {
                if o < start || o >= start.saturating_add(b) {
                    return false;
                }
            }
            // Strictly forward, and no gap (advance by at most B).
            Some(p) => {
                if o <= p || o > p.saturating_add(b) {
                    return false;
                }
            }
        }
        prev = Some(o);
    }
    // Coverage runs contiguously from `start`, so ending at the root's
    // newest leaf covers the whole range up to it.
    last.block.newest(history_root)
}

/// Full-history sigil queries, available only on a ledger that keeps the
/// records behind the history leaves ([`Archival`]). A pruned ([`Pruned`])
/// ledger has no such method — that is a compile error, not a runtime `None`.
impl Ledger<Archival> {
    /// Locate the sigil that spent `nullifier` anywhere in the full history
    /// and prove its inclusion, or `None` if it was never accepted.
    ///
    /// Returns the record (the block-tree leaf's preimage: nullifier,
    /// account-state commitment, anchor, publisher, tag and head — see [`SigilRecord::inclusion_leaf`]), the path to
    /// its block's sigil root, and the [`BlockCommitment`] binding that root
    /// at the block's history ordinal — so the proof attests *which
    /// transition* landed, *who submitted it*, and *in which block*. The
    /// block's history path is the one under [`Self::root_after`] the block:
    /// the block is that root's newest leaf.
    pub fn prove_nullifier_inclusion(&self, nullifier: &Nullifier) -> Option<SigilInclusion> {
        self.archived_nullifier_inclusion_from(nullifier, 0)
    }
}

impl<I: SigilStore> Ledger<I> {
    /// First occurrence at or after `start`; consult complete records on archival ledgers.
    pub fn canonical_nullifier_inclusion_from(
        &self,
        nullifier: &Nullifier,
        start: u64,
    ) -> Option<SigilInclusion> {
        if self.sigils.archival_log().is_some() {
            self.archived_nullifier_inclusion_from(nullifier, start)
        } else {
            self.recent_nullifier_inclusion_from(nullifier, start)
        }
    }

    fn archived_nullifier_inclusion_from(
        &self,
        nullifier: &Nullifier,
        start: u64,
    ) -> Option<SigilInclusion> {
        let log = self.sigils.archival_log()?;
        let (ordinal, index, record) = log.find_from(nullifier, start)?;
        let (height, smt_root) = log.block_meta(ordinal)?;
        let mut sigils = BlockSigils::default();
        sigils.batch_append(
            log.block_records(ordinal)?
                .iter()
                .map(SigilRecord::inclusion_leaf),
        );
        let block_proof = sigils.get_inclusion_proof(&u64::from(index))?;
        let block = BlockCommitment {
            height,
            ordinal,
            smt_root,
            sigil_root: sigils.get_root(),
            history_proof: self
                .window
                .history()
                .get_inclusion_proof_as_of(ordinal, ordinal + 1)?,
        };
        if self.window.history().retrieve(&ordinal) != Some(block.leaf()) {
            return None;
        }
        Some(SigilInclusion {
            record,
            block_proof,
            block,
        })
    }
}

/// Window queries, available on *every* ledger shape: the window answers the
/// window queries, the history tree the historical/range ones, and both are
/// maintained regardless of whether a node keeps sigil records.
impl<I: SigilStore> Ledger<I> {
    /// The newest block's [`BlockCommitment`] — the live window *is* its window
    /// snapshot. `None` while the ledger has no nullifier-bearing block.
    fn tip_block_commitment(&self) -> Option<BlockCommitment> {
        let ordinal = self.window.history().leaf_count().checked_sub(1)?;
        let entry = self.blocks.back()?;
        Some(BlockCommitment {
            height: entry.height,
            ordinal,
            smt_root: self.window.smt().get_root(),
            sigil_root: entry.sigil_root,
            history_proof: self.window.history().get_inclusion_proof(&ordinal)?,
        })
    }

    /// Non-inclusion of `nullifier` in the current consensus window, anchored
    /// at the tip history leaf (verify with
    /// [`HistoricalNonInclusion::verify_tip`]). There is always a tip leaf,
    /// the genesis leaf at the least.
    pub fn tip_non_inclusion(&self, nullifier: &Nullifier) -> HistoricalNonInclusion {
        let key = nullifier.0;
        HistoricalNonInclusion {
            block: self
                .tip_block_commitment()
                .expect("a history always has its genesis leaf"),
            smt_proof: self.window.smt().get_non_inclusion_proof(&key),
        }
    }

    /// Locate the sigil that spent `nullifier` within the retained blocks
    /// (`B'` reach) and prove its inclusion: the record, its path in the
    /// block's sigil tree, and the block's commitment at its history ordinal,
    /// under [`Self::root_after`] the block. This inspection query looks
    /// for the earliest retained occurrence. A payment lookup uses
    /// [`Self::recent_nullifier_inclusion_from`] with its history bound.
    ///
    /// Every shape serves this: the retained blocks carry their records, so
    /// recent inclusion needs no sigil log.
    pub fn recent_nullifier_inclusion(&self, nullifier: &Nullifier) -> Option<SigilInclusion> {
        self.recent_nullifier_inclusion_from(nullifier, self.first_retained_ordinal())
    }

    /// The first ordinal whose sigil records are retained in the live deque.
    pub fn first_retained_ordinal(&self) -> u64 {
        self.history_leaf_count() - self.blocks.len() as u64
    }

    /// First retained occurrence at or after `start`. A positive result is
    /// useful even if the requested start predates retention. A miss only
    /// shows absence from the retained blocks. The block is found through
    /// an index of nullifiers ([`Self::first_retained_holding`]), so a miss
    /// reads no block and a hit reads one, however many are retained.
    pub fn recent_nullifier_inclusion_from(
        &self,
        nullifier: &Nullifier,
        start: u64,
    ) -> Option<SigilInclusion> {
        let deque_start = self.first_retained_ordinal();
        let ordinal = self.first_retained_holding(nullifier, start)?;
        let entry = self
            .blocks
            .get(usize::try_from(ordinal.checked_sub(deque_start)?).ok()?)?;
        let position = entry
            .records
            .iter()
            .position(|record| &record.nullifier == nullifier)?;
        let mut sigils = BlockSigils::default();
        sigils.batch_append(entry.records.iter().map(SigilRecord::inclusion_leaf));
        Some(SigilInclusion {
            record: entry.records[position],
            block_proof: sigils.get_inclusion_proof(&(position as u64))?,
            block: self.retained_block_commitment(ordinal)?,
        })
    }

    /// Where the pair `entry` first landed under `nullifier`, as a published
    /// sigil, in a block at history ordinal `start` or later: its record's
    /// inclusion, the block opened as the newest of the ledger it made, and
    /// `rest`, the segment of the nullifier's entries accepted after it in
    /// that block (`docs/shielded-csv-sigil-mac.md` §4, §5). Read from the
    /// retained blocks or the sigil log; no window is opened. Fails
    /// [`NoLanding::NotKept`] when a block from `start` has left this
    /// ledger, so an earlier landing could be missed, and
    /// [`NoLanding::Absent`] when no block from `start` accepted the pair.
    pub fn landing(
        &self,
        nullifier: &Nullifier,
        entry: &Entry,
        start: u64,
    ) -> Result<(SigilInclusion, Digest), NoLanding> {
        let holding = |from| match self.sigils.archival_log() {
            Some(log) => log
                .find_from(nullifier, from)
                .map(|(ordinal, _, _)| ordinal),
            None => self.first_retained_holding(nullifier, from),
        };
        if start < self.first_retained_ordinal() && !self.sigils.keeps_block(start) {
            return Err(NoLanding::NotKept);
        }
        let mut from = start;
        while let Some(ordinal) = holding(from) {
            let records = self.kept_block_records(ordinal).ok_or(NoLanding::NotKept)?;
            let (at, ours): (Vec<usize>, Vec<Entry>) = (records.iter().enumerate())
                .filter(|(_, r)| &r.nullifier == nullifier && r.publisher.is_some())
                .map(|(at, r)| (at, r.entry()))
                .unzip();
            if let Some(i) = ours.iter().position(|e| e == entry) {
                let mut sigils = BlockSigils::default();
                sigils.batch_append(records.iter().map(SigilRecord::inclusion_leaf));
                let inclusion = SigilInclusion {
                    record: records[at[i]],
                    block_proof: (sigils.get_inclusion_proof(&(at[i] as u64)))
                        .ok_or(NoLanding::NotKept)?,
                    block: (self.retained_block_commitment(ordinal)).ok_or(NoLanding::NotKept)?,
                };
                return Ok((inclusion, list::segment(&ours[i + 1..])));
            }
            from = ordinal + 1;
        }
        Err(NoLanding::Absent)
    }

    /// The entries of `nullifier`'s list in each block with history ordinal
    /// in `first..=last` that has any, oldest first: every pair `(d, t)` in
    /// accepted order (`docs/shielded-csv-sigil-mac.md` §4, §6.3). `None`
    /// unless every block of the range is retained; `first = last + 1` is the
    /// empty range just past `last`.
    pub fn list_blocks(
        &self,
        nullifier: &Nullifier,
        first: u64,
        last: u64,
    ) -> Option<Vec<ListBlock>> {
        let retained = self.first_retained_ordinal();
        if first < retained || first > last + 1 || last >= self.history_leaf_count() {
            return None;
        }
        let blocks = self.blocks.iter().zip(retained..);
        let range = blocks
            .skip((first - retained) as usize)
            .take((last + 1 - first) as usize);
        Some(
            range
                .filter_map(|(entry, ordinal)| {
                    let entries: Vec<Entry> = entry
                        .records
                        .iter()
                        .filter(|record| {
                            record.nullifier == *nullifier && record.publisher.is_some()
                        })
                        .map(SigilRecord::entry)
                        .collect();
                    (!entries.is_empty()).then_some(ListBlock { ordinal, entries })
                })
                .collect(),
        )
    }

    /// The newest block with history ordinal in `first..=last` that has
    /// entries under `nullifier`, and the list head it left
    /// (`docs/shielded-csv-sigil-mac.md` §4); `Some(None)` if no block of the
    /// range has any. `None` if the retained part of the range has none and
    /// an older part is not retained.
    pub fn newest_list_block(
        &self,
        nullifier: &Nullifier,
        first: u64,
        last: u64,
    ) -> Option<Option<(ListBlock, Digest)>> {
        let retained = self.first_retained_ordinal();
        let Some(block) = self
            .list_blocks(nullifier, first.max(retained), last)?
            .pop()
        else {
            return (first >= retained).then_some(None);
        };
        let entry = self
            .blocks
            .get(usize::try_from(block.ordinal - retained).ok()?)?;
        let (_, head) = entry.heads.iter().find(|(n, _)| n == nullifier)?;
        Some(Some((block, *head)))
    }

    /// The first retained block at or after ordinal `start` that holds
    /// `nullifier`: from the index of retained nullifiers, or on a ledger
    /// with a sigil log from the log's own index, which covers the retained
    /// blocks and is searched from the first of them.
    /// A `start` past the tip holds nothing, and is answered before either
    /// index is read: the log turns an ordinal into a file offset.
    fn first_retained_holding(&self, nullifier: &Nullifier, start: u64) -> Option<u64> {
        if start >= self.history_leaf_count() {
            return None;
        }
        match &self.retained {
            Some(retained) => retained.first_from(nullifier, start),
            None => {
                let start = start.max(self.first_retained_ordinal());
                let (ordinal, _, _) = self.sigils.archival_log()?.find_from(nullifier, start)?;
                Some(ordinal)
            }
        }
    }

    /// The [`BlockCommitment`] of the retained block at history `ordinal`,
    /// with its history path under [`Self::root_after`] the block — the
    /// block as that root's newest leaf. `None` beyond retention.
    fn retained_block_commitment(&self, ordinal: u64) -> Option<BlockCommitment> {
        let deque_start = self.history_leaf_count() - self.blocks.len() as u64;
        let (height, smt_root, sigil_root) = match ordinal
            .checked_sub(deque_start)
            .and_then(|idx| self.blocks.get(usize::try_from(idx).ok()?))
        {
            Some(entry) => (entry.height, entry.smt_root, entry.sigil_root),
            // Beyond the deque only an archival ledger still serves the
            // block. Its leaf's preimage is read back as it was recorded,
            // the genesis block's like any other.
            None if self.sigils.keeps_block(ordinal) => self.openings.get(ordinal)?,
            None => return None,
        };
        Some(BlockCommitment {
            height,
            ordinal,
            smt_root,
            sigil_root,
            history_proof: self
                .window
                .history()
                .get_inclusion_proof_as_of(ordinal, ordinal + 1)?,
        })
    }

    /// A [`RangeNonInclusion`] for `nullifier` from the account anchor root
    /// `anchor` to the newest leaf of `end` — the lifetime-uniqueness proof,
    /// tiled from window snapshots one `B`-block hop at a time, with the
    /// anchor located by its root's newest block and every tile's history
    /// path under `end`, which may be the current root or any earlier one a
    /// client holds. `None` if either root is not one this history has had,
    /// if `end` is before `anchor`, or if an older hop has been pruned beyond
    /// retention (the caller falls back to an archive).
    pub fn range_non_inclusion(
        &self,
        nullifier: &Nullifier,
        anchor: &StateRoot,
        end: &StateRoot,
    ) -> Option<RangeNonInclusion> {
        serving::range_non_inclusion(self, nullifier, anchor, Some(end)).map(|served| served.range)
    }

    /// The number of leaves in the history tree: the genesis leaf plus one per
    /// nullifier-bearing block ever ingested. Clients address history by
    /// root; this is the position behind the current one.
    pub fn history_leaf_count(&self) -> u64 {
        self.window.history().leaf_count()
    }

    /// An append-only consistency proof for the history tree from
    /// `from_leaves` to `to_leaves` — that the signed root at `to_leaves` is a
    /// genuine extension of the client's anchored root at `from_leaves`. Lets
    /// a light client verify a new root is a real successor of one it already
    /// trusts, rather than a stale or forged root (see
    /// [`AppendOnlyAccumulator::verify_consistency`]).
    pub fn history_consistency_proof(
        &self,
        from_leaves: u64,
        to_leaves: u64,
    ) -> Option<HistoryExtension> {
        self.window
            .history()
            .get_extension_proof(from_leaves, to_leaves)
    }

    /// The [`LedgerRef`] behind a root this history has had; `None` for any
    /// other root.
    pub fn ledger_ref_of(&self, root: &StateRoot) -> Option<LedgerRef> {
        let (root, n) = self
            .window
            .history()
            .reference_at(self.history_leaf_count_of(&root.digest())?)?;
        Some(LedgerRef { root, n })
    }

    /// The leaf count at which the history tree had `root` — the point a
    /// client holding only a root needs to ask for a consistency proof from.
    /// `None` for a root this history never had. Constant-time against the
    /// index every [`WindowState`] keeps of its own roots.
    pub fn history_leaf_count_of(&self, root: &Digest) -> Option<u64> {
        self.window.leaf_count_of(root)
    }

    /// [`Self::history_consistency_proof`] between two roots this history
    /// has had, or a root and itself. `None` if either root is
    /// unknown or `to` is earlier than `from`.
    pub fn history_consistency_between_roots(
        &self,
        from: &Digest,
        to: &Digest,
    ) -> Option<HistoryExtension> {
        self.history_consistency_proof(
            self.history_leaf_count_of(from)?,
            self.history_leaf_count_of(to)?,
        )
    }

    /// The prover inputs for a range's tiles ([`serving::range_non_inclusion`]).
    fn proof_context(&self) -> ProofContext<'_> {
        ProofContext {
            blocks: &self.blocks,
            history: self.window.history(),
            live_smt: self.window.smt(),
            store: self.snapshot_store.as_ref(),
            uniqueness_window: self.config.consensus.uniqueness_window,
        }
    }
}

/// The signed root at each count this history has had
/// ([`Ledger::ledger_ref_at`]): the roots a node checks sigil signatures
/// against.
impl<I: SigilStore> AnchorRoots for Ledger<I> {
    fn root_at(&self, n: u64) -> Option<StateRoot> {
        self.ledger_ref_at(n).as_ref().map(StateRoot::of)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::ZERO_DIGEST;
    use crate::ledger::snapshots::SNAPSHOT_CACHE_ENTRIES;
    use crate::testing::{bundle, bundle_on, genesis_roots, sigil};

    /// A distinct, validly-signed filler sigil anchored at `anchor`, for
    /// histories longer than `A` blocks, where the fixture sigils' empty
    /// anchor goes stale.
    fn fresh_sigil(i: u128, anchor: LedgerRef) -> crate::claim::sigil::Sigil {
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&i.to_le_bytes());
        crate::resource::id::IDSeed(bytes)
            .genesis_privkey(&ZERO_DIGEST)
            .sign_account_state(
                &crate::claim::sigil::AccountStateCommitment::dummy(i),
                &anchor,
                [0; 16],
            )
    }

    /// The root the history had after `leaves` leaves — an anchor root a
    /// range can start from.
    fn root_at<I: SigilStore>(node: &Ledger<I>, leaves: u64) -> StateRoot {
        StateRoot(node.window().history().get_root_as_of(leaves).unwrap())
    }

    /// Every root the history has had opens to its pair, the pair signs as
    /// that root, and the genesis leaf is the newest of the genesis root.
    #[test]
    fn roots_open_to_their_ledger_refs() {
        let mut node = archival_test_node(2);
        node.ingest_block(1, [block(&[1])]);
        node.ingest_block(2, [block(&[2])]);
        for leaves in 1..=3 {
            let root = root_at(&node, leaves);
            let at = node.ledger_ref_of(&root).unwrap();
            assert_eq!((at.n, StateRoot::of(&at)), (leaves, root));
        }
        assert_eq!(node.ledger_ref_of(&StateRoot([7; 32])), None);
        let genesis = node.retained_block_commitment(0).unwrap();
        assert!(genesis.newest(&StateRoot::genesis().digest()));
        assert!(!genesis.newest(&node.root().digest()));
    }

    /// A signed DA payload carrying the fixture sigils for `indices`.
    fn block(indices: &[u128]) -> Vec<u8> {
        bundle(&indices.iter().map(|i| sigil(*i)).collect::<Vec<_>>())
    }

    fn archival_test_node(uniqueness_window: u32) -> Ledger<Archival> {
        Ledger::new_for_testing(LedgerConfig::new(uniqueness_window))
    }

    /// The tip history leaf carries the *live* window root: the leaf is
    /// recorded after the block's nullifiers are applied and after expiry, so
    /// the snapshot is current, not lagging the window by `B`. What reaches `B`
    /// back is a snapshot's non-inclusion *coverage*, not its age.
    #[test]
    fn tip_history_leaf_carries_the_live_smt_root() {
        let mut node = archival_test_node(3);
        // Well past the window, so expiry has run repeatedly.
        for height in 1..=10u32 {
            node.ingest_block(height, [block(&[height as u128])]);
        }
        let root = node.root();
        let leaves = node.history_leaf_count();
        let ordinal = leaves - 1;
        // A single-sigil block's sigil root: the tree over its one leaf,
        // which binds the head the window holds for its nullifier.
        let mut sigils = BlockSigils::default();
        sigils.append(
            SigilRecord {
                head: node.window().smt().head(&sigil(10).nullifier().0),
                ..SigilRecord::of(
                    &sigil(10),
                    LedgerRef::genesis(),
                    crate::testing::test_publisher().public(),
                )
            }
            .inclusion_leaf(),
        );
        let sigil_root = sigils.get_root();
        let leaf = history_leaf(
            node.last_height().unwrap(),
            &node.window().smt().get_root(),
            &sigil_root,
        );
        let proof = node
            .window()
            .history()
            .get_inclusion_proof(&ordinal)
            .expect("tip leaf");
        assert!(History::verify_inclusion_at(
            &root.digest(),
            &leaf,
            ordinal,
            &proof
        ));
    }

    /// Two published sigils of one nullifier in one block carry one head,
    /// the head the window holds for the nullifier after the block. The
    /// block's sigil root is rebuilt from its stored records, retained and
    /// logged alike, and records made from the sigils alone are matched to
    /// it.
    #[test]
    fn published_records_carry_their_list_head_after_the_block() {
        let mut node = archival_test_node(3);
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
        node.ingest_block(1, [bundle(&[mac(1), mac(2), sigil(1)])]);
        let ordinal = node.history_leaf_count() - 1;
        let entry = node.blocks.back().expect("the block");
        let head = |nullifier: &Nullifier| node.window().smt().head(&nullifier.0);
        let ours: Vec<_> = entry
            .records
            .iter()
            .filter(|record| record.nullifier == nullifier)
            .collect();
        assert_eq!(ours.len(), 2);
        assert_ne!(head(&nullifier), ZERO_DIGEST);
        assert!(ours.iter().all(|record| record.head == head(&nullifier)));
        assert!(
            entry
                .records
                .iter()
                .all(|record| record.head == head(&record.nullifier))
        );

        let rebuilt = |records: &[SigilRecord]| {
            let mut sigils = BlockSigils::default();
            sigils.batch_append(records.iter().map(SigilRecord::inclusion_leaf));
            sigils.get_root()
        };
        assert_eq!(rebuilt(&entry.records), entry.sigil_root);
        let logged = node.sigils().log().block_records(ordinal).expect("logged");
        assert_eq!(logged, entry.records);
        assert_eq!(
            Some(rebuilt(&logged)),
            node.openings.get(ordinal).map(|(_, _, root)| root)
        );

        let bare: Vec<_> = entry
            .records
            .iter()
            .map(|record| SigilRecord {
                head: ZERO_DIGEST,
                ..*record
            })
            .collect();
        assert_ne!(rebuilt(&bare), entry.sigil_root);
        assert_eq!(node.carried_records_root(&bare), Some(node.root()));
        assert_eq!(node.carried_records_root(&bare[1..]), None);
    }

    /// Blocks without accepted sigils advance `last_height` but not the
    /// history tree, so the tip leaf's height is the last *nullifier-bearing*
    /// height — what a verifier must reconstruct the leaf with.
    #[test]
    fn tip_leaf_carries_the_bearing_height_not_the_last_height() {
        let mut node = archival_test_node(3);
        node.ingest_block(1, [block(&[1])]);
        node.ingest_block(2, Vec::<Vec<u8>>::new());
        assert_eq!(node.last_height(), Some(2));

        let tile = node.tip_non_inclusion(&sigil(9).nullifier());
        assert_eq!(tile.block.height, 1);
        assert!(tile.verify_tip(&node.root().digest(), &sigil(9).nullifier()));

        // Reconstructing the leaf with the last ingested height fails.
        let mut wrong = tile;
        wrong.block.height = 2;
        assert!(!wrong.verify_tip(&node.root().digest(), &sigil(9).nullifier()));
    }

    /// A fresh ledger already has a leaf: the genesis leaf, at ordinal 0,
    /// under the genesis root. Its tile attests "nothing is spent", no sigil
    /// is in it, and the root is the protocol constant every wallet binds.
    #[test]
    fn a_fresh_ledger_serves_the_genesis_tile_and_signs_the_genesis_root() {
        let node = archival_test_node(3);
        assert_eq!(node.root(), StateRoot::genesis());
        assert_ne!(node.root().digest(), ZERO_DIGEST);
        assert_eq!(node.history_leaf_count(), 1);
        let tile = node.tip_non_inclusion(&sigil(1).nullifier());
        assert_eq!(tile.block.ordinal, 0);
        assert_eq!(tile.block.height, 0);
        assert!(tile.verify_tip(&node.root().digest(), &sigil(1).nullifier()));
        assert!(
            node.recent_nullifier_inclusion(&sigil(1).nullifier())
                .is_none()
        );
        // The genesis leaf is retained and logged like any block.
        assert_eq!(node.sigils().log().blocks(), 1);
        assert_eq!(node.sigils().log().len(), 0);
        assert!(node.anchor_is_fresh(1));
    }

    #[test]
    fn unverifiable_bundles_are_rejected_whole() {
        use crate::claim::sigil::encode_bundle;
        use crate::testing::{publisher_key, test_publisher};

        let mut node = archival_test_node(4);

        // A bundle whose sigil was altered after signing: the signature no
        // longer covers it, so the *whole* payload is dropped — none of its
        // sigils are accepted, exactly like an undecodable one.
        let mut tampered = test_publisher().sign(vec![sigil(1), sigil(2)], &genesis_roots);
        tampered.sigils[1].msg.0[0] ^= 1;
        let outcome = node.ingest_block(1, [encode_bundle(&tampered)]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
        assert!(outcome.publishers.is_empty());

        // The publisher authenticated this exact bundle, but one account
        // signature is for a different commitment. No sibling can land.
        let mut invalid = sigil(2);
        invalid.msg = sigil(3).msg;
        let bad_aggregate = test_publisher().sign(vec![sigil(1), invalid], &genesis_roots);
        let before = node.root();
        let outcome = node.ingest_block(1, [encode_bundle(&bad_aggregate)]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
        assert_eq!(node.root(), before);

        // With no publisher pinned, a bundle from any key is accepted as long
        // as its signature verifies under the key it names.
        let foreign = publisher_key(0x42);
        let outcome = node.ingest_block(
            2,
            [encode_bundle(&foreign.sign(vec![sigil(1)], &genesis_roots))],
        );
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));
        assert_eq!(outcome.publishers, vec![foreign.public().into()]);
    }

    /// With a publisher pinned, a correctly signed bundle under any other key
    /// is rejected whole and leaves the ledger untouched; the pinned
    /// publisher's bundles land as before.
    #[test]
    fn only_the_pinned_publisher_lands_bundles() {
        use crate::claim::sigil::encode_bundle;
        use crate::testing::{publisher_key, test_publisher};

        let mut node = Ledger::<Archival>::new_for_testing(LedgerConfig {
            publisher: Some(test_publisher().public()),
            ..LedgerConfig::new(4)
        });
        let foreign = publisher_key(0x42).sign(vec![sigil(1)], &genesis_roots);
        let outcome = node.ingest_block(1, [encode_bundle(&foreign)]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
        assert_eq!(node.root(), StateRoot::genesis());

        let outcome = node.ingest_block(2, [block(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));
    }

    #[test]
    fn accepted_sigils_are_attributed_to_their_publisher() {
        use crate::claim::sigil::encode_bundle;
        use crate::testing::publisher_key;

        let (alice, bob) = (publisher_key(1), publisher_key(2));
        let mut node = archival_test_node(4);
        let outcome = node.ingest_block(
            1,
            [
                encode_bundle(&alice.sign(vec![sigil(1)], &genesis_roots)),
                encode_bundle(&bob.sign(vec![sigil(2), sigil(3)], &genesis_roots)),
            ],
        );
        assert_eq!(outcome.accepted, 3);
        assert_eq!(
            outcome.publishers,
            vec![alice.public().into(), bob.public().into()]
        );

        // The attribution is durable: the sigil log records it per sigil, and
        // the block-tree leaf commits to it.
        let SigilInclusion {
            record,
            block_proof,
            block: block_commitment,
        } = node
            .prove_nullifier_inclusion(&sigil(2).nullifier())
            .unwrap();
        assert_eq!(record.publisher, Some(bob.public().into()));
        assert!(block_commitment.verify(&node.root().digest()));
        assert!(BlockSigils::verify_inclusion(
            &block_commitment.sigil_root,
            &record.inclusion_leaf(),
            &block_proof
        ));
        // ...and re-attributing it breaks the leaf.
        let mut relabelled = record;
        relabelled.publisher = Some(alice.public().into());
        assert!(!BlockSigils::verify_inclusion(
            &block_commitment.sigil_root,
            &relabelled.inclusion_leaf(),
            &block_proof
        ));
    }

    #[test]
    fn accepts_valid_bundles_and_rejects_malformed_payloads() {
        let mut node = archival_test_node(2);
        let outcome = node.ingest_block(
            1,
            [block(&[1, 2, 3]), vec![0xde, 0xad]], // second payload malformed
        );
        assert_eq!(outcome.accepted, 3);
        assert_eq!(outcome.rejected, 1);
        assert_ne!(outcome.root.digest(), ZERO_DIGEST);
    }

    #[test]
    fn double_spends_rejected_within_window_accepted_after_expiry() {
        let mut node = archival_test_node(2);

        let outcome = node.ingest_block(1, [block(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));

        // Same nullifier again: still in the window → rejected. Heights may
        // gap (the scanner skips blocks without publications); the window
        // counts nullifier-bearing blocks, not heights.
        let outcome = node.ingest_block(10, [block(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));

        // The fully rejected block did not occupy a window slot, so the
        // nullifier is still windowed no matter how far the height advances.
        let outcome = node.ingest_block(1000, [block(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));

        // One more nullifier-bearing block makes the next one block `1 + B`
        // (B=2): the window `(n − B, n]` for that block no longer holds block
        // 1, so its nullifier is spendable again exactly `B` blocks on, even
        // though the window still holds it until the block is recorded.
        node.ingest_block(1001, [block(&[2])]);
        assert!(node.window().is_spent(&sigil(1).nullifier()));
        assert!(!node.is_repeat(&sigil(1).published()));
        assert!(node.is_repeat(&sigil(2).published()));
        let outcome = node.ingest_block(1002, [block(&[1, 2])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 1));
        // The committed window at that block holds exactly the last B blocks.
        assert!(node.window().is_spent(&sigil(1).nullifier()));
        assert!(node.window().is_spent(&sigil(2).nullifier()));
        assert_eq!(node.sigils().log().blocks(), 4);
    }

    #[test]
    fn duplicates_within_one_block_are_rejected() {
        let mut node = archival_test_node(2);
        let outcome = node.ingest_block(1, [block(&[5]), block(&[5])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 1));
        // Within one bundle the repeat breaks the bundle's encoding, so the
        // whole bundle is rejected.
        let outcome = node.ingest_block(2, [block(&[6, 6])]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
    }

    /// A nullifier published again once out of the window has two landings;
    /// both the retained-block lookup and the full-history one answer with
    /// the first, which is the finalisation.
    #[test]
    fn inclusion_lookups_serve_the_first_landing_of_a_recurring_nullifier() {
        let mut node = Ledger::<Archival>::new_for_testing(LedgerConfig::with_retention(2, 8));
        node.ingest_block(1, [block(&[5])]);
        node.ingest_block(2, [block(&[6])]);
        // Block 3 is `1 + B`: the same nullifier is admitted again.
        let outcome = node.ingest_block(3, [block(&[5])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));

        let nullifier = sigil(5).nullifier();
        let recent = node.recent_nullifier_inclusion(&nullifier).unwrap().block;
        let archived = node.prove_nullifier_inclusion(&nullifier).unwrap().block;
        assert_eq!(recent.ordinal, 1);
        assert_eq!(archived.ordinal, 1);
        assert_eq!(recent, archived);
    }

    /// The retained-block lookup goes through an index of nullifiers. It
    /// answers as reading every retained block would: for nullifiers that
    /// recur within retention, from every start, after blocks have left
    /// retention, and on a ledger reopened from disk, whose index is rebuilt.
    /// The same on a ledger with a sigil log, which keeps no index of its
    /// own and asks the log's.
    #[test]
    fn the_retained_lookup_matches_a_read_of_every_retained_block() {
        check::<Pruned>("pruned");
        check::<Archival>("archival");
    }

    fn check<I: SigilStore>(shape: &str) {
        fn read_all<I: SigilStore>(
            node: &Ledger<I>,
            nullifier: &Nullifier,
            start: u64,
        ) -> Option<(SigilRecord, u64)> {
            let first = node.first_retained_ordinal();
            (first..).zip(&node.blocks).find_map(|(ordinal, entry)| {
                let record = entry.records.iter().find(|r| &r.nullifier == nullifier)?;
                (ordinal >= start).then_some((*record, ordinal))
            })
        }
        let dir = std::env::temp_dir().join(format!("scsv_retained_index_test_{shape}"));
        let _ = std::fs::remove_dir_all(&dir);
        // B = 2, five blocks retained: a nullifier spent every fourth block
        // sits in two retained blocks at once.
        let config = LedgerConfig::with_retention(2, 5);
        let mut hits = 0;
        for height in 1..=14u32 {
            let mut node = Ledger::<I>::open_for_testing(config, dir.clone()).unwrap();
            let spent = [1 + u128::from(height % 4), 10 + u128::from(height)];
            let outcome = node
                .commit_block(height, [height as u8; 32], [block(&spent)])
                .unwrap();
            assert_eq!(outcome.accepted, 2);
            let reopened = Ledger::<I>::open_for_testing(config, dir.clone()).unwrap();
            assert_eq!(
                node.retained.is_some(),
                node.sigils.archival_log().is_none()
            );
            for node in [&node, &reopened] {
                for n in (1..=4).chain(10..=25).chain([999]) {
                    let nullifier = sigil(n).nullifier();
                    for start in (0..=node.history_leaf_count() + 1).chain([u64::MAX]) {
                        let found = node.recent_nullifier_inclusion_from(&nullifier, start);
                        let expected = read_all(node, &nullifier, start);
                        assert_eq!(
                            found
                                .as_ref()
                                .map(|found| (found.record, found.block.ordinal)),
                            expected,
                            "{shape}: nullifier {n} from {start} at height {height}"
                        );
                        hits += usize::from(found.is_some());
                    }
                }
            }
        }
        assert!(hits > 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_a_sigil_whose_anchor_is_a_or_more_blocks_stale() {
        // `uniqueness_window` well above `A` so nothing expires from the window
        // mid-test — this is about the anchor-freshness check, not the
        // uniqueness window.
        let mut node = archival_test_node(MAX_ANCHOR_AGE * 2);
        for height in 1..=MAX_ANCHOR_AGE {
            // Distinct nullifiers, offset clear of `sigil(1)` below.
            node.ingest_block(height, [block(&[1_000_000 + height as u128])]);
        }
        assert_eq!(node.history_leaf_count(), u64::from(MAX_ANCHOR_AGE) + 1);

        // `sigil(1)` anchors at the genesis root — genuine `A` blocks ago,
        // exactly at the staleness boundary.
        let outcome = node.ingest_block(MAX_ANCHOR_AGE + 1, [block(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
    }

    #[test]
    fn accepts_a_sigil_whose_anchor_is_within_a_blocks() {
        let mut node = archival_test_node(MAX_ANCHOR_AGE * 2);
        for height in 1..MAX_ANCHOR_AGE {
            node.ingest_block(height, [block(&[1_000_000 + height as u128])]);
        }
        assert_eq!(node.history_leaf_count(), u64::from(MAX_ANCHOR_AGE));

        let outcome = node.ingest_block(MAX_ANCHOR_AGE, [block(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));
    }

    #[test]
    fn a_configured_max_anchor_age_bounds_anchor_freshness() {
        let mut node: Ledger<Archival> = Ledger::new_for_testing(LedgerConfig {
            consensus: Consensus::new(3, 8),
            ..LedgerConfig::new(8)
        });
        for height in 1..3 {
            node.ingest_block(height, [block(&[1_000_000 + height as u128])]);
        }
        assert!(node.anchor_is_fresh(1));
        node.ingest_block(3, [block(&[1_000_003])]);
        assert!(!node.anchor_is_fresh(1));
    }

    /// Scan a bundle into block `n = 1`, anchored one root back (`n − a = 1`,
    /// the tightest anchor), then scan the same bytes again — as a DA
    /// reorganisation does — beside a fresh filler in each later block up
    /// to `n + B`. Before `n + B` the replay is refused as spent. Returns
    /// whether the replay lands at `n + B`, where its nullifier has left the
    /// window, and the root after that block. A pair outside `A <= B` needs
    /// the unchecked constructor.
    fn replay_at_n_plus_b(max_anchor_age: u32, b: u32, retention: u32) -> (bool, StateRoot) {
        let config = LedgerConfig {
            consensus: Consensus::new(max_anchor_age, b),
            ..LedgerConfig::with_retention(b, retention)
        };
        let mut node: Ledger<Pruned> = if config.check_bounds().is_ok() {
            Ledger::new(config)
        } else {
            Ledger::new_for_testing(config)
        };
        let anchor = node.tip();
        let replayed = bundle(&[fresh_sigil(1, anchor)]);
        let replay = fresh_sigil(1, anchor).published();
        assert_eq!(node.ingest_block(1, [replayed.clone()]).accepted, 1);
        for k in 1..b {
            // Block `n + k` is still within both bounds: spent, and fresh.
            assert!(node.is_repeat(&replay));
            assert!(node.anchor_is_fresh(anchor.n));
            let filler = bundle(&[fresh_sigil(1_000 + u128::from(k), node.tip())]);
            let outcome = node.ingest_block(1 + k, [filler, replayed.clone()]);
            assert_eq!((outcome.accepted, outcome.rejected), (1, 1));
        }
        // Block `n + B`: the first whose window no longer holds block `n`.
        assert!(!node.is_repeat(&replay));
        let filler = bundle(&[fresh_sigil(2_000, node.tip())]);
        let outcome = node.ingest_block(1 + b, [filler, replayed]);
        (outcome.accepted == 2, outcome.root)
    }

    /// Re-scan idempotence holds at `A = B`: the replay leaves the window in
    /// the same block its anchor goes stale, whatever the retention. At
    /// `A = B + 1` the anchor is still fresh there and the bundle lands
    /// twice, which is why `Consensus::check_bounds` refuses `A > B`.
    #[test]
    fn a_rescanned_bundle_never_lands_twice_at_a_equal_to_b() {
        for b in 1..=3 {
            let (landed, minimal) = replay_at_n_plus_b(b, b, b);
            assert!(!landed);
            let (landed, retained) = replay_at_n_plus_b(b, b, b + 3);
            assert!(!landed);
            assert_eq!(minimal, retained);
            assert!(replay_at_n_plus_b(b + 1, b, b).0);
        }
    }

    /// The production constructors refuse a config outside
    /// `1 <= A <= B <= retention`: `new` panics, and `open` returns
    /// `InvalidInput` without creating the data directory.
    #[test]
    fn production_constructors_reject_invalid_bounds_before_touching_disk() {
        let dir = std::env::temp_dir().join("scsv_invalid_bounds_test");
        let _ = std::fs::remove_dir_all(&dir);
        for (a, b, retention) in [(0, 1, 1), (0, 0, 0), (1, 0, 1), (3, 2, 2), (1, 2, 1)] {
            let config = LedgerConfig {
                consensus: Consensus::new(a, b),
                retention,
                ..LedgerConfig::new(1)
            };
            assert!(std::panic::catch_unwind(|| Ledger::<Pruned>::new(config)).is_err());
            let Err(error) = Ledger::<Pruned>::open(config, dir.clone()) else {
                panic!("invalid bounds must be refused");
            };
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(!dir.exists(), "a refused config must not create a store");
        }
        let config = LedgerConfig {
            consensus: Consensus::new(1, 1),
            ..LedgerConfig::new(1)
        };
        assert_eq!(Ledger::<Pruned>::new(config).root(), StateRoot::genesis());
        assert_eq!(
            Ledger::<Pruned>::open(config, dir.clone()).unwrap().root(),
            StateRoot::genesis()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ledger_serves_both_proofs() {
        let mut node = archival_test_node(2);
        node.ingest_block(1, [block(&[1, 2])]);
        let root = node.root();

        // Inclusion of the first accepted sigil: block-tree path to the sigil
        // root, then the block's history leaf at its ordinal. The tree leaf is
        // the sigil commitment, not the bare nullifier.
        let SigilInclusion {
            record,
            block_proof,
            block: block_commitment,
        } = node
            .prove_nullifier_inclusion(&sigil(1).nullifier())
            .expect("accepted sigil");
        assert_eq!(block_commitment.ordinal, 1);
        assert_eq!(block_commitment.height, 1);
        assert!(block_commitment.verify(&root.digest()));
        assert!(BlockSigils::verify_inclusion(
            &block_commitment.sigil_root,
            &record.inclusion_leaf(),
            &block_proof
        ));
        assert!(!BlockSigils::verify_inclusion(
            &block_commitment.sigil_root,
            &sigil(1).nullifier().0,
            &block_proof
        ));
        // The ordinal is bound: the same commitment at another one fails.
        let mut moved = block_commitment;
        moved.ordinal = 0;
        assert!(!moved.verify(&root.digest()));

        // Non-inclusion of an unseen nullifier, anchored at the tip.
        let unseen = sigil(9).nullifier();
        let tile = node.tip_non_inclusion(&unseen);
        assert!(tile.verify_tip(&root.digest(), &unseen));

        // A spent nullifier has no valid non-inclusion proof.
        let spent = sigil(1).nullifier();
        let tile = node.tip_non_inclusion(&spent);
        assert!(!tile.verify_tip(&root.digest(), &spent));
    }

    #[test]
    fn window_expiry_restores_non_inclusion() {
        let mut node = archival_test_node(2);
        node.ingest_block(1, [block(&[1])]);
        let nullifier = sigil(1).nullifier();

        // Empty blocks do not advance the window: the nullifier stays in the
        // non-inclusion set.
        node.ingest_block(2, Vec::<Vec<u8>>::new());
        assert!(node.window().is_spent(&nullifier));

        // Two nullifier-bearing blocks push it past the window (B=2).
        node.ingest_block(3, [block(&[2])]);
        node.ingest_block(4, [block(&[3])]);

        let root = node.root();
        let tile = node.tip_non_inclusion(&nullifier);
        assert!(tile.verify_tip(&root.digest(), &nullifier));
        // The sigil log still holds the full history, genesis included.
        assert_eq!(node.sigils().log().len(), 3);
        assert_eq!(node.sigils().log().blocks(), 4);
    }

    /// A ledger with unbounded retention (so every historical window is
    /// rebuildable), like an archive.
    fn archival_node(uniqueness_window: u32) -> Ledger<Archival> {
        Ledger::new_for_testing(LedgerConfig::unbounded_retention(uniqueness_window))
    }

    #[test]
    fn range_non_inclusion_tiles_the_whole_span_across_windows() {
        // B = 2, six nullifier-bearing blocks. A fresh nullifier is absent from
        // every window, so a range from the first leaf to the tip verifies —
        // and it spans three windows, so it genuinely needs multiple tiles.
        let mut node = archival_node(2);
        for i in 1..=6u128 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let history_root = node.root().digest();
        let fresh = sigil(99).nullifier();

        let range = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();
        assert_eq!(
            range.tiles.len(),
            4,
            "genesis plus six blocks at B=2 tile into four hops"
        );
        assert!(range.verify(&history_root, &fresh, &StateRoot::genesis(), 2));

        // An anchor within one window of the tip collapses to a single tile
        // (the active-client case — no tiling needed).
        let anchor = root_at(&node, 6);
        let recent = node
            .range_non_inclusion(&fresh, &anchor, &node.root())
            .unwrap();
        assert_eq!(recent.tiles.len(), 1);
        assert!(recent.verify(&history_root, &fresh, &anchor, 2));
    }

    #[test]
    fn range_tiles_are_grid_aligned_and_shared_across_anchors() {
        // Tiles sit on the fixed B-grid (ordinals ≡ B-1 mod B) plus the tip,
        // so different anchors address the *same* snapshots — what lets the
        // snapshot cache amortize rebuilds across all clients.
        let mut node = archival_node(2);
        for i in 1..=7u128 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let history_root = node.root().digest();
        let fresh = sigil(99).nullifier();

        let ordinals = |range: &RangeNonInclusion| {
            range
                .tiles
                .iter()
                .map(|t| t.block.ordinal)
                .collect::<Vec<_>>()
        };
        let from_first = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();
        assert_eq!(ordinals(&from_first), [1, 3, 5, 7]);
        assert!(from_first.verify(&history_root, &fresh, &StateRoot::genesis(), 2));

        // A different anchor within the same grid cell lands on identical
        // tiles.
        let second = root_at(&node, 2);
        let from_second = node
            .range_non_inclusion(&fresh, &second, &node.root())
            .unwrap();
        assert_eq!(ordinals(&from_second), [1, 3, 5, 7]);
        assert!(from_second.verify(&history_root, &fresh, &second, 2));

        // A later anchor drops leading grid tiles but keeps the shared rest.
        let third = root_at(&node, 3);
        let from_third = node
            .range_non_inclusion(&fresh, &third, &node.root())
            .unwrap();
        assert_eq!(ordinals(&from_third), [3, 5, 7]);
        assert!(from_third.verify(&history_root, &fresh, &third, 2));
    }

    #[test]
    fn snapshot_cache_serves_identical_proofs_across_hits_and_evictions() {
        // More history ordinals than the cache holds, at B=1 so every ordinal
        // is its own snapshot: a full-history range churns the cache end to
        // end, and repeating it (cache hits, then re-rebuilds after eviction)
        // must reproduce the exact same proof as the first pass.
        let blocks = (SNAPSHOT_CACHE_ENTRIES + 4) as u128;
        let mut node = archival_node(1);
        for i in 1..=blocks {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let history_root = node.root().digest();
        let fresh = sigil(99).nullifier();

        let first = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();
        let second = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();
        assert_eq!(first, second);
        assert!(first.verify(&history_root, &fresh, &StateRoot::genesis(), 1));
    }

    /// An anchor the tip window covers is served by the tip tile alone, even
    /// when a grid ordinal sits between the anchor and the tip — no snapshot
    /// is materialized for a range a live proof already covers.
    #[test]
    fn range_within_the_tip_window_is_a_single_tip_tile() {
        // B = 3, ten blocks: ordinals 0..=9, grid {2, 5, 8}, tip 9.
        let mut node: Ledger<Archival> =
            Ledger::new_for_testing(LedgerConfig::with_retention(3, 8));
        for i in 1..=10u128 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let fresh = sigil(99).nullifier();

        // Anchor ordinal 8 (the root after 9 leaves): inside the tip window
        // [8, 10], with grid ordinal 8 at its edge.
        let anchor = root_at(&node, 9);
        let range = node
            .range_non_inclusion(&fresh, &anchor, &node.root())
            .unwrap();
        assert_eq!(range.tiles.len(), 1);
        assert_eq!(range.tiles[0].block.ordinal, 10);
        assert!(range.verify(&node.root().digest(), &fresh, &anchor, 3));

        // One block deeper (anchor ordinal 7) the tip no longer covers: the
        // grid tile appears again.
        let anchor = root_at(&node, 8);
        let range = node
            .range_non_inclusion(&fresh, &anchor, &node.root())
            .unwrap();
        assert_eq!(range.tiles.len(), 2);
        assert_eq!(range.tiles[0].block.ordinal, 8);
        assert!(range.verify(&node.root().digest(), &fresh, &anchor, 3));
    }

    #[test]
    fn range_non_inclusion_fails_for_a_nullifier_spent_mid_range() {
        // sigil(3) lands in block 3, inside the [1, tip] range — the tile whose
        // window covers that block carries it, so its non-inclusion fails and
        // the whole range is rejected.
        let mut node = archival_node(2);
        for i in 1..=6u128 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let history_root = node.root().digest();
        let spent = sigil(3).nullifier();

        let range = node
            .range_non_inclusion(&spent, &StateRoot::genesis(), &node.root())
            .unwrap();
        assert!(!range.verify(&history_root, &spent, &StateRoot::genesis(), 2));
    }

    #[test]
    fn range_non_inclusion_rejects_a_gap_and_a_tampered_ordinal() {
        let mut node = archival_node(2);
        for i in 1..=6u128 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let history_root = node.root().digest();
        let fresh = sigil(99).nullifier();

        // Dropping a middle tile leaves an uncovered stretch: the coverage
        // (overlap) check must reject it, even though the surviving tiles still
        // individually verify.
        let mut gapped = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();
        gapped.tiles.remove(1);
        assert!(!gapped.verify(&history_root, &fresh, &StateRoot::genesis(), 2));

        // A tile whose claimed ordinal is moved (to fake coverage) fails,
        // because the ordinal is bound into its history-tree proof.
        let mut forged = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();
        forged.tiles[0].block.ordinal += 1;
        assert!(!forged.verify(&history_root, &fresh, &StateRoot::genesis(), 2));

        // Dropping the tip tile leaves the range short of the root's newest
        // leaf, and swapping in a later anchor block to shrink the range fails
        // that block's opening under the anchor root.
        let mut short = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();
        short.tiles.pop();
        assert!(!short.verify(&history_root, &fresh, &StateRoot::genesis(), 2));
        let anchor = root_at(&node, 2);
        let mut shrunk = node
            .range_non_inclusion(&fresh, &anchor, &node.root())
            .unwrap();
        shrunk.anchor_block = node
            .range_non_inclusion(&fresh, &root_at(&node, 4), &node.root())
            .unwrap()
            .anchor_block;
        assert!(!shrunk.verify(&history_root, &fresh, &anchor, 2));
    }

    #[test]
    fn range_non_inclusion_is_none_when_an_older_hop_is_pruned() {
        // A pruned node (retention just past the window) cannot reach back to an
        // old anchor: the first hop's window is gone, so it returns None and a
        // client must fall back to an archive.
        let mut pruned = Ledger::<Archival>::new_for_testing(LedgerConfig::with_retention(2, 4));
        let mut archive = archival_node(2);
        for i in 1..=10u128 {
            pruned.ingest_block(i as u32, [block(&[i])]);
            archive.ingest_block(i as u32, [block(&[i])]);
        }
        let fresh = sigil(99).nullifier();

        // An anchor before the first leaf is beyond the pruned node's
        // retention…
        assert!(
            pruned
                .range_non_inclusion(&fresh, &StateRoot::genesis(), &pruned.root())
                .is_none()
        );
        // …but the archive still tiles the whole gap.
        let range = archive
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &archive.root())
            .unwrap();
        assert!(range.verify(&archive.root().digest(), &fresh, &StateRoot::genesis(), 2));
    }

    #[test]
    fn range_non_inclusion_with_unit_window_needs_one_tile_per_block() {
        // B = 1: every tile covers exactly one ordinal, so the range must carry
        // one tile per block and coverage is the tightest (advance by exactly 1).
        let mut node = archival_node(1);
        for i in 1..=5u128 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let history_root = node.root().digest();
        let fresh = sigil(99).nullifier();

        let range = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();
        assert_eq!(
            range.tiles.len(),
            6,
            "B=1 tiles one per block, genesis included"
        );
        assert!(range.verify(&history_root, &fresh, &StateRoot::genesis(), 1));
        // Removing any single tile opens a one-block gap the coverage rejects.
        let mut gapped = range.clone();
        gapped.tiles.remove(2);
        assert!(!gapped.verify(&history_root, &fresh, &StateRoot::genesis(), 1));
    }

    #[test]
    fn range_non_inclusion_verify_rejects_malformed_shapes() {
        let n = sigil(1).nullifier();
        let mut node = archival_node(2);
        node.ingest_block(1, [block(&[1])]);
        let anchor = root_at(&node, 1);
        let real = node.range_non_inclusion(&n, &anchor, &node.root()).unwrap();
        // Empty tiles.
        let mut empty = real.clone();
        empty.tiles.clear();
        assert!(!empty.verify(&node.root().digest(), &n, &anchor, 2));
        // An anchor block that is not the anchor root's newest leaf.
        assert!(!real.verify(&node.root().digest(), &n, &node.root(), 2));
        assert!(!real.verify(&node.root().digest(), &n, &StateRoot([7u8; 32]), 2));
    }

    #[test]
    fn range_non_inclusion_verify_trusts_the_callers_window() {
        // Tiles built for B=2. A caller passing a *larger* B still accepts them
        // (the looseness the response layer must guard against by binding B);
        // a *smaller* B rejects them (the 2-spaced tiles now look gapped). This
        // is why the range's soundness rests on the true consensus B.
        let mut node = archival_node(2);
        for i in 1..=6u128 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let history_root = node.root().digest();
        let fresh = sigil(99).nullifier();
        let range = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();

        assert!(range.verify(&history_root, &fresh, &StateRoot::genesis(), 2)); // true B
        assert!(range.verify(&history_root, &fresh, &StateRoot::genesis(), 3)); // larger B over-accepts
        assert!(!range.verify(&history_root, &fresh, &StateRoot::genesis(), 1)); // smaller B sees gaps
    }

    #[test]
    fn range_non_inclusion_verify_does_not_panic_on_saturating_inputs() {
        // A decoded proof with adversarial u64::MAX leaf/ordinal fields must be
        // rejected, not panic (overflow-checks are on under `cargo test`).
        let mut node = archival_node(2);
        for i in 1..=4u128 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let history_root = node.root().digest();
        let fresh = sigil(99).nullifier();
        let anchor = root_at(&node, 2);
        let mut range = node
            .range_non_inclusion(&fresh, &anchor, &node.root())
            .unwrap();

        // Blow up every wire field the coverage arithmetic touches.
        range.anchor_block.ordinal = u64::MAX;
        range.tiles[0].block.ordinal = u64::MAX;
        assert!(!range.verify(&history_root, &fresh, &anchor, 2));
        let mut range = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();
        range.tiles[0].block.ordinal = u64::MAX;
        assert!(!range.verify(&history_root, &fresh, &StateRoot::genesis(), 2));
    }

    /// Every root the history has had is found by root — as it is appended,
    /// and after a reopen indexes the persisted history on first use — and a
    /// root it never had is not.
    #[test]
    fn history_roots_are_found_by_root_across_appends_and_a_reopen() {
        let dir = std::env::temp_dir().join("scsv_root_index_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(4);

        let roots = {
            let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            assert_eq!(
                node.history_leaf_count_of(&StateRoot::genesis().digest()),
                Some(1)
            );
            let mut roots = Vec::new();
            for i in 1..=3u128 {
                node.commit_block(i as u32, [i as u8; 32], [block(&[i])])
                    .unwrap();
                roots.push(node.root().digest());
                assert_eq!(
                    node.history_leaf_count_of(&roots[i as usize - 1]),
                    Some(i as u64 + 1)
                );
            }
            roots
        };

        let node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        for (i, root) in roots.iter().enumerate() {
            assert_eq!(node.history_leaf_count_of(root), Some(i as u64 + 2));
        }
        assert_eq!(
            node.history_leaf_count_of(&StateRoot::genesis().digest()),
            Some(1)
        );
        assert_eq!(node.history_leaf_count_of(&ZERO_DIGEST), None);
        assert_eq!(node.history_leaf_count_of(&[7u8; 32]), None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `anchor_is_fresh` is the ingest rule asked ahead of time: the last
    /// `A` counts are fresh, the one before them is not, and neither is
    /// count 0, a history tree without its genesis leaf, nor a count past
    /// the tip.
    #[test]
    fn anchor_freshness_matches_the_ingest_rule() {
        let mut node = archival_node(2);
        assert!(node.anchor_is_fresh(1));
        assert!(!node.anchor_is_fresh(0));
        assert!(!node.anchor_is_fresh(2));
        let mut anchors = vec![node.tip()];
        for i in 1..=u128::from(MAX_ANCHOR_AGE) {
            let sigil = fresh_sigil(i, *anchors.last().unwrap());
            let outcome = node.ingest_block(i as u32, [bundle(&[sigil])]);
            assert_eq!(outcome.accepted, 1);
            anchors.push(node.tip());
        }
        // `A` blocks in, the genesis count is one too old...
        assert!(!node.anchor_is_fresh(1));
        // ...the count after the first block is the oldest fresh one, and the
        // tip is fresh.
        assert!(node.anchor_is_fresh(anchors[1].n));
        assert!(node.anchor_is_fresh(anchors.last().unwrap().n));
        assert!(!node.anchor_is_fresh(anchors.last().unwrap().n + 1));
        // Ingest agrees on both sides of the line: the stale sigil's root is
        // still in the history, so the bundle verifies and the sigil alone
        // is refused.
        let stale = fresh_sigil(1_000, anchors[0]);
        let fresh = fresh_sigil(1_001, anchors[1]);
        let payload = bundle_on(&[stale, fresh], &node);
        let outcome = node.ingest_block(MAX_ANCHOR_AGE + 1, [payload]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 1));
    }

    /// A sigil reads its anchor root off the ingesting ledger at its count.
    /// Beside an honest control: a count past the tip has no root, so the
    /// bundle's aggregate cannot be checked and the bundle is refused
    /// whole, and a sigil signed over another root at the same count fails
    /// its signature, refusing its bundle as any bad signature does.
    #[test]
    fn a_sigil_is_checked_against_the_ledgers_own_root_at_its_count() {
        let mut node = archival_node(4);
        node.ingest_block(1, [bundle(&[fresh_sigil(1, node.tip())])]);
        let tip = node.tip();
        let honest = bundle_on(&[fresh_sigil(2, tip), fresh_sigil(3, tip)], &node);
        let beyond = LedgerRef {
            n: tip.n + 1,
            ..tip
        };
        let ahead = bundle_on(&[fresh_sigil(4, tip), fresh_sigil(5, beyond)], &|n: u64| {
            node.root_at(n)
                .or((n == beyond.n).then(|| StateRoot::of(&beyond)))
        });
        let elsewhere = LedgerRef {
            root: [7; 32],
            ..tip
        };
        let forked = bundle_on(
            &[fresh_sigil(6, tip), fresh_sigil(7, elsewhere)],
            &|n: u64| match n == tip.n {
                true => Some(StateRoot::of(&elsewhere)),
                false => node.root_at(n),
            },
        );
        let before = node.root();
        for refused in [ahead, forked] {
            let outcome = node.ingest_block(2, [refused]);
            assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
            assert_eq!(node.root(), before);
        }
        let outcome = node.ingest_block(2, [honest]);
        assert_eq!((outcome.accepted, outcome.rejected), (2, 0));
    }

    /// The scan trail keeps the last `SCAN_TRAIL_LEN` scanned blocks, starts
    /// only on an empty ledger, survives a reopen, and rewinds to a fork
    /// point without touching the ledger.
    #[test]
    fn the_scan_trail_persists_and_rewinds() {
        let dir = std::env::temp_dir().join("scsv_scan_trail_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(4);
        let start = [8u32, 9].map(|height| Cursor {
            height,
            block_hash: [height as u8; 32],
        });
        let root = {
            let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            node.start_trail(&start).unwrap();
            node.start_trail(&[Cursor {
                height: 50,
                block_hash: [50u8; 32],
            }])
            .unwrap();
            assert_eq!(node.trail(), &start, "starts only once");
            for height in 10..40u32 {
                let payloads = if height == 12 {
                    vec![block(&[1])]
                } else {
                    vec![]
                };
                node.commit_block(height, [height as u8; 32], payloads)
                    .unwrap();
            }
            assert_eq!(node.trail().len(), SCAN_TRAIL_LEN);
            assert_eq!(
                node.trail().front().unwrap().height,
                40 - SCAN_TRAIL_LEN as u32
            );
            node.root()
        };

        // Blocks that accepted nothing checkpoint the trail only every
        // `SCAN_TRAIL_LEN` heights: the reopened trail ends at height 25.
        let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(node.cursor().unwrap().height, 25);
        node.rewind_trail(20).unwrap();
        assert_eq!(node.cursor().unwrap().height, 20);
        assert_eq!(node.root(), root);
        let reopened = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(reopened.cursor().unwrap().height, 20);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `accepted_root` finds the root after the block that accepted exactly
    /// this record, and nothing for the same nullifier under another sigil.
    #[test]
    fn accepted_root_matches_only_the_accepted_record() {
        use crate::testing::{sigil_anchored, test_publisher};
        let mut node = archival_test_node(4);
        node.ingest_block(1, [block(&[1])]);
        let after = node.root();
        node.ingest_block(2, [block(&[2])]);

        let record = SigilRecord::of(&sigil(1), LedgerRef::genesis(), test_publisher().public());
        assert_eq!(node.accepted_root(&record), Some(after));
        let other = SigilRecord::of(
            &sigil_anchored(1, node.ledger_ref_of(&after).unwrap()),
            node.ledger_ref_of(&after).unwrap(),
            test_publisher().public(),
        );
        assert_eq!(other.nullifier, record.nullifier);
        assert_eq!(node.accepted_root(&other), None);
    }

    /// The bounded lookup finds a record only in the blocks it is given.
    #[test]
    fn accepted_between_reads_only_the_named_blocks() {
        use crate::testing::{sigil_anchored, test_publisher};
        let mut node = archival_test_node(4);
        node.ingest_block(1, [block(&[1])]);
        let after = node.root();
        node.ingest_block(2, [block(&[2])]);
        node.ingest_block(3, [block(&[3])]);

        let record = SigilRecord::of(&sigil(2), LedgerRef::genesis(), test_publisher().public());
        assert!(node.accepted_between(&record, 2, 2));
        assert!(node.accepted_between(&record, 1, 3));
        assert!(node.accepted_between(&record, 0, u64::MAX));
        assert!(!node.accepted_between(&record, 1, 1));
        assert!(!node.accepted_between(&record, 3, 3));
        assert!(!node.accepted_between(&record, 3, 2));
        assert!(!node.accepted_between(&record, 9, 12));
        // A start beyond the tip names no block, however far: nothing is
        // narrowed into a retained one, on a 32-bit target either.
        let far = node.first_retained_ordinal() + (1 << 32);
        assert!(!node.accepted_between(&record, far, u64::MAX));
        assert!(!node.accepted_between(&record, node.history_leaf_count(), u64::MAX));
        let other = SigilRecord::of(
            &sigil_anchored(2, node.ledger_ref_of(&after).unwrap()),
            node.ledger_ref_of(&after).unwrap(),
            test_publisher().public(),
        );
        assert!(!node.accepted_between(&other, 0, u64::MAX));
    }

    /// A record is ruled out only over blocks that are all still retained.
    #[test]
    fn accepted_none_between_needs_the_whole_range_retained() {
        use crate::testing::test_publisher;
        let mut node = Ledger::<Pruned>::new_for_testing(LedgerConfig::with_retention(2, 2));
        for i in 1..=4 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let record =
            |i| SigilRecord::of(&sigil(i), LedgerRef::genesis(), test_publisher().public());
        assert_eq!(node.first_retained_ordinal(), 3);
        assert!(node.accepted_none_between(&[record(9)], 3, 4));
        assert!(node.accepted_none_between(&[record(9)], 3, u64::MAX));
        assert!(!node.accepted_none_between(&[record(9), record(4)], 3, 4));
        assert!(node.accepted_none_between(&[record(4)], 3, 3));
        // Block 2 is gone: nothing can be said of it.
        assert!(!node.accepted_none_between(&[record(9)], 2, 4));
        // Blocks beyond the tip do not exist, so none accepted anything.
        let far = node.first_retained_ordinal() + (1 << 32);
        assert!(node.accepted_none_between(&[record(4)], far, u64::MAX));
        assert!(node.accepted_none_between(&[record(4)], 5, u64::MAX));
    }

    /// The consensus and the DA marker are part of the checkpoint: reopening
    /// a directory under another version, `A`, `B` or marker is refused.
    #[test]
    fn reopening_under_another_consensus_is_refused() {
        let dir = std::env::temp_dir().join("scsv_consensus_parameters_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(4);
        Ledger::<Archival>::open_for_testing(config, dir.clone())
            .unwrap()
            .commit_block(1, [1u8; 32], [block(&[1])])
            .unwrap();
        for other in [
            LedgerConfig::new(5),
            LedgerConfig {
                consensus: Consensus {
                    max_anchor_age: config.consensus.max_anchor_age - 1,
                    ..config.consensus
                },
                ..config
            },
            LedgerConfig {
                consensus: Consensus {
                    version: config.consensus.version + 1,
                    ..config.consensus
                },
                ..config
            },
            LedgerConfig {
                marker: "5c06",
                ..config
            },
        ] {
            let Err(err) = Ledger::<Archival>::open_for_testing(other, dir.clone()) else {
                panic!("reopening under another consensus must fail");
            };
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
        assert!(Ledger::<Archival>::open_for_testing(config, dir.clone()).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A checkpoint is reopened only under the network identity it recorded.
    #[test]
    fn reopening_under_another_network_identity_is_refused() {
        let dir = std::env::temp_dir().join(format!("scsv_network_id_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig {
            marker: "5c05",
            unbound_for_testing: false,
            ..LedgerConfig::new(4)
        };
        let genesis = StateRoot::genesis_of(&config.network());
        assert_ne!(genesis, StateRoot::genesis());
        let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(node.root(), genesis);
        // The genesis block opens as an ordinary history leaf whose
        // sigil-root field is the network's identity.
        let opened = node.retained_block_commitment(0).unwrap();
        assert_eq!(opened.sigil_root, config.network().0);
        assert!(opened.newest(&genesis.digest()));
        node.commit_block(
            1,
            [1u8; 32],
            [bundle(&[crate::testing::sigil_anchored(
                1,
                LedgerRef::genesis_of(&config.network()),
            )])],
        )
        .unwrap();
        let tip = node.root();
        assert_ne!(tip, genesis);
        drop(node);
        for (other, named) in [
            (
                LedgerConfig {
                    publisher: Some(crate::testing::publisher_key(7).public()),
                    ..config
                },
                "pinned publisher",
            ),
            (
                LedgerConfig {
                    marker: "5c06",
                    ..config
                },
                "DA marker",
            ),
        ] {
            assert_ne!(other.network(), config.network());
            let Err(err) = Ledger::<Archival>::open_for_testing(other, dir.clone()) else {
                panic!("reopening under another identity must fail");
            };
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(err.to_string().contains(named), "{err}");
        }
        let unbound = LedgerConfig {
            unbound_for_testing: true,
            ..config
        };
        let Err(err) = Ledger::<Archival>::open_for_testing(unbound, dir.clone()) else {
            panic!("reopening under another network identity must fail");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("different network identity"),
            "{err}"
        );
        let node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(node.root(), tip);
        assert_eq!(node.network(), config.network());
        assert_eq!(node.root_after(0), Some(genesis));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An archival ledger whose retention no longer covers the genesis
    /// block still opens it, with the network's identity where a block has
    /// its sigil root: leaves are opened from their recorded preimages, not
    /// recomputed from a block's sigils. A later block opens the same way.
    #[test]
    fn an_archival_ledger_opens_the_genesis_block_past_retention() {
        let config = LedgerConfig {
            marker: "5c05",
            unbound_for_testing: false,
            ..LedgerConfig::with_retention(2, 2)
        };
        let mut node = Ledger::<Archival>::new_for_testing(config);
        let genesis = node.root();
        for height in 1..=4u32 {
            let sigil = crate::testing::sigil_anchored(height as u128, node.tip());
            node.ingest_block(height, [bundle(&[sigil])]);
        }
        assert_eq!(node.blocks.len(), 2, "the genesis block left the deque");
        let opened = node.retained_block_commitment(0).unwrap();
        assert_eq!(opened.sigil_root, config.network().0);
        assert_eq!(opened.leaf(), genesis_leaf(&config.network()));
        assert!(opened.newest(&genesis.digest()));
        let first = node.retained_block_commitment(1).unwrap();
        assert!(first.newest(&node.root_after(1).unwrap().digest()));
        // A pruned ledger serves nothing past its retention.
        let mut pruned = Ledger::<Pruned>::new_for_testing(config);
        for height in 1..=4u32 {
            let sigil = crate::testing::sigil_anchored(height as u128, pruned.tip());
            pruned.ingest_block(height, [bundle(&[sigil])]);
        }
        assert!(pruned.retained_block_commitment(0).is_none());
        assert!(pruned.retained_block_commitment(3).is_some());
    }

    /// The layout is unchanged by count-bound history roots. The saved consensus
    /// must reject old-root data before restoration can trim its crash tail.
    #[test]
    fn old_root_consensus_is_refused_before_restoring_same_format_files() {
        // Published versions 7 and 8 share this store shape; the version
        // guard must run before opening files can trim a crash tail.
        for version in [2, 7, 8] {
            let dir = std::env::temp_dir().join(format!("scsv_old_root_consensus_test_{version}"));
            let _ = std::fs::remove_dir_all(&dir);
            let config = LedgerConfig::new(4);
            let old_config = LedgerConfig {
                consensus: Consensus {
                    version,
                    ..config.consensus
                },
                ..config
            };
            Ledger::<Archival>::open_for_testing(old_config, dir.clone())
                .unwrap()
                .commit_block(1, [1; 32], [block(&[1])])
                .unwrap();
            let path = dir.join("history/mmr_nodes");
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(&[0xaa; 17])
                .unwrap();
            let before = std::fs::read(&path).unwrap();
            let Err(error) = Ledger::<Archival>::open_for_testing(config, dir.clone()) else {
                panic!("older consensus data must not reopen under the current rules");
            };
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("under consensus"));
            assert_eq!(std::fs::read(path).unwrap(), before);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn scan_start_height_is_immutable_and_matching_state_resumes() {
        let dir = std::env::temp_dir().join("scsv_scan_start_identity_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig {
            scan_start_height: Some(100),
            ..LedgerConfig::new(4)
        };
        let root = {
            let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            node.commit_block(100, [100; 32], [block(&[1])]).unwrap();
            node.root()
        };
        let checkpoint = std::fs::read(dir.join(SIDECAR_FILE)).unwrap();
        let other = LedgerConfig {
            scan_start_height: Some(101),
            ..config
        };
        let Err(error) = Ledger::<Archival>::open_for_testing(other, dir.clone()) else {
            panic!("changing the network's historical replay boundary must be refused");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("DA height 100"), "{error}");
        assert!(
            error.to_string().contains("reopened from DA height 101"),
            "{error}"
        );
        assert_eq!(std::fs::read(dir.join(SIDECAR_FILE)).unwrap(), checkpoint);

        let mut resumed = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(resumed.config().scan_start_height, Some(100));
        assert_eq!(resumed.root(), root);
        assert_eq!(resumed.cursor().unwrap().height, 100);
        resumed.commit_block(101, [101; 32], [block(&[2])]).unwrap();
        let mut uninterrupted = Ledger::<Archival>::new_for_testing(config);
        uninterrupted.ingest_block(100, [block(&[1])]);
        uninterrupted.ingest_block(101, [block(&[2])]);
        assert_eq!(resumed.root(), uninterrupted.root());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_empty_start_checkpoint_preserves_the_configured_boundary() {
        // An unset bootstrap policy and explicit genesis replay are distinct,
        // even before either has scanned its first DA block.
        let starts = [None, Some(0), Some(37)];
        for (case, scan_start_height) in starts.into_iter().enumerate() {
            let dir = std::env::temp_dir().join(format!("scsv_empty_scan_start_test_{case}"));
            let _ = std::fs::remove_dir_all(&dir);
            let config = LedgerConfig {
                scan_start_height,
                ..LedgerConfig::new(4)
            };
            {
                let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
                assert!(!node.has_checkpoint());
                node.start_trail(&[]).unwrap();
                assert!(node.has_checkpoint());
                assert_eq!(node.cursor(), None);
            }
            let saved = Sidecar::load(&dir).unwrap();
            assert_eq!(saved.scan_start_height, scan_start_height);
            assert!(saved.consensus.is_some());
            let checkpoint = std::fs::read(dir.join(SIDECAR_FILE)).unwrap();
            for other in starts {
                if other == scan_start_height {
                    continue;
                }
                let Err(error) = Ledger::<Archival>::open_for_testing(
                    LedgerConfig {
                        scan_start_height: other,
                        ..config
                    },
                    dir.clone(),
                ) else {
                    panic!("changing a checkpointed bootstrap policy must be refused");
                };
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert!(error.to_string().contains("reopened from"), "{error}");
                assert_eq!(std::fs::read(dir.join(SIDECAR_FILE)).unwrap(), checkpoint);
            }
            let mut resumed = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            assert!(resumed.has_checkpoint());
            assert_eq!(resumed.cursor(), None);
            assert_eq!(resumed.root(), StateRoot::genesis());
            resumed
                .start_trail(&[Cursor {
                    height: 123,
                    block_hash: [123; 32],
                }])
                .unwrap();
            assert_eq!(resumed.cursor(), None, "the chosen empty boundary is final");
            let _ = std::fs::remove_dir_all(dir);
        }
        let mut memory = Ledger::<Pruned>::new_for_testing(LedgerConfig::new(4));
        assert!(!memory.has_checkpoint());
        memory.start_trail(&[]).unwrap();
        assert!(memory.has_checkpoint());
    }

    #[test]
    fn unset_scan_start_resumes_the_saved_tip_bootstrap_cursor() {
        let dir = std::env::temp_dir().join("scsv_tip_bootstrap_resume_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(4);
        assert_eq!(config.scan_start_height, None);
        let cursor = Cursor {
            height: 123,
            block_hash: [123; 32],
        };
        {
            let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            node.start_trail(&[cursor]).unwrap();
        }
        let mut resumed = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(resumed.cursor(), Some(cursor));
        resumed.commit_block(124, [124; 32], [block(&[1])]).unwrap();
        let root = resumed.root();
        drop(resumed);
        let resumed = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(resumed.cursor().unwrap().height, 124);
        assert_eq!(resumed.root(), root);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn open_refuses_the_previous_mandatory_scan_start_layout() {
        // Format 13 encoded an unconditional u32 at this position. Even a
        // zero there must not be reinterpreted as the new `None` policy.
        #[derive(Serialize)]
        struct PreviousSidecar<'a> {
            format: u32,
            block_log: &'a BlockLogCheckpoint,
            last_height: Option<u32>,
            trail: &'a VecDeque<Cursor>,
            sigils: &'a Option<SigilCheckpoint>,
            history_counts: Option<(u64, u64)>,
            consensus: Option<Consensus>,
            marker: &'a str,
            scan_start_height: u32,
            publisher: Option<PublisherId>,
        }
        let dir = std::env::temp_dir().join("scsv_previous_scan_start_layout_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(4);
        {
            let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            node.commit_block(1, [1; 32], [block(&[1])]).unwrap();
        }
        let saved = Sidecar::load(&dir).unwrap();
        let previous = PreviousSidecar {
            format: 15,
            block_log: &saved.block_log,
            last_height: saved.last_height,
            trail: &saved.trail,
            sigils: &saved.sigils,
            history_counts: saved.history_counts,
            consensus: saved.consensus,
            marker: &saved.marker,
            scan_start_height: 0,
            publisher: saved.publisher,
        };
        let bytes = bincode::serde::encode_to_vec(previous, bincode::config::standard()).unwrap();
        std::fs::write(dir.join(SIDECAR_FILE), &bytes).unwrap();
        let history_path = dir.join("history/mmr_nodes");
        let history = std::fs::read(&history_path).unwrap();
        let Err(error) = Ledger::<Archival>::open_for_testing(config, dir.clone()) else {
            panic!("the old mandatory-start layout must not become tip bootstrap");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error
                .to_string()
                .contains(&format!("format {SIDECAR_FORMAT}")),
            "{error}"
        );
        assert_eq!(std::fs::read(dir.join(SIDECAR_FILE)).unwrap(), bytes);
        assert_eq!(std::fs::read(history_path).unwrap(), history);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The pinned publisher is part of the checkpoint: reopening a directory
    /// under another one (or none) is refused.
    #[test]
    fn reopening_under_another_publisher_is_refused() {
        use crate::testing::{publisher_key, test_publisher};
        let dir = std::env::temp_dir().join("scsv_publisher_pin_test");
        let _ = std::fs::remove_dir_all(&dir);
        let pinned = LedgerConfig {
            publisher: Some(test_publisher().public()),
            ..LedgerConfig::new(4)
        };
        Ledger::<Archival>::open_for_testing(pinned, dir.clone())
            .unwrap()
            .commit_block(1, [1u8; 32], [block(&[1])])
            .unwrap();
        for other in [
            LedgerConfig {
                publisher: Some(publisher_key(9).public()),
                ..pinned
            },
            LedgerConfig::new(4),
        ] {
            let Err(err) = Ledger::<Archival>::open_for_testing(other, dir.clone()) else {
                panic!("reopening under another publisher must fail");
            };
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
        assert!(Ledger::<Archival>::open_for_testing(pinned, dir.clone()).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Under validator sequencing the checkpoint holds the effective
    /// publisher, the validator's service ID. A configuration that leaves
    /// `publisher` unset and one that names an L1 publisher key are the same
    /// network, so a directory checkpointed under either reopens under the
    /// other.
    #[test]
    fn a_validator_sequenced_checkpoint_reopens_however_the_publisher_is_spelled() {
        let omitted = sequenced_config(4);
        let explicit = LedgerConfig {
            publisher: Some(crate::testing::test_publisher().public()),
            ..omitted
        };
        assert_eq!(omitted.network(), explicit.network());
        for (name, first, second) in [
            ("omitted", omitted, explicit),
            ("explicit", explicit, omitted),
        ] {
            let dir = std::env::temp_dir().join(format!("scsv_l2_publisher_spelling_{name}"));
            let _ = std::fs::remove_dir_all(&dir);
            Ledger::<Archival>::open_for_testing(first, dir.clone())
                .unwrap()
                .checkpoint()
                .unwrap();
            // The other spelling reopens it, and a checkpoint it writes
            // reopens under the first.
            Ledger::<Archival>::open_for_testing(second, dir.clone())
                .expect("the same network reopens its checkpoint")
                .checkpoint()
                .unwrap();
            assert!(Ledger::<Archival>::open_for_testing(first, dir.clone()).is_ok());
            // Another validator is another network.
            let other = LedgerConfig {
                validator: Some(crate::testing::validator_key(9).service_key()),
                ..omitted
            };
            assert!(Ledger::<Archival>::open_for_testing(other, dir.clone()).is_err());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Under validator sequencing [`LedgerConfig::publisher`] is ignored: a
    /// sigil the ledger sequenced is its own under the validator's key,
    /// whatever that field holds, and under no other.
    #[test]
    fn a_sequenced_sigil_is_accepted_under_the_validator_whatever_publisher_is_configured() {
        use crate::testing::{publisher_key, test_validator};
        let stray = publisher_key(9).public();
        let mut node = Ledger::<Archival>::new_for_testing(LedgerConfig {
            publisher: Some(stray),
            ..sequenced_config(8)
        });
        let block = sequence(&mut node, &[sigil(1)]);
        let validator = crate::claim::sigil::PublisherId::from(&test_validator().service_key());
        assert_eq!(
            node.accepted_root(&SigilRecord::of(&sigil(1), LedgerRef::genesis(), validator)),
            Some(block.root)
        );
        assert_eq!(
            node.accepted_root(&SigilRecord::of(&sigil(1), LedgerRef::genesis(), stray)),
            None
        );
    }

    /// A validator-sequenced ledger pinned to the test validator, which is
    /// also its publisher, with a window of `B`.
    fn sequenced_config(uniqueness_window: u32) -> LedgerConfig {
        use crate::testing::test_validator;
        LedgerConfig {
            consensus: Consensus::new(MAX_ANCHOR_AGE.min(uniqueness_window), uniqueness_window)
                .with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(uniqueness_window)
        }
    }

    /// Sequence `sigils` into the validator's ledger, returning the block.
    fn sequence(node: &mut Ledger<Archival>, sigils: &[crate::claim::sigil::Sigil]) -> L2Block {
        use crate::testing::test_validator;
        node.sequence_block(sigils, &test_validator())
            .unwrap()
            .expect("an admissible block")
    }

    /// The validator's blocks, posted in batches, rebuild the same ledger on
    /// a node that only scans: every root it signed is reproduced, a batch
    /// re-presenting held blocks changes nothing, and a block arriving
    /// ahead of its predecessor waits for it.
    #[test]
    fn carried_blocks_replay_to_the_validator_s_roots() {
        let mut validator = Ledger::<Archival>::new_for_testing(sequenced_config(8));
        let first = sequence(&mut validator, &[sigil(1), sigil(2)]);
        let second = sequence(&mut validator, &[sigil(3)]);
        let third = sequence(&mut validator, &[sigil(4)]);
        assert_eq!((first.ordinal, second.ordinal, third.ordinal), (1, 2, 3));
        // Sequencing signs at once; it does not move the DA scan.
        assert_eq!(validator.last_height(), None);
        assert_eq!(third.root, validator.root());

        let mut follower = Ledger::<Archival>::new_for_testing(sequenced_config(8));
        let later = Batch::encode_blocks(std::slice::from_ref(&third), &genesis_roots);
        let outcome = follower.ingest_block(5, [&later]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 0));
        assert_eq!(
            follower.history_leaf_count(),
            1,
            "block 3 waits for 1 and 2"
        );
        let earlier = Batch::encode_blocks(&[first.clone(), second.clone()], &genesis_roots);
        let outcome = follower.ingest_block(6, [earlier.clone()]);
        assert_eq!(outcome.accepted, 3);
        // The validator is the publisher: its key is what the sigils are
        // attributed to.
        let validator_key =
            crate::claim::sigil::PublisherId::from(&crate::testing::test_validator().service_key());
        assert_eq!(outcome.publishers, vec![validator_key]);
        assert_eq!(validator.config().pinned_publisher(), Some(validator_key));
        assert_eq!(follower.replay_from().unwrap(), Some(5));
        follower.ingest_block(5, [later]);
        assert_eq!(follower.root(), validator.root());
        assert_eq!(follower.root_after(1), Some(first.root));
        // Bundles mean nothing under validator sequencing, and a batch
        // seen again is a no-op.
        let outcome = follower.ingest_block(7, [earlier, block(&[9])]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
        assert_eq!(follower.root(), validator.root());
    }

    /// The validator sequences a sigil only at its own root at the sigil's
    /// count, beside an honest control: one anchored past its tip, or
    /// signed over another root at its tip's count, is left out.
    #[test]
    fn the_validator_sequences_a_sigil_only_at_its_own_root() {
        let mut validator = Ledger::<Archival>::new_for_testing(sequenced_config(8));
        let tip = validator.tip();
        let beyond = crate::testing::sigil_anchored(
            1,
            LedgerRef {
                n: tip.n + 1,
                ..tip
            },
        );
        let forked = crate::testing::sigil_anchored(
            2,
            LedgerRef {
                root: [7; 32],
                ..tip
            },
        );
        let key = crate::testing::test_validator();
        assert_eq!(
            validator.sequence_block(&[beyond, forked], &key).unwrap(),
            None
        );
        let block = (validator.sequence_block(&[beyond, forked, sigil(3)], &key))
            .unwrap()
            .unwrap();
        assert_eq!(block.sigils, vec![sigil(3)]);
    }

    /// A batch ahead of the ledger whose sigils are anchored at a count
    /// only its missing predecessor reaches cannot have its aggregate
    /// checked yet: it is deferred on its headers, not rejected, whatever
    /// its response, and is checked whole when the replay reaches it.
    #[test]
    fn a_batch_anchored_past_the_ledger_is_deferred_on_its_headers() {
        let mut validator = Ledger::<Archival>::new_for_testing(sequenced_config(8));
        let first = sequence(&mut validator, &[sigil(1)]);
        let tip = validator.tip();
        let anchored = [2, 3].map(|i| crate::testing::sigil_anchored(i, tip));
        let second = sequence(&mut validator, &anchored);
        let mut follower = Ledger::<Archival>::new_for_testing(sequenced_config(8));
        let mut ahead = Batch::from_blocks(std::slice::from_ref(&second), &validator);
        assert!(!ahead.has_anchor_roots(&follower));
        ahead.response[0] ^= 1;
        let outcome = follower.ingest_block(4, [ahead.encode()]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 0));
        assert!(follower.deferred_from.is_some());
        // Its predecessor applied, the count has a root and the batch is
        // checked: with the altered response it is refused.
        let outcome = follower.ingest_block(5, [Batch::encode_blocks(&[first], &validator)]);
        assert_eq!(outcome.accepted, 1);
        assert!(ahead.has_anchor_roots(&follower));
        assert!(!follower.batch_verifies(&ahead));
    }

    /// One aggregate covers a batch of several multi-sigil blocks, which a
    /// follower replays to the validator's roots. The same batch with its
    /// response altered is rejected whole: every sigil counts as rejected,
    /// and no block is applied or deferred, not even one ahead of the
    /// ledger. Its blocks regrouped under the original response fail too.
    #[test]
    fn a_batch_counts_only_whole_under_its_aggregate() {
        let mut validator = Ledger::<Archival>::new_for_testing(sequenced_config(8));
        let blocks = [
            sequence(&mut validator, &[sigil(1), sigil(2)]),
            sequence(&mut validator, &[sigil(3), sigil(4), sigil(5)]),
            sequence(&mut validator, &[sigil(6), sigil(7)]),
        ];
        let batch = Batch::from_blocks(&blocks, &validator);

        let mut altered = batch.clone();
        altered.response[0] ^= 1;
        let mut follower = Ledger::<Archival>::new_for_testing(sequenced_config(8));
        let genesis = follower.root();
        let outcome = follower.ingest_block(4, [altered.encode()]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 7));
        assert_eq!(follower.history_leaf_count(), 1);
        assert_eq!(follower.root(), genesis);
        assert!(follower.deferred_from.is_none());
        // Only the later blocks, under the whole batch's response: one is
        // ahead of the ledger, and would otherwise be deferred.
        let regrouped = Batch {
            response: batch.response,
            blocks: batch.blocks[1..].to_vec(),
        };
        let outcome = follower.ingest_block(5, [regrouped.encode()]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 5));
        assert!(follower.deferred_from.is_none());
        let regrouped = Batch {
            response: batch.response,
            blocks: batch.blocks[..1].to_vec(),
        };
        let outcome = follower.ingest_block(6, [regrouped.encode()]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 2));
        assert_eq!(follower.history_leaf_count(), 1);

        // One block the pinned validator did not sign as it stands rejects
        // the batch whole, before the aggregate, which is valid here: the
        // signatures are untouched. The blocks ahead of it are not taken.
        let mut unsigned = blocks.to_vec();
        unsigned[2].root = StateRoot([9; 32]);
        let unsigned = Batch::from_blocks(&unsigned, &genesis_roots);
        assert!(unsigned.verify_accounts(&genesis_roots));
        assert!(!follower.batch_verifies(&unsigned));
        let outcome = follower.ingest_block(7, [unsigned.encode()]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 7));
        assert_eq!(follower.history_leaf_count(), 1);
        assert!(follower.deferred_from.is_none());

        assert!(follower.batch_verifies(&batch));
        let outcome = follower.ingest_block(8, [batch.encode()]);
        assert_eq!((outcome.accepted, outcome.rejected), (7, 0));
        for block in &blocks {
            assert_eq!(follower.root_after(block.ordinal), Some(block.root));
        }
        assert_eq!(follower.root(), validator.root());
    }

    /// A batch of one sigil in one block verifies as that sigil's BIP340
    /// signature, and only under its own response.
    #[test]
    fn a_batch_of_one_sigil_replays_by_its_bip340_signature() {
        let mut validator = Ledger::<Archival>::new_for_testing(sequenced_config(8));
        let block = sequence(&mut validator, &[sigil(1)]);
        let batch = Batch::from_blocks(std::slice::from_ref(&block), &genesis_roots);
        let mut follower = Ledger::<Archival>::new_for_testing(sequenced_config(8));
        let mut altered = batch.clone();
        altered.response = sigil(2).sig.0.serialize()[32..].try_into().unwrap();
        let outcome = follower.ingest_block(1, [altered.encode()]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
        let outcome = follower.ingest_block(2, [batch.encode()]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));
        assert_eq!(follower.root(), block.root);
    }

    /// A block replayed from a record of its full signatures counts only if
    /// every one of them verifies: [`Ledger::apply_block`] takes no
    /// aggregate on trust.
    #[test]
    fn a_logged_block_replays_only_with_valid_signatures() {
        let mut validator = Ledger::<Archival>::new_for_testing(sequenced_config(8));
        let block = sequence(&mut validator, &[sigil(1), sigil(2)]);
        let mut forged = block.clone();
        forged.sigils[1].sig = sigil(3).sig;
        let mut follower = Ledger::<Archival>::new_for_testing(sequenced_config(8));
        assert!(matches!(
            follower.apply_block(&forged),
            Err(BlockViolation::Refused(_))
        ));
        assert_eq!(follower.history_leaf_count(), 1);
        follower.apply_block(&block).unwrap();
        assert_eq!(follower.root(), block.root);
    }

    /// A validator's blocks verify only under the network identity it signed.
    #[test]
    fn a_ledger_of_another_network_takes_no_block_of_the_old_one() {
        use crate::testing::sigil_anchored;
        let old = LedgerConfig {
            marker: "5c05",
            unbound_for_testing: false,
            ..sequenced_config(8)
        };
        let mut source = Ledger::<Archival>::new(old);
        let first = sigil_anchored(1, source.tip());
        let first = sequence(&mut source, &[first]);
        let second = sigil_anchored(2, source.tip());
        let blocks = [first, sequence(&mut source, &[second])];
        let mut newer_version = old;
        newer_version.consensus.version += 1;
        let other_marker = LedgerConfig {
            marker: "5c06",
            ..old
        };
        for new in [newer_version, other_marker] {
            assert_ne!(new.network(), old.network());
            let mut fresh = Ledger::<Archival>::new(new);
            let genesis = fresh.root();
            let outcome = fresh.ingest_block(10, [Batch::encode_blocks(&blocks, &source)]);
            assert_eq!((outcome.accepted, outcome.rejected), (0, 2));
            assert_eq!(fresh.history_leaf_count(), 1);
            assert!(fresh.deferred_from.is_none());
            assert_eq!(fresh.root(), genesis);
            // The same ledger sequences its own first block as usual, and
            // a ledger of the old network refuses that one in turn.
            let own = sigil_anchored(1, fresh.tip());
            let own = sequence(&mut fresh, &[own]);
            assert_eq!(own.ordinal, 1);
            let mut stale = Ledger::<Archival>::new(old);
            assert!(matches!(
                stale.apply_block(&own),
                Err(BlockViolation::Refused(_))
            ));
        }
    }

    /// A carried block counts only if the pinned validator signed it (its
    /// network, ordinal, body and root), which is the only signature over
    /// it, its body is in its unique order, the rules accept all of it, and
    /// it produces the root signed. A signature copied onto another body,
    /// ordinal or root authenticates nothing.
    #[test]
    fn a_carried_block_must_follow_the_rules_and_its_signature() {
        use crate::testing::{test_validator, validator_key};
        let mut validator = Ledger::<Archival>::new_for_testing(sequenced_config(8));
        let sequenced = sequence(&mut validator, &[sigil(1)]);
        let good = CarriedBlock::from(&sequenced);
        let follower = || Ledger::<Archival>::new_for_testing(sequenced_config(8));
        let rejected = |block: &CarriedBlock| {
            let mut node = follower();
            let result = node.apply_carried_block(block);
            assert_eq!(node.history_leaf_count(), 1);
            result.unwrap_err()
        };
        let refused = |block: &CarriedBlock| matches!(rejected(block), BlockViolation::Refused(_));
        // The validator's signature copied onto another body, another
        // ordinal or another root.
        assert!(refused(&CarriedBlock {
            sigils: vec![sigil(2).published()],
            ..good.clone()
        }));
        assert!(refused(&CarriedBlock {
            ordinal: 2,
            ..good.clone()
        }));
        assert!(refused(&CarriedBlock {
            root: StateRoot([7; 32]),
            ..good.clone()
        }));
        // The same block signed by another validator.
        let signed = |key: &ValidatorKey, block: &CarriedBlock| CarriedBlock {
            signature: key
                .sign_block(
                    &NetworkId::unbound(),
                    block.ordinal,
                    &block.sigils,
                    &block.root,
                )
                .unwrap(),
            ..block.clone()
        };
        assert!(refused(&signed(&validator_key(6), &good)));
        // The same block signed by the pinned validator for another
        // network: a block of another history under the same key.
        assert!(refused(&CarriedBlock {
            signature: test_validator()
                .sign_block(&NetworkId([9; 32]), good.ordinal, &good.sigils, &good.root)
                .unwrap(),
            ..good.clone()
        }));
        // Blocks the pinned validator did sign, which still do not count:
        // an empty body, one out of its unique order, one repeating a
        // sigil, one the rules reject, and one that is not the next block.
        let resigned = |block: CarriedBlock| signed(&test_validator(), &block);
        assert!(refused(&resigned(CarriedBlock {
            sigils: Vec::new(),
            ..good.clone()
        })));
        let mut pair = vec![sigil(1).published(), sigil(2).published()];
        pair.sort_by_key(|sigil| (sigil.anchor, sigil.pubkey.to_bytes()));
        pair.reverse();
        assert!(refused(&resigned(CarriedBlock {
            sigils: pair,
            ..good.clone()
        })));
        assert!(refused(&resigned(CarriedBlock {
            sigils: vec![sigil(1).published(), sigil(1).published()],
            ..good.clone()
        })));
        let stale = crate::testing::sigil_anchored(
            1,
            LedgerRef {
                root: [0x33; 32],
                n: 2,
            },
        );
        assert!(refused(&resigned(CarriedBlock {
            sigils: vec![stale.published()],
            ..good.clone()
        })));
        assert!(refused(&resigned(CarriedBlock {
            ordinal: 2,
            ..good.clone()
        })));
        // A block the validator signed whose body does not produce its
        // root: the one rejection that needs the block applied.
        let wrong = resigned(CarriedBlock {
            root: StateRoot([7; 32]),
            ..good.clone()
        });
        assert!(matches!(rejected(&wrong), BlockViolation::WrongRoot(_)));
        let mut node = follower();
        node.apply_carried_block(&good).unwrap();
        let outcome = follower().ingest_block(
            1,
            [Batch {
                response: Batch::from_blocks(std::slice::from_ref(&sequenced), &genesis_roots)
                    .response,
                blocks: vec![wrong],
            }
            .encode()],
        );
        assert_eq!(outcome.rejected, 1);
    }

    /// A copied root signature does not authenticate a different body. The
    /// rejected candidate changes neither the live state nor the disk files,
    /// and a later genuine copy remains applicable.
    #[test]
    fn a_mismatching_carried_body_never_changes_the_ledger() {
        let dir = std::env::temp_dir().join("scsv_carried_body_stage_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = sequenced_config(8);
        let mut source = Ledger::<Archival>::new(config);
        let good = sequence(&mut source, &[sigil(1)]);
        let bad = crate::testing::rebodied(&good, vec![sigil(99)]);
        let mut follower = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        follower.checkpoint().unwrap();
        let root = follower.root();
        let history = follower.window.history_counts();
        let sigils = follower.sigils.checkpoint();
        assert!(matches!(
            follower.apply_block(&bad),
            Err(BlockViolation::WrongRoot(_))
        ));
        assert_eq!(follower.root(), root);
        assert_eq!(follower.window.history_counts(), history);
        assert_eq!(follower.sigils.checkpoint(), sigils);
        let rejected = follower
            .commit_block(1, [1; 32], [Batch::encode_blocks(&[bad], &genesis_roots)])
            .unwrap();
        assert_eq!((rejected.accepted, rejected.rejected), (0, 1));
        drop(follower);
        let mut follower = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        assert_eq!(follower.root(), root);
        assert_eq!(follower.window.history_counts(), history);
        follower
            .commit_block(2, [2; 32], [Batch::encode_blocks(&[good], &genesis_roots)])
            .unwrap();
        assert_eq!(follower.root(), source.root());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn carried_root_preview_matches_expiry_and_the_real_append() {
        use crate::testing::sigil_anchored;
        let config = sequenced_config(2);
        let mut source = Ledger::<Archival>::new(config);
        let mut follower = Ledger::<Archival>::new(config);
        for i in 1..=6 {
            let sigil = sigil_anchored(i, source.tip());
            let block = sequence(&mut source, &[sigil]);
            follower.apply_block(&block).unwrap();
            assert_eq!(follower.root(), source.root());
        }
    }

    #[test]
    fn carried_root_preview_reinserts_nullifiers_expiring_in_the_same_block() {
        use crate::testing::sigil_anchored;
        let config = sequenced_config(2);
        let mut source = Ledger::<Archival>::new(config);
        let mut follower = Ledger::<Archival>::new(config);
        for i in 0..8 {
            let sigil = sigil_anchored(i % 2 + 1, source.tip());
            let block = sequence(&mut source, &[sigil]);
            follower.apply_block(&block).unwrap();
            assert_eq!(follower.root(), source.root());
            assert!(follower.window.is_spent(&sigil.nullifier()));
        }
    }

    #[test]
    fn equivocating_future_candidates_choose_the_same_chain_across_restart() {
        let config = sequenced_config(8);
        let mut source = Ledger::<Archival>::new(config);
        let first = sequence(&mut source, &[sigil(1)]);
        let a = sequence(&mut source, &[sigil(2)]);
        let mut alternate = Ledger::<Archival>::new(config);
        alternate.apply_block(&first).unwrap();
        let b = sequence(&mut alternate, &[sigil(3)]);
        assert_ne!(a.root, b.root);
        let at_five = Batch::encode_blocks(&[a], &genesis_roots);
        let at_six = Batch::encode_blocks(&[first, b.clone()], &genesis_roots);
        let dir = std::env::temp_dir().join(format!(
            "shielded-csv-equivocation-restart-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut live = Ledger::<Archival>::new(config);
        let mut restarted = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        for node in [&mut live, &mut restarted] {
            node.commit_block(5, [5; 32], [&at_five]).unwrap();
        }
        drop(restarted);
        let mut restarted = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        // Restart recovery may revisit height 5 before discovering height 6.
        if restarted.replay_from().unwrap().is_some() {
            restarted.commit_block(5, [5; 32], [&at_five]).unwrap();
        }
        for node in [&mut live, &mut restarted] {
            node.commit_block(6, [6; 32], [&at_six]).unwrap();
            if node.replay_from().unwrap().is_some() {
                node.commit_block(5, [5; 32], [&at_five]).unwrap();
                node.commit_block(6, [6; 32], [&at_six]).unwrap();
                node.replay_from().unwrap();
            }
            assert_eq!(node.root(), b.root);
        }
        assert_eq!(live.root(), restarted.root());
        drop(restarted);
        let reopened = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        assert_eq!(reopened.root(), live.root());
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn future_alternatives_are_checked_instead_of_first_wins() {
        let config = sequenced_config(8);
        let mut source = Ledger::<Archival>::new(config);
        let first = sequence(&mut source, &[sigil(1)]);
        let second = sequence(&mut source, &[sigil(2)]);
        let bad = crate::testing::rebodied(&second, vec![sigil(99)]);
        let mut follower = Ledger::<Archival>::new(config);
        for candidate in [bad.clone(), second.clone()] {
            follower.ingest_block(1, [Batch::encode_blocks(&[candidate], &genesis_roots)]);
        }
        let outcome = follower.ingest_block(2, [Batch::encode_blocks(&[first], &genesis_roots)]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));
        assert_eq!(follower.replay_from().unwrap(), Some(1));
        let replayed = follower.ingest_block(
            1,
            [
                Batch::encode_blocks(&[bad], &genesis_roots),
                Batch::encode_blocks(&[second], &genesis_roots),
            ],
        );
        assert_eq!((replayed.accepted, replayed.rejected), (1, 1));
        assert_eq!(follower.root(), source.root());
    }

    #[test]
    fn evicted_future_alternative_is_recovered_from_the_da_replay() {
        let config = sequenced_config(8);
        let mut source = Ledger::<Archival>::new(config);
        let first = sequence(&mut source, &[sigil(1)]);
        let second = sequence(&mut source, &[sigil(2)]);
        let mut payloads: Vec<Vec<u8>> = (0..128)
            .map(|i| {
                Batch::encode_blocks(
                    &[crate::testing::rebodied(
                        &second,
                        vec![sigil(100 + i as u128)],
                    )],
                    &genesis_roots,
                )
            })
            .collect();
        payloads.push(Batch::encode_blocks(&[second], &genesis_roots));
        let mut follower = Ledger::<Archival>::new(config);
        follower.commit_block(10, [10; 32], &payloads).unwrap();
        assert!(follower.deferred_from.is_some());
        let first_payload = Batch::encode_blocks(std::slice::from_ref(&first), &genesis_roots);
        follower
            .commit_block(11, [11; 32], [&first_payload])
            .unwrap();
        assert_eq!(
            follower.root(),
            first.root,
            "the genuine future copy was not cached"
        );
        assert_eq!(follower.replay_from().unwrap(), Some(10));
        follower.commit_block(10, [10; 32], payloads).unwrap();
        assert_eq!(follower.root(), source.root());
        assert_eq!(
            follower.replay_from().unwrap(),
            None,
            "finish the old scan tip first"
        );
        follower
            .commit_block(11, [11; 32], [first_payload])
            .unwrap();
        assert_eq!(follower.replay_from().unwrap(), None);
        assert!(follower.deferred_from.is_none());
    }

    #[test]
    fn deferred_replay_survives_restart_and_scan_trail_expiry() {
        let dir = std::env::temp_dir().join("scsv_deferred_replay_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = sequenced_config(8);
        let mut source = Ledger::<Archival>::new(config);
        let first = sequence(&mut source, &[sigil(1)]);
        let second = sequence(&mut source, &[sigil(2)]);
        let future = Batch::encode_blocks(&[second], &genesis_roots);
        let earlier = Batch::encode_blocks(&[first], &genesis_roots);
        let mut follower = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        follower
            .commit_block(9, [9; 32], std::iter::empty::<Vec<u8>>())
            .unwrap();
        follower.commit_block(10, [10; 32], [&future]).unwrap();
        for height in 11..=50 {
            follower
                .commit_block(height, [height as u8; 32], std::iter::empty::<Vec<u8>>())
                .unwrap();
        }
        assert!(follower.trail.front().unwrap().height > 10);
        drop(follower);
        let mut follower = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        assert_eq!(follower.cursor().unwrap().height, 50);
        assert_eq!(follower.replay_from().unwrap(), Some(10));
        assert_eq!(follower.cursor().unwrap().height, 9);
        // A second crash before the first reread retains the exact restart.
        drop(follower);
        let mut follower = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        assert_eq!(follower.replay_from().unwrap(), Some(10));
        follower.commit_block(10, [10; 32], [&future]).unwrap();
        for height in 11..=50 {
            follower
                .commit_block(height, [height as u8; 32], std::iter::empty::<Vec<u8>>())
                .unwrap();
        }
        assert_eq!(
            follower.replay_from().unwrap(),
            None,
            "no progress, so no replay spin"
        );
        follower.commit_block(51, [51; 32], [&earlier]).unwrap();
        assert_ne!(follower.root(), source.root());
        assert_eq!(follower.replay_from().unwrap(), Some(10));
        follower.commit_block(10, [10; 32], [&future]).unwrap();
        for height in 11..51 {
            follower
                .commit_block(height, [height as u8; 32], std::iter::empty::<Vec<u8>>())
                .unwrap();
        }
        follower.commit_block(51, [51; 32], [&earlier]).unwrap();
        assert_eq!(follower.replay_from().unwrap(), None);
        drop(follower);
        assert!(
            !Ledger::<Archival>::open(config, dir.clone())
                .unwrap()
                .has_replay()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn replay_before_da_height_zero_survives_another_restart() {
        let dir = std::env::temp_dir().join("scsv_replay_zero_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = sequenced_config(8);
        let mut source = Ledger::<Archival>::new(config);
        sequence(&mut source, &[sigil(1)]);
        let second = sequence(&mut source, &[sigil(2)]);
        let mut follower = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        follower
            .commit_block(
                0,
                [0; 32],
                [Batch::encode_blocks(&[second], &genesis_roots)],
            )
            .unwrap();
        drop(follower);
        let mut follower = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        assert_eq!(follower.replay_from().unwrap(), Some(0));
        assert_eq!(follower.cursor(), None);
        drop(follower);
        let mut follower = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        assert!(follower.has_replay());
        assert_eq!(follower.replay_from().unwrap(), Some(0));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A copy of a block the ledger already holds, relabelled as a future
    /// one, is refused when it is read: the validator signed it for the
    /// ordinal it has, not the one written beside the copy.
    #[test]
    fn a_known_block_relabelled_as_a_future_block_is_refused() {
        let config = sequenced_config(8);
        let mut source = Ledger::<Archival>::new(config);
        let first = sequence(&mut source, &[sigil(1)]);
        let second = sequence(&mut source, &[sigil(2)]);
        let mut follower = Ledger::<Archival>::new(config);
        follower.apply_block(&first).unwrap();
        let relabelled = L2Block {
            ordinal: 3,
            ..first
        };
        let future = Batch::encode_blocks(&[relabelled], &genesis_roots);
        let outcome = follower.ingest_block(10, [&future]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
        assert!(follower.deferred_from.is_none());
        follower.ingest_block(11, [Batch::encode_blocks(&[second], &genesis_roots)]);
        assert_eq!(follower.replay_from().unwrap(), None);
        assert_eq!(follower.root(), source.root());
    }

    /// A block ahead of the ledger cannot be applied yet, so it is deferred
    /// on what can be checked as it is read. That is the validator's
    /// signature over the block: its network, ordinal, bundle
    /// and root. A
    /// copy of a genuine block under any other ordinal is rejected at once:
    /// it is never deferred, so it never forces a replay, however many
    /// blocks follow. While the validator signed only the root, which a
    /// batch did not carry, such a copy at an ordinal the ledger never
    /// reaches was deferred for ever and cost one replay from its height
    /// per later block.
    #[test]
    fn a_copied_block_under_another_ordinal_is_never_deferred() {
        use crate::testing::sigil_anchored;
        let config = sequenced_config(8);
        let mut source = Ledger::<Archival>::new(config);
        let first = sequence(&mut source, &[sigil(1)]);
        let relabelled = |ordinal: u64| {
            Batch::encode_blocks(
                &[L2Block {
                    ordinal,
                    ..first.clone()
                }],
                &genesis_roots,
            )
        };
        let mut follower = Ledger::<Archival>::new(config);
        let junk = [
            relabelled(2),
            relabelled(3),
            relabelled(u64::from(u32::MAX) - 1),
        ];
        let outcome = follower.commit_block(10, [10; 32], &junk).unwrap();
        assert_eq!((outcome.accepted, outcome.rejected), (0, junk.len()));
        assert!(follower.deferred_from.is_none());
        assert!(!follower.has_replay());

        let mut block = first.clone();
        for height in 11..=16u32 {
            let payload = Batch::encode_blocks(std::slice::from_ref(&block), &genesis_roots);
            let outcome = follower
                .commit_block(height, [height as u8; 32], [&payload])
                .unwrap();
            assert_eq!((outcome.accepted, outcome.rejected), (1, 0));
            assert_eq!(follower.root(), source.root());
            assert_eq!(follower.replay_from().unwrap(), None, "at {height}");
            assert!(follower.deferred_from.is_none());
            let next = sigil_anchored(u128::from(height), source.tip());
            block = sequence(&mut source, &[next]);
        }

        // A block the validator did sign for a later ordinal still waits
        // for the blocks before it, and applies once they arrive.
        let anchored = sigil_anchored(99, source.tip());
        let later = sequence(&mut source, &[anchored]);
        let early = Batch::encode_blocks(std::slice::from_ref(&later), &genesis_roots);
        let outcome = follower.commit_block(17, [17; 32], [&early]).unwrap();
        assert_eq!((outcome.accepted, outcome.rejected), (0, 0));
        assert!(follower.deferred_from.is_some());
        let payload = Batch::encode_blocks(std::slice::from_ref(&block), &genesis_roots);
        follower.commit_block(18, [18; 32], [&payload]).unwrap();
        assert_eq!(follower.replay_from().unwrap(), Some(17));
        follower.commit_block(17, [17; 32], [&early]).unwrap();
        assert_eq!(follower.root(), source.root());
    }

    /// The sequencing mode and the pinned validator are part of a data
    /// directory's identity.
    #[test]
    fn reopening_under_another_mode_or_validator_is_refused() {
        use crate::testing::validator_key;
        let dir = std::env::temp_dir().join("scsv_sequencing_pin_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = sequenced_config(4);
        let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        sequence(&mut node, &[sigil(1)]);
        node.checkpoint().unwrap();
        drop(node);
        for other in [
            LedgerConfig {
                validator: Some(validator_key(6).service_key()),
                ..config
            },
            LedgerConfig {
                consensus: config.consensus.with_sequencing(Sequencing::L1),
                ..config
            },
        ] {
            let Err(err) = Ledger::<Archival>::open_for_testing(other, dir.clone()) else {
                panic!("reopening under another mode or validator must fail");
            };
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
        let reopened = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(reopened.history_leaf_count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_node_reloads_state_and_cursor_on_reopen() {
        let dir = std::env::temp_dir().join("scsv_fullnode_persist_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(4);

        let (root, cursor) = {
            let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            node.commit_block(1, [1u8; 32], [block(&[1, 2])]).unwrap();
            node.commit_block(2, [2u8; 32], [block(&[3])]).unwrap();
            assert!(node.window().is_spent(&sigil(1).nullifier()));
            (node.root(), node.cursor().unwrap())
        };

        // Reopen from disk: spent nullifiers, the cursor, and the history and window roots
        // all survive.
        let node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert!(node.window().is_spent(&sigil(1).nullifier()));
        assert!(node.window().is_spent(&sigil(3).nullifier()));
        assert!(!node.window().is_spent(&sigil(99).nullifier()));
        assert_eq!(node.cursor().unwrap(), cursor);
        assert_eq!(node.cursor().unwrap().height, 2);
        assert_eq!(node.cursor().unwrap().block_hash, [2u8; 32]);
        assert_eq!(node.root(), root);

        // The sigil log behind the history leaves reloaded too, so the
        // reopened node still serves inclusion proofs a verifier can
        // recompute.
        assert_eq!(node.sigils().log().len(), 3);
        assert_eq!(node.sigils().log().blocks(), 3);
        let SigilInclusion {
            record,
            block_proof,
            block: block_commitment,
        } = node
            .prove_nullifier_inclusion(&sigil(3).nullifier())
            .expect("archived sigil");
        assert!(record.same_sigil(&sigil_log::SigilRecord::of(
            &sigil(3),
            LedgerRef::genesis(),
            crate::testing::test_publisher().public()
        )));
        assert_eq!(
            record.head,
            node.window().smt().head(&sigil(3).nullifier().0)
        );
        assert_eq!(block_commitment.ordinal, 2);
        assert!(block_commitment.verify(&node.root().digest()));
        assert!(BlockSigils::verify_inclusion(
            &block_commitment.sigil_root,
            &record.inclusion_leaf(),
            &block_proof
        ));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every node shape signs the *same* root over the same history, whether
    /// or not it keeps sigil records — or a wallet's ID / anchor would depend
    /// on which node shape it happened to ask.
    #[test]
    fn pruned_and_full_shapes_sign_identical_roots() {
        let mut pruned = Ledger::<Pruned>::new_for_testing(LedgerConfig::new(2));
        let mut full = archival_test_node(2);
        // Enough blocks to slide the window (B = 2), so expiry is covered too.
        for (height, indices) in [(1, vec![1, 2]), (2, vec![3]), (4, vec![4, 5]), (7, vec![6])] {
            let payload = block(&indices);
            let pruned_root = pruned.ingest_block(height, [payload.clone()]).root;
            let full_root = full.ingest_block(height, [payload]).root;
            assert_eq!(pruned_root, full_root);
            assert_ne!(pruned_root.digest(), ZERO_DIGEST);
        }
        assert_eq!(pruned.root().digest(), full.root().digest());
    }

    /// Reopening a data directory under the *other* sigil-store shape must
    /// fail loudly: an archival node cannot recover records a pruned run never
    /// kept, and a pruned run over an archival directory would strand its log
    /// while history moves on.
    #[test]
    fn open_rejects_a_data_directory_from_the_other_inclusion_shape() {
        let dir = std::env::temp_dir().join("scsv_ledger_shape_swap_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(4);

        {
            let mut archival = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            archival
                .commit_block(1, [1u8; 32], [block(&[1, 2])])
                .unwrap();
        }
        let Err(err) = Ledger::<Pruned>::open_for_testing(config, dir.clone()) else {
            panic!("reopening an archival directory as pruned must fail");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let pruned_dir = std::env::temp_dir().join("scsv_ledger_shape_swap_test_pruned");
        let _ = std::fs::remove_dir_all(&pruned_dir);
        {
            let mut pruned =
                Ledger::<Pruned>::open_for_testing(config, pruned_dir.clone()).unwrap();
            pruned.commit_block(1, [1u8; 32], [block(&[1, 2])]).unwrap();
        }
        let Err(err) = Ledger::<Archival>::open_for_testing(config, pruned_dir.clone()) else {
            panic!("reopening a pruned directory as archival must fail");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&pruned_dir).unwrap();
    }

    /// A disk-backed pruned node's accumulators are checkpointed with the
    /// cursor: a reopen resumes with the same signed root and keeps matching
    /// the full shape as further blocks land.
    #[test]
    fn pruned_disk_node_resumes_with_the_same_root() {
        let dir = std::env::temp_dir().join("scsv_pruned_peaks_persist_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(4);

        let mut full = archival_test_node(4);
        let root = {
            let mut node = Ledger::<Pruned>::open_for_testing(config, dir.clone()).unwrap();
            node.commit_block(1, [1u8; 32], [block(&[1, 2])]).unwrap();
            node.commit_block(2, [2u8; 32], [block(&[3])]).unwrap();
            node.root()
        };
        full.ingest_block(1, [block(&[1, 2])]);
        full.ingest_block(2, [block(&[3])]);
        assert_eq!(root, full.root());

        let mut node = Ledger::<Pruned>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(node.root(), root);
        node.commit_block(3, [3u8; 32], [block(&[4])]).unwrap();
        full.ingest_block(3, [block(&[4])]);
        assert_eq!(node.root(), full.root());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn grid_snapshots_persist_and_serve_ranges_beyond_deque_retention() {
        // Snapshot-persisting node with minimal retention (retention == B —
        // an artificial combination; real archives retain everything): the
        // deque alone cannot rebuild old windows, so old grid tiles must come
        // from the persisted snapshot files — proving the disk tier is the
        // serving source — and the range still reaches the genesis anchor.
        let dir = std::env::temp_dir().join("scsv_grid_snapshot_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig {
            persist_snapshots: true,
            ..LedgerConfig::new(2)
        };

        let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        for i in 1..=6u128 {
            node.commit_block(i as u32, [i as u8; 32], [block(&[i])])
                .unwrap();
        }
        let history_root = node.root().digest();
        let fresh = sigil(99).nullifier();

        let range = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();
        assert!(range.verify(&history_root, &fresh, &StateRoot::genesis(), 2));

        // Without the disk store (a vRPC-shaped config) the same retention
        // cannot reach that far back.
        let mut mem = Ledger::<Archival>::new_for_testing(LedgerConfig::new(2));
        for i in 1..=6u128 {
            mem.ingest_block(i as u32, [block(&[i])]);
        }
        assert!(
            mem.range_non_inclusion(&fresh, &StateRoot::genesis(), &mem.root())
                .is_none()
        );

        // A reopened node (empty RAM cache) serves the same range from disk,
        // and a nullifier spent mid-range still fails verification.
        drop(node);
        let node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        let range = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();
        assert!(range.verify(&history_root, &fresh, &StateRoot::genesis(), 2));
        let spent = sigil(3).nullifier();
        let range = node
            .range_non_inclusion(&spent, &StateRoot::genesis(), &node.root())
            .unwrap();
        assert!(!range.verify(&history_root, &spent, &StateRoot::genesis(), 2));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The grid snapshot files under `dir`, by ordinal.
    fn grid_files(dir: &std::path::Path) -> Vec<u64> {
        let mut ordinals: Vec<u64> = std::fs::read_dir(dir.join(snapshots::SNAPSHOTS_DIR))
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name().into_string().unwrap();
                u64::from_str_radix(name.strip_suffix(".smt")?, 16).ok()
            })
            .collect();
        ordinals.sort_unstable();
        ordinals
    }

    /// Every grid ordinal `node` has reached has a snapshot file whose
    /// contents hash to the history leaf recorded there.
    fn assert_grid_persisted(node: &Ledger<Archival>, dir: &std::path::Path) {
        let b = u64::from(node.config().consensus.uniqueness_window);
        let leaves = node.history_leaf_count();
        let grid: Vec<u64> = (0..leaves).filter(|o| (o + 1) % b == 0).collect();
        assert!(grid.len() >= 2, "the history spans several grid ordinals");
        assert_eq!(grid_files(dir), grid);
        for ordinal in grid {
            let path = dir
                .join(snapshots::SNAPSHOTS_DIR)
                .join(format!("{ordinal:016x}.smt"));
            let (height, sigil_root, smt): (u32, Digest, Vec<u8>) =
                crate::wire::decode_exact(&std::fs::read(path).unwrap()).unwrap();
            let smt = Window::from_snapshot_bytes(&smt).unwrap();
            assert_eq!(
                node.window.history().retrieve(&ordinal),
                Some(history_leaf(height, &smt.get_root(), &sigil_root)),
                "the file at ordinal {ordinal} is that block's snapshot"
            );
        }
    }

    /// Under validator sequencing blocks are not appended one per committed
    /// DA block: the validator sequences them between scans, and a follower
    /// applies a whole batch in one. Each grid snapshot is saved as its
    /// block is appended, on both sides, not only when a DA block happens to
    /// end on the grid.
    #[test]
    fn grid_snapshots_persist_for_sequenced_and_batched_blocks() {
        let config = LedgerConfig {
            retention: u32::MAX,
            persist_snapshots: true,
            ..sequenced_config(2)
        };
        let validator_dir =
            std::env::temp_dir().join(format!("scsv_grid_sequenced_test_{}", std::process::id()));
        let follower_dir =
            std::env::temp_dir().join(format!("scsv_grid_batched_test_{}", std::process::id()));
        for dir in [&validator_dir, &follower_dir] {
            let _ = std::fs::remove_dir_all(dir);
        }

        // The validator: sequence, then checkpoint, as the publisher does.
        let mut validator =
            Ledger::<Archival>::open_for_testing(config, validator_dir.clone()).unwrap();
        let mut blocks = Vec::new();
        for i in 1..=7u128 {
            let sigil = crate::testing::sigil_anchored(i, validator.tip());
            blocks.push(sequence(&mut validator, &[sigil]));
            validator.checkpoint().unwrap();
        }
        assert_grid_persisted(&validator, &validator_dir);
        // Its own batch landing later appends nothing and changes no file.
        let batch = Batch::encode_blocks(&blocks, &validator);
        validator.commit_block(40, [40; 32], [&batch]).unwrap();
        assert_grid_persisted(&validator, &validator_dir);

        // A follower: all seven blocks in one batch, one DA block.
        let mut follower =
            Ledger::<Archival>::open_for_testing(config, follower_dir.clone()).unwrap();
        assert_eq!(
            follower
                .commit_block(40, [40; 32], [&batch])
                .unwrap()
                .accepted,
            7
        );
        assert_eq!(follower.root(), validator.root());
        assert_grid_persisted(&follower, &follower_dir);

        for dir in [validator_dir, follower_dir] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// A file left at a grid ordinal by a run that crashed before its
    /// checkpoint (and whose block was then different) is not this history's
    /// snapshot. Committing the ordinal replaces it, and so does the rebuild
    /// that serves a range once the file fails to authenticate.
    #[test]
    fn a_stale_grid_snapshot_file_is_replaced() {
        let dir = std::env::temp_dir().join(format!("scsv_grid_stale_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig {
            persist_snapshots: true,
            ..LedgerConfig::with_retention(2, 16)
        };
        let file = |ordinal: u64| {
            dir.join(snapshots::SNAPSHOTS_DIR)
                .join(format!("{ordinal:016x}.smt"))
        };
        // A decodable snapshot of some other history.
        let stale = {
            let mut other = Window::default();
            other.batch_append([[7u8; 32]]);
            crate::wire::encode(&(9u32, [9u8; 32], other.to_snapshot_bytes()))
        };

        let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        std::fs::write(file(1), &stale).unwrap();
        for i in 1..=6u128 {
            node.commit_block(i as u32, [i as u8; 32], [block(&[i])])
                .unwrap();
        }
        assert_ne!(std::fs::read(file(1)).unwrap(), stale, "replaced at commit");
        assert_grid_persisted(&node, &dir);

        // Staled again behind a closed node: the range is still served, by
        // rebuilding the tile, which puts the right file back.
        drop(node);
        std::fs::write(file(3), &stale).unwrap();
        let node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        let fresh = sigil(99).nullifier();
        let range = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();
        assert!(range.verify(&node.root().digest(), &fresh, &StateRoot::genesis(), 2));
        assert_grid_persisted(&node, &dir);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn counted_mmr_version_three_is_not_the_sequencing_consensus() {
        let dir = std::env::temp_dir().join("scsv_presequencing_version_test");
        let _ = std::fs::remove_dir_all(&dir);
        let mut old = LedgerConfig::new(8);
        old.consensus.version = 3;
        {
            // Keep the current sidecar shape to isolate the version guard
            // from unrelated sidecar-layout rejection.
            let mut ledger = Ledger::<Archival>::open_for_testing(old, dir.clone()).unwrap();
            ledger.commit_block(1, [1; 32], [block(&[1])]).unwrap();
        }
        let Err(error) = Ledger::<Archival>::open_for_testing(LedgerConfig::new(8), dir.clone())
        else {
            panic!("the pre-sequencing consensus must require a fresh directory");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("consensus"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn open_rejects_a_changed_consensus_window() {
        // Reopening a checkpointed ledger under a different B would silently
        // rebuild an window root that diverges from consensus; open must refuse.
        let dir = std::env::temp_dir().join("scsv_ledger_window_change_test");
        let _ = std::fs::remove_dir_all(&dir);

        {
            let mut node =
                Ledger::<Archival>::open_for_testing(LedgerConfig::new(4), dir.clone()).unwrap();
            node.commit_block(1, [1u8; 32], [block(&[1])]).unwrap();
        }

        let Err(err) = Ledger::<Archival>::open_for_testing(LedgerConfig::new(5), dir.clone())
        else {
            panic!("opening under a changed B must fail");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        // Retention may change freely; only B is consensus-critical.
        Ledger::<Archival>::open_for_testing(LedgerConfig::with_retention(4, 16), dir.clone())
            .unwrap();

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_discards_un_checkpointed_mmr_appends() {
        let dir = std::env::temp_dir().join("scsv_ledger_crash_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(8);

        // Commit block 1 (checkpointed).
        let root_after_1 = {
            let mut ledger = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            ledger.commit_block(1, [1u8; 32], [block(&[1])]).unwrap();
            ledger.root()
        };

        // Simulate a crash: ingest block 2 into the history files WITHOUT
        // checkpointing (ingest_block does not update the sidecar).
        {
            let mut ledger = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            ledger.ingest_block(2, [block(&[2])]);
        }

        // Reopen: the un-checkpointed block-2 append is truncated away, so the
        // history and window roots match the checkpointed 1-block state — and the sigil
        // log rolled back with the history leaves rather than keeping a block
        // the tree no longer commits to.
        let mut reopened = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(reopened.root(), root_after_1);
        assert_eq!(reopened.sigils().log().len(), 1);
        assert_eq!(reopened.sigils().log().blocks(), 2);
        assert!(
            reopened
                .prove_nullifier_inclusion(&sigil(2).nullifier())
                .is_none()
        );

        // Re-ingesting block 2 now yields a clean 2-block state — no double
        // append (which would diverge the history root).
        reopened.commit_block(2, [2u8; 32], [block(&[2])]).unwrap();
        let mut clean = Ledger::<Archival>::new_for_testing(config);
        clean.ingest_block(1, [block(&[1])]);
        clean.ingest_block(2, [block(&[2])]);
        assert_eq!(reopened.root(), clean.root());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_discards_mmr_appends_from_a_crash_before_the_first_checkpoint() {
        // A crash during the very FIRST commit_block can leave the history files
        // fsync'd but no sidecar written. Reopen must not trust those files.
        let dir = std::env::temp_dir().join("scsv_ledger_first_crash_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(8);

        // Ingest block 1 into the history files WITHOUT ever checkpointing
        // (no sidecar is written) — i.e. a crash before the first save.
        {
            let mut ledger = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            ledger.ingest_block(1, [block(&[1])]);
        }

        // Reopen: with no sidecar, the un-checkpointed appends are discarded,
        // so the node resumes from an empty ledger and re-scans block 1 once.
        let mut reopened = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(
            reopened.root(),
            Ledger::<Archival>::new_for_testing(config).root()
        );
        assert_eq!(reopened.cursor(), None);

        reopened.commit_block(1, [1u8; 32], [block(&[1])]).unwrap();
        let mut clean = Ledger::<Archival>::new_for_testing(config);
        clean.ingest_block(1, [block(&[1])]);
        assert_eq!(reopened.root(), clean.root());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_refuses_a_sidecar_of_another_format() {
        let dir = std::env::temp_dir().join("scsv_ledger_format_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(4);

        // A sidecar that is not this format — an old layout or garbage.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(SIDECAR_FILE), [0xde, 0xad, 0xbe, 0xef]).unwrap();
        let Err(err) = Ledger::<Archival>::open_for_testing(config, dir.clone()) else {
            panic!("opening a foreign-format sidecar must fail");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("format"), "{err}");

        // Both the previous format and an unknown newer one are refused,
        // even if their remaining bytes happen to decode as this layout.
        let _ = std::fs::remove_dir_all(&dir);
        {
            let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            node.commit_block(1, [1u8; 32], [block(&[1])]).unwrap();
        }
        let mut sidecar = Sidecar::load(&dir).unwrap();
        for format in [SIDECAR_FORMAT - 1, SIDECAR_FORMAT + 1] {
            sidecar.format = format;
            sidecar.save(&dir).unwrap();
            let Err(error) = Ledger::<Archival>::open_for_testing(config, dir.clone()) else {
                panic!("opening another sidecar format must be refused");
            };
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(
                error
                    .to_string()
                    .contains(&format!("format {SIDECAR_FORMAT}")),
                "{error}"
            );
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn checkpointed_integrity_fixture(dir: &Path) -> (LedgerConfig, StateRoot) {
        let _ = std::fs::remove_dir_all(dir);
        let config = LedgerConfig::new(4);
        let mut node = Ledger::<Archival>::open_for_testing(config, dir.to_path_buf()).unwrap();
        node.commit_block(1, [1; 32], [block(&[1])]).unwrap();
        node.commit_block(2, [2; 32], [block(&[2])]).unwrap();
        // A fourth leaf completes the history tree's first node.
        node.commit_block(3, [3; 32], [block(&[3])]).unwrap();
        (config, node.root())
    }

    const INTEGRITY_FILES: [&str; 4] = [
        "history/mmr_nodes",
        "history/mmr_leaves",
        "sigils",
        "sigil_blocks",
    ];

    #[test]
    fn missing_or_short_checkpointed_files_are_refused_without_padding() {
        let parent = std::env::temp_dir().join("scsv_short_checkpoint_files_test");
        let _ = std::fs::remove_dir_all(&parent);
        for relative in INTEGRITY_FILES {
            for missing in [false, true] {
                let dir = parent.join(format!("{}-{missing}", relative.replace('/', "-")));
                let (config, _) = checkpointed_integrity_fixture(&dir);
                let path = dir.join(relative);
                let short_len = std::fs::metadata(&path).unwrap().len() - 1;
                if missing {
                    std::fs::remove_file(&path).unwrap();
                } else {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&path)
                        .unwrap()
                        .set_len(short_len)
                        .unwrap();
                }
                let Err(error) = Ledger::<Archival>::open_for_testing(config, dir.clone()) else {
                    panic!("reopened missing or short checkpointed {relative}");
                };
                assert_eq!(
                    error.kind(),
                    io::ErrorKind::InvalidData,
                    "{relative}: {error}"
                );
                if missing {
                    assert!(!path.exists(), "missing {relative} was recreated");
                } else {
                    assert_eq!(std::fs::metadata(&path).unwrap().len(), short_len);
                }
            }
        }
        let _ = std::fs::remove_dir_all(parent);
    }

    #[test]
    fn checkpoint_restore_still_trims_uncommitted_partial_tails() {
        let dir = std::env::temp_dir().join("scsv_extra_checkpoint_tails_test");
        let (config, expected) = checkpointed_integrity_fixture(&dir);
        let original: Vec<_> = INTEGRITY_FILES
            .iter()
            .map(|relative| (relative, std::fs::read(dir.join(relative)).unwrap()))
            .collect();
        for (relative, _) in &original {
            std::fs::OpenOptions::new()
                .append(true)
                .open(dir.join(relative))
                .unwrap()
                .write_all(&[0xaa; 17])
                .unwrap();
        }
        let reopened = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(reopened.root(), expected);
        for (relative, bytes) in original {
            assert_eq!(std::fs::read(dir.join(relative)).unwrap(), bytes);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn inconsistent_or_overflowing_checkpoint_counts_are_refused() {
        let dir = std::env::temp_dir().join("scsv_checkpoint_count_bounds_test");
        let (config, _) = checkpointed_integrity_fixture(&dir);
        let original_sidecar = std::fs::read(dir.join(SIDECAR_FILE)).unwrap();
        let lengths: Vec<_> = INTEGRITY_FILES
            .iter()
            .map(|relative| {
                (
                    relative,
                    std::fs::metadata(dir.join(relative)).unwrap().len(),
                )
            })
            .collect();
        for case in 0..4 {
            std::fs::write(dir.join(SIDECAR_FILE), &original_sidecar).unwrap();
            let mut sidecar = Sidecar::load(&dir).unwrap();
            match case {
                0 => sidecar.history_counts = Some((3, 5)),
                1 => sidecar.history_counts = Some((u64::MAX, u64::MAX)),
                2 => {
                    sidecar.sigils = Some(SigilCheckpoint::Log {
                        records: u64::MAX,
                        blocks: 3,
                    })
                }
                3 => {
                    sidecar.sigils = Some(SigilCheckpoint::Log {
                        records: 2,
                        blocks: u64::MAX,
                    })
                }
                _ => unreachable!(),
            }
            sidecar.save(&dir).unwrap();
            let Err(error) = Ledger::<Archival>::open_for_testing(config, dir.clone()) else {
                panic!("reopened invalid checkpoint case {case}");
            };
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidData,
                "case {case}: {error}"
            );
            for (relative, len) in &lengths {
                assert_eq!(std::fs::metadata(dir.join(relative)).unwrap().len(), *len);
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_archival_block_boundaries_are_refused_on_open() {
        let parent = std::env::temp_dir().join("scsv_archival_boundary_bounds_test");
        let _ = std::fs::remove_dir_all(&parent);
        for (case, ordinal, end) in [("out-of-bounds", 1, u64::MAX), ("descending", 0, 2)] {
            let dir = parent.join(case);
            let (config, _) = checkpointed_integrity_fixture(&dir);
            let path = dir.join("sigil_blocks");
            let mut bytes = std::fs::read(&path).unwrap();
            // Metadata records encode height:u32, smt_root:32, end:u64.
            let at = ordinal * (4 + 32 + 8) + 4 + 32;
            bytes[at..at + 8].copy_from_slice(&end.to_le_bytes());
            std::fs::write(&path, &bytes).unwrap();
            let Err(error) = Ledger::<Archival>::open_for_testing(config, dir.clone()) else {
                panic!("reopened archival boundaries that are {case}");
            };
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{case}: {error}");
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
        let _ = std::fs::remove_dir_all(parent);
    }

    /// A snapshot from before a recent spend still verifies *as historical*,
    /// but cannot pose as the current window: the tip bind rejects it.
    #[test]
    fn a_stale_snapshot_cannot_pose_as_the_current_window() {
        let mut node = archival_node(2);
        node.ingest_block(1, [block(&[1])]);
        node.ingest_block(2, [block(&[2])]);
        // sigil(3) spends at block 3, after the ordinal-1 snapshot.
        node.ingest_block(3, [block(&[3])]);
        let root = node.root().digest();
        let spent = sigil(3).nullifier();

        // A range from the start of history tiles the window as of block 2
        // (grid ordinal 1) before the tip.
        let stale = node
            .range_non_inclusion(&spent, &StateRoot::genesis(), &node.root())
            .unwrap()
            .tiles
            .remove(0);
        assert_eq!(stale.block.height, 1);
        assert!(stale.verify(&root, &spent), "absent as of block 2");
        assert!(
            !stale.verify_tip(&root, &spent),
            "but not absent *now* — the tip bind must refuse it"
        );
        let current = node.tip_non_inclusion(&spent);
        assert!(!current.verify_tip(&root, &spent));
    }

    /// A reopened ledger matches one fed the same blocks in memory: the
    /// signed root, the window, and the retained blocks.
    fn assert_same_ledger<I: SigilStore, J: SigilStore>(disk: &Ledger<I>, mem: &Ledger<J>) {
        assert_eq!(disk.root(), mem.root());
        assert_eq!(
            disk.window().smt().get_root(),
            mem.window().smt().get_root()
        );
        assert_eq!(disk.blocks, mem.blocks);
        assert_eq!(disk.expired_prefix, mem.expired_prefix);
    }

    /// The block log files in `dir`, by name.
    fn block_logs(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("blocks."))
            .collect();
        names.sort();
        names
    }

    /// Sync a disk ledger's block log as [`Ledger::checkpoint`] does, without
    /// saving the sidecar; returns the file a rewrite superseded.
    fn sync_block_log<I: SigilStore>(node: &mut Ledger<I>) -> Option<PathBuf> {
        let start = node.history_leaf_count() - node.blocks.len() as u64;
        node.block_log
            .as_mut()
            .unwrap()
            .sync(&node.blocks, start)
            .unwrap()
    }

    /// A block whose entry reached the block log but whose checkpoint did not
    /// is dropped on reopen, log tail included, and ingests again cleanly; a
    /// log shorter than its checkpoint is refused.
    #[test]
    fn open_drops_a_block_log_append_no_checkpoint_covered() {
        let dir = std::env::temp_dir().join("scsv_block_log_tail_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(8);
        let log = dir.join("blocks.0.log");
        let len = || std::fs::metadata(&log).unwrap().len();

        let (root_after_1, len_after_1) = {
            let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            node.commit_block(1, [1u8; 32], [block(&[1])]).unwrap();
            (node.root(), len())
        };
        // Crash: block 2's entry is appended and synced, the sidecar never
        // saved.
        {
            let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            node.ingest_block(2, [block(&[2])]);
            assert_eq!(sync_block_log(&mut node), None);
            assert!(len() > len_after_1);
        }

        let mut reopened = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(len(), len_after_1);
        assert_eq!(reopened.root(), root_after_1);
        assert_eq!(reopened.blocks.len(), 2);
        reopened.commit_block(2, [2u8; 32], [block(&[2])]).unwrap();
        let mut clean = Ledger::<Archival>::new_for_testing(config);
        clean.ingest_block(1, [block(&[1])]);
        clean.ingest_block(2, [block(&[2])]);
        assert_same_ledger(&reopened, &clean);
        drop(reopened);
        assert_same_ledger(
            &Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap(),
            &clean,
        );

        // The checkpoint covers bytes the file no longer has.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&log)
            .unwrap()
            .set_len(len() - 1)
            .unwrap();
        let Err(err) = Ledger::<Archival>::open_for_testing(config, dir.clone()) else {
            panic!("a block log shorter than its checkpoint must be refused");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Blocks leaving retention are dropped from the reopened deque, and once
    /// they outweigh the retained ones the log is rewritten into one file of
    /// retained blocks; a reopen after any block matches the in-memory
    /// ledger, on the shape that keeps no sigil log too.
    #[test]
    fn reopen_after_retention_expiry_matches_the_in_memory_ledger() {
        let dir = std::env::temp_dir().join("scsv_block_log_expiry_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::with_retention(2, 3);
        let mut mem = Ledger::<Pruned>::new_for_testing(config);
        for height in 1..=20u32 {
            let payloads = match height % 4 {
                0 => vec![],
                1 => vec![block(&[height as u128, 100 + height as u128])],
                _ => vec![block(&[height as u128])],
            };
            let mut node = Ledger::<Pruned>::open_for_testing(config, dir.clone()).unwrap();
            node.commit_block(height, [height as u8; 32], payloads.clone())
                .unwrap();
            mem.ingest_block(height, payloads);
            assert_same_ledger(&node, &mem);
            drop(node);
            assert_same_ledger(
                &Ledger::<Pruned>::open_for_testing(config, dir.clone()).unwrap(),
                &mem,
            );
            assert_eq!(block_logs(&dir).len(), 1);
        }
        assert_ne!(block_logs(&dir), ["blocks.0.log"], "the log was rewritten");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A disk ledger at B = 2, retention 2, with blocks 1..=3 committed and
    /// block 4 ingested. Block 4 drops a third block out of retention, which
    /// then outweighs the two retained, so its checkpoint rewrites the log.
    fn ledger_before_a_rewrite(dir: &Path) -> Ledger<Archival> {
        let _ = std::fs::remove_dir_all(dir);
        let mut node = Ledger::<Archival>::open_for_testing(
            LedgerConfig::with_retention(2, 2),
            dir.to_path_buf(),
        )
        .unwrap();
        for height in 1..=3u32 {
            node.commit_block(height, [height as u8; 32], [block(&[height as u128])])
                .unwrap();
        }
        node.ingest_block(4, [block(&[4])]);
        node
    }

    /// The in-memory ledger after blocks `1..=last`, at B = 2, retention 2.
    fn clean_ledger(last: u32) -> Ledger<Archival> {
        let mut node = Ledger::<Archival>::new_for_testing(LedgerConfig::with_retention(2, 2));
        for height in 1..=last {
            node.ingest_block(height, [block(&[height as u128])]);
        }
        node
    }

    /// A crash anywhere in a log rewrite reopens consistently: before the
    /// sidecar names the new file, the reopen is at the old checkpoint over
    /// the old file and the block ingests again; after, it is at the new
    /// one. Either way the other file is removed.
    #[test]
    fn a_crash_during_a_block_log_rewrite_reopens_consistently() {
        let config = LedgerConfig::with_retention(2, 2);

        // Mid-write: the new file is partial.
        let dir = std::env::temp_dir().join("scsv_block_log_rewrite_partial_test");
        drop(ledger_before_a_rewrite(&dir));
        assert_eq!(block_logs(&dir), ["blocks.0.log"]);
        std::fs::write(dir.join("blocks.1.log"), [0xaa; 10]).unwrap();
        let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(block_logs(&dir), ["blocks.0.log"]);
        assert_same_ledger(&node, &clean_ledger(3));
        node.commit_block(4, [4u8; 32], [block(&[4])]).unwrap();
        assert_eq!(block_logs(&dir), ["blocks.1.log"]);
        drop(node);
        assert_same_ledger(
            &Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap(),
            &clean_ledger(4),
        );
        std::fs::remove_dir_all(&dir).unwrap();

        // Written and synced, but the sidecar still names the old file.
        let dir = std::env::temp_dir().join("scsv_block_log_rewrite_unsaved_test");
        let mut node = ledger_before_a_rewrite(&dir);
        assert_eq!(sync_block_log(&mut node), Some(dir.join("blocks.0.log")));
        drop(node);
        assert_eq!(block_logs(&dir), ["blocks.0.log", "blocks.1.log"]);
        let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(block_logs(&dir), ["blocks.0.log"]);
        assert_same_ledger(&node, &clean_ledger(3));
        node.commit_block(4, [4u8; 32], [block(&[4])]).unwrap();
        node.commit_block(5, [5u8; 32], [block(&[5])]).unwrap();
        drop(node);
        assert_same_ledger(
            &Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap(),
            &clean_ledger(5),
        );
        std::fs::remove_dir_all(&dir).unwrap();

        // The sidecar names the new file, the old one is not yet removed.
        let dir = std::env::temp_dir().join("scsv_block_log_rewrite_saved_test");
        let mut node = ledger_before_a_rewrite(&dir);
        assert!(sync_block_log(&mut node).is_some());
        node.sidecar().save(&dir).unwrap();
        drop(node);
        assert_eq!(block_logs(&dir), ["blocks.0.log", "blocks.1.log"]);
        let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(block_logs(&dir), ["blocks.1.log"]);
        assert_same_ledger(&node, &clean_ledger(4));
        node.commit_block(5, [5u8; 32], [block(&[5])]).unwrap();
        drop(node);
        assert_same_ledger(
            &Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap(),
            &clean_ledger(5),
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An unbounded-retention archive only ever appends to its first log
    /// file, reopens to the in-memory archive's state and range proofs, and
    /// its sidecar does not grow with the history.
    #[test]
    fn an_archive_reopens_from_a_log_it_never_rewrites() {
        let dir = std::env::temp_dir().join("scsv_block_log_archive_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::unbounded_retention(2);
        let mut mem = archival_node(2);
        let mut sidecar_len = Vec::new();
        for height in 1..=40u32 {
            let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            node.commit_block(height, [height as u8; 32], [block(&[height as u128])])
                .unwrap();
            mem.ingest_block(height, [block(&[height as u128])]);
            sidecar_len.push(std::fs::metadata(dir.join(SIDECAR_FILE)).unwrap().len());
        }
        assert_eq!(block_logs(&dir), ["blocks.0.log"]);
        assert_eq!(sidecar_len[29], sidecar_len[39]);

        let node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_same_ledger(&node, &mem);
        assert_eq!(node.blocks.len(), 41);
        let fresh = sigil(999).nullifier();
        let range = node
            .range_non_inclusion(&fresh, &StateRoot::genesis(), &node.root())
            .unwrap();
        assert_eq!(
            Some(&range),
            mem.range_non_inclusion(&fresh, &StateRoot::genesis(), &mem.root())
                .as_ref()
        );
        assert!(range.verify(&node.root().digest(), &fresh, &StateRoot::genesis(), 2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn genesis_deposit(amount: u64) -> GenesisDeposit {
        GenesisDeposit {
            recipient: crate::resource::id::Address([7; 32]),
            amount: crate::resource::value::Value(amount),
        }
    }

    /// Under L1 sequencing a configured genesis deposit leads block 1, the
    /// first DA block scanned, sigils or none, anchored at the genesis
    /// ledger; inclusion lookups serve it by its nullifier. Without one,
    /// the history is the genesis block alone until a block has sigils.
    #[test]
    fn a_genesis_deposit_is_block_one() {
        let mut plain = archival_test_node(4);
        plain.ingest_block(9, std::iter::empty::<Vec<u8>>());
        assert_eq!(plain.history_leaf_count(), 1);
        let config = LedgerConfig {
            genesis_deposit: Some(genesis_deposit(70)),
            ..LedgerConfig::new(4)
        };
        let empty = |config| {
            let mut node = Ledger::<Archival>::new_for_testing(config);
            assert_eq!(node.history_leaf_count(), 1);
            node.ingest_block(9, std::iter::empty::<Vec<u8>>());
            node
        };
        let node = empty(config);
        assert_eq!(node.history_leaf_count(), 2);
        let genesis = LedgerRef::genesis_of(&node.network());
        let nullifier = crate::claim::deposit::nullifier(&genesis);
        let inclusion = node.prove_nullifier_inclusion(&nullifier).unwrap();
        assert!(inclusion.verify(&node.root(), &nullifier));
        assert_eq!(
            inclusion.record,
            genesis_deposit(70).record(&node.network())
        );
        assert_eq!(inclusion.record.publisher, None);
        assert_eq!((inclusion.block.ordinal, inclusion.block.height), (1, 9));
        assert!(node.window().is_spent(&nullifier));
        // The genesis root stays an anchor block 2 takes.
        let mut node = node;
        assert_eq!(node.ingest_block(10, [block(&[1])]).accepted, 1);
        // Another deposit, or none, is another block 1.
        let other = empty(LedgerConfig {
            genesis_deposit: Some(genesis_deposit(71)),
            ..config
        });
        assert_ne!(other.root(), empty(config).root());
        assert_eq!(other.network(), plain.network());
    }

    /// Block 1 is wherever the network started, the first DA block a node
    /// scans: one with sigils holds the deposit first and them after it. A
    /// node given that height as `scan_start_height` builds the same block
    /// 1 as the node that first scanned there from the tip, whose
    /// configuration names no height.
    #[test]
    fn block_one_is_the_first_block_scanned_and_leads_with_the_deposit() {
        let config = LedgerConfig {
            genesis_deposit: Some(genesis_deposit(70)),
            ..LedgerConfig::new(4)
        };
        let mut launched = Ledger::<Archival>::new_for_testing(config);
        assert_eq!(launched.ingest_block(12, [block(&[1, 2])]).accepted, 2);
        let mut joined = Ledger::<Archival>::new_for_testing(LedgerConfig {
            scan_start_height: Some(12),
            ..config
        });
        joined.ingest_block(12, [block(&[1, 2])]);
        assert_eq!(joined.root(), launched.root());
        assert_eq!(launched.history_leaf_count(), 2);
        let genesis = LedgerRef::genesis_of(&launched.network());
        let inclusion = launched
            .prove_nullifier_inclusion(&crate::claim::deposit::nullifier(&genesis))
            .unwrap();
        assert_eq!((inclusion.block.ordinal, inclusion.block.height), (1, 12));
        assert_eq!(
            BlockSigils::proven_index(&inclusion.block_proof),
            0,
            "the deposit leads block 1"
        );
    }

    /// Under validator sequencing every node builds block 1 from its own
    /// configuration. A follower configured with another genesis deposit
    /// computes another block 1, so the validator's next block does not
    /// produce the root it signed there; one configured alike follows.
    #[test]
    fn a_follower_with_another_genesis_deposit_refuses_the_validator_s_blocks() {
        let deposited = |amount| LedgerConfig {
            genesis_deposit: Some(genesis_deposit(amount)),
            ..sequenced_config(8)
        };
        let mut validator = Ledger::<Archival>::new_for_testing(deposited(70));
        let block = sequence(&mut validator, &[sigil(1)]);
        assert_eq!(block.ordinal, 2, "block 1 is the deposit");
        let mut alike = Ledger::<Archival>::new_for_testing(deposited(70));
        assert_eq!(alike.apply_block(&block), Ok(()));
        assert_eq!(alike.root(), validator.root());
        for other in [deposited(71), sequenced_config(8)] {
            let mut follower = Ledger::<Archival>::new_for_testing(other);
            assert!(follower.apply_block(&block).is_err());
        }
    }

    /// A validator-sequenced follower shown a later block before the first
    /// signed one reports the bootstrap block missing: block 2 when the
    /// genesis deposit is block 1, block 1 without one.
    #[test]
    fn a_later_block_before_the_first_signed_one_is_a_missing_bootstrap_block() {
        let deposited = LedgerConfig {
            genesis_deposit: Some(genesis_deposit(70)),
            ..sequenced_config(8)
        };
        for (config, first) in [(deposited, 2), (sequenced_config(8), 1)] {
            let mut validator = Ledger::<Archival>::new_for_testing(config);
            assert_eq!(validator.first_signed_ordinal(), first);
            let signed = sequence(&mut validator, &[sigil(1)]);
            assert_eq!(signed.ordinal, first);
            let later = sequence(&mut validator, &[sigil(2)]);
            let mut follower = Ledger::<Archival>::new_for_testing(config);
            assert!(!follower.missing_bootstrap_block());
            follower.ingest_block(10, [Batch::encode_blocks(&[later], &genesis_roots)]);
            assert!(follower.deferred_from.is_some());
            assert!(follower.missing_bootstrap_block());
            follower.ingest_block(11, [Batch::encode_blocks(&[signed], &genesis_roots)]);
            assert!(!follower.missing_bootstrap_block());
        }
    }

    /// A data directory remembers its genesis deposit: reopening it under
    /// another is refused, as its block 1 pays the old one.
    #[test]
    fn reopening_under_another_genesis_deposit_is_refused() {
        let dir = std::env::temp_dir().join(format!("scsv_genesis_deposit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig {
            genesis_deposit: Some(genesis_deposit(70)),
            ..sequenced_config(4)
        };
        Ledger::<Archival>::open_for_testing(config, dir.clone())
            .unwrap()
            .checkpoint()
            .unwrap();
        let other = LedgerConfig {
            genesis_deposit: Some(genesis_deposit(71)),
            ..config
        };
        let Err(err) = Ledger::<Archival>::open_for_testing(other, dir.clone()) else {
            panic!("reopening under another genesis deposit must fail");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let reopened = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(reopened.history_leaf_count(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `open_resuming` opens a checkpointed directory as `open` does, and
    /// refuses one without a checkpoint (missing, empty, or holding a
    /// ledger's files but no sidecar) before creating or writing anything.
    #[test]
    fn opening_to_resume_requires_the_checkpoint_and_creates_nothing_without_it() {
        let dir = std::env::temp_dir().join(format!("scsv_open_resuming_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = sequenced_config(8);
        let refused = |dir: &Path| {
            let Err(error) = Ledger::<Archival>::open_resuming(config, dir.to_path_buf()) else {
                panic!("resuming a directory without a checkpoint must fail");
            };
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert!(MissingCheckpoint::is(&error), "{error}");
            let Err(error) = crate::archive::Archive::open_resuming(
                LedgerConfig {
                    retention: u32::MAX,
                    ..config
                },
                dir.to_path_buf(),
            ) else {
                panic!("resuming an archive without a checkpoint must fail");
            };
            assert!(MissingCheckpoint::is(&error), "{error}");
        };
        let entries = |dir: &Path| {
            let mut names = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            names.sort();
            names
        };

        refused(&dir);
        assert!(!dir.exists());
        std::fs::create_dir_all(&dir).unwrap();
        refused(&dir);
        assert!(entries(&dir).is_empty());
        // A ledger opened but never checkpointed: its files, no sidecar.
        drop(Ledger::<Archival>::open(config, dir.clone()).unwrap());
        let files = entries(&dir);
        assert!(!dir.join(SIDECAR_FILE).exists());
        refused(&dir);
        assert_eq!(entries(&dir), files);

        let mut ledger = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        ledger.checkpoint().unwrap();
        drop(ledger);
        let resumed = Ledger::<Archival>::open_resuming(config, dir.clone()).unwrap();
        assert!(resumed.has_checkpoint());
        let (root, leaves) = (resumed.root(), resumed.history_leaf_count());
        drop(resumed);
        let opened = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        assert_eq!((opened.root(), opened.history_leaf_count()), (root, leaves));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A sigil under key `k`'s nullifier for the core `[core; 32]`, with
    /// the tag `[t; 32]`, anchored at the genesis root.
    fn mac_sigil(k: u8, core: u8, t: u8) -> crate::claim::sigil::Sigil {
        crate::resource::id::PrivateKey(secp256k1::SecretKey::from_slice(&[k; 32]).unwrap())
            .sign_account_state(
                &crate::claim::sigil::AccountStateCommitment([core; 32]),
                &LedgerRef::genesis(),
                [t; 16],
            )
    }

    /// `H_ENT(d ‖ t ‖ rest)` of `sigil`, written out from the record kind.
    fn ent(sigil: &crate::claim::sigil::Sigil, rest: &Digest) -> Digest {
        let d = crate::claim::sigil::sigil_digest(
            &sigil.nullifier().0,
            &sigil.msg,
            &LedgerRef::genesis(),
        );
        crate::hash::hash(crate::hash::kind::ENT, &[&d, &sigil.t, rest])
    }

    /// `H_OCC(prev ‖ s ‖ n)`, written out from the record kind.
    fn occ(prev: &Digest, s: &Digest, n: u64) -> Digest {
        crate::hash::hash(crate::hash::kind::OCC, &[prev, s, &n.to_le_bytes()])
    }

    /// The newest block's ordinal.
    fn tip(node: &Ledger<Archival>) -> u64 {
        node.history_leaf_count() - 1
    }

    /// What the window as of block `ordinal` shows of `sigil`'s nullifier,
    /// served under the current root and read under it.
    fn sighting_at(
        node: &Ledger<Archival>,
        sigil: &crate::claim::sigil::Sigil,
        ordinal: u64,
    ) -> Option<Sighting> {
        let nullifier = sigil.nullifier();
        let tile = serving::window_sighting(node, &nullifier, ordinal, &node.root())?;
        assert_eq!(tile.block.ordinal, ordinal);
        tile.sighting(&node.root().digest(), &nullifier)
    }

    /// Each block links a nullifier's entries in accepted order, the first
    /// outermost, over its head before the block; a block without its
    /// entries adds no link, and a sighting at each block reads that
    /// block's head (`docs/shielded-csv-sigil-mac.md` §4).
    #[test]
    fn a_nullifiers_list_links_its_blocks_in_accepted_order() {
        let mut node = archival_test_node(4);
        let (a1, a2, b1) = (mac_sigil(1, 1, 2), mac_sigil(1, 1, 1), mac_sigil(2, 1, 1));
        let outcome = node.ingest_block(1, [bundle(&[a1, a2, b1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (3, 0));
        let first = tip(&node);
        // Publication order puts the tag `[1; 32]` first.
        let head = occ(&ZERO_DIGEST, &ent(&a2, &ent(&a1, &ZERO_DIGEST)), first);
        assert_eq!(node.window().smt().head(&a1.nullifier().0), head);
        node.ingest_block(2, [bundle(&[mac_sigil(3, 1, 1)])]);
        let quiet = tip(&node);
        let a3 = mac_sigil(1, 2, 9);
        node.ingest_block(3, [bundle(&[a3])]);
        let last = tip(&node);
        let next = occ(&head, &ent(&a3, &ZERO_DIGEST), last);
        assert_eq!(node.window().smt().head(&a1.nullifier().0), next);

        assert_eq!(sighting_at(&node, &a1, first - 1), Some(Sighting::Absent));
        assert_eq!(
            sighting_at(&node, &a1, first),
            Some(Sighting::Present { head })
        );
        assert_eq!(
            sighting_at(&node, &a1, quiet),
            Some(Sighting::Present { head })
        );
        assert_eq!(
            sighting_at(&node, &a1, last),
            Some(Sighting::Present { head: next })
        );
        assert_eq!(
            sighting_at(&node, &mac_sigil(9, 1, 1), last),
            Some(Sighting::Absent)
        );
        // The list as served: every pair per block, which links to the head.
        let blocks = node.list_blocks(&a1.nullifier(), first, last).unwrap();
        assert_eq!(
            blocks.iter().map(|block| block.ordinal).collect::<Vec<_>>(),
            [first, last]
        );
        assert_eq!(blocks[0].entries[0].t, a2.t);
        assert_eq!(
            crate::claim::sigil::list::extend(&ZERO_DIGEST, &blocks),
            next
        );
        assert_eq!(node.list_blocks(&a1.nullifier(), 0, last + 1), None);
        // Just past the tip is the empty range; further is no range.
        assert_eq!(
            node.list_blocks(&a1.nullifier(), last + 1, last),
            Some(vec![])
        );
        assert_eq!(node.list_blocks(&a1.nullifier(), last + 2, last), None);
    }

    /// Distinct pairs under one nullifier are all accepted, in one block and
    /// across blocks; an exact repeat in the window, earlier in its block or
    /// in another bundle of it, is suppressed (`docs/shielded-csv-sigil-mac.md`
    /// §4).
    #[test]
    fn distinct_pairs_are_accepted_and_repeats_suppressed() {
        let mut node = archival_test_node(4);
        let outcome = node.ingest_block(1, [bundle(&[mac_sigil(1, 1, 1), mac_sigil(1, 1, 2)])]);
        assert_eq!((outcome.accepted, outcome.rejected), (2, 0));
        // Another core under the same tag is another pair.
        let outcome = node.ingest_block(2, [bundle(&[mac_sigil(1, 1, 1), mac_sigil(1, 2, 1)])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 1));
        assert!(node.is_repeat(&mac_sigil(1, 2, 1).published()));
        assert!(!node.is_repeat(&mac_sigil(1, 2, 2).published()));
        let repeated = bundle(&[mac_sigil(1, 3, 3)]);
        let outcome = node.ingest_block(3, [repeated.clone(), repeated]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 1));
        let entries: usize = node
            .list_blocks(&mac_sigil(1, 1, 1).nullifier(), 1, tip(&node))
            .unwrap()
            .iter()
            .map(|block| block.entries.len())
            .sum();
        assert_eq!(entries, 4);
    }

    /// A nullifier with no entry for `B` blocks leaves the window, and its
    /// next entry starts its list from the empty head, not from the head it
    /// had (`docs/shielded-csv-sigil-mac.md` §4).
    #[test]
    fn a_list_restarts_from_the_empty_head_after_b_blocks_without_an_entry() {
        let mut node = archival_test_node(2);
        let a = mac_sigil(1, 1, 1);
        node.ingest_block(1, [bundle(&[a])]);
        let first = tip(&node);
        let head = occ(&ZERO_DIGEST, &ent(&a, &ZERO_DIGEST), first);
        node.ingest_block(2, [bundle(&[mac_sigil(2, 1, 1)])]);
        assert_eq!(
            sighting_at(&node, &a, tip(&node)),
            Some(Sighting::Present { head })
        );
        node.ingest_block(3, [bundle(&[mac_sigil(3, 1, 1)])]);
        assert_eq!(sighting_at(&node, &a, tip(&node)), Some(Sighting::Absent));
        assert_eq!(node.window().smt().head(&a.nullifier().0), ZERO_DIGEST);
        // Out of the window, the same pair is no repeat.
        assert!(!node.is_repeat(&a.published()));
        node.ingest_block(4, [bundle(&[a])]);
        let again = tip(&node);
        assert_eq!(
            sighting_at(&node, &a, again),
            Some(Sighting::Present {
                head: occ(&ZERO_DIGEST, &ent(&a, &ZERO_DIGEST), again)
            })
        );
        // An entry within `B` blocks keeps the list: one block apart.
        node.ingest_block(5, [bundle(&[mac_sigil(4, 1, 1)])]);
        let b = mac_sigil(1, 1, 2);
        node.ingest_block(6, [bundle(&[b])]);
        let head = occ(&ZERO_DIGEST, &ent(&a, &ZERO_DIGEST), again);
        assert_eq!(
            node.window().smt().head(&a.nullifier().0),
            occ(&head, &ent(&b, &ZERO_DIGEST), tip(&node))
        );
    }

    /// The window grown block by block, and rebuilt once blocks leave it,
    /// is the window rebuilt from scratch over its blocks, and the live
    /// index answers admission as a scan of the staying blocks does, over a
    /// run in which keys leave the window and re-enter it
    /// (`docs/shielded-csv-sigil-mac.md` §4).
    #[test]
    fn the_grown_window_and_the_live_index_match_a_rebuild() {
        let mut node = archival_test_node(4);
        let blocks: [&[(u8, u8, u8)]; 10] = [
            &[(1, 1, 1), (2, 1, 1)],
            &[(1, 1, 2), (3, 1, 1)],
            &[(2, 2, 1)],
            &[(4, 1, 1)],
            &[(3, 2, 2)],
            &[(5, 1, 1)],
            &[(1, 1, 1)],
            &[(2, 1, 1), (1, 1, 1)],
            &[(6, 1, 1)],
            &[(1, 2, 2)],
        ];
        let probes: Vec<_> = blocks
            .iter()
            .flat_map(|block| block.iter())
            .map(|&(k, core, t)| mac_sigil(k, core, t).published())
            .collect();
        for (height, block) in (1..).zip(blocks) {
            let sigils: Vec<_> = block.iter().map(|&(k, c, t)| mac_sigil(k, c, t)).collect();
            node.ingest_block(height, [bundle(&sigils)]);
            let rebuilt = state::window_of(state::window_entries(
                node.blocks
                    .iter()
                    .skip(node.expired_prefix)
                    .map(BlockEntry::window_part),
            ));
            assert_eq!(node.window().smt().get_root(), rebuilt.get_root());
            let staying: Vec<_> = node
                .staying_blocks()
                .flat_map(|entry| &entry.records)
                .collect();
            let keys: HashSet<_> = staying.iter().map(|record| record.nullifier).collect();
            assert_eq!(node.staying_keys(), keys.len());
            for probe in &probes {
                let scanned = staying.iter().any(|record| {
                    record.nullifier == probe.nullifier()
                        && record.commitment == probe.msg
                        && record.t == probe.t
                });
                assert_eq!(node.is_repeat(probe), scanned);
            }
        }
        // Key 1 left after block 2 and re-entered at block 7, which block 8
        // suppresses an exact repeat of.
        let entries: usize = node
            .list_blocks(&mac_sigil(1, 1, 1).nullifier(), 7, tip(&node))
            .unwrap()
            .iter()
            .map(|block| block.entries.len())
            .sum();
        assert_eq!(entries, 2);
    }

    /// A reopened ledger restores the window with its heads from the
    /// retained blocks, and a grid snapshot saved and loaded serves the
    /// sighting the live window did (`docs/shielded-csv-sigil-mac.md` §9).
    #[test]
    fn the_window_and_its_heads_survive_a_reopen_and_a_snapshot() {
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-list-reopen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::unbounded_retention(2);
        let a = [mac_sigil(1, 1, 1), mac_sigil(1, 1, 2), mac_sigil(1, 2, 3)];
        let (root, head, sightings) = {
            let mut node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
            for (height, sigil) in (1..).zip(&a) {
                node.commit_block(height, [height as u8; 32], [bundle(&[*sigil])])
                    .unwrap();
            }
            let sightings: Vec<_> = (0..node.history_leaf_count())
                .map(|ordinal| sighting_at(&node, &a[0], ordinal))
                .collect();
            let head = node.window().smt().head(&a[0].nullifier().0);
            (node.root(), head, sightings)
        };
        assert_ne!(head, ZERO_DIGEST);
        let node = Ledger::<Archival>::open_for_testing(config, dir.clone()).unwrap();
        assert_eq!(node.root(), root);
        assert_eq!(node.window().smt().head(&a[0].nullifier().0), head);
        for (ordinal, sighting) in (0..).zip(&sightings) {
            assert_eq!(&sighting_at(&node, &a[0], ordinal), sighting);
        }
        assert!(sightings.iter().all(Option::is_some));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
