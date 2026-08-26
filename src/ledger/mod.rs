//! The ledger: consumes DA blocks, validates sigils, and maintains the
//! consensus accumulator. A *full node* is a service that runs one of these.
//!
//! The one accumulator is the **history MMR** ([`WindowState`]): one leaf per
//! nullifier-bearing block, committing that block's height, its post-block
//! window SMT root, and the root of its per-block sigil tree
//! ([`history_leaf`]). It therefore transitively commits to every accepted
//! sigil *and* every historical window root, and [`StateRoot`] — what the
//! validator signs — is just its root. Every shape maintains it; ledgers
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
//! 1. parses the payload as a bundle of wire-encoded [`Sigil`]s
//!    (malformed payloads are rejected whole),
//! 2. checks the sigil signature,
//! 3. rejects nullifiers already seen within the window (double spends),
//!    including duplicates inside the same block,
//! 4. appends accepted nullifiers to the accumulators, and
//! 5. if the block contributed at least one nullifier, enters it into the
//!    window and expires the oldest window block beyond
//!    [`LedgerConfig::window_blocks`].
//!
//! The window counts nullifier-bearing blocks, not heights: blocks without
//! accepted nullifiers never occupy (or expire) a window slot, so DA heights
//! may gap freely — the scanner only reports blocks carrying publications —
//! and quiet periods never leave the window stale.

pub mod accumulator;
pub mod block_tree;
pub mod mmr;
pub mod sigil_log;
pub mod smt;
mod snapshots;
pub mod state;
mod store;

use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use secp256k1::{Keypair, Message, SECP256K1, SecretKey, XOnlyPublicKey, schnorr};
use serde::{Deserialize, Serialize};

use crate::claim::sigil::{Bundle, decode_bundle};
use crate::hash::Digest;
use crate::ledger::accumulator::{Accumulator, InclusionAccumulator, NonInclusionAccumulator};
use crate::ledger::block_tree::BlockTreeProof;
use crate::ledger::mmr::{MmrAccumulator, MmrConsistencyProof, MmrInclusionProof};
use crate::ledger::sigil_log::SigilRecord;
use crate::ledger::smt::{CompiledNonInclusionProof, SmtAccumulator, key_of};
use crate::ledger::snapshots::{ProofContext, SnapshotCache, SnapshotStore, prove_range};
use crate::resource::id::PublicKey;

pub use crate::ledger::state::{Archival, Pruned, SigilCheckpoint, SigilStore, WindowState};

/// The uniqueness window `B`, in nullifier-bearing blocks. A consensus rule:
/// every service on a network runs this value, and a config `window` overrides
/// it only to stand up a separate network (tests, devnets).
pub const WINDOW_BLOCKS: u32 = 8;

#[derive(Debug, Clone, Copy)]
pub struct LedgerConfig {
    /// The *consensus* uniqueness window `B`: nullifiers must be unique among
    /// the last `window_blocks` DA blocks that contributed at least one
    /// accepted nullifier. Blocks without accepted nullifiers do not occupy a
    /// window slot. Every node runs the same `B` — the SMT always expires
    /// after `B` blocks, so all nodes agree on the SMT root.
    ///
    /// Whether the ledger keeps sigil records is chosen at the type level by
    /// its [`SigilStore`] parameter; the accumulators this value governs are
    /// maintained by every shape.
    pub window_blocks: u32,
    /// How many nullifier-bearing block entries to *retain* (`>= B`).
    /// Retention does not affect consensus: entries past `B` are already
    /// expired from the SMT, but keeping them lets the node rebuild the
    /// window SMT as of a recent historical block and serve non-inclusion
    /// proofs against historical roots (what a vRPC does over `B'`).
    pub retention_blocks: u32,
    /// Whether a disk-backed ledger persists grid window snapshots (see
    /// [`SnapshotStore`]) — an *archive* capability: the store grows without
    /// bound and lets grid tiles be served over any gap. `false` (the
    /// default) keeps a vRPC's serving reach bounded by `retention_blocks`
    /// and its disk footprint bounded by the window sidecar.
    pub persist_snapshots: bool,
}

impl LedgerConfig {
    /// A consensus-only config: retain exactly the window.
    ///
    /// # Panics
    /// If `window_blocks == 0` (a degenerate window; the SMT/expiry and range
    /// arithmetic assume `B >= 1`).
    pub const fn new(window_blocks: u32) -> Self {
        assert!(window_blocks >= 1, "consensus window B must be >= 1");
        Self {
            window_blocks,
            retention_blocks: window_blocks,
            persist_snapshots: false,
        }
    }

    /// Retain `retention_blocks` (clamped to at least the window) of history
    /// beyond consensus, for serving historical non-inclusion proofs.
    ///
    /// # Panics
    /// If `window_blocks == 0` (see [`LedgerConfig::new`]).
    pub fn with_retention(window_blocks: u32, retention_blocks: u32) -> Self {
        assert!(window_blocks >= 1, "consensus window B must be >= 1");
        Self {
            window_blocks,
            retention_blocks: retention_blocks.max(window_blocks),
            persist_snapshots: false,
        }
    }

    /// Retain *all* history (an archive: every history checkpoint and
    /// window entry is kept, so non-inclusion is provable over any gap), and —
    /// when disk-backed — persist grid window snapshots so historical/range
    /// tiles are served without O(B) rebuilds. The window deque grows without
    /// bound — demo-grade; a production archive would page it to disk.
    pub fn unbounded_retention(window_blocks: u32) -> Self {
        Self {
            persist_snapshots: true,
            ..Self::with_retention(window_blocks, u32::MAX)
        }
    }
}

/// A moment in ledger history: the number of history-MMR leaves (one per
/// nullifier-bearing block) that existed at that moment. Serializes as the bare
/// count.
///
/// The coordinate lifetime-uniqueness ranges are anchored in; tile coverage is
/// checked in 0-based ordinals, which [`Self::tip_ordinal`] converts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HistoryPoint(u64);

impl HistoryPoint {
    /// The empty ledger: zero leaves.
    pub const GENESIS: Self = Self(0);

    /// The point at which the history MMR had `leaves` leaves.
    pub const fn at_leaf_count(leaves: u64) -> Self {
        Self(leaves)
    }

    /// The number of history leaves at this point.
    pub const fn leaf_count(self) -> u64 {
        self.0
    }

    /// The 0-based ordinal of the newest leaf at this point; `None` at
    /// [`Self::GENESIS`].
    pub const fn tip_ordinal(self) -> Option<u64> {
        self.0.checked_sub(1)
    }
}

impl std::fmt::Display for HistoryPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Commitment to a node's ledger state: the root of the history MMR, whose
/// leaves commit each nullifier-bearing block's height, window SMT root, and
/// sigil-tree root ([`history_leaf`]). Every node shape maintains the same MMR
/// and signs an identical `StateRoot` over the same history. Append-only, so
/// any older root is provably an ancestor via an MMR consistency proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateRoot(pub Digest);

impl StateRoot {
    /// The root of an empty ledger — the empty MMR's
    /// [`ZERO_DIGEST`](crate::hash::ZERO_DIGEST). Byte-identical to what a
    /// freshly started node signs before it ingests anything.
    pub fn empty() -> Self {
        Self(crate::hash::ZERO_DIGEST)
    }

    /// The 32-byte root digest — e.g. a sigil's anchor (see
    /// [`crate::claim::sigil::Sigil::anchor`]) or the accumulator an account
    /// ID binds.
    pub fn digest(&self) -> Digest {
        self.0
    }

    /// The BIP340 message a validator signs to attest this root.
    pub fn signing_message(&self) -> Message {
        Message::from_digest(self.0)
    }
}

/// A validator's key for attesting [`StateRoot`]s (the permissioned iteration:
/// the validator signs each root it publishes; the permissionless direction
/// replaces the signature with a chain-state proof).
#[derive(Clone)]
pub struct ValidatorKey(Keypair);

impl ValidatorKey {
    pub fn new(secret: SecretKey) -> Self {
        Self(Keypair::from_secret_key(SECP256K1, &secret))
    }

