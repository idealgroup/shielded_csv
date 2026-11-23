//! The vRPC (verifiable RPC): a read-only service that serves clients real
//! non-inclusion and inclusion proofs, each naming the [`StateRoot`] it
//! verifies under.
//!
//! A wallet building a transaction must show its nullifier has not already
//! been spent — a non-inclusion proof against the ledger's sliding SMT
//! window, anchored at the tip leaf of the history MMR. The vRPC runs
//! a pruned [`Ledger<Pruned>`]: it scans the DA layer (like the publisher)
//! but keeps no sigil records, so it is cheap to run and can be replicated.
//!
//! # Consensus window `B` vs. retention `B'`
//!
//! There is ONE consensus window `B` ([`VrpcConfig::uniqueness_window`]) — every
//! node expires nullifiers from the SMT after `B` nullifier-bearing blocks,
//! so all nodes agree on the SMT root. What distinguishes a vRPC is
//! *retention* `B'` ([`VrpcConfig::retention`]): it keeps exactly the
//! last `B'` nullifier-bearing blocks. A proof is servable while its
//! ingredient blocks remain — sigil inclusion over the whole deque, and
//! lifetime-uniqueness range tiles for every grid window still fully
//! retained, however long ago those windows expired from the live SMT. See
//! [`RangeNonInclusionResponse`].
//!
//! # Trust
//!
//! A vRPC is *untrusted* and holds no key, so anyone can run one. A response
//! is hash-only: it proves its statement under the root it names and says
//! nothing about whether that root is the ledger's. A client
//! (`glass_wallet::vrpc::VrpcClient`) has that exact root attested
//! separately, by the validator it pins — see [`crate::validator`].

use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::archive::ArchiveApi;
use crate::claim::sigil::Nullifier;
use crate::claim::sigil::{AccountStateCommitment, inclusion_leaf};
use crate::hash::Digest;
use crate::ledger::block_tree::{self, BlockTreeProof};
use crate::ledger::mmr::MmrConsistencyProof;
use crate::ledger::serving::{self, ConsistencyRefusal, WithLedger};
use crate::ledger::sigil_log::SigilRecord;
use crate::ledger::{
    Archival, BlockCommitment, BlockOutcome, Cursor, HistoricalNonInclusion, Ledger, LedgerConfig,
    Pruned, RangeNonInclusion, SharedLedger, SigilStore, StateRoot, share,
};
use crate::parameters::Consensus;
use crate::resource::id::PublicKey;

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
/// ledger with an archive — the MMR history rides along in the same state).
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
    /// it resumes after a restart. The SMT itself is rebuilt from the retained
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
        inclusion_response(ledger, nullifier, located)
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
        inclusion_response(ledger, nullifier, located)
    })
}

/// Range absence through the last admissible publication block of a
/// candidate, even if the current tip has since advanced past that deadline.
pub fn candidate_expiry<I: SigilStore>(
    ledger: &impl WithLedger<I>,
    nullifier: Nullifier,
    anchor: &StateRoot,
) -> Option<RangeNonInclusionResponse> {
    let (end, window) = ledger.with_ledger(|ledger| {
        let ordinal = InclusionStart::At(*anchor).ordinal(ledger)?;
        let consensus = ledger.config().consensus;
        let deadline = ordinal.checked_add(u64::from(consensus.max_anchor_age))?;
        let tip = ledger.history_leaf_count().checked_sub(1)?;
        Some((
            ledger.root_after(deadline.min(tip))?,
            consensus.uniqueness_window,
        ))
    })?;
    let response = range_non_inclusion(ledger, nullifier, anchor, Some(&end))?;
    response
        .verify(&nullifier, anchor, window)
        .then_some(response)
}

