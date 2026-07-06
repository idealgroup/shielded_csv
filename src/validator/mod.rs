//! The validator node core: consumes DA blocks, validates tachygrams, and
//! maintains the consensus accumulators.
//!
//! The validator is generic over its [`LedgerState`], so the accumulators a
//! node maintains are picked at the type level and unsupported queries are
//! compile errors, mirroring the capability split of the accumulator traits:
//!
//! - [`InclusionOnly`]: MMR over the full nullifier history (archival-ish).
//!   Cannot enforce the uniqueness rule — it has no non-inclusion window.
//! - [`NonInclusionOnly`]: SMT over the nullifiers of the last
//!   [`ValidatorConfig::window_blocks`] DA blocks; serves non-inclusion
//!   proofs and enforces uniqueness.
//! - [`FullState`]: both — what the doc calls a full node / validator.
//!
//! For binaries that pick the shape at runtime (e.g. from a config file),
//! [`AnyValidator::from_config`] wraps the three instantiations in an enum.
//!
//! # Consensus rules applied per block
//!
//! For each publication in a DA block, [`Validator::ingest_block`]:
//!
//! 1. parses the payload as a bundle of wire-encoded [`Tachygram`]s
//!    (malformed payloads are rejected whole),
//! 2. checks the tachygram signature,
//! 3. rejects nullifiers already seen within the window (double spends),
//!    including duplicates inside the same block,
//! 4. appends accepted nullifiers to the accumulators, and
//! 5. expires nullifiers from blocks that aged out of the window.

use std::collections::VecDeque;

use crate::claim::tachygram::{TACHYGRAM_WIRE_LEN, Tachygram};
use crate::full_node::accumulator::{
    Accumulator, InclusionAccumulator, NonInclusionAccumulator, RemovableAccumulator,
};
use crate::full_node::mmr::{MmrAccumulator, MmrInclusionProof};
use crate::full_node::smt::{SmtAccumulator, SmtNonInclusionProof, key_of};
use crate::poseidon::Digest;

/// Which accumulators a runtime-configured validator maintains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// MMR only: inclusion proofs over the full history.
    InclusionOnly,
    /// SMT only: non-inclusion proofs over the recent window.
    NonInclusionOnly,
    /// MMR + SMT: full node / validator.
    Full,
}

#[derive(Debug, Clone, Copy)]
pub struct ValidatorConfig {
    pub mode: Mode,
    /// The uniqueness window `B`: nullifiers must be unique among the last
    /// `window_blocks` DA blocks.
    pub window_blocks: u32,
}

/// Commitment to a validator's accumulator state; `None` for accumulators
/// this node does not maintain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateRoot {
    pub inclusion: Option<Digest>,
    pub non_inclusion: Option<Digest>,
}

/// Per-block ingestion summary.
#[derive(Debug)]
pub struct BlockOutcome {
    pub height: u32,
    /// Tachygrams accepted and appended to the accumulators.
    pub accepted: usize,
    /// Tachygrams rejected (bad signature, double spend) plus malformed
    /// payloads (counted once each).
    pub rejected: usize,
    pub root: StateRoot,
}

/// The accumulator state a validator maintains; implementations decide which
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
}

/// MMR over the full nullifier history. Cannot enforce uniqueness on its
/// own ([`LedgerState::is_spent`] is always `false`).
#[derive(Default)]
pub struct InclusionOnly(pub MmrAccumulator);

impl LedgerState for InclusionOnly {
    fn apply(&mut self, nullifiers: &[Digest]) {
        self.0.extend(nullifiers.iter().copied());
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
}

/// SMT over the nullifiers of the last `B` blocks.
#[derive(Default)]
pub struct NonInclusionOnly(pub SmtAccumulator);

impl LedgerState for NonInclusionOnly {
    fn apply(&mut self, nullifiers: &[Digest]) {
        self.0.extend(nullifiers.iter().copied());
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
}

/// MMR + SMT: the full node / validator state.
#[derive(Default)]
pub struct FullState {
    pub mmr: MmrAccumulator,
    pub smt: SmtAccumulator,
}

impl LedgerState for FullState {
    fn apply(&mut self, nullifiers: &[Digest]) {
        self.mmr.extend(nullifiers.iter().copied());
        self.smt.extend(nullifiers.iter().copied());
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
}

/// Parse a DA payload as a bundle of concatenated wire-encoded tachygrams.
fn parse_bundle(data: &[u8]) -> Option<Vec<Tachygram>> {
    if data.is_empty() || !data.len().is_multiple_of(TACHYGRAM_WIRE_LEN) {
        return None;
    }
    data.chunks(TACHYGRAM_WIRE_LEN)
        .map(Tachygram::from_wire)
        .collect()
}

/// A validator node generic over the accumulator state it maintains.
pub struct Validator<S: LedgerState> {
    config: ValidatorConfig,
    state: S,
    /// Nullifiers per ingested block, oldest first; drained as blocks age
    /// out of the window.
    window: VecDeque<(u32, Vec<Digest>)>,
    last_height: Option<u32>,
}

impl<S: LedgerState> Validator<S> {
    pub fn new(config: ValidatorConfig) -> Self {
        Self {
            config,
            state: S::default(),
            window: VecDeque::new(),
            last_height: None,
        }
    }