    /// The validator's x-only public key — the identity a client pins a
    /// [`SignedRoot`] against.
    pub fn public(&self) -> XOnlyPublicKey {
        XOnlyPublicKey::from_keypair(&self.0).0
    }

    /// Sign `root`, producing a [`SignedRoot`] a client can trust out-of-band.
    pub fn sign(&self, root: StateRoot) -> SignedRoot {
        SignedRoot {
            root,
            validator: self.public(),
            signature: SECP256K1.sign_schnorr_no_aux_rand(&root.signing_message(), &self.0),
        }
    }
}

/// A [`StateRoot`] with the validator's BIP340 Schnorr signature over it, so a
/// client can trust a root fetched from an untrusted RPC by checking the
/// signature against the validator's known public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRoot {
    pub root: StateRoot,
    pub validator: XOnlyPublicKey,
    pub signature: schnorr::Signature,
}

impl SignedRoot {
    /// Whether `signature` is a valid attestation of `root` by `validator`.
    /// The caller must *additionally* check `validator` is the validator it
    /// expects — a valid signature by an unknown key proves nothing.
    pub fn verify(&self) -> bool {
        SECP256K1
            .verify_schnorr(
                &self.signature,
                &self.root.signing_message(),
                &self.validator,
            )
            .is_ok()
    }

    /// The attested [`StateRoot`], but only if this root is signed by *exactly*
    /// `expected_validator` and the signature verifies — the validator-pinning
    /// check every self-verifying response shares (a valid signature by any
    /// other key proves nothing). `None` otherwise.
    pub fn checked_root(&self, expected_validator: &XOnlyPublicKey) -> Option<StateRoot> {
        (self.validator == *expected_validator && self.verify()).then_some(self.root)
    }
}

/// Per-block ingestion summary.
#[derive(Debug)]
pub struct BlockOutcome {
    pub height: u32,
    /// Sigils accepted and appended to the accumulators.
    pub accepted: usize,
    /// Sigils rejected (bad signature, double spend) plus malformed or
    /// unverifiable-bundle payloads (counted once each).
    pub rejected: usize,
    /// The distinct publishers whose bundles contributed an accepted sigil, in
    /// first-seen order — cryptographically attributed, since every bundle's
    /// signature was checked under the key it names.
    pub publishers: Vec<PublicKey>,
    pub root: StateRoot,
}

/// The history MMR leaf for one nullifier-bearing block:
///
/// ```text
/// leaf = H(height_le ‖ smt_root ‖ sigil_root)   // 4 + 32 + 32 = 68 bytes
/// ```
///
/// `height` names the block, `smt_root` is the window SMT after it (what
/// historical non-inclusion verifies against), and `sigil_root` is the root of
/// the block's sigil tree ([`block_tree`]) — so the one leaf commits both the
/// block's window state and every sigil it accepted. **This preimage and its
/// ordering are consensus format.**
///
/// `height` is the block's own (nullifier-bearing) height: blocks without
/// accepted sigils leave no leaf, so it can lag the last ingested DA height.
pub fn history_leaf(height: u32, smt_root: &Digest, sigil_root: &Digest) -> Digest {
    let mut preimage = [0u8; 68];
    preimage[..4].copy_from_slice(&height.to_le_bytes());
    preimage[4..36].copy_from_slice(smt_root);
    preimage[36..].copy_from_slice(sigil_root);
    crate::hash::hash_bytes(&preimage)
}

/// One nullifier-bearing block's history leaf, opened for a verifier: the
/// leaf's preimage plus the MMR path binding it at `ordinal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockCommitment {
    /// The block's DA height.
    pub height: u32,
    /// The block's 0-based leaf index in the history MMR — its position among
    /// all nullifier-bearing blocks, bound by `history_proof` (see
    /// [`MmrAccumulator::verify_inclusion_at`]).
    pub ordinal: u64,
    /// The window SMT root after this block (post-apply, post-expiry).
    pub smt_root: Digest,
    /// The root of the block's sigil tree ([`block_tree`]).
    pub sigil_root: Digest,
    /// Inclusion of the history leaf at `ordinal`.
    pub history_proof: MmrInclusionProof,
}

impl BlockCommitment {
    /// The history leaf this opens.
    pub fn leaf(&self) -> Digest {
        history_leaf(self.height, &self.smt_root, &self.sigil_root)
    }

    /// Verify the leaf sits at `ordinal` under the signed `history_root`.
    pub fn verify(&self, history_root: &Digest) -> bool {
        MmrAccumulator::verify_inclusion_at(
            history_root,
            &self.leaf(),
            self.ordinal,
            &self.history_proof,
        )
    }

    /// Verify, additionally requiring this block to be the **newest** history
    /// leaf under `history_root` — what binds a current-window statement to
    /// the signed root's present, so a stale snapshot cannot pose as current.
    pub fn verify_tip(&self, history_root: &Digest) -> bool {
        MmrAccumulator::verify_tip_inclusion(
            history_root,
            &self.leaf(),
            self.ordinal,
            &self.history_proof,
        )
    }
}

/// Parse a DA payload as a publisher-signed [`Bundle`]. A payload is rejected
/// **whole** — as one unit, exactly like an undecodable one — if it is
/// malformed (bad encoding, trailing bytes), carries no sigils, or its
/// signature does not verify under the publisher key it names.
///
/// Note the signature is checked against the *embedded* key, with no allowlist:
/// the DA layer is open, so consensus cannot stop foreign publications. What
/// this buys is that every accepted sigil has a cryptographically attributable
/// submitter — see [`Bundle`].
fn parse_bundle(data: &[u8]) -> Option<Bundle> {
    let bundle = decode_bundle(data)?;
    (!bundle.sigils.is_empty() && bundle.verify()).then_some(bundle)
}

/// The scan cursor: the last DA block a node ingested, for resume and reorg
/// detection on restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub height: u32,
    pub block_hash: [u8; 32],
}

/// Basename of the bincode sidecar holding a node's window + cursor. The MMR
/// lives in its own files (see [`MmrAccumulator::open`]).
const SIDECAR_FILE: &str = "state.bin";

/// The sidecar's on-disk format version. [`Sidecar::load`] refuses any other
/// value, so a data directory written by an incompatible version fails with a
/// clear error instead of a decode artifact.
const SIDECAR_FORMAT: u32 = 4;

/// One retained nullifier-bearing block.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct BlockEntry {
    height: u32,
    /// The block's sigil-tree root (a [`history_leaf`] component).
    sigil_root: Digest,
    /// The post-block window SMT root (the other [`history_leaf`] component),
    /// so a retained block can open its history leaf when served.
    smt_root: Digest,
    /// The block's accepted sigils, in tree-leaf order. Retention of the full
    /// records is what lets any shape serve inclusion proofs within `B'`.
    records: Vec<SigilRecord>,
}

impl BlockEntry {
    /// The nullifiers the block contributed to the window.
    fn nullifiers(&self) -> Vec<Digest> {
        self.records.iter().map(|record| record.nullifier).collect()
    }
}

/// On-disk snapshot of the non-MMR state: the sliding window (from which the
/// SMT is rebuilt) and the scan cursor.
#[derive(Serialize, Deserialize)]
struct Sidecar {
    /// Always [`SIDECAR_FORMAT`]; first field so version checking never
    /// depends on the rest of the layout.
    format: u32,
    window: VecDeque<BlockEntry>,
    last_height: Option<u32>,
    last_block_hash: Option<[u8; 32]>,
    /// The sigil store's crash-consistency checkpoint (see
    /// [`SigilCheckpoint`]). Living in the sidecar keeps it atomic with the
    /// cursor: a crash between an append and a checkpoint reopens at the old
    /// log state *and* the old cursor, so re-ingesting the block cannot
    /// double-append. `None` only in a freshly defaulted (never saved) sidecar.
    sigils: Option<SigilCheckpoint>,
    /// Same crash-consistency checkpoint for the history MMR.
    history_counts: Option<(u64, u64)>,
    /// The consensus window `B` this checkpoint was written under. The window
    /// deque and the recorded history leaves are only meaningful for that `B`;
    /// reopening with a different one would silently rebuild an SMT root that
    /// diverges from consensus, so [`Ledger::open`] rejects a mismatch.
    /// `None` only in a freshly defaulted (never saved) sidecar.
    window_blocks: Option<u32>,
}

