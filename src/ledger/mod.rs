//! The ledger: consumes DA blocks, validates sigils, and maintains the
//! consensus accumulators. A *full node* is a service that runs one of these.
//!
//! [`Ledger`] is generic over its [`LedgerState`], so the accumulators it
//! maintains are picked at the type level and unsupported queries are
//! compile errors, mirroring the capability split of the accumulator traits:
//!
//! - [`NonInclusionOnly`]: SMT over the nullifiers of the last
//!   [`LedgerConfig::window_blocks`] nullifier-bearing DA blocks (plus the
//!   SMT-history MMR); serves non-inclusion proofs and enforces uniqueness
//!   (the pruned / vRPC shape).
//! - [`FullState`]: the SMT window *and* the full-history inclusion MMR — a
//!   full node / validator, and (with unbounded retention) an archive.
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
pub mod mmr;
pub mod smt;

use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use bitcoin::hashes::{Hash, sha256};
use secp256k1::{Keypair, Message, SECP256K1, SecretKey, XOnlyPublicKey, schnorr};
use serde::{Deserialize, Serialize};

use crate::claim::sigil::{Sigil, decode_bundle};
use crate::ledger::accumulator::{
    Accumulator, InclusionAccumulator, NonInclusionAccumulator, RemovableAccumulator,
};
use crate::ledger::mmr::{MmrAccumulator, MmrConsistencyProof, MmrInclusionProof};
use crate::ledger::smt::{
    CompiledInclusionProof, CompiledNonInclusionProof, SmtAccumulator, SmtNonInclusionProof, key_of,
};
use crate::poseidon::Digest;

#[derive(Debug, Clone, Copy)]
pub struct LedgerConfig {
    /// The *consensus* uniqueness window `B`: nullifiers must be unique among
    /// the last `window_blocks` DA blocks that contributed at least one
    /// accepted nullifier. Blocks without accepted nullifiers do not occupy a
    /// window slot. Every node runs the same `B` — the SMT always expires
    /// after `B` blocks, so all nodes agree on the SMT root.
    ///
    /// Which accumulators the ledger maintains (inclusion, non-inclusion, or
    /// both) is chosen at the type level by its [`LedgerState`] parameter.
    pub window_blocks: u32,
    /// How many nullifier-bearing block entries to *retain* (`>= B`).
    /// Retention does not affect consensus: entries past `B` are already
    /// expired from the SMT, but keeping them lets the node rebuild the
    /// window SMT as of a recent historical block and serve non-inclusion
    /// proofs against historical roots (what a vRPC does over `B'`).
    pub retention_blocks: u32,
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
        }
    }

    /// Retain *all* history (an archive: every SMT-history checkpoint and
    /// window entry is kept, so non-inclusion is provable over any gap). The
    /// window deque grows without bound — demo-grade; a production archive
    /// would page it to disk.
    pub fn unbounded_retention(window_blocks: u32) -> Self {
        Self::with_retention(window_blocks, u32::MAX)
    }
}

/// A ledger block height.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub struct BlockHeight(pub u32);

/// Commitment to a full node's accumulator state; `None` for accumulators
/// this node does not maintain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateRoot {
    pub inclusion: Option<Digest>,
    pub non_inclusion: Option<Digest>,
    /// Root of the SMT-history MMR: one leaf per nullifier-bearing block,
    /// committing that block's height and post-block SMT root (see
    /// [`history_leaf`]). Lets historical non-inclusion proofs verify against
    /// the *current* signed root.
    pub smt_history: Option<Digest>,
}

impl StateRoot {
    /// The root of an empty ledger (no accumulators committed yet).
    pub fn empty() -> Self {
        Self {
            inclusion: None,
            non_inclusion: None,
            smt_history: None,
        }
    }

    /// Deterministic 99-byte encoding of the accumulator roots, each tagged
    /// so an absent (`None`) root is distinct from a present all-zero one.
    /// Used as the preimage of validator attestations and inside account-state
    /// commitments.
    pub fn commitment_bytes(&self) -> [u8; 99] {
        let mut bytes = [0u8; 99];
        for (slot, root) in [self.inclusion, self.non_inclusion, self.smt_history]
            .into_iter()
            .enumerate()
        {
            if let Some(digest) = root {
                bytes[slot * 33] = 1;
                bytes[slot * 33 + 1..(slot + 1) * 33].copy_from_slice(&digest);
            }
        }
        bytes
    }

    /// The BIP340 message a validator signs to attest this root: a 32-byte
    /// SHA-256 digest over [`Self::commitment_bytes`].
    pub fn signing_message(&self) -> Message {
        Message::from_digest(sha256::Hash::hash(&self.commitment_bytes()).to_byte_array())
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
    /// Sigils rejected (bad signature, double spend) plus malformed
    /// payloads (counted once each).
    pub rejected: usize,
    pub root: StateRoot,
}

/// The accumulator state a full node maintains; implementations decide which
/// capabilities they support.
pub trait LedgerState: Default {
    /// Append the nullifiers of a newly validated block.
    fn apply(&mut self, nullifiers: &[Digest]);

    /// Drop nullifiers whose block aged out of the uniqueness window.
    /// No-op for append-only (inclusion) state.
    fn expire(&mut self, nullifiers: &[Digest]);

    /// Whether `nullifier` was seen within the current window. States
    /// without a window cannot check and return `false`.
    fn is_spent(&self, nullifier: &Digest) -> bool;

    fn root(&self) -> StateRoot;

    /// Open the disk-backed parts of the state under `dir` (the archival MMR).
    /// Windowed parts start empty and are rebuilt via [`LedgerState::rebuild_window`].
    fn open(dir: &Path) -> io::Result<Self>;

    /// Rebuild the sliding-window (non-inclusion) structure from the retained
    /// window's nullifiers, after [`LedgerState::open`]. The inclusion (MMR)
    /// state is already loaded from disk and must not be touched here.
    fn rebuild_window(&mut self, nullifiers: &[Digest]);

    /// The MMR's `(leaf_count, node_count)`, for the crash-consistency
    /// checkpoint, or `None` for states without an MMR.
    fn mmr_counts(&self) -> Option<(u64, u64)>;

