//! The ledger: consumes DA blocks, validates sigils, and maintains the
//! consensus accumulators. A *full node* is a service that runs one of these.
//!
//! [`Ledger`] is generic over its [`LedgerState`], so the accumulators it
//! maintains are picked at the type level and unsupported queries are
//! compile errors, mirroring the capability split of the accumulator traits:
//!
//! - [`InclusionOnly`]: MMR over the full nullifier history (archival).
//!   Cannot enforce the uniqueness rule — it has no non-inclusion window.
//! - [`NonInclusionOnly`]: SMT over the nullifiers of the last
//!   [`LedgerConfig::window_blocks`] nullifier-bearing DA blocks; serves
//!   non-inclusion proofs and enforces uniqueness (the pruned / vRPC shape).
//! - [`FullState`]: both — a full node / validator.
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
use crate::ledger::mmr::{MmrAccumulator, MmrInclusionProof};
use crate::ledger::smt::{
    CompiledInclusionProof, CompiledNonInclusionProof, SmtAccumulator, SmtNonInclusionProof, key_of,
};
use crate::poseidon::Digest;

#[derive(Debug, Clone, Copy)]
pub struct LedgerConfig {
    /// The uniqueness window `B`: nullifiers must be unique among the last
    /// `window_blocks` DA blocks that contributed at least one accepted
    /// nullifier. Blocks without accepted nullifiers do not occupy a
    /// window slot.
    ///
    /// Which accumulators the ledger maintains (inclusion, non-inclusion, or
    /// both) is chosen at the type level by its [`LedgerState`] parameter.
    pub window_blocks: u32,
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
}

impl StateRoot {
    /// The root of an empty ledger (no accumulators committed yet).
    pub fn empty() -> Self {
        Self {
            inclusion: None,
            non_inclusion: None,
        }
    }

    /// Deterministic 66-byte encoding of both accumulator roots, each tagged
    /// so an absent (`None`) root is distinct from a present all-zero one.
    /// Used as the preimage of validator attestations and inside account-state
    /// commitments.
    pub fn commitment_bytes(&self) -> [u8; 66] {
        let mut bytes = [0u8; 66];
        for (slot, root) in [self.inclusion, self.non_inclusion].into_iter().enumerate() {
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
}

/// MMR over the full nullifier history. Cannot enforce uniqueness on its
/// own ([`LedgerState::is_spent`] is always `false`).
#[derive(Default)]
pub struct InclusionOnly(pub MmrAccumulator);

impl LedgerState for InclusionOnly {
    fn apply(&mut self, nullifiers: &[Digest]) {
        self.0.batch_append(nullifiers.iter().copied());
    }

    fn expire(&mut self, _nullifiers: &[Digest]) {}

    fn is_spent(&self, _nullifier: &Digest) -> bool {
        false
    }

    fn root(&self) -> StateRoot {
        StateRoot {
            inclusion: Some(self.0.get_root()),
            non_inclusion: None,
        }
    }

    fn open(dir: &Path) -> io::Result<Self> {
        Ok(Self(MmrAccumulator::open(dir)?))
    }

    fn rebuild_window(&mut self, _nullifiers: &[Digest]) {}

    fn mmr_counts(&self) -> Option<(u64, u64)> {
        Some((self.0.leaf_count(), self.0.node_count()))
    }

    fn truncate_mmr(&mut self, leaves: u64, nodes: u64) {
        self.0.truncate(leaves, nodes);
    }
}

/// SMT over the nullifiers of the last `B` nullifier-bearing blocks.
#[derive(Default)]
pub struct NonInclusionOnly(pub SmtAccumulator);

impl LedgerState for NonInclusionOnly {
    fn apply(&mut self, nullifiers: &[Digest]) {
        self.0.batch_append(nullifiers.iter().copied());
    }

    fn expire(&mut self, nullifiers: &[Digest]) {
        for nullifier in nullifiers {
            self.0.remove(&key_of(nullifier));
        }
    }

    fn is_spent(&self, nullifier: &Digest) -> bool {
        self.0.retrieve(&key_of(nullifier)).is_some()
    }

    fn root(&self) -> StateRoot {
        StateRoot {
            inclusion: None,
            non_inclusion: Some(self.0.get_root()),
        }
    }

    fn open(_dir: &Path) -> io::Result<Self> {
        // The SMT is bounded (last B blocks) and reconstructed from the window,
        // so a pruned node keeps it in RAM.
        Ok(Self::default())
    }

    fn rebuild_window(&mut self, nullifiers: &[Digest]) {
        self.0.batch_append(nullifiers.iter().copied());
    }

    fn mmr_counts(&self) -> Option<(u64, u64)> {
        None
    }

    fn truncate_mmr(&mut self, _leaves: u64, _nodes: u64) {}
}

/// MMR + SMT: the full node state.
#[derive(Default)]
pub struct FullState {
    pub mmr: MmrAccumulator,
    pub smt: SmtAccumulator,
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
        }
    }

    fn open(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            mmr: MmrAccumulator::open(dir)?,
            smt: SmtAccumulator::new(),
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
}

/// Parse a DA payload as a bincode-encoded bundle of sigils. A malformed
/// payload (bad encoding, trailing bytes, or an empty bundle) is rejected
/// whole.
fn parse_bundle(data: &[u8]) -> Option<Vec<Sigil>> {
    let sigils = decode_bundle(data)?;
    (!sigils.is_empty()).then_some(sigils)
}

/// A full node generic over the accumulator state it maintains.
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

pub struct Ledger<S: LedgerState> {
    config: LedgerConfig,
    state: S,
    /// Accepted nullifiers per nullifier-bearing block, oldest first; the
    /// oldest entry is expired once the window exceeds
    /// `config.window_blocks` entries.
    window: VecDeque<(u32, Vec<Digest>)>,

