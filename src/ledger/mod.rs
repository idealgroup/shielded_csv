//! The ledger: consumes DA blocks, validates sigils, and maintains the
//! consensus accumulators. A *full node* is a service that runs one of these.
//!
//! [`Ledger`] is generic over its [`LedgerState`], so the accumulators it
//! maintains are picked at the type level and unsupported queries are
//! compile errors, mirroring the capability split of the accumulator traits:
//!
//! - [`NonInclusionOnly`]: SMT over the nullifiers of the last
//!   [`LedgerConfig::window_blocks`] nullifier-bearing DA blocks, the
//!   SMT-history MMR, and a **peaks-only** inclusion MMR ([`PeakMmr`] — the
//!   root without the nodes); serves non-inclusion proofs and enforces
//!   uniqueness (the pruned / vRPC shape).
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
pub mod sigil_log;
pub mod smt;
mod store;

use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use secp256k1::{Keypair, Message, SECP256K1, SecretKey, XOnlyPublicKey, schnorr};
use serde::{Deserialize, Serialize};

use crate::claim::sigil::{Bundle, decode_bundle};
use crate::hash::Digest;
use crate::ledger::accumulator::{
    Accumulator, InclusionAccumulator, NonInclusionAccumulator, RemovableAccumulator,
};
use crate::ledger::mmr::{MmrAccumulator, MmrConsistencyProof, MmrInclusionProof, PeakMmr};
use crate::ledger::sigil_log::{SigilLog, SigilRecord};
use crate::ledger::smt::{
    CompiledInclusionProof, CompiledNonInclusionProof, SmtAccumulator, SmtNonInclusionProof, key_of,
};
use crate::resource::id::PublicKey;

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

    /// Retain *all* history (an archive: every SMT-history checkpoint and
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

/// A ledger block height.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub struct BlockHeight(pub u32);

/// A moment in ledger history, identified by how many SMT-history leaves (one
/// per nullifier-bearing block) existed at that moment.
///
/// This is the coordinate lifetime-uniqueness ranges are anchored in — "the
/// ledger as of when it had N leaves" names a prefix of the append-only
/// history, the same way a consistency proof does. It is a *count*, not an
/// index: [`HistoryPoint::GENESIS`] (zero leaves, "before any history") is a
/// valid point that contains no leaf, and the newest leaf at a non-genesis
/// point has the 0-based **ordinal** `leaf_count - 1`
/// ([`Self::tip_ordinal`] — the coordinate
/// [`HistoricalNonInclusion::ordinal`] and the tile-coverage arithmetic work
/// in). Keeping the ±1 conversion here, in one place, is the point of the
/// type.
///
/// Serializes transparently as the bare leaf count, so it is
/// wire-compatible with a `u64` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HistoryPoint(u64);

impl HistoryPoint {
    /// Before any history: the empty ledger, zero leaves.
    pub const GENESIS: Self = Self(0);

    /// The point at which the SMT-history MMR had `leaves` leaves.
    pub const fn at_leaf_count(leaves: u64) -> Self {
        Self(leaves)
    }

    /// The number of SMT-history leaves at this point.
    pub const fn leaf_count(self) -> u64 {
        self.0
    }

    /// The 0-based ordinal of the newest leaf at this point, or `None` at
    /// [`Self::GENESIS`] (no leaf exists to have an ordinal).
    pub const fn tip_ordinal(self) -> Option<u64> {
        self.0.checked_sub(1)
    }
}