    /// Truncate the MMR to `leaves`/`nodes` (a no-op for states without one).
    fn truncate_mmr(&mut self, leaves: u64, nodes: u64);

    /// Record the post-block SMT root for `height` into the SMT-history MMR
    /// (a no-op for states without a window). Called once per
    /// nullifier-bearing block, after apply + expiry.
    fn record_history(&mut self, height: u32);

    /// The SMT-history MMR's `(leaf_count, node_count)`, or `None` for
    /// states without one.
    fn history_counts(&self) -> Option<(u64, u64)>;

    /// Truncate the SMT-history MMR (a no-op for states without one).
    fn truncate_history(&mut self, leaves: u64, nodes: u64);
}

/// The SMT-history MMR leaf item for (`height`, `smt_root`): the height is
/// bound into the leaf so a verifier knows *which* block a historical root
/// belongs to.
pub fn history_leaf(height: u32, smt_root: &Digest) -> Digest {
    let mut preimage = [0u8; 36];
    preimage[..4].copy_from_slice(&height.to_le_bytes());
    preimage[4..].copy_from_slice(smt_root);
    crate::poseidon::hash_bytes(&preimage)
}

/// Subdirectory holding the SMT-history MMR's files.
const HISTORY_DIR: &str = "smt_history";

/// SMT over the nullifiers of the last `B` nullifier-bearing blocks, plus
/// the MMR of historical per-block SMT roots.
#[derive(Default)]
pub struct NonInclusionOnly {
    pub smt: SmtAccumulator,
    pub history: MmrAccumulator,
}

impl LedgerState for NonInclusionOnly {
    fn apply(&mut self, nullifiers: &[Digest]) {
        self.smt.batch_append(nullifiers.iter().copied());
    }

    fn expire(&mut self, nullifiers: &[Digest]) {
        for nullifier in nullifiers {
            self.smt.remove(&key_of(nullifier));
        }
    }

    fn is_spent(&self, nullifier: &Digest) -> bool {
        self.smt.retrieve(&key_of(nullifier)).is_some()
    }

    fn root(&self) -> StateRoot {
        StateRoot {
            inclusion: None,
            non_inclusion: Some(self.smt.get_root()),
            smt_history: Some(self.history.get_root()),
        }
    }

    fn open(dir: &Path) -> io::Result<Self> {
        // The SMT is bounded (last B blocks) and reconstructed from the window,
        // so a pruned node keeps it in RAM; the root history persists.
        Ok(Self {
            smt: SmtAccumulator::new(),
            history: MmrAccumulator::open(&dir.join(HISTORY_DIR))?,
        })
    }

    fn rebuild_window(&mut self, nullifiers: &[Digest]) {
        self.smt.batch_append(nullifiers.iter().copied());
    }

    fn mmr_counts(&self) -> Option<(u64, u64)> {
        None
    }

    fn truncate_mmr(&mut self, _leaves: u64, _nodes: u64) {}

    fn record_history(&mut self, height: u32) {
        self.history
            .append(history_leaf(height, &self.smt.get_root()));
    }

    fn history_counts(&self) -> Option<(u64, u64)> {
        Some((self.history.leaf_count(), self.history.node_count()))
    }

    fn truncate_history(&mut self, leaves: u64, nodes: u64) {
        self.history.truncate(leaves, nodes);
    }
}

/// MMR + SMT + SMT-root history: the full node state.
#[derive(Default)]
pub struct FullState {
    pub mmr: MmrAccumulator,
    pub smt: SmtAccumulator,
    pub history: MmrAccumulator,
}

impl LedgerState for FullState {
    fn apply(&mut self, nullifiers: &[Digest]) {
        self.mmr.batch_append(nullifiers.iter().copied());
        self.smt.batch_append(nullifiers.iter().copied());
    }

    fn expire(&mut self, nullifiers: &[Digest]) {
        for nullifier in nullifiers {
            self.smt.remove(&key_of(nullifier));
        }
    }

    fn is_spent(&self, nullifier: &Digest) -> bool {
        self.smt.retrieve(&key_of(nullifier)).is_some()
    }

    fn root(&self) -> StateRoot {
        StateRoot {
            inclusion: Some(self.mmr.get_root()),
            non_inclusion: Some(self.smt.get_root()),
            smt_history: Some(self.history.get_root()),
        }
    }

    fn open(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            mmr: MmrAccumulator::open(dir)?,
            smt: SmtAccumulator::new(),
            history: MmrAccumulator::open(&dir.join(HISTORY_DIR))?,
        })
    }

    fn rebuild_window(&mut self, nullifiers: &[Digest]) {
        self.smt.batch_append(nullifiers.iter().copied());
    }

    fn mmr_counts(&self) -> Option<(u64, u64)> {
        Some((self.mmr.leaf_count(), self.mmr.node_count()))
    }

    fn truncate_mmr(&mut self, leaves: u64, nodes: u64) {
        self.mmr.truncate(leaves, nodes);
    }

    fn record_history(&mut self, height: u32) {
        self.history
            .append(history_leaf(height, &self.smt.get_root()));
    }

    fn history_counts(&self) -> Option<(u64, u64)> {
        Some((self.history.leaf_count(), self.history.node_count()))
    }

    fn truncate_history(&mut self, leaves: u64, nodes: u64) {
        self.history.truncate(leaves, nodes);
    }
}