impl Default for Sidecar {
    fn default() -> Self {
        Self {
            format: SIDECAR_FORMAT,
            window: VecDeque::new(),
            last_height: None,
            last_block_hash: None,
            sigils: None,
            history_counts: None,
            window_blocks: None,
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
        let sidecar: Self = bincode::serde::decode_from_slice(&bytes, bincode::config::standard())
            .map(|(sidecar, _)| sidecar)
            .map_err(|_| incompatible())?;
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
        std::fs::rename(&tmp, dir.join(SIDECAR_FILE))
    }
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
    /// The accumulators every shape maintains.
    window: WindowState,
    /// The sigil records, in whichever shape this node keeps.
    sigils: I,
    /// Retained nullifier-bearing blocks, oldest first. An entry is expired
    /// *from the SMT* once it slides past the consensus window
    /// (`config.window_blocks`) but stays retained here up to
    /// `config.retention_blocks` entries, for rebuilding historical windows.
    blocks: VecDeque<BlockEntry>,
    /// How many front entries of `blocks` are already expired from the SMT
    /// (they are retention-only history).
    expired_prefix: usize,

    last_height: Option<u32>,
    /// Hash of the block at `last_height`, for reorg detection on resume.
    last_block_hash: Option<[u8; 32]>,
    /// Data directory for persistence; `None` for an in-memory node.
    dir: Option<PathBuf>,
    /// Materialized historical window SMTs for historical/range proofs (see
    /// [`SnapshotCache`]). Interior mutability because the query surface takes
    /// `&self`; the ledger itself is shared behind [`SharedLedger`]'s mutex,
    /// so this inner lock is uncontended.
    snapshots: std::sync::Mutex<SnapshotCache>,
    /// Write-once grid snapshot files (see [`SnapshotStore`]); `None` for an
    /// in-memory node.
    snapshot_store: Option<SnapshotStore>,
}

impl<I: SigilStore> Ledger<I> {
    pub fn new(config: LedgerConfig) -> Self {
        assert!(
            config.retention_blocks >= config.window_blocks,
            "retention must cover at least the consensus window"
        );
        Self {
            config,
            window: WindowState::default(),
            sigils: I::default(),
            blocks: VecDeque::new(),
            expired_prefix: 0,
            last_height: None,
            last_block_hash: None,
            dir: None,
            snapshots: std::sync::Mutex::default(),
            snapshot_store: None,
        }
    }