    pub fn config(&self) -> &ValidatorConfig {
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
    /// wire-encoded tachygrams.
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

        // Age out blocks first so the uniqueness window is
        // (height - window_blocks, height] when checking this block.
        while let Some((front_height, _)) = self.window.front() {
            if height.saturating_sub(*front_height) < self.config.window_blocks {
                break;
            }
            let (_, expired) = self.window.pop_front().expect("front exists");
            self.state.expire(&expired);
        }

        let mut accepted: Vec<Digest> = Vec::new();
        let mut rejected = 0usize;
        for payload in payloads {
            let Some(tachygrams) = parse_bundle(payload.as_ref()) else {
                rejected += 1;
                continue;
            };
            for tachygram in tachygrams {
                let nullifier = tachygram.nullifier();
                // The all-zero nullifier is reserved for absent accumulator
                // leaves and can never be spent.
                let valid = nullifier != [0u8; 32]
                    && tachygram.verify(&tachygram.sig)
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
        self.window.push_back((height, accepted));
        self.last_height = Some(height);

        BlockOutcome {
            height,
            accepted: accepted_count,
            rejected,
            root: self.state.root(),
        }
    }
}

impl Validator<InclusionOnly> {
    pub fn inclusion_proof(&self, leaf_index: u64) -> Option<MmrInclusionProof> {
        self.state.0.get_inclusion_proof(&leaf_index)
    }
}

impl Validator<NonInclusionOnly> {
    pub fn non_inclusion_proof(&self, nullifier: &Digest) -> SmtNonInclusionProof {
        self.state.0.get_non_inclusion_proof(&key_of(nullifier))
    }
}

impl Validator<FullState> {
    pub fn inclusion_proof(&self, leaf_index: u64) -> Option<MmrInclusionProof> {
        self.state.mmr.get_inclusion_proof(&leaf_index)
    }

    pub fn non_inclusion_proof(&self, nullifier: &Digest) -> SmtNonInclusionProof {
        self.state.smt.get_non_inclusion_proof(&key_of(nullifier))
    }
}

/// Runtime-selected validator shape, for binaries driven by a config file.
/// Library code should prefer the typed [`Validator`] instantiations.
pub enum AnyValidator {
    Inclusion(Validator<InclusionOnly>),
    NonInclusion(Validator<NonInclusionOnly>),
    Full(Validator<FullState>),
}

impl AnyValidator {
    pub fn from_config(config: ValidatorConfig) -> Self {
        match config.mode {
            Mode::InclusionOnly => Self::Inclusion(Validator::new(config)),
            Mode::NonInclusionOnly => Self::NonInclusion(Validator::new(config)),
            Mode::Full => Self::Full(Validator::new(config)),
        }
    }

    pub fn ingest_block(
        &mut self,
        height: u32,
        payloads: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> BlockOutcome {
        match self {
            Self::Inclusion(v) => v.ingest_block(height, payloads),
            Self::NonInclusion(v) => v.ingest_block(height, payloads),
            Self::Full(v) => v.ingest_block(height, payloads),
        }
    }

    pub fn root(&self) -> StateRoot {
        match self {
            Self::Inclusion(v) => v.root(),
            Self::NonInclusion(v) => v.root(),
            Self::Full(v) => v.root(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::tachygram::AccountStateCommitment;
    use crate::full_node::smt::SmtAccumulator;
    use crate::resource::id::{IDSeed, PrivateKey};

    fn tachygram(i: u128) -> Tachygram {
        let (tachygram, _) =
            PrivateKey(i).sign_account_state(IDSeed(i), &AccountStateCommitment(i));
        tachygram
    }

    fn bundle(indices: &[u128]) -> Vec<u8> {
        indices
            .iter()
            .flat_map(|i| tachygram(*i).to_wire())
            .collect()
    }

    fn full_validator(window_blocks: u32) -> Validator<FullState> {
        Validator::new(ValidatorConfig {
            mode: Mode::Full,
            window_blocks,
        })
    }

    #[test]
    fn wire_codec_round_trips() {
        let t = tachygram(7);
        assert_eq!(Tachygram::from_wire(&t.to_wire()), Some(t));
        assert_eq!(Tachygram::from_wire(&[0u8; 47]), None);
    }

    #[test]
    fn accepts_valid_bundles_and_rejects_malformed_payloads() {
        let mut validator = full_validator(2);
        let outcome = validator.ingest_block(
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
        let mut validator = full_validator(2);

        let outcome = validator.ingest_block(1, [bundle(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));

        // Same nullifier again at height 2: still in the window → rejected.
        let outcome = validator.ingest_block(2, [bundle(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (0, 1));

        // At height 3 the block-1 nullifier has aged out (3 - 1 >= B=2) and
        // is spendable again.
        let outcome = validator.ingest_block(3, [bundle(&[1])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 0));
    }

    #[test]
    fn duplicates_within_one_block_are_rejected() {
        let mut validator = full_validator(2);
        let outcome = validator.ingest_block(1, [bundle(&[5, 5])]);
        assert_eq!((outcome.accepted, outcome.rejected), (1, 1));
    }

    #[test]
    fn full_validator_serves_both_proofs() {
        let mut validator = full_validator(2);
        validator.ingest_block(1, [bundle(&[1, 2])]);
        let root = validator.root();

        // Inclusion of the first accepted nullifier.
        let proof = validator.inclusion_proof(0).expect("leaf exists");
        assert!(MmrAccumulator::verify_inclusion(
            &root.inclusion.unwrap(),
            &tachygram(1).nullifier(),
            &proof
        ));

        // Non-inclusion of an unseen nullifier.
        let unseen = tachygram(9).nullifier();
        let proof = validator.non_inclusion_proof(&unseen);
        assert!(SmtAccumulator::verify_non_inclusion(
            &root.non_inclusion.unwrap(),
            &key_of(&unseen),
            &proof
        ));

        // A spent nullifier has no valid non-inclusion proof.
        let spent = tachygram(1).nullifier();
        let proof = validator.non_inclusion_proof(&spent);
        assert!(!SmtAccumulator::verify_non_inclusion(
            &root.non_inclusion.unwrap(),
            &key_of(&spent),
            &proof
        ));
    }

    #[test]
    fn window_expiry_restores_non_inclusion() {
        let mut validator = full_validator(2);
        validator.ingest_block(1, [bundle(&[1])]);
        let nullifier = tachygram(1).nullifier();

        // Advance past the window with empty blocks.
        validator.ingest_block(2, Vec::<Vec<u8>>::new());
        validator.ingest_block(3, Vec::<Vec<u8>>::new());

        let root = validator.root();
        let proof = validator.non_inclusion_proof(&nullifier);
        assert!(SmtAccumulator::verify_non_inclusion(
            &root.non_inclusion.unwrap(),
            &key_of(&nullifier),
            &proof
        ));
        // The MMR still commits to the full history.
        assert_eq!(validator.state().mmr.leaf_count(), 1);
    }

    #[test]
    fn inclusion_only_validator_has_no_window() {
        let mut validator: Validator<InclusionOnly> = Validator::new(ValidatorConfig {
            mode: Mode::InclusionOnly,
            window_blocks: 2,
        });
        validator.ingest_block(1, [bundle(&[1])]);
        // No non-inclusion window → the repeat is accepted; history is
        // append-only.
        let outcome = validator.ingest_block(2, [bundle(&[1])]);
        assert_eq!(outcome.accepted, 1);
        assert_eq!(validator.state().0.leaf_count(), 2);
        assert!(outcome.root.non_inclusion.is_none());
    }

    #[test]
    fn any_validator_dispatches_by_config() {
        let mut validator = AnyValidator::from_config(ValidatorConfig {
            mode: Mode::NonInclusionOnly,
            window_blocks: 2,
        });
        let outcome = validator.ingest_block(1, [bundle(&[1])]);
        assert_eq!(outcome.accepted, 1);
        assert!(matches!(validator, AnyValidator::NonInclusion(_)));

        let root = validator.root();
        assert!(root.inclusion.is_none());
        assert!(root.non_inclusion.is_some());
    }
}