    last_height: Option<u32>,
    /// Hash of the block at `last_height`, for reorg detection on resume.
    last_block_hash: Option<[u8; 32]>,
    /// Data directory for persistence; `None` for an in-memory node.
    dir: Option<PathBuf>,
}

impl<S: LedgerState> Ledger<S> {
    pub fn new(config: LedgerConfig) -> Self {
        Self {
            config,
            state: S::default(),
            window: VecDeque::new(),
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
        let sidecar = Sidecar::load(&dir)?;
        let mut state = S::open(&dir)?;
        // Crash-consistency: truncate the MMR back to the last checkpoint so an
        // append that outran its cursor is discarded before we resume (the same
        // block is then re-ingested cleanly). A fresh dir has `None` and is left
        // as-is.
        if let Some((leaves, nodes)) = sidecar.mmr_counts {
            state.truncate_mmr(leaves, nodes);
        }
        let window_nullifiers: Vec<Digest> = sidecar
            .window
            .iter()
            .flat_map(|(_, nullifiers)| nullifiers.iter().copied())
            .collect();
        state.rebuild_window(&window_nullifiers);
        Ok(Self {
            config,
            state,
            window: sidecar.window,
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
            while self.window.len() > self.config.window_blocks as usize {
                let (_, expired) = self.window.pop_front().expect("window is non-empty");
                self.state.expire(&expired);
            }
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

/// Window (SMT) queries a vRPC serves — implemented by every ledger shape
/// that maintains the non-inclusion accumulator, so a service can be generic
/// over pruned ([`NonInclusionOnly`]) and full ([`FullState`]) ledgers.
pub trait WindowQueries {
    /// The wire-serializable non-inclusion proof for `nullifier`.
    fn compiled_non_inclusion_proof(&self, nullifier: &Digest) -> CompiledNonInclusionProof;

    /// A membership proof that `nullifier` IS in the retained window, or
    /// `None` if it is not (never spent, or already expired).
    fn compiled_inclusion_proof(&self, nullifier: &Digest) -> Option<CompiledInclusionProof>;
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

impl HistoryQueries for Ledger<InclusionOnly> {
    fn prove_nullifier(&self, nullifier: &Digest) -> Option<MmrInclusionProof> {
        prove_in_mmr(&self.state.0, nullifier)
    }
}

impl WindowQueries for Ledger<NonInclusionOnly> {
    fn compiled_non_inclusion_proof(&self, nullifier: &Digest) -> CompiledNonInclusionProof {
        compiled_non_inclusion(&self.state.0, nullifier)
    }

    fn compiled_inclusion_proof(&self, nullifier: &Digest) -> Option<CompiledInclusionProof> {
        self.state.0.compiled_inclusion_proof(nullifier)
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
}

impl HistoryQueries for Ledger<FullState> {
    fn prove_nullifier(&self, nullifier: &Digest) -> Option<MmrInclusionProof> {
        prove_in_mmr(&self.state.mmr, nullifier)
    }
}

impl Ledger<InclusionOnly> {
    pub fn inclusion_proof(&self, leaf_index: u64) -> Option<MmrInclusionProof> {
        self.state.0.get_inclusion_proof(&leaf_index)
    }
}

impl Ledger<NonInclusionOnly> {
    pub fn non_inclusion_proof(&self, nullifier: &Digest) -> SmtNonInclusionProof {
        self.state.0.get_non_inclusion_proof(&key_of(nullifier))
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
    use crate::claim::sigil::{AccountStateCommitment, encode_bundle};
    use crate::ledger::smt::SmtAccumulator;
    use crate::resource::id::IDSeed;

    /// A distinct, validly-signed sigil per `i`.
    fn sigil(i: u128) -> Sigil {
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&i.to_le_bytes());
        let seed = IDSeed(bytes);
        seed.derive_privkey()
            .sign_account_state(&AccountStateCommitment::dummy(i))
    }

    fn bundle(indices: &[u128]) -> Vec<u8> {
        encode_bundle(&indices.iter().map(|i| sigil(*i)).collect::<Vec<_>>())
    }

    fn full_state_node(window_blocks: u32) -> Ledger<FullState> {
        Ledger::new(LedgerConfig { window_blocks })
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

    #[test]
    fn inclusion_only_node_has_no_window() {
        let mut node: Ledger<InclusionOnly> = Ledger::new(LedgerConfig { window_blocks: 2 });
        node.ingest_block(1, [bundle(&[1])]);
        // No non-inclusion window → the repeat is accepted; history is
        // append-only.
        let outcome = node.ingest_block(2, [bundle(&[1])]);
        assert_eq!(outcome.accepted, 1);
        assert_eq!(node.state().0.leaf_count(), 2);
        assert!(outcome.root.non_inclusion.is_none());
    }

    #[test]
    fn disk_node_reloads_state_and_cursor_on_reopen() {
        let dir = std::env::temp_dir().join("scsv_fullnode_persist_test");
        let _ = std::fs::remove_dir_all(&dir);
        let config = LedgerConfig { window_blocks: 4 };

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
        let config = LedgerConfig { window_blocks: 8 };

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
}