/// The inclusion response for a located sigil: its record, its path in its
/// block's sigil tree and the block's commitment, under the root the ledger
/// had right after that block.
fn inclusion_response<I: SigilStore>(
    ledger: &Ledger<I>,
    nullifier: Nullifier,
    (record, block_proof, block): (SigilRecord, BlockTreeProof, BlockCommitment),
) -> Option<InclusionResponse> {
    Some(InclusionResponse {
        nullifier,
        commitment: record.commitment,
        anchor: record.anchor,
        nonce: record.nonce,
        publisher: record.publisher,
        block_proof,
        root: ledger.root_after(block.ordinal)?,
        block,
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
        let located = ledger.recent_nullifier_inclusion(&nullifier)?;
        inclusion_response(ledger, nullifier, located)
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
        let located = ledger.prove_nullifier_inclusion(&nullifier)?;
        inclusion_response(ledger, nullifier, located)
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

/// A consistency proof between two roots the client named — hash-only, and
/// checked by the client against roots it already holds and has verified by
/// other means ([`Wallet::update_ledger_state`](crate::wallet::Wallet::update_ledger_state)),
/// so it carries no signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootConsistencyResponse {
    /// The proof that the later root extends the earlier.
    pub proof: MmrConsistencyProof,
}

impl From<RootConsistencyResponse> for MmrConsistencyProof {
    fn from(response: RootConsistencyResponse) -> Self {
        response.proof
    }
}

impl From<&RootConsistencyResponse> for MmrConsistencyProof {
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

/// A [`RangeNonInclusion`] bundled with the root it verifies against:
/// `nullifier` was absent from the consensus window across every
/// nullifier-bearing block from the account's anchor to that root — provable
/// however long ago the anchor was, because each tile's historical SMT root is
/// committed in the root's history MMR.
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

/// Inclusion of the `(sigil, publisher)` tuple that spent a nullifier — the
/// recipient's counterpart to [`NonInclusionResponse`], and the proof an
/// account finalises against: the sender's transition landed on the ledger.
/// Served by a vRPC from its retained blocks (`B'` reach) and by an archive
/// over any gap; one response type, one verification path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InclusionResponse {
    /// The nullifier this proves was accepted.
    pub nullifier: Nullifier,
    /// The account-state commitment the accepted sigil produced.
    pub commitment: AccountStateCommitment,
    /// The signed anchor and public nonce committed by the block.
    pub anchor: Digest,
    pub nonce: Digest,
    /// The publisher whose signed bundle carried it onto the DA layer.
    pub publisher: PublicKey,
    /// Path from the sigil's leaf to `block.sigil_root`.
    pub block_proof: BlockTreeProof,
    /// The accepting block, authenticated at its history ordinal.
    pub block: BlockCommitment,
    /// The root the proof verifies against: the root the ledger had right
    /// after `block`, of which the block is the newest leaf
    /// ([`Self::verify_against_root`] checks exactly that). An account
    /// anchoring at this root is anchored at the block its sigil landed in.
    pub root: StateRoot,
    /// The server's last ingested DA height (freshness), or `None`.
    pub tip_height: Option<u32>,
}

impl InclusionResponse {
    /// Match the signed wallet submission to the compact statement proved on DA.
    pub fn matches_sigil(&self, sigil: &crate::claim::sigil::Sigil) -> bool {
        self.nullifier == sigil.nullifier()
            && self.commitment == sigil.msg
            && self.anchor == sigil.anchor
            && self.nonce == sigil.published().nonce
            && sigil.verify(&sigil.sig)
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
    /// [`Self::root`] (hash-only, with the request binding of
    /// [`NonInclusionResponse::verify`]).
    ///
    /// The block-tree path is checked against the leaf recomputed from all
    /// three components, so a server cannot pair a genuine path with a
    /// different commitment, anchor or public nonce; the block's history
    /// leaf is checked as the newest leaf at its claimed ordinal, so it
    /// cannot relocate the block in history or serve the proof under a
    /// later root either.
    pub fn verify(&self, expected_nullifier: &Nullifier) -> bool {
        self.verify_against_root(&self.root, expected_nullifier)
    }

    /// [`Self::verify`] against a `root` the caller holds rather than the
    /// one this response names.
    pub fn verify_against_root(&self, root: &StateRoot, expected_nullifier: &Nullifier) -> bool {
        if &self.nullifier != expected_nullifier {
            return false;
        }
        let leaf = inclusion_leaf(
            &self.nullifier,
            &self.commitment,
            &self.anchor,
            &self.nonce,
            &self.publisher,
        );
        block_tree::verify(&self.block.sigil_root, &leaf, &self.block_proof)
            && self.block.verify_tip(&root.digest())
    }

    /// The accepted transition as a [`SigilRecord`] — the leaf preimage, for a
    /// caller that wants to chain it (what the account-chain PCD consumes).
    pub fn record(&self) -> SigilRecord {
        SigilRecord {
            nullifier: self.nullifier,
            commitment: self.commitment,
            anchor: self.anchor,
            nonce: self.nonce,
            publisher: self.publisher,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_candidate_stays_locatable_when_only_its_lookup_start_was_pruned() {
        use crate::testing::{bundle, sigil_anchored};

        let mut service = Vrpc::new(VrpcConfig {
            uniqueness_window: 2,
            max_anchor_age: 2,
            retention: 2,
        });
        let end = service.ledger().lock().unwrap().root();
        let candidate = sigil_anchored(1, end);
        assert_eq!(
            service
                .ingest_block(1, [bundle(&[sigil_anchored(2, end)])])
                .accepted,
            1
        );
        assert_eq!(service.ingest_block(2, [bundle(&[candidate])]).accepted, 1);
        let published = service.ledger().lock().unwrap().root();
        assert_eq!(
            service
                .ingest_block(3, [bundle(&[sigil_anchored(3, published)])])
                .accepted,
            1
        );

        let ledger = service.ledger().lock().unwrap();
        let start = InclusionStart::After(end);
        assert_eq!(start.ordinal(&ledger), Some(1));
        assert_eq!(ledger.first_retained_ordinal(), 2);
        assert!(!ledger.covers_sigil_history_from(1));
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
            let root = service.ledger().lock().unwrap().root();
            let outcome = service.ingest_block(height, [bundle(&[sigil_anchored(key, root)])]);
            assert_eq!(outcome.accepted, 1);
            service.ledger().lock().unwrap().root()
        };
        let old = land(&mut service, 1, 5);
        for height in 2..5 {
            land(&mut service, height, u128::from(height) + 100);
        }
        let endpoint = land(&mut service, 5, 105);
        let nullifier = sigil_anchored(5, endpoint).nullifier();
        let inclusive =
            canonical_inclusion_from(service.ledger(), nullifier, InclusionStart::At(old))
                .expect("account lookup includes the account anchor's block");
        assert_eq!(inclusive.block.ordinal, 1);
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
        let deadline = land(&mut service, 8, 108);
        land(&mut service, 9, 5);
        let (recent, archive) = (
            recent_inclusion_from(service.ledger(), nullifier, InclusionStart::After(endpoint))
                .unwrap(),
            canonical_inclusion_from(service.ledger(), nullifier, InclusionStart::After(endpoint))
                .unwrap(),
        );
        assert_eq!(recent, archive);
        assert_eq!(archive.block.ordinal, 8);
        assert_eq!(archive.block.height, 9);
        let expiry = candidate_expiry(service.ledger(), nullifier, &endpoint).unwrap();
        assert_eq!(expiry.root, deadline);
        assert_eq!(expiry.range.tip_ordinal(), Some(7));
        assert!(expiry.verify(&nullifier, &endpoint, config.uniqueness_window));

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
        // History side (MMR, via the archive API) — same ledger, same ingest.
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