    /// Open a disk-backed node under `dir`, reloading persisted state (the
    /// archival MMR from its own files, plus the window and cursor from the
    /// sidecar) and rebuilding the sliding window. Later [`Ledger::commit_block`]
    /// calls checkpoint back to `dir`. Reused by any service that owns a full
    /// node (the publisher today, a standalone full-node binary later).
    pub fn open(config: LedgerConfig, dir: PathBuf) -> io::Result<Self> {
        assert!(
            config.retention_blocks >= config.window_blocks,
            "retention must cover at least the consensus window"
        );
        let mut sidecar = Sidecar::load(&dir)?;
        if let Some(saved) = sidecar.window_blocks
            && saved != config.window_blocks
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ledger at {} was checkpointed with window_blocks={saved} but is being \
                     reopened with window_blocks={}; changing the consensus window B across a \
                     restart would silently diverge the rebuilt SMT root from consensus",
                    dir.display(),
                    config.window_blocks,
                ),
            ));
        }
        let mut window = WindowState::open(&dir)?;
        let mut sigils = I::open(&dir)?;
        // Crash-consistency: roll the accumulators back to the last checkpoint
        // so an append that outran its cursor is discarded before we resume
        // (the same block is then re-ingested cleanly). A missing checkpoint
        // means none has been written yet — including a crash during the very
        // first commit_block, which can leave files fsync'd but no sidecar — so
        // reset to empty rather than trusting on-disk files, which would
        // otherwise be re-ingested and double-appended.
        let (history_leaves, history_nodes) = sidecar.history_counts.unwrap_or((0, 0));
        window.truncate_history(history_leaves, history_nodes);
        sigils.restore(sidecar.sigils.take(), history_leaves)?;
        // Only the last `window_blocks` retained entries are live in the SMT;
        // older retained entries are history for rebuilding past windows.
        let expired_prefix = sidecar
            .window
            .len()
            .saturating_sub(config.window_blocks as usize);
        let window_nullifiers: Vec<Digest> = sidecar
            .window
            .iter()
            .skip(expired_prefix)
            .flat_map(|entry| entry.records.iter().map(|record| record.nullifier))
            .collect();
        window.apply(&window_nullifiers);
        Ok(Self {
            config,
            window,
            sigils,
            blocks: sidecar.window,
            expired_prefix,
            last_height: sidecar.last_height,
            last_block_hash: sidecar.last_block_hash,
            snapshot_store: config
                .persist_snapshots
                .then(|| SnapshotStore::open(&dir))
                .transpose()?,
            dir: Some(dir),
            snapshots: std::sync::Mutex::default(),
        })
    }

    /// The last ingested block as a resume cursor (height + block hash), or
    /// `None` if no block has been committed with its hash yet. Only
    /// [`Ledger::commit_block`] records the hash; a bare [`Ledger::ingest_block`]
    /// (the in-memory test path) leaves no cursor rather than fabricating a
    /// zero hash that reorg detection would take for a real one.
    pub fn cursor(&self) -> Option<Cursor> {
        Some(Cursor {
            height: self.last_height?,
            block_hash: self.last_block_hash?,
        })
    }

    /// Ingest a block and, for a disk-backed node, record its hash and
    /// checkpoint to disk. This is the persistence-aware entry point services
    /// should drive; [`Ledger::ingest_block`] is the pure in-memory core.
    pub fn commit_block(
        &mut self,
        height: u32,
        block_hash: [u8; 32],
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> io::Result<BlockOutcome> {
        let outcome = self.ingest_block(height, payloads);
        self.persist_grid_snapshot()?;
        self.last_block_hash = Some(block_hash);
        self.checkpoint()?;
        Ok(outcome)
    }

    /// Persist the newest window snapshot if it sits on the tile grid (see
    /// [`SnapshotStore`]): at commit time the live SMT *is* the snapshot at
    /// the just-recorded tip ordinal, so saving costs serialization only.
    /// Write-once — re-commits after crash recovery skip existing files. A
    /// no-op for in-memory nodes.
    fn persist_grid_snapshot(&self) -> io::Result<()> {
        let Some(store) = &self.snapshot_store else {
            return Ok(());
        };
        let (leaves, _) = self.window.history_counts();
        // `leaves` history leaves means tip ordinal `leaves - 1`; on-grid ⇔
        // `(leaves - 1) ≡ B-1 (mod B)` ⇔ `leaves % B == 0`.
        if leaves == 0 || leaves % self.config.window_blocks as u64 != 0 {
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

    /// Persist the retained blocks + cursor + sigil checkpoint sidecar (a
    /// no-op for an in-memory node); the history MMR persists itself as it
    /// appends.
    pub fn checkpoint(&self) -> io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        Sidecar {
            format: SIDECAR_FORMAT,
            window: self.blocks.clone(),
            last_height: self.last_height,
            last_block_hash: self.last_block_hash,
            sigils: Some(self.sigils.checkpoint()),
            history_counts: Some(self.window.history_counts()),
            window_blocks: Some(self.config.window_blocks),
        }
        .save(dir)
    }

    pub fn config(&self) -> &LedgerConfig {
        &self.config
    }

    /// The accumulators (window SMT + history MMR), which every shape has.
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

    pub fn last_height(&self) -> Option<u32> {
        self.last_height
    }

    /// Validate and ingest one DA block's publications.
    ///
    /// `payloads` are the recovered annex payloads of the block (e.g.
    /// `Publication::data` from the Mutinynet scanner), each a bundle of
    /// wire-encoded sigils.
    ///
    /// Heights may arrive with gaps (the scanner skips blocks carrying no
    /// publications). Only blocks that contribute at least one accepted
    /// nullifier occupy a slot in the uniqueness window; see
    /// [`LedgerConfig::window_blocks`].
    ///
    /// # Panics
    ///
    /// Panics if `height` does not increase monotonically.
    pub fn ingest_block(
        &mut self,
        height: u32,
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> BlockOutcome {
        assert!(
            self.last_height.is_none_or(|last| height > last),
            "DA blocks must be ingested in increasing height order"
        );

        let mut accepted: Vec<SigilRecord> = Vec::new();
        let mut nullifiers: Vec<Digest> = Vec::new();
        let mut publishers: Vec<PublicKey> = Vec::new();
        let mut rejected = 0usize;
        for payload in payloads {
            // An unsigned, mis-signed, or malformed bundle is rejected whole —
            // its sigils are never attributable, so none of them are accepted.
            let Some(bundle) = parse_bundle(payload.as_ref()) else {
                rejected += 1;
                continue;
            };
            for sigil in &bundle.sigils {
                let nullifier = sigil.nullifier();
                // The all-zero nullifier is reserved for absent accumulator
                // leaves and can never be spent.
                let valid = nullifier != [0u8; 32]
                    && sigil.verify(&sigil.sig)
                    && !self.window.is_spent(&nullifier)
                    && !nullifiers.contains(&nullifier);
                if valid {
                    nullifiers.push(nullifier);
                    accepted.push(SigilRecord::of(sigil, bundle.publisher));
                    if !publishers.contains(&bundle.publisher) {
                        publishers.push(bundle.publisher);
                    }
                } else {
                    rejected += 1;
                }
            }
        }

        self.window.apply(&nullifiers);
        let accepted_count = accepted.len();
        // Only blocks that contributed a nullifier occupy a window slot, so
        // empty or fully rejected blocks never advance the window. Expiry
        // runs after the push: the window at check time was the previous
        // `window_blocks` nullifier-bearing blocks.
        if !nullifiers.is_empty() {
            // The block's sigil tree: one leaf per accepted sigil, in order.
            let leaves: Vec<Digest> = accepted.iter().map(SigilRecord::inclusion_leaf).collect();
            let sigil_root = block_tree::root(&leaves);
            self.blocks.push_back(BlockEntry {
                height,
                sigil_root,
                // Final only after expiry below; patched before the leaf is
                // recorded.
                smt_root: crate::hash::ZERO_DIGEST,
                records: accepted.clone(),
            });
            // Consensus expiry: entries sliding past B leave the SMT (but stay
            // retained in the deque, marked by `expired_prefix`).
            while self.blocks.len() - self.expired_prefix > self.config.window_blocks as usize {
                let expired = self.blocks[self.expired_prefix].nullifiers();
                self.window.expire(&expired);
                self.expired_prefix += 1;
            }
            // Retention: drop history-only entries beyond `retention_blocks`.
            while self.blocks.len() > self.config.retention_blocks as usize {
                self.blocks.pop_front().expect("blocks is non-empty");
                self.expired_prefix -= 1;
            }
            // The post-expiry SMT root: the block's history-leaf snapshot.
            let smt_root = self.window.smt().get_root();
            self.blocks.back_mut().expect("just pushed").smt_root = smt_root;
            self.window.record_history(height, &sigil_root);
            self.sigils.append_block(height, &smt_root, &accepted);
        }
        self.last_height = Some(height);

        BlockOutcome {
            height,
            accepted: accepted_count,
            rejected,
            publishers,
            root: self.root(),
        }
    }
}

/// A historical non-inclusion proof: `nullifier` was absent from the
/// consensus window *as of* the nullifier-bearing block in `block`. The
/// snapshot's SMT root is authenticated by the block's history leaf, whose MMR
/// root the validator signs as the current [`StateRoot`] — so old proofs
/// verify against the *current* signed root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoricalNonInclusion {
    /// The window snapshot, authenticated against the history MMR.
    /// [`RangeNonInclusion`] uses its `ordinal` to check that a range's tiles
    /// overlap with no gap.
    pub block: BlockCommitment,
    /// Non-inclusion of the nullifier against `block.smt_root`.
    pub smt_proof: CompiledNonInclusionProof,
}

impl HistoricalNonInclusion {
    /// Verify against the (signed) current `history_root`: the snapshot root
    /// is genuine for its height at its ordinal, and the nullifier is absent
    /// from it.
    pub fn verify(&self, history_root: &Digest, nullifier: &Digest) -> bool {
        self.block.verify(history_root) && self.verify_smt(nullifier)
    }

    /// As [`Self::verify`], but the snapshot must be the **newest** history
    /// leaf — the current-window statement "unspent *now*". Without the tip
    /// bind, a snapshot from before a recent spend would pass as current.
    pub fn verify_tip(&self, history_root: &Digest, nullifier: &Digest) -> bool {
        self.block.verify_tip(history_root) && self.verify_smt(nullifier)
    }

    fn verify_smt(&self, nullifier: &Digest) -> bool {
        SmtAccumulator::verify_compiled_non_inclusion(
            &self.block.smt_root,
            &key_of(nullifier),
            &self.smt_proof,
        )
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
/// # Coordinates
///
/// Endpoints are [`HistoryPoint`]s; a tile's
/// [`ordinal`](HistoricalNonInclusion::ordinal) is a 0-based leaf index. Ranges
/// are requested in points and checked in ordinals, with
/// [`HistoryPoint::tip_ordinal`] the one conversion between them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeNonInclusion {
    /// The account's anchor point; its [`tip_ordinal`](HistoryPoint::tip_ordinal)
    /// is the first ordinal the range must cover. A from-birth range anchors
    /// at leaf count 1.
    pub anchor: HistoryPoint,
    /// The tip point the range reaches; its ordinal is the last one the range
    /// must cover.
    pub tip: HistoryPoint,
    /// The window tiles, oldest first.
    pub tiles: Vec<HistoricalNonInclusion>,
}

impl RangeNonInclusion {
    /// Verify the tiles prove `nullifier` absent across the whole ordinal range
    /// `[anchor.tip_ordinal(), tip.tip_ordinal()]`, against the signed current
    /// `history_root`, for consensus window `window_blocks` (`B`). In order: a
    /// non-empty range and tile list; every tile verifies against `history_root`
    /// for `nullifier`; the first tile's window reaches back to the anchor;
    /// consecutive tiles advance by at most `B` (overlap — no block skipped);
    /// and the last tile's window reaches the tip.
    ///
    /// # Precondition (soundness)
    ///
    /// `window_blocks` **must be the protocol's `B`**, held by the caller as a
    /// consensus rule rather than taken from wire data: an SMT root does not
    /// reveal how many blocks it aggregated, so a `B` larger than consensus
    /// accepts a gapped range. A smaller one only over-rejects.
    pub fn verify(&self, history_root: &Digest, nullifier: &Digest, window_blocks: u32) -> bool {
        // A genesis endpoint has no ordinal to cover: an empty range.
        let (Some(anchor), Some(tip)) = (self.anchor.tip_ordinal(), self.tip.tip_ordinal()) else {
            return false;
        };
        if anchor > tip || self.tiles.is_empty() {
            return false;
        }
        let b = window_blocks as u64;
        let mut prev: Option<u64> = None;
        for tile in &self.tiles {
            if !tile.verify(history_root, nullifier) {
                return false;
            }
            let o = tile.block.ordinal;
            // `anchor`, `tip`, and every `ordinal` are attacker-controlled wire
            // fields; `saturating_add` keeps the bounds honest without
            // overflowing on adversarial values (which would panic under
            // overflow-checks and merely wrap otherwise).
            match prev {
                // First tile must cover the anchor: anchor ∈ [o-B+1, o].
                None => {
                    if o < anchor || o >= anchor.saturating_add(b) {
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
        // Coverage runs contiguously from the anchor, so reaching the tip
        // ordinal is enough to have covered the whole range.
        prev.is_some_and(|last| last >= tip)
    }
}

/// Full-history sigil queries, available only on a ledger that keeps the
/// records behind the history leaves ([`Archival`]). A pruned ([`Pruned`])
/// ledger has no such method — that is a compile error, not a runtime `None`.
impl Ledger<Archival> {
    /// Locate the sigil that spent `nullifier` anywhere in the full history
    /// and prove its inclusion, or `None` if it was never accepted.
    ///
    /// Returns the record (the block-tree leaf's preimage: nullifier,
    /// account-state commitment, signature, publisher — see
    /// [`inclusion_leaf`](crate::claim::sigil::inclusion_leaf)), the path to
    /// its block's sigil root, and the [`BlockCommitment`] binding that root
    /// at the block's history ordinal — so the proof attests *which
    /// transition* landed, *who submitted it*, and *in which block*.
    pub fn prove_nullifier_inclusion(
        &self,
        nullifier: &Digest,
    ) -> Option<(SigilRecord, BlockTreeProof, BlockCommitment)> {
        let log = self.sigils.log();
        let (ordinal, index, record) = log.find(nullifier)?;
        let (height, smt_root) = log.block_meta(ordinal)?;
        let leaves: Vec<Digest> = log
            .block_records(ordinal)?
            .iter()
            .map(SigilRecord::inclusion_leaf)
            .collect();
        let block_proof = block_tree::prove(&leaves, index as usize)?;
        let block = BlockCommitment {
            height,
            ordinal,
            smt_root,
            sigil_root: block_tree::root(&leaves),
            history_proof: self.window.history().get_inclusion_proof(&ordinal)?,
        };
        debug_assert_eq!(
            self.window.history().retrieve(&ordinal),
            Some(block.leaf()),
            "the sigil log's block must open the history leaf at its ordinal"
        );
        Some((record, block_proof, block))
    }
}

/// Window queries, available on *every* ledger shape: the SMT answers the
/// window queries, the history MMR the historical/range ones, and both are
/// maintained regardless of whether a node keeps sigil records.
impl<I: SigilStore> Ledger<I> {
    /// The newest block's [`BlockCommitment`] — the live SMT *is* its window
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
    /// [`HistoricalNonInclusion::verify_tip`]). `None` on a ledger with no
    /// history — there is no leaf to anchor to, and nothing is spent, which
    /// the signed empty [`StateRoot`] itself attests.
    pub fn tip_non_inclusion(&self, nullifier: &Digest) -> Option<HistoricalNonInclusion> {
        let key = key_of(nullifier);
        Some(HistoricalNonInclusion {
            block: self.tip_block_commitment()?,
            smt_proof: self
                .window
                .smt()
                .get_non_inclusion_proof(&key)
                .compile(&key),
        })
    }

    /// Locate the sigil that spent `nullifier` within the retained blocks
    /// (`B'` reach) and prove its inclusion: the record, its path in the
    /// block's sigil tree, and the block's commitment at its history ordinal.
    /// Newest occurrence first (a nullifier can recur once out of the
    /// uniqueness window). `None` if no retained block accepted it — the
    /// caller falls back to an archive.
    ///
    /// Every shape serves this: the retained blocks carry their records, so
    /// recent inclusion needs no sigil log.
    pub fn recent_nullifier_inclusion(
        &self,
        nullifier: &Digest,
    ) -> Option<(SigilRecord, BlockTreeProof, BlockCommitment)> {
        let deque_start = self.history_leaf_count() - self.blocks.len() as u64;
        for (idx, entry) in self.blocks.iter().enumerate().rev() {
            let Some(position) = entry
                .records
                .iter()
                .position(|record| &record.nullifier == nullifier)
            else {
                continue;
            };
            let leaves: Vec<Digest> = entry
                .records
                .iter()
                .map(SigilRecord::inclusion_leaf)
                .collect();
            let ordinal = deque_start + idx as u64;
            return Some((
                entry.records[position],
                block_tree::prove(&leaves, position)?,
                BlockCommitment {
                    height: entry.height,
                    ordinal,
                    smt_root: entry.smt_root,
                    sigil_root: entry.sigil_root,
                    history_proof: self.window.history().get_inclusion_proof(&ordinal)?,
                },
            ));
        }
        None
    }

    /// A [`RangeNonInclusion`] for `nullifier` over the history range
    /// `[from, to]` — the lifetime-uniqueness proof, tiled from window
    /// snapshots one `B`-block hop at a time. `None` if the range is
    /// empty/out of range, or an older hop has been pruned beyond retention
    /// (the caller falls back to an archive).
    pub fn range_non_inclusion(
        &self,
        nullifier: &Digest,
        from: HistoryPoint,
        to: HistoryPoint,
    ) -> Option<RangeNonInclusion> {
        prove_range(
            &self.proof_context(),
            &mut self.snapshots.lock().unwrap(),
            nullifier,
            from,
            to,
        )
    }

    /// The number of leaves in the history MMR — one per nullifier-bearing
    /// block ever ingested. Identifies the signed [`StateRoot`]'s position in
    /// the append-only log, so a client can request a consistency proof from
    /// its anchored count to this one.
    pub fn history_leaf_count(&self) -> u64 {
        self.window.history().leaf_count()
    }

    /// An append-only consistency proof for the history MMR from
    /// `from_leaves` to `to_leaves` — that the signed root at `to_leaves` is a
    /// genuine extension of the client's anchored root at `from_leaves`. Lets
    /// a light client verify a new root is a real successor of one it already
    /// trusts, rather than a stale or forged root (see
    /// [`MmrAccumulator::verify_consistency`]).
    pub fn history_consistency_proof(
        &self,
        from_leaves: u64,
        to_leaves: u64,
    ) -> Option<MmrConsistencyProof> {
        self.window
            .history()
            .consistency_proof_between(from_leaves, to_leaves)
    }

    /// The prover inputs for [`prove_range`] and its tile serving.
    fn proof_context(&self) -> ProofContext<'_> {
        ProofContext {
            blocks: &self.blocks,
            history: self.window.history(),
            live_smt: self.window.smt(),
            store: self.snapshot_store.as_ref(),
            window_blocks: self.config.window_blocks,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::ZERO_DIGEST;
    use crate::ledger::snapshots::SNAPSHOT_CACHE_ENTRIES;
    use crate::testing::{bundle, sigil};

    /// Shorthand for [`HistoryPoint::at_leaf_count`].
    fn at(leaves: u64) -> HistoryPoint {
        HistoryPoint::at_leaf_count(leaves)
    }

    /// A signed DA payload carrying the fixture sigils for `indices`.
    fn block(indices: &[u128]) -> Vec<u8> {
        bundle(&indices.iter().map(|i| sigil(*i)).collect::<Vec<_>>())
    }

    fn archival_test_node(window_blocks: u32) -> Ledger<Archival> {
        Ledger::new(LedgerConfig::new(window_blocks))
    }

    /// The tip history leaf carries the *live* window SMT root: the leaf is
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
        // A single-sigil block's tree roots as its one leaf.
        let sigil_root = sigil(10).inclusion_leaf(&crate::testing::test_publisher().public());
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
        assert!(MmrAccumulator::verify_inclusion_at(
            &root.digest(),
            &leaf,
            ordinal,
            &proof
        ));
    }

    /// Blocks without accepted sigils advance `last_height` but not the
    /// history MMR, so the tip leaf's height is the last *nullifier-bearing*
    /// height — what a verifier must reconstruct the leaf with.
    #[test]
    fn tip_leaf_carries_the_bearing_height_not_the_last_height() {
        let mut node = archival_test_node(3);
        node.ingest_block(1, [block(&[1])]);
        node.ingest_block(2, Vec::<Vec<u8>>::new());
        assert_eq!(node.last_height(), Some(2));

        let tile = node.tip_non_inclusion(&sigil(9).nullifier()).unwrap();
        assert_eq!(tile.block.height, 1);
        assert!(tile.verify_tip(&node.root().digest(), &sigil(9).nullifier()));

        // Reconstructing the leaf with the last ingested height fails.
        let mut wrong = tile;
        wrong.block.height = 2;
        assert!(!wrong.verify_tip(&node.root().digest(), &sigil(9).nullifier()));
    }

    /// An empty ledger has no tip leaf to anchor a window statement to: the
    /// query is `None`, and the signed empty root is what attests "nothing is
    /// spent".
    #[test]
    fn an_empty_ledger_serves_no_tip_tile_and_signs_the_empty_root() {
        let node = archival_test_node(3);
        assert!(node.tip_non_inclusion(&sigil(1).nullifier()).is_none());
        assert!(
            node.recent_nullifier_inclusion(&sigil(1).nullifier())
                .is_none()
        );
        assert_eq!(node.root(), StateRoot::empty());
        assert_eq!(node.root().digest(), ZERO_DIGEST);
    }

    #[test]
    fn bundle_codec_round_trips() {
        let payload = block(&[7, 8]);
        let decoded = decode_bundle(&payload).expect("a signed bundle");
        assert_eq!(decoded.sigils, vec![sigil(7), sigil(8)]);
        assert!(decoded.verify());
        // Garbage bytes are not a valid bundle.
        assert_eq!(decode_bundle(&[0xde, 0xad]), None);
    }

    #[test]
    fn unverifiable_bundles_are_rejected_whole() {
        use crate::claim::sigil::encode_bundle;
        use crate::testing::{publisher_key, test_publisher};

        let mut node = archival_test_node(4);

        // A bundle whose sigils were swapped after signing: the signature no
        // longer covers them, so the *whole* payload is dropped — none of its
        // sigils are accepted, exactly like an undecodable one.
        let mut tampered = test_publisher().sign(vec![sigil(1), sigil(2)]);
        tampered.sigils[1] = sigil(3);
        let outcome = node.ingest_block(1, [encode_bundle(&tampered)]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));
        assert!(outcome.publishers.is_empty());

        // A bundle from an unknown publisher is accepted — there is no
        // allowlist; what matters is that the signature verifies under the key
        // it names, so the sigils are attributable.
        let foreign = publisher_key(0x42);
        let outcome = node.ingest_block(2, [encode_bundle(&foreign.sign(vec![sigil(1)]))]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));
        assert_eq!(outcome.publishers, vec![foreign.public()]);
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
                encode_bundle(&alice.sign(vec![sigil(1)])),
                encode_bundle(&bob.sign(vec![sigil(2), sigil(3)])),
            ],
        );
        assert_eq!(outcome.accepted, 3);
        assert_eq!(outcome.publishers, vec![alice.public(), bob.public()]);

        // The attribution is durable: the sigil log records it per sigil, and
        // the block-tree leaf commits to it.
        let (record, block_proof, block_commitment) = node
            .prove_nullifier_inclusion(&sigil(2).nullifier())
            .unwrap();
        assert_eq!(record.publisher, bob.public());
        assert!(block_commitment.verify(&node.root().digest()));
        assert!(block_tree::verify(
            &block_commitment.sigil_root,
            &record.inclusion_leaf(),
            &block_proof
        ));
        // ...and re-attributing it breaks the leaf.
        let mut relabelled = record;
        relabelled.publisher = alice.public();
        assert!(!block_tree::verify(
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

        // Two nullifier-bearing blocks push block 1 out of the window (B=2)…
        node.ingest_block(1001, [block(&[2])]);
        node.ingest_block(1002, [block(&[3])]);

        // …making its nullifier spendable again.
        let outcome = node.ingest_block(1003, [block(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));
    }

    #[test]
    fn duplicates_within_one_block_are_rejected() {
        let mut node = archival_test_node(2);
        let outcome = node.ingest_block(1, [block(&[5, 5])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 1));
    }

    #[test]
    fn ledger_serves_both_proofs() {
        let mut node = archival_test_node(2);
        node.ingest_block(1, [block(&[1, 2])]);
        let root = node.root();

        // Inclusion of the first accepted sigil: block-tree path to the sigil
        // root, then the block's history leaf at its ordinal. The tree leaf is
        // the sigil commitment, not the bare nullifier.
        let (record, block_proof, block_commitment) = node
            .prove_nullifier_inclusion(&sigil(1).nullifier())
            .expect("accepted sigil");
        assert_eq!(block_commitment.ordinal, 0);
        assert_eq!(block_commitment.height, 1);
        assert!(block_commitment.verify(&root.digest()));
        assert!(block_tree::verify(
            &block_commitment.sigil_root,
            &record.inclusion_leaf(),
            &block_proof
        ));
        assert!(!block_tree::verify(
            &block_commitment.sigil_root,
            &sigil(1).nullifier(),
            &block_proof
        ));
        // The ordinal is bound: the same commitment at another one fails.
        let mut moved = block_commitment;
        moved.ordinal = 1;
        assert!(!moved.verify(&root.digest()));

        // Non-inclusion of an unseen nullifier, anchored at the tip.
        let unseen = sigil(9).nullifier();
        let tile = node.tip_non_inclusion(&unseen).unwrap();
        assert!(tile.verify_tip(&root.digest(), &unseen));

        // A spent nullifier has no valid non-inclusion proof.
        let spent = sigil(1).nullifier();
        let tile = node.tip_non_inclusion(&spent).unwrap();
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
        let tile = node.tip_non_inclusion(&nullifier).unwrap();
        assert!(tile.verify_tip(&root.digest(), &nullifier));
        // The sigil log still holds the full history.
        assert_eq!(node.sigils().log().len(), 3);
        assert_eq!(node.sigils().log().blocks(), 3);
    }

    /// A ledger with unbounded retention (so every historical window is
    /// rebuildable), like an archive.
    fn archival_node(window_blocks: u32) -> Ledger<Archival> {
        Ledger::new(LedgerConfig::unbounded_retention(window_blocks))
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
        let leaves = node.history_leaf_count(); // 6
        let fresh = sigil(99).nullifier();

        let range = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();
        assert_eq!(
            range.tiles.len(),
            3,
            "six blocks at B=2 tile into three hops"
        );
        assert!(range.verify(&history_root, &fresh, 2));

        // An anchor within one window of the tip collapses to a single tile
        // (the active-client case — no tiling needed).
        let recent = node
            .range_non_inclusion(&fresh, at(leaves - 1), at(leaves))
            .unwrap();
        assert_eq!(recent.tiles.len(), 1);
        assert!(recent.verify(&history_root, &fresh, 2));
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
        let leaves = node.history_leaf_count(); // 7, tip ordinal 6
        let fresh = sigil(99).nullifier();

        let ordinals = |range: &RangeNonInclusion| {
            range
                .tiles
                .iter()
                .map(|t| t.block.ordinal)
                .collect::<Vec<_>>()
        };
        let from_first = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();
        assert_eq!(ordinals(&from_first), [1, 3, 5, 6]);
        assert!(from_first.verify(&history_root, &fresh, 2));

        // A different anchor within the same grid cell lands on identical
        // tiles.
        let from_second = node.range_non_inclusion(&fresh, at(2), at(leaves)).unwrap();
        assert_eq!(ordinals(&from_second), [1, 3, 5, 6]);
        assert!(from_second.verify(&history_root, &fresh, 2));

        // A later anchor drops leading grid tiles but keeps the shared rest.
        let from_third = node.range_non_inclusion(&fresh, at(3), at(leaves)).unwrap();
        assert_eq!(ordinals(&from_third), [3, 5, 6]);
        assert!(from_third.verify(&history_root, &fresh, 2));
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
        let leaves = node.history_leaf_count();
        let fresh = sigil(99).nullifier();

        let first = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();
        let second = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();
        assert_eq!(first, second);
        assert!(first.verify(&history_root, &fresh, 1));
    }

    /// An anchor the tip window covers is served by the tip tile alone, even
    /// when a grid ordinal sits between the anchor and the tip — no snapshot
    /// is materialized for a range a live proof already covers.
    #[test]
    fn range_within_the_tip_window_is_a_single_tip_tile() {
        // B = 3, ten blocks: ordinals 0..=9, grid {2, 5, 8}, tip 9.
        let mut node: Ledger<Archival> = Ledger::new(LedgerConfig::with_retention(3, 8));
        for i in 1..=10u128 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let fresh = sigil(99).nullifier();

        // Anchor ordinal 7 (leaf count 8): inside the tip window [7, 9], with
        // grid ordinal 8 in between.
        let range = node.range_non_inclusion(&fresh, at(8), at(10)).unwrap();
        assert_eq!(range.tiles.len(), 1);
        assert_eq!(range.tiles[0].block.ordinal, 9);
        assert!(range.verify(&node.root().digest(), &fresh, 3));

        // One block deeper (anchor ordinal 6) the tip no longer covers: the
        // grid tile appears again.
        let range = node.range_non_inclusion(&fresh, at(7), at(10)).unwrap();
        assert_eq!(range.tiles.len(), 2);
        assert_eq!(range.tiles[0].block.ordinal, 8);
        assert!(range.verify(&node.root().digest(), &fresh, 3));
    }

    /// The anchor is the range's start; the first tile is the grid snapshot
    /// covering it. B = 3, ten blocks, anchor ordinal 3: the tile sequence is
    /// grid ordinals 5, 8, then the tip — the first tile's window [3, 5]
    /// contains the anchor, and consecutive tiles sit exactly B apart.
    #[test]
    fn range_tiles_start_at_the_grid_ordinal_covering_the_anchor() {
        let mut node: Ledger<Archival> = Ledger::new(LedgerConfig::with_retention(3, 100));
        for i in 1..=10u128 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let fresh = sigil(99).nullifier();
        let range = node.range_non_inclusion(&fresh, at(4), at(10)).unwrap();
        let ordinals: Vec<u64> = range.tiles.iter().map(|t| t.block.ordinal).collect();
        assert_eq!(ordinals, vec![5, 8, 9]);
        assert!(range.verify(&node.root().digest(), &fresh, 3));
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
        let leaves = node.history_leaf_count();
        let spent = sigil(3).nullifier();

        let range = node.range_non_inclusion(&spent, at(1), at(leaves)).unwrap();
        assert!(!range.verify(&history_root, &spent, 2));
    }

    #[test]
    fn range_non_inclusion_rejects_a_gap_and_a_tampered_ordinal() {
        let mut node = archival_node(2);
        for i in 1..=6u128 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let history_root = node.root().digest();
        let leaves = node.history_leaf_count();
        let fresh = sigil(99).nullifier();

        // Dropping a middle tile leaves an uncovered stretch: the coverage
        // (overlap) check must reject it, even though the surviving tiles still
        // individually verify.
        let mut gapped = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();
        gapped.tiles.remove(1);
        assert!(!gapped.verify(&history_root, &fresh, 2));

        // A tile whose claimed ordinal is moved (to fake coverage) fails,
        // because the ordinal is bound into its history-MMR proof.
        let mut forged = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();
        forged.tiles[0].block.ordinal += 1;
        assert!(!forged.verify(&history_root, &fresh, 2));
    }

    #[test]
    fn range_non_inclusion_is_none_when_an_older_hop_is_pruned() {
        // A pruned node (retention just past the window) cannot reach back to an
        // old anchor: the first hop's window is gone, so it returns None and a
        // client must fall back to an archive.
        let mut pruned = Ledger::<Archival>::new(LedgerConfig::with_retention(2, 4));
        let mut archive = archival_node(2);
        for i in 1..=10u128 {
            pruned.ingest_block(i as u32, [block(&[i])]);
            archive.ingest_block(i as u32, [block(&[i])]);
        }
        let leaves = pruned.history_leaf_count(); // 10
        let fresh = sigil(99).nullifier();

        // Anchor at the very first leaf is beyond the pruned node's retention…
        assert!(
            pruned
                .range_non_inclusion(&fresh, at(1), at(leaves))
                .is_none()
        );
        // …but the archive still tiles the whole gap.
        let range = archive
            .range_non_inclusion(&fresh, at(1), at(leaves))
            .unwrap();
        assert!(range.verify(&archive.root().digest(), &fresh, 2));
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
        let leaves = node.history_leaf_count(); // 5
        let fresh = sigil(99).nullifier();

        let range = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();
        assert_eq!(range.tiles.len(), 5, "B=1 tiles one per block");
        assert!(range.verify(&history_root, &fresh, 1));
        // Removing any single tile opens a one-block gap the coverage rejects.
        let mut gapped = range.clone();
        gapped.tiles.remove(2);
        assert!(!gapped.verify(&history_root, &fresh, 1));
    }

    #[test]
    fn range_non_inclusion_covers_a_single_ordinal_range() {
        // anchor == tip (from_leaves == to_leaves): a one-ordinal span is a
        // single tile and still verifies.
        let mut node = archival_node(2);
        for i in 1..=4u128 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let history_root = node.root().digest();
        let leaves = node.history_leaf_count(); // 4
        let fresh = sigil(99).nullifier();

        let range = node
            .range_non_inclusion(&fresh, at(leaves), at(leaves))
            .unwrap();
        assert_eq!(range.tiles.len(), 1);
        assert_eq!(range.anchor, range.tip);
        assert!(range.verify(&history_root, &fresh, 2));
    }

    #[test]
    fn range_non_inclusion_verify_rejects_malformed_shapes() {
        // The early-return guards need no real tiles/root to exercise.
        let root = [0u8; 32];
        let n = sigil(1).nullifier();
        let tile = || RangeNonInclusion {
            anchor: at(1),
            tip: at(2),
            tiles: Vec::new(),
        };
        // Empty tiles.
        assert!(!tile().verify(&root, &n, 2));
        // Anchor at zero leaves (unanchored — no chainable history).
        assert!(
            !RangeNonInclusion {
                anchor: HistoryPoint::GENESIS,
                tip: at(2),
                tiles: Vec::new(),
            }
            .verify(&root, &n, 2)
        );
        // Anchor after the tip.
        assert!(
            !RangeNonInclusion {
                anchor: at(5),
                tip: at(2),
                tiles: Vec::new(),
            }
            .verify(&root, &n, 2)
        );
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
        let leaves = node.history_leaf_count();
        let fresh = sigil(99).nullifier();
        let range = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();

        assert!(range.verify(&history_root, &fresh, 2)); // true B
        assert!(range.verify(&history_root, &fresh, 3)); // larger B over-accepts
        assert!(!range.verify(&history_root, &fresh, 1)); // smaller B sees gaps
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
        let leaves = node.history_leaf_count();
        let fresh = sigil(99).nullifier();
        let mut range = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();

        // Blow up every wire field the coverage arithmetic touches.
        range.anchor = at(u64::MAX);
        range.tip = at(u64::MAX);
        range.tiles[0].block.ordinal = u64::MAX;
        assert!(!range.verify(&history_root, &fresh, 2));
    }

    #[test]
    fn disk_node_reloads_state_and_cursor_on_reopen() {
        let dir = std::env::temp_dir().join("scsv_fullnode_persist_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(4);

        let (root, cursor) = {
            let mut node = Ledger::<Archival>::open(config, dir.clone()).unwrap();
            node.commit_block(1, [1u8; 32], [block(&[1, 2])]).unwrap();
            node.commit_block(2, [2u8; 32], [block(&[3])]).unwrap();
            assert!(node.window().is_spent(&sigil(1).nullifier()));
            (node.root(), node.cursor().unwrap())
        };

        // Reopen from disk: spent nullifiers, the cursor, and the MMR/SMT roots
        // all survive.
        let node = Ledger::<Archival>::open(config, dir.clone()).unwrap();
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
        assert_eq!(node.sigils().log().blocks(), 2);
        let (record, block_proof, block_commitment) = node
            .prove_nullifier_inclusion(&sigil(3).nullifier())
            .expect("archived sigil");
        assert_eq!(
            record,
            sigil_log::SigilRecord::of(&sigil(3), crate::testing::test_publisher().public())
        );
        assert_eq!(block_commitment.ordinal, 1);
        assert!(block_commitment.verify(&node.root().digest()));
        assert!(block_tree::verify(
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
        let mut pruned = Ledger::<Pruned>::new(LedgerConfig::new(2));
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
            let mut archival = Ledger::<Archival>::open(config, dir.clone()).unwrap();
            archival
                .commit_block(1, [1u8; 32], [block(&[1, 2])])
                .unwrap();
        }
        let Err(err) = Ledger::<Pruned>::open(config, dir.clone()) else {
            panic!("reopening an archival directory as pruned must fail");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let pruned_dir = std::env::temp_dir().join("scsv_ledger_shape_swap_test_pruned");
        let _ = std::fs::remove_dir_all(&pruned_dir);
        {
            let mut pruned = Ledger::<Pruned>::open(config, pruned_dir.clone()).unwrap();
            pruned.commit_block(1, [1u8; 32], [block(&[1, 2])]).unwrap();
        }
        let Err(err) = Ledger::<Archival>::open(config, pruned_dir.clone()) else {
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
            let mut node = Ledger::<Pruned>::open(config, dir.clone()).unwrap();
            node.commit_block(1, [1u8; 32], [block(&[1, 2])]).unwrap();
            node.commit_block(2, [2u8; 32], [block(&[3])]).unwrap();
            node.root()
        };
        full.ingest_block(1, [block(&[1, 2])]);
        full.ingest_block(2, [block(&[3])]);
        assert_eq!(root, full.root());

        let mut node = Ledger::<Pruned>::open(config, dir.clone()).unwrap();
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

        let mut node = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        for i in 1..=6u128 {
            node.commit_block(i as u32, [i as u8; 32], [block(&[i])])
                .unwrap();
        }
        let history_root = node.root().digest();
        let leaves = node.history_leaf_count(); // 6
        let fresh = sigil(99).nullifier();

        let range = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();
        assert!(range.verify(&history_root, &fresh, 2));

        // Without the disk store (a vRPC-shaped config) the same retention
        // cannot reach that far back.
        let mut mem = Ledger::<Archival>::new(LedgerConfig::new(2));
        for i in 1..=6u128 {
            mem.ingest_block(i as u32, [block(&[i])]);
        }
        assert!(mem.range_non_inclusion(&fresh, at(1), at(leaves)).is_none());

        // A reopened node (empty RAM cache) serves the same range from disk,
        // and a nullifier spent mid-range still fails verification.
        drop(node);
        let node = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        let range = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();
        assert!(range.verify(&history_root, &fresh, 2));
        let spent = sigil(3).nullifier();
        let range = node.range_non_inclusion(&spent, at(1), at(leaves)).unwrap();
        assert!(!range.verify(&history_root, &spent, 2));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_rejects_a_changed_consensus_window() {
        // Reopening a checkpointed ledger under a different B would silently
        // rebuild an SMT root that diverges from consensus; open must refuse.
        let dir = std::env::temp_dir().join("scsv_ledger_window_change_test");
        let _ = std::fs::remove_dir_all(&dir);

        {
            let mut node = Ledger::<Archival>::open(LedgerConfig::new(4), dir.clone()).unwrap();
            node.commit_block(1, [1u8; 32], [block(&[1])]).unwrap();
        }

        let Err(err) = Ledger::<Archival>::open(LedgerConfig::new(5), dir.clone()) else {
            panic!("opening under a changed B must fail");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        // Retention may change freely; only B is consensus-critical.
        Ledger::<Archival>::open(LedgerConfig::with_retention(4, 16), dir.clone()).unwrap();

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_discards_un_checkpointed_mmr_appends() {
        let dir = std::env::temp_dir().join("scsv_ledger_crash_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(8);

        // Commit block 1 (checkpointed).
        let root_after_1 = {
            let mut ledger = Ledger::<Archival>::open(config, dir.clone()).unwrap();
            ledger.commit_block(1, [1u8; 32], [block(&[1])]).unwrap();
            ledger.root()
        };

        // Simulate a crash: ingest block 2 into the MMR files WITHOUT
        // checkpointing (ingest_block does not update the sidecar).
        {
            let mut ledger = Ledger::<Archival>::open(config, dir.clone()).unwrap();
            ledger.ingest_block(2, [block(&[2])]);
        }

        // Reopen: the un-checkpointed block-2 append is truncated away, so the
        // MMR/SMT roots match the checkpointed 1-block state — and the sigil
        // log rolled back with the history leaves rather than keeping a block
        // the tree no longer commits to.
        let mut reopened = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        assert_eq!(reopened.root(), root_after_1);
        assert_eq!(reopened.sigils().log().len(), 1);
        assert_eq!(reopened.sigils().log().blocks(), 1);
        assert!(
            reopened
                .prove_nullifier_inclusion(&sigil(2).nullifier())
                .is_none()
        );

        // Re-ingesting block 2 now yields a clean 2-block state — no double
        // append (which would diverge the MMR root).
        reopened.commit_block(2, [2u8; 32], [block(&[2])]).unwrap();
        let mut clean = Ledger::<Archival>::new(config);
        clean.ingest_block(1, [block(&[1])]);
        clean.ingest_block(2, [block(&[2])]);
        assert_eq!(reopened.root(), clean.root());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_discards_mmr_appends_from_a_crash_before_the_first_checkpoint() {
        // A crash during the very FIRST commit_block can leave the MMR files
        // fsync'd but no sidecar written. Reopen must not trust those files.
        let dir = std::env::temp_dir().join("scsv_ledger_first_crash_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(8);

        // Ingest block 1 into the MMR/history files WITHOUT ever checkpointing
        // (no sidecar is written) — i.e. a crash before the first save.
        {
            let mut ledger = Ledger::<Archival>::open(config, dir.clone()).unwrap();
            ledger.ingest_block(1, [block(&[1])]);
        }

        // Reopen: with no sidecar, the un-checkpointed appends are discarded,
        // so the node resumes from an empty ledger and re-scans block 1 once.
        let mut reopened = Ledger::<Archival>::open(config, dir.clone()).unwrap();
        assert_eq!(reopened.root(), Ledger::<Archival>::new(config).root());
        assert_eq!(reopened.cursor(), None);

        reopened.commit_block(1, [1u8; 32], [block(&[1])]).unwrap();
        let mut clean = Ledger::<Archival>::new(config);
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
        let Err(err) = Ledger::<Archival>::open(config, dir.clone()) else {
            panic!("opening a foreign-format sidecar must fail");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("format"), "{err}");

        // A current sidecar whose version field was bumped is refused too.
        let _ = std::fs::remove_dir_all(&dir);
        {
            let mut node = Ledger::<Archival>::open(config, dir.clone()).unwrap();
            node.commit_block(1, [1u8; 32], [block(&[1])]).unwrap();
        }
        let mut sidecar = Sidecar::load(&dir).unwrap();
        sidecar.format += 1;
        sidecar.save(&dir).unwrap();
        assert!(Ledger::<Archival>::open(config, dir.clone()).is_err());

        std::fs::remove_dir_all(&dir).unwrap();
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

        // A range ending at ordinal 1 tiles the window as of block 2.
        let stale = node
            .range_non_inclusion(&spent, at(1), at(2))
            .unwrap()
            .tiles
            .pop()
            .expect("a tile");
        assert_eq!(stale.block.height, 2);
        assert!(stale.verify(&root, &spent), "absent as of block 2");
        assert!(
            !stale.verify_tip(&root, &spent),
            "but not absent *now* — the tip bind must refuse it"
        );
        let current = node.tip_non_inclusion(&spent).unwrap();
        assert!(!current.verify_tip(&root, &spent));
    }
}