/// Parse a DA payload as a bincode-encoded bundle of sigils. A malformed
/// payload (bad encoding, trailing bytes, or an empty bundle) is rejected
/// whole.
fn parse_bundle(data: &[u8]) -> Option<Vec<Sigil>> {
    let sigils = decode_bundle(data)?;
    (!sigils.is_empty()).then_some(sigils)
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

/// On-disk snapshot of the non-MMR state: the sliding window (from which the
/// SMT is rebuilt) and the scan cursor.
#[derive(Default, Serialize, Deserialize)]
struct Sidecar {
    window: VecDeque<(u32, Vec<Digest>)>,
    last_height: Option<u32>,
    last_block_hash: Option<[u8; 32]>,
    /// MMR leaf/node counts at the last checkpoint. On open the MMR files are
    /// truncated to these, discarding any appends that a crash left un-
    /// checkpointed — so a re-ingested block cannot double-append. `None` for
    /// non-inclusion-only nodes (no MMR).
    mmr_counts: Option<(u64, u64)>,
    /// Same crash-consistency checkpoint for the SMT-history MMR.
    history_counts: Option<(u64, u64)>,
}

impl Sidecar {
    fn load(dir: &Path) -> io::Result<Self> {
        match std::fs::read(dir.join(SIDECAR_FILE)) {
            Ok(bytes) => bincode::serde::decode_from_slice(&bytes, bincode::config::standard())
                .map(|(sidecar, _)| sidecar)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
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
pub type SharedLedger<S> = std::sync::Arc<std::sync::Mutex<Ledger<S>>>;

/// Wrap a ledger for sharing.
pub fn share<S: LedgerState>(ledger: Ledger<S>) -> SharedLedger<S> {
    std::sync::Arc::new(std::sync::Mutex::new(ledger))
}

/// A ledger: the block-ingesting state machine, generic over the accumulator
/// [`LedgerState`] it maintains. This is the shared core every service role
/// runs — the publisher/vRPC/archive are views and query surfaces over one of
/// these.
pub struct Ledger<S: LedgerState> {
    config: LedgerConfig,
    state: S,
    /// Accepted nullifiers per nullifier-bearing block, oldest first. An
    /// entry is expired *from the SMT* once it slides past the consensus
    /// window (`config.window_blocks`) but stays retained here up to
    /// `config.retention_blocks` entries, for rebuilding historical windows.
    window: VecDeque<(u32, Vec<Digest>)>,
    /// How many front entries of `window` are already expired from the SMT
    /// (they are retention-only history).
    expired_prefix: usize,

    last_height: Option<u32>,
    /// Hash of the block at `last_height`, for reorg detection on resume.
    last_block_hash: Option<[u8; 32]>,
    /// Data directory for persistence; `None` for an in-memory node.
    dir: Option<PathBuf>,
}

impl<S: LedgerState> Ledger<S> {
    pub fn new(config: LedgerConfig) -> Self {
        assert!(
            config.retention_blocks >= config.window_blocks,
            "retention must cover at least the consensus window"
        );
        Self {
            config,
            state: S::default(),
            window: VecDeque::new(),
            expired_prefix: 0,
            last_height: None,
            last_block_hash: None,
            dir: None,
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
        let sidecar = Sidecar::load(&dir)?;
        let mut state = S::open(&dir)?;
        // Crash-consistency: truncate the MMRs back to the last checkpoint so
        // an append that outran its cursor is discarded before we resume (the
        // same block is then re-ingested cleanly). A missing count means no
        // checkpoint has been written yet — including a crash during the very
        // first commit_block, which can leave MMR files fsync'd but no sidecar
        // — so truncate to empty rather than trusting the on-disk files, which
        // would otherwise be re-ingested and double-appended.
        let (mmr_leaves, mmr_nodes) = sidecar.mmr_counts.unwrap_or((0, 0));
        state.truncate_mmr(mmr_leaves, mmr_nodes);
        let (history_leaves, history_nodes) = sidecar.history_counts.unwrap_or((0, 0));
        state.truncate_history(history_leaves, history_nodes);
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
            .flat_map(|(_, nullifiers)| nullifiers.iter().copied())
            .collect();
        state.rebuild_window(&window_nullifiers);
        Ok(Self {
            config,
            state,
            window: sidecar.window,
            expired_prefix,
            last_height: sidecar.last_height,
            last_block_hash: sidecar.last_block_hash,
            dir: Some(dir),
        })
    }

    /// The last ingested block as a resume cursor (height + block hash), or
    /// `None` if nothing has been ingested.
    pub fn cursor(&self) -> Option<Cursor> {
        Some(Cursor {
            height: self.last_height?,
            block_hash: self.last_block_hash.unwrap_or([0u8; 32]),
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
        self.last_block_hash = Some(block_hash);
        self.checkpoint()?;
        Ok(outcome)
    }

    /// Persist the window + cursor sidecar (a no-op for an in-memory node); the
    /// MMR persists itself as it appends.
    pub fn checkpoint(&self) -> io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        Sidecar {
            window: self.window.clone(),
            last_height: self.last_height,
            last_block_hash: self.last_block_hash,
            mmr_counts: self.state.mmr_counts(),
            history_counts: self.state.history_counts(),
        }
        .save(dir)
    }

    pub fn config(&self) -> &LedgerConfig {
        &self.config
    }

    pub fn state(&self) -> &S {
        &self.state
    }

    pub fn root(&self) -> StateRoot {
        self.state.root()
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

        let mut accepted: Vec<Digest> = Vec::new();
        let mut rejected = 0usize;
        for payload in payloads {
            let Some(sigils) = parse_bundle(payload.as_ref()) else {
                rejected += 1;
                continue;
            };
            for sigil in sigils {
                let nullifier = sigil.nullifier();
                // The all-zero nullifier is reserved for absent accumulator
                // leaves and can never be spent.
                let valid = nullifier != [0u8; 32]
                    && sigil.verify(&sigil.sig)
                    && !self.state.is_spent(&nullifier)
                    && !accepted.contains(&nullifier);
                if valid {
                    accepted.push(nullifier);
                } else {
                    rejected += 1;
                }
            }
        }

        self.state.apply(&accepted);
        let accepted_count = accepted.len();
        // Only blocks that contributed a nullifier occupy a window slot, so
        // empty or fully rejected blocks never advance the window. Expiry
        // runs after the push: the window at check time was the previous
        // `window_blocks` nullifier-bearing blocks.
        if !accepted.is_empty() {
            self.window.push_back((height, accepted));
            // Consensus expiry: entries sliding past B leave the SMT (but stay
            // retained in the deque, marked by `expired_prefix`).
            while self.window.len() - self.expired_prefix > self.config.window_blocks as usize {
                let (_, expired) = &self.window[self.expired_prefix];
                let expired = expired.clone();
                self.state.expire(&expired);
                self.expired_prefix += 1;
            }
            // Retention: drop history-only entries beyond `retention_blocks`.
            while self.window.len() > self.config.retention_blocks as usize {
                self.window.pop_front().expect("window is non-empty");
                self.expired_prefix -= 1;
            }
            // Record this block's post-expiry SMT root into the history MMR.
            self.state.record_history(height);
        }
        self.last_height = Some(height);

        BlockOutcome {
            height,
            accepted: accepted_count,
            rejected,
            root: self.state.root(),
        }
    }
}

/// A historical non-inclusion proof: `nullifier` was absent from the
/// consensus window *as of* nullifier-bearing block `height`. The historical
/// SMT root is authenticated by its inclusion (as [`history_leaf`]) in the
/// SMT-history MMR, whose root the validator signs in the current
/// [`StateRoot`] — so old proofs verify against the *current* signed root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoricalNonInclusion {
    /// The nullifier-bearing block this window snapshot belongs to.
    pub height: u32,
    /// The 0-based ordinal of this snapshot among all nullifier-bearing blocks
    /// — its leaf index in the SMT-history MMR. Bound by `history_proof` (see
    /// [`MmrAccumulator::verify_inclusion_at`]); [`RangeNonInclusion`] uses it
    /// to check that a range's tiles overlap with no gap.
    pub ordinal: u64,
    /// The SMT root as of `height` (covering the `B` blocks up to it).
    pub smt_root: Digest,
    /// Non-inclusion of the nullifier against `smt_root`.
    pub smt_proof: CompiledNonInclusionProof,
    /// Inclusion of `history_leaf(height, smt_root)` at leaf `ordinal` of the
    /// history MMR.
    pub history_proof: MmrInclusionProof,
}

impl HistoricalNonInclusion {
    /// Verify against the (signed) current `smt_history` root: the snapshot
    /// root is genuine for `height` at `ordinal`, and the nullifier is absent
    /// from it.
    pub fn verify(&self, history_root: &Digest, nullifier: &Digest) -> bool {
        MmrAccumulator::verify_inclusion_at(
            history_root,
            &history_leaf(self.height, &self.smt_root),
            self.ordinal,
            &self.history_proof,
        ) && SmtAccumulator::verify_compiled_non_inclusion(
            &self.smt_root,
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
/// fixed-size recursive proof — see the repo `CLAUDE.md`.
///
/// # Coordinates
///
/// SMT-history **leaf counts** (`anchor_leaves`, `tip_leaves`,
/// [`WindowQueries::history_leaf_count`]) are 1-based; a window snapshot's
/// **ordinal** ([`HistoricalNonInclusion::ordinal`]) is its 0-based leaf index.
/// The two differ by one: `ordinal = leaves − 1`. Ranges are requested in leaf
/// counts and checked in ordinals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeNonInclusion {
    /// SMT-history leaf count at the account's anchor. The anchor ordinal is
    /// `anchor_leaves - 1` — the first ordinal the range must cover.
    pub anchor_leaves: u64,
    /// SMT-history leaf count at the tip the range reaches. The tip ordinal is
    /// `tip_leaves - 1` — the last ordinal the range must cover.
    pub tip_leaves: u64,
    /// The window tiles, oldest first.
    pub tiles: Vec<HistoricalNonInclusion>,
}

impl RangeNonInclusion {
    /// Verify the tiles prove `nullifier` absent across the whole ordinal range
    /// `[anchor_leaves-1, tip_leaves-1]`, against the signed current
    /// `history_root`, for consensus window `window_blocks` (`B`). In order: a
    /// non-empty range and tile list; every tile verifies against `history_root`
    /// for `nullifier`; the first tile's window reaches back to the anchor;
    /// consecutive tiles advance by at most `B` (overlap — no block skipped);
    /// and the last tile's window reaches the tip.
    ///
    /// # Precondition (soundness)
    ///
    /// `window_blocks` **must be the true consensus `B`**. A snapshot's SMT root
    /// does not reveal how many blocks it aggregated, so `verify` trusts the
    /// caller for that width: passing a `B` *larger* than consensus accepts a
    /// gapped range (tiles spaced by the larger `B` while each covers only the
    /// true, smaller window — leaving uncovered blocks). Callers must hardcode
    /// the genuine consensus `B`, never a server-advertised one. A `B` *smaller*
    /// than consensus only over-rejects honest ranges (a liveness cost).
    pub fn verify(&self, history_root: &Digest, nullifier: &Digest, window_blocks: u32) -> bool {
        if self.anchor_leaves == 0 || self.anchor_leaves > self.tip_leaves || self.tiles.is_empty()
        {
            return false;
        }
        let b = window_blocks as u64;
        let anchor = self.anchor_leaves - 1;
        let tip = self.tip_leaves - 1;
        let mut prev: Option<u64> = None;
        for tile in &self.tiles {
            if !tile.verify(history_root, nullifier) {
                return false;
            }
            let o = tile.ordinal;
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

/// Window (SMT) queries a vRPC serves — implemented by every ledger shape
/// that maintains the non-inclusion accumulator, so a service can be generic
/// over pruned ([`NonInclusionOnly`]) and full ([`FullState`]) ledgers.
pub trait WindowQueries {
    /// The wire-serializable non-inclusion proof for `nullifier`.
    fn compiled_non_inclusion_proof(&self, nullifier: &Digest) -> CompiledNonInclusionProof;

    /// A membership proof that `nullifier` IS in the retained window, or
    /// `None` if it is not (never spent, or already expired).
    fn compiled_inclusion_proof(&self, nullifier: &Digest) -> Option<CompiledInclusionProof>;

    /// A [`HistoricalNonInclusion`] as of nullifier-bearing block `height`,
    /// or `None` if `height` bears no nullifiers or is out of retention.
    fn historical_non_inclusion(
        &self,
        nullifier: &Digest,
        height: u32,
    ) -> Option<HistoricalNonInclusion>;

    /// A [`RangeNonInclusion`] for `nullifier` over the SMT-history leaf range
    /// `[from_leaves, to_leaves]` — the lifetime-uniqueness proof, tiled from
    /// window snapshots one `B`-block hop at a time. `None` if the range is
    /// empty/out of range, or an older hop has been pruned beyond retention
    /// (the caller falls back to an archive).
    fn range_non_inclusion(
        &self,
        nullifier: &Digest,
        from_leaves: u64,
        to_leaves: u64,
    ) -> Option<RangeNonInclusion>;

    /// The number of leaves in the SMT-history MMR — one per nullifier-bearing
    /// block ever ingested. Identifies the [`StateRoot::smt_history`] root's
    /// position in the append-only log, so a client can request a consistency
    /// proof from its anchored count to this one.
    fn history_leaf_count(&self) -> u64;

    /// An append-only consistency proof for the SMT-history MMR from
    /// `from_leaves` to `to_leaves` — that the signed root at `to_leaves` is a
    /// genuine extension of the client's anchored root at `from_leaves`. Lets
    /// a light client verify a new root is a real successor of one it already
    /// trusts, rather than a stale or forged root (see
    /// [`MmrAccumulator::verify_consistency`]).
    fn history_consistency_proof(
        &self,
        from_leaves: u64,
        to_leaves: u64,
    ) -> Option<MmrConsistencyProof>;
}

/// Rebuild the window SMT as of the retained entry at `height` and prove
/// `nullifier`'s non-inclusion against it, plus the history-MMR inclusion of
/// that snapshot root. Retention permitting: the full window at that time
/// must still be in the deque.
fn prove_historical(
    window: &VecDeque<(u32, Vec<Digest>)>,
    history: &MmrAccumulator,
    window_blocks: u32,
    nullifier: &Digest,
    height: u32,
) -> Option<HistoricalNonInclusion> {
    let idx = window.iter().position(|(h, _)| *h == height)?;
    prove_historical_at_idx(window, history, window_blocks, nullifier, idx)
}

/// The core of [`prove_historical`], addressing the window snapshot by its
/// position `idx` in the retained deque rather than by height — what
/// [`prove_range`] walks.
fn prove_historical_at_idx(
    window: &VecDeque<(u32, Vec<Digest>)>,
    history: &MmrAccumulator,
    window_blocks: u32,
    nullifier: &Digest,
    idx: usize,
) -> Option<HistoricalNonInclusion> {
    let (height, _) = window.get(idx)?;
    // Global ordinal of this entry among all checkpoints ever recorded: one
    // history leaf is appended per nullifier-bearing block, so the deque's
    // last entry has ordinal `leaf_count - 1`.
    let deque_start_global = history.leaf_count() - window.len() as u64;
    let ordinal = deque_start_global + idx as u64;
    // The window at that time covered ordinals (ordinal-B, ordinal]; all of
    // them must still be retained to rebuild the snapshot.
    let start_ordinal = ordinal.saturating_sub(window_blocks as u64 - 1);
    if start_ordinal < deque_start_global {
        return None;
    }
    let start_idx = (start_ordinal - deque_start_global) as usize;

    let mut snapshot = SmtAccumulator::new();
    for (_, nullifiers) in window.iter().skip(start_idx).take(idx - start_idx + 1) {
        snapshot.batch_append(nullifiers.iter().copied());
    }
    let smt_root = snapshot.get_root();
    // Sanity in debug; fails *closed* in release: if a rebuild bug made
    // `smt_root` disagree with the recorded leaf, `history_leaf(height, smt_root)`
    // simply won't be the leaf committed at `ordinal`, so the resulting tile is
    // unverifiable (a liveness failure) rather than a false accept.
    debug_assert_eq!(
        history.retrieve(&ordinal),
        Some(history_leaf(*height, &smt_root)),
        "rebuilt snapshot must match the recorded history leaf"
    );
    let key = key_of(nullifier);
    Some(HistoricalNonInclusion {
        height: *height,
        ordinal,
        smt_root,
        smt_proof: snapshot.get_non_inclusion_proof(&key).compile(&key),
        history_proof: history.get_inclusion_proof(&ordinal)?,
    })
}

/// Assemble a [`RangeNonInclusion`] proving `nullifier` absent over the
/// SMT-history ordinal range `[from_leaves-1, to_leaves-1]` — one window tile
/// per `B`-block hop, spaced so the windows tile the range with no gap. `None`
/// if the range is empty/invalid, or if an older hop's window is no longer
/// retained (the caller falls back to an archive, which retains everything).
fn prove_range(
    window: &VecDeque<(u32, Vec<Digest>)>,
    history: &MmrAccumulator,
    window_blocks: u32,
    nullifier: &Digest,
    from_leaves: u64,
    to_leaves: u64,
) -> Option<RangeNonInclusion> {
    if from_leaves == 0 || from_leaves > to_leaves || to_leaves > history.leaf_count() {
        return None;
    }
    let b = window_blocks as u64;
    let anchor = from_leaves - 1;
    let tip = to_leaves - 1;
    let deque_start = history.leaf_count() - window.len() as u64;

    let mut tiles = Vec::new();
    // Start with the furthest-forward window that still covers the anchor
    // (ordinal `anchor + B - 1`), capped at the tip, then advance by `B` until
    // a tile's window reaches the tip.
    let mut o = (anchor + b - 1).min(tip);
    loop {
        let idx = o.checked_sub(deque_start)?; // hop older than retention → None
        tiles.push(prove_historical_at_idx(
            window,
            history,
            window_blocks,
            nullifier,
            idx as usize,
        )?);
        if o >= tip {
            break;
        }
        o = (o + b).min(tip);
    }
    Some(RangeNonInclusion {
        anchor_leaves: from_leaves,
        tip_leaves: to_leaves,
        tiles,
    })
}

/// Full-history (MMR) queries an archive serves — implemented by every
/// ledger shape that maintains the inclusion accumulator.
pub trait HistoryQueries {
    /// Locate `nullifier` anywhere in the full history and prove its
    /// inclusion, or `None` if it was never accepted. Linear scan over the
    /// leaf store — demo grade; an index would replace this.
    fn prove_nullifier(&self, nullifier: &Digest) -> Option<MmrInclusionProof>;
}

fn prove_in_mmr(mmr: &MmrAccumulator, nullifier: &Digest) -> Option<MmrInclusionProof> {
    let leaf = (0..mmr.leaf_count()).find(|i| mmr.retrieve(i) == Some(*nullifier))?;
    mmr.get_inclusion_proof(&leaf)
}

fn compiled_non_inclusion(smt: &SmtAccumulator, nullifier: &Digest) -> CompiledNonInclusionProof {
    let key = key_of(nullifier);
    smt.get_non_inclusion_proof(&key).compile(&key)
}

impl WindowQueries for Ledger<NonInclusionOnly> {
    fn compiled_non_inclusion_proof(&self, nullifier: &Digest) -> CompiledNonInclusionProof {
        compiled_non_inclusion(&self.state.smt, nullifier)
    }

    fn compiled_inclusion_proof(&self, nullifier: &Digest) -> Option<CompiledInclusionProof> {
        self.state.smt.compiled_inclusion_proof(nullifier)
    }

    fn historical_non_inclusion(
        &self,
        nullifier: &Digest,
        height: u32,
    ) -> Option<HistoricalNonInclusion> {
        prove_historical(
            &self.window,
            &self.state.history,
            self.config.window_blocks,
            nullifier,
            height,
        )
    }

    fn range_non_inclusion(
        &self,
        nullifier: &Digest,
        from_leaves: u64,
        to_leaves: u64,
    ) -> Option<RangeNonInclusion> {
        prove_range(
            &self.window,
            &self.state.history,
            self.config.window_blocks,
            nullifier,
            from_leaves,
            to_leaves,
        )
    }

    fn history_leaf_count(&self) -> u64 {
        self.state.history.leaf_count()
    }

    fn history_consistency_proof(&self, from: u64, to: u64) -> Option<MmrConsistencyProof> {
        self.state.history.consistency_proof_between(from, to)
    }
}

// A full ledger answers both: window queries from its SMT and history
// queries from its MMR — one state serves the vRPC *and* the archive.
impl WindowQueries for Ledger<FullState> {
    fn compiled_non_inclusion_proof(&self, nullifier: &Digest) -> CompiledNonInclusionProof {
        compiled_non_inclusion(&self.state.smt, nullifier)
    }

    fn compiled_inclusion_proof(&self, nullifier: &Digest) -> Option<CompiledInclusionProof> {
        self.state.smt.compiled_inclusion_proof(nullifier)
    }

    fn historical_non_inclusion(
        &self,
        nullifier: &Digest,
        height: u32,
    ) -> Option<HistoricalNonInclusion> {
        prove_historical(
            &self.window,
            &self.state.history,
            self.config.window_blocks,
            nullifier,
            height,
        )
    }

    fn range_non_inclusion(
        &self,
        nullifier: &Digest,
        from_leaves: u64,
        to_leaves: u64,
    ) -> Option<RangeNonInclusion> {
        prove_range(
            &self.window,
            &self.state.history,
            self.config.window_blocks,
            nullifier,
            from_leaves,
            to_leaves,
        )
    }

    fn history_leaf_count(&self) -> u64 {
        self.state.history.leaf_count()
    }

    fn history_consistency_proof(&self, from: u64, to: u64) -> Option<MmrConsistencyProof> {
        self.state.history.consistency_proof_between(from, to)
    }
}

impl HistoryQueries for Ledger<FullState> {
    fn prove_nullifier(&self, nullifier: &Digest) -> Option<MmrInclusionProof> {
        prove_in_mmr(&self.state.mmr, nullifier)
    }
}

impl Ledger<NonInclusionOnly> {
    pub fn non_inclusion_proof(&self, nullifier: &Digest) -> SmtNonInclusionProof {
        self.state.smt.get_non_inclusion_proof(&key_of(nullifier))
    }
}

impl Ledger<FullState> {
    pub fn inclusion_proof(&self, leaf_index: u64) -> Option<MmrInclusionProof> {
        self.state.mmr.get_inclusion_proof(&leaf_index)
    }

    pub fn non_inclusion_proof(&self, nullifier: &Digest) -> SmtNonInclusionProof {
        self.state.smt.get_non_inclusion_proof(&key_of(nullifier))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::encode_bundle;
    use crate::ledger::smt::SmtAccumulator;
    use crate::testing::sigil;

    fn bundle(indices: &[u128]) -> Vec<u8> {
        encode_bundle(&indices.iter().map(|i| sigil(*i)).collect::<Vec<_>>())
    }

    fn full_state_node(window_blocks: u32) -> Ledger<FullState> {
        Ledger::new(LedgerConfig::new(window_blocks))
    }

    #[test]
    fn bundle_codec_round_trips() {
        let sigils = vec![sigil(7), sigil(8)];
        assert_eq!(decode_bundle(&encode_bundle(&sigils)), Some(sigils));
        // Garbage bytes are not a valid bundle.
        assert_eq!(decode_bundle(&[0xde, 0xad]), None);
    }

    #[test]
    fn accepts_valid_bundles_and_rejects_malformed_payloads() {
        let mut node = full_state_node(2);
        let outcome = node.ingest_block(
            1,
            [bundle(&[1, 2, 3]), vec![0xde, 0xad]], // second payload malformed
        );
        assert_eq!(outcome.accepted, 3);
        assert_eq!(outcome.rejected, 1);
        assert!(outcome.root.inclusion.is_some());
        assert!(outcome.root.non_inclusion.is_some());
    }

    #[test]
    fn double_spends_rejected_within_window_accepted_after_expiry() {
        let mut node = full_state_node(2);

        let outcome = node.ingest_block(1, [bundle(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));

        // Same nullifier again: still in the window → rejected. Heights may
        // gap (the scanner skips blocks without publications); the window
        // counts nullifier-bearing blocks, not heights.
        let outcome = node.ingest_block(10, [bundle(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));

        // The fully rejected block did not occupy a window slot, so the
        // nullifier is still windowed no matter how far the height advances.
        let outcome = node.ingest_block(1000, [bundle(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));

        // Two nullifier-bearing blocks push block 1 out of the window (B=2)…
        node.ingest_block(1001, [bundle(&[2])]);
        node.ingest_block(1002, [bundle(&[3])]);

        // …making its nullifier spendable again.
        let outcome = node.ingest_block(1003, [bundle(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));
    }

    #[test]
    fn duplicates_within_one_block_are_rejected() {
        let mut node = full_state_node(2);
        let outcome = node.ingest_block(1, [bundle(&[5, 5])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 1));
    }

    #[test]
    fn ledger_serves_both_proofs() {
        let mut node = full_state_node(2);
        node.ingest_block(1, [bundle(&[1, 2])]);
        let root = node.root();

        // Inclusion of the first accepted nullifier.
        let proof = node.inclusion_proof(0).expect("leaf exists");
        assert!(MmrAccumulator::verify_inclusion(
            &root.inclusion.unwrap(),
            &sigil(1).nullifier(),
            &proof
        ));

        // Non-inclusion of an unseen nullifier.
        let unseen = sigil(9).nullifier();
        let proof = node.non_inclusion_proof(&unseen);
        assert!(SmtAccumulator::verify_non_inclusion(
            &root.non_inclusion.unwrap(),
            &key_of(&unseen),
            &proof
        ));

        // A spent nullifier has no valid non-inclusion proof.
        let spent = sigil(1).nullifier();
        let proof = node.non_inclusion_proof(&spent);
        assert!(!SmtAccumulator::verify_non_inclusion(
            &root.non_inclusion.unwrap(),
            &key_of(&spent),
            &proof
        ));
    }

    #[test]
    fn window_expiry_restores_non_inclusion() {
        let mut node = full_state_node(2);
        node.ingest_block(1, [bundle(&[1])]);
        let nullifier = sigil(1).nullifier();

        // Empty blocks do not advance the window: the nullifier stays in the
        // non-inclusion set.
        node.ingest_block(2, Vec::<Vec<u8>>::new());
        assert!(node.state().is_spent(&nullifier));

        // Two nullifier-bearing blocks push it past the window (B=2).
        node.ingest_block(3, [bundle(&[2])]);
        node.ingest_block(4, [bundle(&[3])]);

        let root = node.root();
        let proof = node.non_inclusion_proof(&nullifier);
        assert!(SmtAccumulator::verify_non_inclusion(
            &root.non_inclusion.unwrap(),
            &key_of(&nullifier),
            &proof
        ));
        // The MMR still commits to the full history.
        assert_eq!(node.state().mmr.leaf_count(), 3);
    }

    /// A ledger with unbounded retention (so every historical window is
    /// rebuildable), like an archive.
    fn archival_node(window_blocks: u32) -> Ledger<FullState> {
        Ledger::new(LedgerConfig::unbounded_retention(window_blocks))
    }

    #[test]
    fn range_non_inclusion_tiles_the_whole_span_across_windows() {
        // B = 2, six nullifier-bearing blocks. A fresh nullifier is absent from
        // every window, so a range from the first leaf to the tip verifies —
        // and it spans three windows, so it genuinely needs multiple tiles.
        let mut node = archival_node(2);
        for i in 1..=6u128 {
            node.ingest_block(i as u32, [bundle(&[i])]);
        }
        let history_root = node.root().smt_history.unwrap();
        let leaves = node.history_leaf_count(); // 6
        let fresh = sigil(99).nullifier();

        let range = node.range_non_inclusion(&fresh, 1, leaves).unwrap();
        assert_eq!(
            range.tiles.len(),
            3,
            "six blocks at B=2 tile into three hops"
        );
        assert!(range.verify(&history_root, &fresh, 2));

        // An anchor within one window of the tip collapses to a single tile
        // (the active-client case — no tiling needed).
        let recent = node
            .range_non_inclusion(&fresh, leaves - 1, leaves)
            .unwrap();
        assert_eq!(recent.tiles.len(), 1);
        assert!(recent.verify(&history_root, &fresh, 2));
    }

    #[test]
    fn range_non_inclusion_fails_for_a_nullifier_spent_mid_range() {
        // sigil(3) lands in block 3, inside the [1, tip] range — the tile whose
        // window covers that block carries it, so its non-inclusion fails and
        // the whole range is rejected.
        let mut node = archival_node(2);
        for i in 1..=6u128 {
            node.ingest_block(i as u32, [bundle(&[i])]);
        }
        let history_root = node.root().smt_history.unwrap();
        let leaves = node.history_leaf_count();
        let spent = sigil(3).nullifier();

        let range = node.range_non_inclusion(&spent, 1, leaves).unwrap();
        assert!(!range.verify(&history_root, &spent, 2));
    }

    #[test]
    fn range_non_inclusion_rejects_a_gap_and_a_tampered_ordinal() {
        let mut node = archival_node(2);
        for i in 1..=6u128 {
            node.ingest_block(i as u32, [bundle(&[i])]);
        }
        let history_root = node.root().smt_history.unwrap();
        let leaves = node.history_leaf_count();
        let fresh = sigil(99).nullifier();

        // Dropping a middle tile leaves an uncovered stretch: the coverage
        // (overlap) check must reject it, even though the surviving tiles still
        // individually verify.
        let mut gapped = node.range_non_inclusion(&fresh, 1, leaves).unwrap();
        gapped.tiles.remove(1);
        assert!(!gapped.verify(&history_root, &fresh, 2));

        // A tile whose claimed ordinal is moved (to fake coverage) fails,
        // because the ordinal is bound into its history-MMR proof.
        let mut forged = node.range_non_inclusion(&fresh, 1, leaves).unwrap();
        forged.tiles[0].ordinal += 1;
        assert!(!forged.verify(&history_root, &fresh, 2));
    }

    #[test]
    fn range_non_inclusion_is_none_when_an_older_hop_is_pruned() {
        // A pruned node (retention just past the window) cannot reach back to an
        // old anchor: the first hop's window is gone, so it returns None and a
        // client must fall back to an archive.
        let mut pruned = Ledger::<FullState>::new(LedgerConfig::with_retention(2, 4));
        let mut archive = archival_node(2);
        for i in 1..=10u128 {
            pruned.ingest_block(i as u32, [bundle(&[i])]);
            archive.ingest_block(i as u32, [bundle(&[i])]);
        }
        let leaves = pruned.history_leaf_count(); // 10
        let fresh = sigil(99).nullifier();

        // Anchor at the very first leaf is beyond the pruned node's retention…
        assert!(pruned.range_non_inclusion(&fresh, 1, leaves).is_none());
        // …but the archive still tiles the whole gap.
        let range = archive.range_non_inclusion(&fresh, 1, leaves).unwrap();
        assert!(range.verify(&archive.root().smt_history.unwrap(), &fresh, 2));
    }

    #[test]
    fn range_non_inclusion_with_unit_window_needs_one_tile_per_block() {
        // B = 1: every tile covers exactly one ordinal, so the range must carry
        // one tile per block and coverage is the tightest (advance by exactly 1).
        let mut node = archival_node(1);
        for i in 1..=5u128 {
            node.ingest_block(i as u32, [bundle(&[i])]);
        }
        let history_root = node.root().smt_history.unwrap();
        let leaves = node.history_leaf_count(); // 5
        let fresh = sigil(99).nullifier();

        let range = node.range_non_inclusion(&fresh, 1, leaves).unwrap();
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
            node.ingest_block(i as u32, [bundle(&[i])]);
        }
        let history_root = node.root().smt_history.unwrap();
        let leaves = node.history_leaf_count(); // 4
        let fresh = sigil(99).nullifier();

        let range = node.range_non_inclusion(&fresh, leaves, leaves).unwrap();
        assert_eq!(range.tiles.len(), 1);
        assert_eq!(range.anchor_leaves, range.tip_leaves);
        assert!(range.verify(&history_root, &fresh, 2));
    }

    #[test]
    fn range_non_inclusion_verify_rejects_malformed_shapes() {
        // The early-return guards need no real tiles/root to exercise.
        let root = [0u8; 32];
        let n = sigil(1).nullifier();
        let tile = || RangeNonInclusion {
            anchor_leaves: 1,
            tip_leaves: 2,
            tiles: Vec::new(),
        };
        // Empty tiles.
        assert!(!tile().verify(&root, &n, 2));
        // Anchor at zero leaves (unanchored — no chainable history).
        assert!(
            !RangeNonInclusion {
                anchor_leaves: 0,
                tip_leaves: 2,
                tiles: Vec::new(),
            }
            .verify(&root, &n, 2)
        );
        // Anchor after the tip.
        assert!(
            !RangeNonInclusion {
                anchor_leaves: 5,
                tip_leaves: 2,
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
            node.ingest_block(i as u32, [bundle(&[i])]);
        }
        let history_root = node.root().smt_history.unwrap();
        let leaves = node.history_leaf_count();
        let fresh = sigil(99).nullifier();
        let range = node.range_non_inclusion(&fresh, 1, leaves).unwrap();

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
            node.ingest_block(i as u32, [bundle(&[i])]);
        }
        let history_root = node.root().smt_history.unwrap();
        let leaves = node.history_leaf_count();
        let fresh = sigil(99).nullifier();
        let mut range = node.range_non_inclusion(&fresh, 1, leaves).unwrap();

        // Blow up every wire field the coverage arithmetic touches.
        range.anchor_leaves = u64::MAX;
        range.tip_leaves = u64::MAX;
        range.tiles[0].ordinal = u64::MAX;
        assert!(!range.verify(&history_root, &fresh, 2));
    }

    #[test]
    fn disk_node_reloads_state_and_cursor_on_reopen() {
        let dir = std::env::temp_dir().join("scsv_fullnode_persist_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(4);

        let (root, cursor) = {
            let mut node = Ledger::<FullState>::open(config, dir.clone()).unwrap();
            node.commit_block(1, [1u8; 32], [bundle(&[1, 2])]).unwrap();
            node.commit_block(2, [2u8; 32], [bundle(&[3])]).unwrap();
            assert!(node.state().is_spent(&sigil(1).nullifier()));
            (node.root(), node.cursor().unwrap())
        };

        // Reopen from disk: spent nullifiers, the cursor, and the MMR/SMT roots
        // all survive.
        let node = Ledger::<FullState>::open(config, dir.clone()).unwrap();
        assert!(node.state().is_spent(&sigil(1).nullifier()));
        assert!(node.state().is_spent(&sigil(3).nullifier()));
        assert!(!node.state().is_spent(&sigil(99).nullifier()));
        assert_eq!(node.cursor().unwrap(), cursor);
        assert_eq!(node.cursor().unwrap().height, 2);
        assert_eq!(node.cursor().unwrap().block_hash, [2u8; 32]);
        assert_eq!(node.root(), root);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_discards_un_checkpointed_mmr_appends() {
        let dir = std::env::temp_dir().join("scsv_ledger_crash_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(8);

        // Commit block 1 (checkpointed).
        let root_after_1 = {
            let mut ledger = Ledger::<FullState>::open(config, dir.clone()).unwrap();
            ledger.commit_block(1, [1u8; 32], [bundle(&[1])]).unwrap();
            ledger.root()
        };

        // Simulate a crash: ingest block 2 into the MMR files WITHOUT
        // checkpointing (ingest_block does not update the sidecar).
        {
            let mut ledger = Ledger::<FullState>::open(config, dir.clone()).unwrap();
            ledger.ingest_block(2, [bundle(&[2])]);
        }

        // Reopen: the un-checkpointed block-2 append is truncated away, so the
        // MMR/SMT roots match the checkpointed 1-block state.
        let mut reopened = Ledger::<FullState>::open(config, dir.clone()).unwrap();
        assert_eq!(reopened.root(), root_after_1);

        // Re-ingesting block 2 now yields a clean 2-block state — no double
        // append (which would diverge the MMR root).
        reopened.commit_block(2, [2u8; 32], [bundle(&[2])]).unwrap();
        let mut clean = Ledger::<FullState>::new(config);
        clean.ingest_block(1, [bundle(&[1])]);
        clean.ingest_block(2, [bundle(&[2])]);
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
            let mut ledger = Ledger::<FullState>::open(config, dir.clone()).unwrap();
            ledger.ingest_block(1, [bundle(&[1])]);
        }

        // Reopen: with no sidecar, the un-checkpointed appends are discarded,
        // so the node resumes from an empty ledger and re-scans block 1 once.
        let mut reopened = Ledger::<FullState>::open(config, dir.clone()).unwrap();
        assert_eq!(reopened.root(), Ledger::<FullState>::new(config).root());
        assert_eq!(reopened.cursor(), None);

        reopened.commit_block(1, [1u8; 32], [bundle(&[1])]).unwrap();
        let mut clean = Ledger::<FullState>::new(config);
        clean.ingest_block(1, [bundle(&[1])]);
        assert_eq!(reopened.root(), clean.root());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