impl std::fmt::Display for HistoryPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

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

    /// A 32-byte digest over [`Self::commitment_bytes`] — a single
    /// hash identifying this root, e.g. for a sigil's anchor (see
    /// [`crate::claim::sigil::Sigil::anchor`]).
    pub fn digest(&self) -> Digest {
        crate::hash::hash_bytes(&self.commitment_bytes())
    }

    /// The BIP340 message a validator signs to attest this root.
    pub fn signing_message(&self) -> Message {
        Message::from_digest(self.digest())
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

/// The accumulator state a full node maintains; implementations decide which
/// capabilities they support.
pub trait LedgerState: Default {
    /// Append the nullifiers of a newly validated block to the *window*
    /// (non-inclusion) side. Uniqueness needs nothing but the nullifier, so
    /// this half of ingestion never sees a sigil's commitment or signature.
    fn apply(&mut self, nullifiers: &[Digest]);

    /// Append a newly validated block's sigils to the *inclusion* side — the
    /// full-history MMR, whose leaf commits to the whole sigil *and its
    /// publisher* (see [`inclusion_leaf`](crate::claim::sigil::inclusion_leaf)),
    /// plus the [`SigilLog`] holding the leaves' preimages.
    ///
    /// Defaults to a no-op: a pruned state maintains no inclusion accumulator,
    /// so it has nowhere to put a sigil and never needs one.
    fn apply_inclusion(&mut self, _sigils: &[SigilRecord]) {}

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

    /// Check the reloaded on-disk state hangs together, after
    /// [`LedgerState::open`] and the crash-consistency truncation. Defaults to
    /// no checks.
    fn check_reloaded(&self) -> io::Result<()> {
        Ok(())
    }

    /// The MMR's `(leaf_count, node_count)`, for the crash-consistency
    /// checkpoint, or `None` for states without an MMR.
    fn mmr_counts(&self) -> Option<(u64, u64)>;

    /// Truncate the MMR — and the sigil log behind its leaves — to
    /// `leaves`/`nodes` (a no-op for states without one).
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

    /// The live window SMT, if this state maintains one — what grid-snapshot
    /// persistence reads at commit time (see [`SnapshotStore`]).
    fn window_smt(&self) -> Option<&SmtAccumulator> {
        None
    }

    /// The peaks-only inclusion MMR, for states that keep the inclusion root
    /// without its nodes. Checkpointed in the sidecar — atomically with the
    /// scan cursor, so a crash can never leave peaks ahead of (or behind) the
    /// blocks the cursor says were ingested. `None` for states whose full MMR
    /// persists itself ([`FullState`]).
    fn inclusion_peaks(&self) -> Option<&PeakMmr> {
        None
    }

    /// Restore the peaks-only inclusion MMR from a sidecar checkpoint (a
    /// no-op for states without one).
    fn restore_inclusion_peaks(&mut self, _peaks: PeakMmr) {}
}

/// The SMT-history MMR leaf item for (`height`, `smt_root`): the height is
/// bound into the leaf so a verifier knows *which* block a historical root
/// belongs to.
pub fn history_leaf(height: u32, smt_root: &Digest) -> Digest {
    let mut preimage = [0u8; 36];
    preimage[..4].copy_from_slice(&height.to_le_bytes());
    preimage[4..].copy_from_slice(smt_root);
    crate::hash::hash_bytes(&preimage)
}

/// Subdirectory holding the SMT-history MMR's files.
const HISTORY_DIR: &str = "smt_history";

/// SMT over the nullifiers of the last `B` nullifier-bearing blocks, the MMR
/// of historical per-block SMT roots, and the **peaks** of the full-history
/// inclusion MMR.
///
/// The peaks are what make this shape's signed root commit to all three
/// accumulators, like a full node's: appending needs only the O(log n) peak
/// digests, so a pruned node can maintain the inclusion *root* — the spec has
/// every full node do so — while inclusion proof *service* stays with
/// [`FullState`] / the archive (proofs need the discarded nodes).
#[derive(Default)]
pub struct NonInclusionOnly {
    pub smt: SmtAccumulator,
    pub history: MmrAccumulator,
    pub inclusion_peaks: PeakMmr,
}

impl LedgerState for NonInclusionOnly {
    fn apply(&mut self, nullifiers: &[Digest]) {
        self.smt.batch_append(nullifiers.iter().copied());
    }

    fn apply_inclusion(&mut self, sigils: &[SigilRecord]) {
        self.inclusion_peaks
            .batch_append(sigils.iter().map(SigilRecord::inclusion_leaf));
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
            inclusion: Some(self.inclusion_peaks.get_root()),
            non_inclusion: Some(self.smt.get_root()),
            smt_history: Some(self.history.get_root()),
        }
    }

    fn open(dir: &Path) -> io::Result<Self> {
        // The SMT is bounded (last B blocks) and reconstructed from the window,
        // so a pruned node keeps it in RAM; the root history persists. The
        // inclusion peaks are restored from the sidecar checkpoint (see
        // [`LedgerState::restore_inclusion_peaks`]) — they cannot be rebuilt
        // from the window, which reaches only `retention_blocks` back.
        Ok(Self {
            smt: SmtAccumulator::new(),
            history: MmrAccumulator::open(&dir.join(HISTORY_DIR))?,
            inclusion_peaks: PeakMmr::new(),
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

    fn window_smt(&self) -> Option<&SmtAccumulator> {
        Some(&self.smt)
    }

    fn inclusion_peaks(&self) -> Option<&PeakMmr> {
        Some(&self.inclusion_peaks)
    }

    fn restore_inclusion_peaks(&mut self, peaks: PeakMmr) {
        self.inclusion_peaks = peaks;
    }
}

/// MMR + SMT + SMT-root history: the full node state.
#[derive(Default)]
pub struct FullState {
    /// The full-history inclusion MMR. Its leaves are *sigil* commitments
    /// ([`inclusion_leaf`](crate::claim::sigil::inclusion_leaf)), not bare
    /// nullifiers.
    pub mmr: MmrAccumulator,
    pub smt: SmtAccumulator,
    pub history: MmrAccumulator,
    /// The preimages of `mmr`'s leaves, in the same order — what lets this node
    /// serve an inclusion proof a verifier can actually recompute the leaf
    /// from. See [`SigilLog`].
    pub sigils: SigilLog,
}

impl LedgerState for FullState {
    fn apply(&mut self, nullifiers: &[Digest]) {
        self.smt.batch_append(nullifiers.iter().copied());
    }

    fn apply_inclusion(&mut self, sigils: &[SigilRecord]) {
        self.mmr
            .batch_append(sigils.iter().map(SigilRecord::inclusion_leaf));
        self.sigils.extend(sigils);
        debug_assert_eq!(
            self.mmr.leaf_count(),
            self.sigils.len(),
            "the sigil log must stay in step with the MMR's leaves"
        );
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
            sigils: SigilLog::open(dir)?,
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
        // The log is indexed by MMR leaf index, so it rolls back with it —
        // otherwise a crash-recovered node would answer inclusion queries from
        // sigils whose leaves it just discarded.
        self.sigils.truncate(leaves);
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

    fn window_smt(&self) -> Option<&SmtAccumulator> {
        Some(&self.smt)
    }

    fn check_reloaded(&self) -> io::Result<()> {
        // The sigil log is indexed by MMR leaf index, so the two counts must
        // agree. They can only diverge on a data directory written before the
        // MMR leaf bound the whole sigil (its leaves were bare nullifiers and
        // there was no log at all) — refuse it loudly rather than serve
        // inclusion proofs whose leaves nobody can reopen.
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
    /// The consensus window `B` this checkpoint was written under. The window
    /// deque and the recorded history leaves are only meaningful for that `B`;
    /// reopening with a different one would silently rebuild an SMT root that
    /// diverges from consensus, so [`Ledger::open`] rejects a mismatch.
    /// `None` only in a freshly defaulted (never saved) sidecar.
    window_blocks: Option<u32>,
    /// The peaks-only inclusion MMR of a pruned state, or `None` for states
    /// with a self-persisting full MMR. Living in the sidecar keeps it atomic
    /// with the cursor: a crash between an append and a checkpoint reopens at
    /// the old peaks *and* the old cursor, so re-ingesting the block cannot
    /// double-append.
    inclusion_peaks: Option<PeakMmr>,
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
    /// Materialized historical window SMTs for historical/range proofs (see
    /// [`SnapshotCache`]). Interior mutability because the query surface takes
    /// `&self`; the ledger itself is shared behind [`SharedLedger`]'s mutex,
    /// so this inner lock is uncontended.
    snapshots: std::sync::Mutex<SnapshotCache>,
    /// Write-once grid snapshot files (see [`SnapshotStore`]); `None` for an
    /// in-memory node.
    snapshot_store: Option<SnapshotStore>,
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
        // A pruned state's inclusion peaks come straight from the checkpoint
        // (nothing to truncate — the sidecar is atomic with the cursor).
        if let Some(peaks) = sidecar.inclusion_peaks.take() {
            state.restore_inclusion_peaks(peaks);
        }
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
        state.check_reloaded()?;
        Ok(Self {
            config,
            state,
            window: sidecar.window,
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
    /// no-op for in-memory nodes and window-less states.
    fn persist_grid_snapshot(&self) -> io::Result<()> {
        let (Some(store), Some(smt), Some((leaves, _))) = (
            &self.snapshot_store,
            self.state.window_smt(),
            self.state.history_counts(),
        ) else {
            return Ok(());
        };
        // `leaves` history leaves means tip ordinal `leaves - 1`; on-grid ⇔
        // `(leaves - 1) ≡ B-1 (mod B)` ⇔ `leaves % B == 0`.
        if leaves == 0 || leaves % self.config.window_blocks as u64 != 0 {
            return Ok(());
        }
        let (height, _) = self
            .window
            .back()
            .expect("a recorded history leaf implies a retained window entry");
        store.save(leaves - 1, *height, smt)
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
            window_blocks: Some(self.config.window_blocks),
            inclusion_peaks: self.state.inclusion_peaks().cloned(),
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
                    && !self.state.is_spent(&nullifier)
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

        // The inclusion side commits to the whole sigil, the window side to the
        // bare nullifier.
        self.state.apply_inclusion(&accepted);
        self.state.apply(&nullifiers);
        let accepted_count = accepted.len();
        // Only blocks that contributed a nullifier occupy a window slot, so
        // empty or fully rejected blocks never advance the window. Expiry
        // runs after the push: the window at check time was the previous
        // `window_blocks` nullifier-bearing blocks.
        if !nullifiers.is_empty() {
            self.window.push_back((height, nullifiers));
            // Consensus expiry: entries sliding past B leave the SMT (but stay
            // retained in the deque, marked by `expired_prefix`).
            while self.window.len() - self.expired_prefix > self.config.window_blocks as usize {
                // `window` and `state` are disjoint fields, so the SMT can drop
                // the expiring block's nullifiers without cloning them out.
                self.state.expire(&self.window[self.expired_prefix].1);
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
            publishers,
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
/// Range endpoints are [`HistoryPoint`]s (leaf counts, 1-based); a window
/// snapshot's **ordinal** ([`HistoricalNonInclusion::ordinal`]) is its 0-based
/// leaf index. Ranges are requested in points and checked in ordinals;
/// [`HistoryPoint::tip_ordinal`] is the one conversion between them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeNonInclusion {
    /// The account's anchor point; its [`tip_ordinal`](HistoryPoint::tip_ordinal)
    /// is the first ordinal the range must cover. [`HistoryPoint::GENESIS`] is
    /// not a valid anchor (there is no ordinal before the first leaf — a
    /// from-birth range anchors at leaf count 1 instead).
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
    /// `window_blocks` **must be the true consensus `B`**. A snapshot's SMT root
    /// does not reveal how many blocks it aggregated, so `verify` trusts the
    /// caller for that width: passing a `B` *larger* than consensus accepts a
    /// gapped range (tiles spaced by the larger `B` while each covers only the
    /// true, smaller window — leaving uncovered blocks). Callers must hardcode
    /// the genuine consensus `B`, never a server-advertised one. A `B` *smaller*
    /// than consensus only over-rejects honest ranges (a liveness cost).
    pub fn verify(&self, history_root: &Digest, nullifier: &Digest, window_blocks: u32) -> bool {
        // A genesis anchor is unexpressible (no ordinal exists before the
        // first leaf), so it is rejected here like the empty range it is.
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

    /// A membership proof that `nullifier` IS in the current consensus window
    /// `B` (the live SMT — retention keeps older entries in the deque but does
    /// not put them back here), or `None` if it is not (never spent, or
    /// already expired from the window).
    fn compiled_inclusion_proof(&self, nullifier: &Digest) -> Option<CompiledInclusionProof>;

    /// A [`HistoricalNonInclusion`] as of nullifier-bearing block `height`,
    /// or `None` if `height` bears no nullifiers or is out of retention.
    fn historical_non_inclusion(
        &self,
        nullifier: &Digest,
        height: u32,
    ) -> Option<HistoricalNonInclusion>;

    /// A [`RangeNonInclusion`] for `nullifier` over the history range
    /// `[from, to]` — the lifetime-uniqueness proof, tiled from window
    /// snapshots one `B`-block hop at a time. `None` if the range is
    /// empty/out of range, or an older hop has been pruned beyond retention
    /// (the caller falls back to an archive).
    fn range_non_inclusion(
        &self,
        nullifier: &Digest,
        from: HistoryPoint,
        to: HistoryPoint,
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

/// Subdirectory holding persisted grid snapshots.
const SNAPSHOTS_DIR: &str = "snapshots";

/// Write-once disk store of materialized window snapshots, one file per *grid*
/// SMT-history ordinal (`ordinal ≡ B−1 (mod B)`, the tile grid of
/// [`prove_range`]). Saved at commit time, when the live SMT *is* the newest
/// snapshot — persisting costs serialization only, no hashing — and loaded on
/// a RAM-cache miss, which beats an O(B) rebuild by orders of magnitude (each
/// SMT insert is dozens of hashes; a reload hashes nothing).
///
/// Files are immutable once written: a snapshot's content is a pure function
/// of its ordinal on the deterministic consensus history, so a re-ingest after
/// crash recovery would recreate equivalent content, and [`Self::save`] skips
/// existing files. Loads are authenticated against the SMT-history MMR before
/// use ([`tile_at_ordinal`]), so a stale or foreign file degrades to a miss,
/// never a wrong proof.
///
/// The store is append-only and unbounded (like the archival MMR): grid
/// windows are disjoint, so its total size is one copy of the full nullifier
/// history plus tree overhead. That growth is why it is an *archive*
/// capability, enabled by [`LedgerConfig::persist_snapshots`]
/// ([`LedgerConfig::unbounded_retention`] sets it): a vRPC persists nothing
/// here and keeps its serving reach bounded by `retention_blocks`.
struct SnapshotStore {
    dir: PathBuf,
}

impl SnapshotStore {
    fn open(ledger_dir: &Path) -> io::Result<Self> {
        let dir = ledger_dir.join(SNAPSHOTS_DIR);
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    fn path(&self, ordinal: u64) -> PathBuf {
        self.dir.join(format!("{ordinal:016x}.smt"))
    }

    /// Persist the snapshot at `ordinal`, tagged with the block `height` its
    /// history leaf binds. A no-op if the file exists (write-once).
    fn save(&self, ordinal: u64, height: u32, smt: &SmtAccumulator) -> io::Result<()> {
        let path = self.path(ordinal);
        if path.exists() {
            return Ok(());
        }
        let bytes = crate::wire::encode(&(height, smt.to_snapshot_bytes()));
        // Atomic write: a crash mid-write leaves only the tmp file, so a
        // present final file is always complete.
        let tmp = path.with_extension("tmp");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    }

    /// Load the snapshot at `ordinal` with its recorded height, or `None` if
    /// absent or undecodable. The caller must authenticate the result against
    /// the SMT-history MMR — the file is not self-certifying.
    fn load(&self, ordinal: u64) -> Option<(u32, SmtAccumulator)> {
        let bytes = std::fs::read(self.path(ordinal)).ok()?;
        let (height, smt_bytes): (u32, Vec<u8>) = crate::wire::decode_exact(&bytes)?;
        Some((height, SmtAccumulator::from_snapshot_bytes(&smt_bytes)?))
    }
}

/// How many materialized historical window SMTs a ledger keeps in RAM for
/// serving historical/range non-inclusion proofs. Each entry holds up to `B`
/// blocks of nullifiers. Grid-aligned range tiling (see [`prove_range`]) means
/// every client's range request addresses the same snapshots, so a handful
/// amortize the loads/rebuilds across all requests.
const SNAPSHOT_CACHE_ENTRIES: usize = 8;

/// Snapshots within this many ordinals of the tip are protected from
/// eviction: young blocks are the ones active clients hit constantly
/// (confirming recent spends), so a dormant client's scan over old history
/// must not flush them. Strictly less than [`SNAPSHOT_CACHE_ENTRIES`] so old
/// tiles always keep some LRU room.
const SNAPSHOT_RECENT_PROTECTED: u64 = 4;

/// Cache of materialized window snapshots, keyed by SMT-history ordinal:
/// LRU, except that the newest [`SNAPSHOT_RECENT_PROTECTED`] ordinals are
/// protected from eviction (see there). A snapshot's content is a pure
/// function of its ordinal (the window of the `B` blocks ending there), so a
/// cached entry never goes stale — new blocks only add new ordinals, and
/// crash-recovery truncation happens in [`Ledger::open`], where the cache
/// starts empty. Eviction only costs a rebuild. Lookup is a linear scan; the
/// capacity is a handful.
#[derive(Default)]
struct SnapshotCache {
    /// `(ordinal, block height, snapshot)`, most recently used at the back.
    entries: VecDeque<(u64, u32, SmtAccumulator)>,
}

impl SnapshotCache {
    /// The snapshot at `ordinal` (with the height its history leaf binds),
    /// materializing (and caching) via `materialize` on a miss. `None` if
    /// materialization fails (no disk file and the window is pruned beyond
    /// retention); failures are not cached. `tip_ordinal` (the newest history
    /// ordinal) decides which entries count as protected young blocks.
    fn get_or_try_insert(
        &mut self,
        ordinal: u64,
        tip_ordinal: u64,
        materialize: impl FnOnce() -> Option<(u32, SmtAccumulator)>,
    ) -> Option<(u32, &SmtAccumulator)> {
        if let Some(i) = self.entries.iter().position(|(o, ..)| *o == ordinal) {
            let entry = self.entries.remove(i).expect("position is in bounds");
            self.entries.push_back(entry);
        } else {
            let (height, snapshot) = materialize()?;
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
            self.entries.push_back((ordinal, height, snapshot));
        }
        let (_, height, snapshot) = self.entries.back().expect("entry was just pushed");
        Some((*height, snapshot))
    }
}

/// Rebuild the window SMT as of the retained entry at `idx` — the O(B)
/// materialization the snapshot cache amortizes. `None` if the window at that
/// time (the `B` entries ending at `idx`) is no longer fully retained.
fn rebuild_snapshot(
    window: &VecDeque<(u32, Vec<Digest>)>,
    deque_start: u64,
    window_blocks: u32,
    idx: usize,
) -> Option<SmtAccumulator> {
    let ordinal = deque_start + idx as u64;
    // The window at that time covered ordinals (ordinal-B, ordinal]; all of
    // them must still be retained to rebuild the snapshot.
    let start_ordinal = ordinal.saturating_sub(window_blocks as u64 - 1);
    if start_ordinal < deque_start {
        return None;
    }
    let start_idx = (start_ordinal - deque_start) as usize;
    let mut snapshot = SmtAccumulator::new();
    for (_, nullifiers) in window.iter().skip(start_idx).take(idx - start_idx + 1) {
        snapshot.batch_append(nullifiers.iter().copied());
    }
    Some(snapshot)
}

/// The read-side inputs of the historical/range provers: the retained deque,
/// the accumulators, the live window SMT (which *is* the newest snapshot),
/// the optional disk snapshot store, and the consensus window. Bundled so the
/// tier chain in [`tile_at_ordinal`] has one signature instead of six.
struct ProofContext<'a> {
    window: &'a VecDeque<(u32, Vec<Digest>)>,
    history: &'a MmrAccumulator,
    live_smt: &'a SmtAccumulator,
    store: Option<&'a SnapshotStore>,
    window_blocks: u32,
}

/// Prove `nullifier`'s non-inclusion in the window snapshot as of the retained
/// entry at `height`, plus the history-MMR inclusion of that snapshot root.
/// The height is resolved through the retained deque, so this reaches at most
/// `retention_blocks` back (unlike a grid tile, which [`tile_at_ordinal`] can
/// also serve from the disk store).
fn prove_historical(
    ctx: &ProofContext<'_>,
    cache: &mut SnapshotCache,
    nullifier: &Digest,
    height: u32,
) -> Option<HistoricalNonInclusion> {
    let idx = ctx.window.iter().position(|(h, _)| *h == height)?;
    // Global ordinal of this entry among all checkpoints ever recorded: one
    // history leaf is appended per nullifier-bearing block, so the deque's
    // last entry has ordinal `leaf_count - 1`.
    let deque_start = ctx.history.leaf_count() - ctx.window.len() as u64;
    tile_at_ordinal(ctx, cache, nullifier, deque_start + idx as u64)
}

/// Prove `nullifier`'s non-inclusion in the window snapshot at SMT-history
/// `ordinal`, plus the history-MMR inclusion of that snapshot root. The
/// snapshot comes from the cheapest tier that can produce it: the live SMT
/// (tip ordinal), the RAM cache, the disk store (grid ordinals), or an O(B)
/// rebuild from the retained deque. `None` when no tier reaches `ordinal`
/// (pruned beyond retention with no persisted grid file).
fn tile_at_ordinal(
    ctx: &ProofContext<'_>,
    cache: &mut SnapshotCache,
    nullifier: &Digest,
    ordinal: u64,
) -> Option<HistoricalNonInclusion> {
    let leaf_count = ctx.history.leaf_count();
    if ordinal >= leaf_count {
        return None;
    }
    let tip_ordinal = leaf_count - 1;
    let key = key_of(nullifier);

    // Tip tile: the live SMT is exactly the newest snapshot — serve it
    // directly. This matters: the tip moves every block, so it can never be
    // pre-persisted, and rebuilding it would put an O(B) cost on every range.
    if ordinal == tip_ordinal {
        let (height, _) = ctx.window.back()?;
        let smt_root = ctx.live_smt.get_root();
        debug_assert_eq!(
            ctx.history.retrieve(&ordinal),
            Some(history_leaf(*height, &smt_root)),
            "live SMT must match the recorded tip history leaf"
        );
        return Some(HistoricalNonInclusion {
            height: *height,
            ordinal,
            smt_root,
            smt_proof: ctx.live_smt.get_non_inclusion_proof(&key).compile(&key),
            history_proof: ctx.history.get_inclusion_proof(&ordinal)?,
        });
    }

    let recorded_leaf = ctx.history.retrieve(&ordinal)?;
    let deque_start = leaf_count - ctx.window.len() as u64;
    let (height, snapshot) = cache.get_or_try_insert(ordinal, tip_ordinal, || {
        // Disk tier: a persisted grid snapshot, accepted only if its claimed
        // (height, root) hash to the consensus-recorded history leaf — a
        // stale or foreign file degrades to a miss, never a wrong snapshot.
        if let Some((height, snapshot)) = ctx.store.and_then(|store| store.load(ordinal))
            && history_leaf(height, &snapshot.get_root()) == recorded_leaf
        {
            return Some((height, snapshot));
        }
        // Rebuild tier: replay the retained deque, retention permitting.
        let idx = usize::try_from(ordinal.checked_sub(deque_start)?).ok()?;
        let (height, _) = ctx.window.get(idx)?;
        let snapshot = rebuild_snapshot(ctx.window, deque_start, ctx.window_blocks, idx)?;
        // Backfill the write-once store (grid ordinals only) so this rebuild
        // never happens again; best-effort — a failed write only means the
        // next miss rebuilds too.
        if (ordinal + 1).is_multiple_of(ctx.window_blocks as u64)
            && let Some(store) = ctx.store
        {
            let _ = store.save(ordinal, *height, &snapshot);
        }
        Some((*height, snapshot))
    })?;
    let smt_root = snapshot.get_root();
    // Sanity in debug; fails *closed* in release: if a rebuild bug made
    // `smt_root` disagree with the recorded leaf, `history_leaf(height, smt_root)`
    // simply won't be the leaf committed at `ordinal`, so the resulting tile is
    // unverifiable (a liveness failure) rather than a false accept. (The disk
    // tier is already checked against `recorded_leaf` above, even in release.)
    debug_assert_eq!(
        recorded_leaf,
        history_leaf(height, &smt_root),
        "materialized snapshot must match the recorded history leaf"
    );
    Some(HistoricalNonInclusion {
        height,
        ordinal,
        smt_root,
        smt_proof: snapshot.get_non_inclusion_proof(&key).compile(&key),
        history_proof: ctx.history.get_inclusion_proof(&ordinal)?,
    })
}

/// Assemble a [`RangeNonInclusion`] proving `nullifier` absent over the
/// ordinal range `[from.tip_ordinal(), to.tip_ordinal()]` — one window tile
/// per `B`-block hop, spaced so the windows tile the range with no gap. `None`
/// if the range is empty/invalid, or if an older hop is out of reach (no
/// persisted grid snapshot and pruned beyond retention — the caller falls
/// back to an archive).
///
/// Tiles sit on a fixed grid — ordinals `≡ B-1 (mod B)`, i.e. exact-`B`
/// partitions of history — plus one final tile at the tip. The verifier only
/// requires ≤ `B` spacing, which the grid satisfies for *any* anchor (every
/// `B`-wide interval contains exactly one grid point), so anchoring tiles to
/// the grid instead of the request's anchor makes every client's range address
/// the *same* snapshots — served from the [`SnapshotCache`] / the write-once
/// [`SnapshotStore`] instead of per-request O(B) rebuilds.
fn prove_range(
    ctx: &ProofContext<'_>,
    cache: &mut SnapshotCache,
    nullifier: &Digest,
    from: HistoryPoint,
    to: HistoryPoint,
) -> Option<RangeNonInclusion> {
    let (anchor, tip) = (from.tip_ordinal()?, to.tip_ordinal()?);
    if anchor > tip || to.leaf_count() > ctx.history.leaf_count() {
        return None;
    }
    let b = ctx.window_blocks as u64;

    let mut tiles = Vec::new();
    // The smallest grid ordinal covering the anchor (≤ anchor + B - 1, so its
    // window [o-B+1, o] contains the anchor), then advance by exactly `B`
    // while still short of the tip; the final tile is the tip itself. When the
    // first grid point already reaches past the tip the single tip tile covers
    // the whole (sub-window-sized) range.
    let mut o = anchor + (b - 1 - anchor % b);
    loop {
        let target = o.min(tip);
        tiles.push(tile_at_ordinal(ctx, cache, nullifier, target)?);
        if target == tip {
            break;
        }
        o += b;
    }
    Some(RangeNonInclusion {
        anchor: from,
        tip: to,
        tiles,
    })
}

/// Full-history (MMR) queries an archive serves — implemented by every
/// ledger shape that maintains the inclusion accumulator.
pub trait HistoryQueries {
    /// Locate the sigil that spent `nullifier` anywhere in the full history and
    /// prove its inclusion, or `None` if it was never accepted.
    ///
    /// Returns the leaf's *preimage* alongside the Merkle path: the MMR leaf is
    /// `H(nullifier, H(cm(σ), H(sig)))`, so a verifier needs the account-state
    /// commitment and signature to recompute it (see
    /// [`inclusion_leaf`](crate::claim::sigil::inclusion_leaf)).
    fn prove_nullifier_inclusion(
        &self,
        nullifier: &Digest,
    ) -> Option<(SigilRecord, MmrInclusionProof)>;
}

fn prove_in_mmr(state: &FullState, nullifier: &Digest) -> Option<(SigilRecord, MmrInclusionProof)> {
    let (leaf_index, record) = state.sigils.find(nullifier)?;
    debug_assert_eq!(
        state.mmr.retrieve(&leaf_index),
        Some(record.inclusion_leaf()),
        "the sigil log's record must open the MMR leaf at the same index"
    );
    Some((record, state.mmr.get_inclusion_proof(&leaf_index)?))
}

fn compiled_non_inclusion(smt: &SmtAccumulator, nullifier: &Digest) -> CompiledNonInclusionProof {
    let key = key_of(nullifier);
    smt.get_non_inclusion_proof(&key).compile(&key)
}

/// The window accumulators (the non-inclusion SMT and the SMT-history MMR) a
/// [`WindowQueries`] ledger reads. Implemented by every [`LedgerState`] that
/// maintains the non-inclusion side ([`NonInclusionOnly`] and [`FullState`]),
/// so [`WindowQueries`] can be one blanket impl over both shapes.
pub trait HasWindow {
    fn smt(&self) -> &SmtAccumulator;
    fn history(&self) -> &MmrAccumulator;
}

impl HasWindow for NonInclusionOnly {
    fn smt(&self) -> &SmtAccumulator {
        &self.smt
    }
    fn history(&self) -> &MmrAccumulator {
        &self.history
    }
}

impl HasWindow for FullState {
    fn smt(&self) -> &SmtAccumulator {
        &self.smt
    }
    fn history(&self) -> &MmrAccumulator {
        &self.history
    }
}

// One impl for every window-bearing ledger shape (pruned or full): the SMT
// answers the window queries, the SMT-history MMR the historical/range ones.
impl<S: LedgerState + HasWindow> WindowQueries for Ledger<S> {
    fn compiled_non_inclusion_proof(&self, nullifier: &Digest) -> CompiledNonInclusionProof {
        compiled_non_inclusion(self.state.smt(), nullifier)
    }

    fn compiled_inclusion_proof(&self, nullifier: &Digest) -> Option<CompiledInclusionProof> {
        self.state.smt().compiled_inclusion_proof(nullifier)
    }

    fn historical_non_inclusion(
        &self,
        nullifier: &Digest,
        height: u32,
    ) -> Option<HistoricalNonInclusion> {
        prove_historical(
            &self.proof_context(),
            &mut self.snapshots.lock().unwrap(),
            nullifier,
            height,
        )
    }

    fn range_non_inclusion(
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

    fn history_leaf_count(&self) -> u64 {
        self.state.history().leaf_count()
    }

    fn history_consistency_proof(&self, from: u64, to: u64) -> Option<MmrConsistencyProof> {
        self.state.history().consistency_proof_between(from, to)
    }
}

impl HistoryQueries for Ledger<FullState> {
    fn prove_nullifier_inclusion(
        &self,
        nullifier: &Digest,
    ) -> Option<(SigilRecord, MmrInclusionProof)> {
        prove_in_mmr(&self.state, nullifier)
    }
}

impl<S: LedgerState + HasWindow> Ledger<S> {
    pub fn non_inclusion_proof(&self, nullifier: &Digest) -> SmtNonInclusionProof {
        self.state.smt().get_non_inclusion_proof(&key_of(nullifier))
    }

    /// The prover inputs for [`prove_historical`] / [`prove_range`].
    fn proof_context(&self) -> ProofContext<'_> {
        ProofContext {
            window: &self.window,
            history: self.state.history(),
            live_smt: self.state.smt(),
            store: self.snapshot_store.as_ref(),
            window_blocks: self.config.window_blocks,
        }
    }
}

impl Ledger<FullState> {
    pub fn inclusion_proof(&self, leaf_index: u64) -> Option<MmrInclusionProof> {
        self.state.mmr.get_inclusion_proof(&leaf_index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::smt::SmtAccumulator;
    use crate::testing::{bundle, sigil};

    /// Shorthand for [`HistoryPoint::at_leaf_count`].
    fn at(leaves: u64) -> HistoryPoint {
        HistoryPoint::at_leaf_count(leaves)
    }

    /// A signed DA payload carrying the fixture sigils for `indices`.
    fn block(indices: &[u128]) -> Vec<u8> {
        bundle(&indices.iter().map(|i| sigil(*i)).collect::<Vec<_>>())
    }

    fn full_state_node(window_blocks: u32) -> Ledger<FullState> {
        Ledger::new(LedgerConfig::new(window_blocks))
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

        let mut node = full_state_node(4);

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
        let mut node = full_state_node(4);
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
        // the MMR leaf commits to it.
        let (record, proof) = node
            .prove_nullifier_inclusion(&sigil(2).nullifier())
            .unwrap();
        assert_eq!(record.publisher, bob.public());
        assert!(MmrAccumulator::verify_inclusion(
            &node.root().inclusion.unwrap(),
            &record.inclusion_leaf(),
            &proof
        ));
        // ...and re-attributing it breaks the leaf.
        let mut relabelled = record;
        relabelled.publisher = alice.public();
        assert!(!MmrAccumulator::verify_inclusion(
            &node.root().inclusion.unwrap(),
            &relabelled.inclusion_leaf(),
            &proof
        ));
    }

    #[test]
    fn accepts_valid_bundles_and_rejects_malformed_payloads() {
        let mut node = full_state_node(2);
        let outcome = node.ingest_block(
            1,
            [block(&[1, 2, 3]), vec![0xde, 0xad]], // second payload malformed
        );
        assert_eq!(outcome.accepted, 3);
        assert_eq!(outcome.rejected, 1);
        assert!(outcome.root.inclusion.is_some());
        assert!(outcome.root.non_inclusion.is_some());
    }

    #[test]
    fn double_spends_rejected_within_window_accepted_after_expiry() {
        let mut node = full_state_node(2);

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
        let mut node = full_state_node(2);
        let outcome = node.ingest_block(1, [block(&[5, 5])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 1));
    }

    #[test]
    fn ledger_serves_both_proofs() {
        let mut node = full_state_node(2);
        node.ingest_block(1, [block(&[1, 2])]);
        let root = node.root();

        // Inclusion of the first accepted sigil. The MMR leaf is the sigil
        // commitment, not the bare nullifier.
        let proof = node.inclusion_proof(0).expect("leaf exists");
        assert!(MmrAccumulator::verify_inclusion(
            &root.inclusion.unwrap(),
            &sigil(1).inclusion_leaf(&crate::testing::test_publisher().public()),
            &proof
        ));
        assert!(!MmrAccumulator::verify_inclusion(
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
        node.ingest_block(1, [block(&[1])]);
        let nullifier = sigil(1).nullifier();

        // Empty blocks do not advance the window: the nullifier stays in the
        // non-inclusion set.
        node.ingest_block(2, Vec::<Vec<u8>>::new());
        assert!(node.state().is_spent(&nullifier));

        // Two nullifier-bearing blocks push it past the window (B=2).
        node.ingest_block(3, [block(&[2])]);
        node.ingest_block(4, [block(&[3])]);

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
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let history_root = node.root().smt_history.unwrap();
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
        let history_root = node.root().smt_history.unwrap();
        let leaves = node.history_leaf_count(); // 7, tip ordinal 6
        let fresh = sigil(99).nullifier();

        let ordinals =
            |range: &RangeNonInclusion| range.tiles.iter().map(|t| t.ordinal).collect::<Vec<_>>();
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
        let history_root = node.root().smt_history.unwrap();
        let leaves = node.history_leaf_count();
        let fresh = sigil(99).nullifier();

        let first = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();
        let second = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();
        assert_eq!(first, second);
        assert!(first.verify(&history_root, &fresh, 1));

        // Single-height queries through the same cache agree with the tiles.
        for tile in &first.tiles {
            let single = node.historical_non_inclusion(&fresh, tile.height).unwrap();
            assert_eq!(&single, tile);
        }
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
        let history_root = node.root().smt_history.unwrap();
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
        let history_root = node.root().smt_history.unwrap();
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
        assert!(range.verify(&archive.root().smt_history.unwrap(), &fresh, 2));
    }

    #[test]
    fn range_non_inclusion_with_unit_window_needs_one_tile_per_block() {
        // B = 1: every tile covers exactly one ordinal, so the range must carry
        // one tile per block and coverage is the tightest (advance by exactly 1).
        let mut node = archival_node(1);
        for i in 1..=5u128 {
            node.ingest_block(i as u32, [block(&[i])]);
        }
        let history_root = node.root().smt_history.unwrap();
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
        let history_root = node.root().smt_history.unwrap();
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
        let history_root = node.root().smt_history.unwrap();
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
        let history_root = node.root().smt_history.unwrap();
        let leaves = node.history_leaf_count();
        let fresh = sigil(99).nullifier();
        let mut range = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();

        // Blow up every wire field the coverage arithmetic touches.
        range.anchor = at(u64::MAX);
        range.tip = at(u64::MAX);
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
            node.commit_block(1, [1u8; 32], [block(&[1, 2])]).unwrap();
            node.commit_block(2, [2u8; 32], [block(&[3])]).unwrap();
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

        // The sigil log behind the MMR's leaves reloaded too, so the reopened
        // node still serves inclusion proofs a verifier can recompute.
        assert_eq!(node.state().sigils.len(), node.state().mmr.leaf_count());
        let (record, proof) = node
            .prove_nullifier_inclusion(&sigil(3).nullifier())
            .expect("archived sigil");
        assert_eq!(
            record,
            sigil_log::SigilRecord::of(&sigil(3), crate::testing::test_publisher().public())
        );
        assert!(MmrAccumulator::verify_inclusion(
            &node.root().inclusion.unwrap(),
            &record.inclusion_leaf(),
            &proof
        ));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every node shape signs the *same* root over the same history: the
    /// pruned shape's peaks-only inclusion MMR must reproduce the full MMR's
    /// root exactly, or a wallet's ID / anchor would depend on which node
    /// shape it happened to ask.
    #[test]
    fn pruned_and_full_shapes_sign_identical_roots() {
        let mut pruned = Ledger::<NonInclusionOnly>::new(LedgerConfig::new(2));
        let mut full = full_state_node(2);
        // Enough blocks to slide the window (B = 2), so expiry is covered too.
        for (height, indices) in [(1, vec![1, 2]), (2, vec![3]), (4, vec![4, 5]), (7, vec![6])] {
            let payload = block(&indices);
            let pruned_root = pruned.ingest_block(height, [payload.clone()]).root;
            let full_root = full.ingest_block(height, [payload]).root;
            assert_eq!(pruned_root, full_root);
            assert!(pruned_root.inclusion.is_some());
        }
        assert_eq!(pruned.root().digest(), full.root().digest());
    }

    /// A disk-backed pruned node's inclusion peaks are checkpointed with the
    /// cursor: a reopen resumes with the same signed root and keeps matching
    /// the full shape as further blocks land.
    #[test]
    fn pruned_disk_node_restores_inclusion_peaks_on_reopen() {
        let dir = std::env::temp_dir().join("scsv_pruned_peaks_persist_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig::new(4);

        let mut full = full_state_node(4);
        let root = {
            let mut node = Ledger::<NonInclusionOnly>::open(config, dir.clone()).unwrap();
            node.commit_block(1, [1u8; 32], [block(&[1, 2])]).unwrap();
            node.commit_block(2, [2u8; 32], [block(&[3])]).unwrap();
            node.root()
        };
        full.ingest_block(1, [block(&[1, 2])]);
        full.ingest_block(2, [block(&[3])]);
        assert_eq!(root, full.root());

        let mut node = Ledger::<NonInclusionOnly>::open(config, dir.clone()).unwrap();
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

        let mut node = Ledger::<FullState>::open(config, dir.clone()).unwrap();
        for i in 1..=6u128 {
            node.commit_block(i as u32, [i as u8; 32], [block(&[i])])
                .unwrap();
        }
        let history_root = node.root().smt_history.unwrap();
        let leaves = node.history_leaf_count(); // 6
        let fresh = sigil(99).nullifier();

        let range = node.range_non_inclusion(&fresh, at(1), at(leaves)).unwrap();
        assert!(range.verify(&history_root, &fresh, 2));

        // Without the disk store (a vRPC-shaped config) the same retention
        // cannot reach that far back.
        let mut mem = Ledger::<FullState>::new(LedgerConfig::new(2));
        for i in 1..=6u128 {
            mem.ingest_block(i as u32, [block(&[i])]);
        }
        assert!(mem.range_non_inclusion(&fresh, at(1), at(leaves)).is_none());

        // A reopened node (empty RAM cache) serves the same range from disk,
        // and a nullifier spent mid-range still fails verification.
        drop(node);
        let node = Ledger::<FullState>::open(config, dir.clone()).unwrap();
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
            let mut node = Ledger::<FullState>::open(LedgerConfig::new(4), dir.clone()).unwrap();
            node.commit_block(1, [1u8; 32], [block(&[1])]).unwrap();
        }

        let Err(err) = Ledger::<FullState>::open(LedgerConfig::new(5), dir.clone()) else {
            panic!("opening under a changed B must fail");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        // Retention may change freely; only B is consensus-critical.
        Ledger::<FullState>::open(LedgerConfig::with_retention(4, 16), dir.clone()).unwrap();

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
            ledger.commit_block(1, [1u8; 32], [block(&[1])]).unwrap();
            ledger.root()
        };

        // Simulate a crash: ingest block 2 into the MMR files WITHOUT
        // checkpointing (ingest_block does not update the sidecar).
        {
            let mut ledger = Ledger::<FullState>::open(config, dir.clone()).unwrap();
            ledger.ingest_block(2, [block(&[2])]);
        }

        // Reopen: the un-checkpointed block-2 append is truncated away, so the
        // MMR/SMT roots match the checkpointed 1-block state — and the sigil
        // log rolled back with the MMR's leaves rather than keeping a record
        // whose leaf is no longer in the tree.
        let mut reopened = Ledger::<FullState>::open(config, dir.clone()).unwrap();
        assert_eq!(reopened.root(), root_after_1);
        assert_eq!(reopened.state().sigils.len(), 1);
        assert!(
            reopened
                .prove_nullifier_inclusion(&sigil(2).nullifier())
                .is_none()
        );

        // Re-ingesting block 2 now yields a clean 2-block state — no double
        // append (which would diverge the MMR root).
        reopened.commit_block(2, [2u8; 32], [block(&[2])]).unwrap();
        let mut clean = Ledger::<FullState>::new(config);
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
            let mut ledger = Ledger::<FullState>::open(config, dir.clone()).unwrap();
            ledger.ingest_block(1, [block(&[1])]);
        }

        // Reopen: with no sidecar, the un-checkpointed appends are discarded,
        // so the node resumes from an empty ledger and re-scans block 1 once.
        let mut reopened = Ledger::<FullState>::open(config, dir.clone()).unwrap();
        assert_eq!(reopened.root(), Ledger::<FullState>::new(config).root());
        assert_eq!(reopened.cursor(), None);

        reopened.commit_block(1, [1u8; 32], [block(&[1])]).unwrap();
        let mut clean = Ledger::<FullState>::new(config);
        clean.ingest_block(1, [block(&[1])]);
        assert_eq!(reopened.root(), clean.root());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
