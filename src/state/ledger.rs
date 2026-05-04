use crate::{
    claim::tachygram::{self, Tachygram},
    resource::id::PublicKey,
    state::{
        State,
        account::{AccountState, StateTransitionProof},
        hardware,
    },
};

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct BlockHeight(u64);

/// NB: We can think of hardware as a local ledger
pub struct Ledger {
    height: BlockHeight,
    accumulator: Accumulator,
    tachygrams: Vec<(Tachygram, BlockHeight)>,
    signature: ValidatorSignature,
    revocation_list: Vec<hardware::PublicKey>,
}

impl Ledger {
    pub fn new() -> Self {
        Self {
            height: BlockHeight(0),
            accumulator: Accumulator(0),
            tachygrams: vec![],
            signature: ValidatorSignature,
            revocation_list: vec![],
        }
    }

    pub fn accumulator(&self) -> Accumulator {
        self.accumulator
    }

    pub fn revocation_list(&self) -> Vec<hardware::PublicKey> {
        self.revocation_list.clone()
    }

    pub fn signature(&self) -> ValidatorSignature {
        self.signature
    }

    pub fn height(&self) -> BlockHeight {
        self.height
    }

    pub fn advance_height(&mut self, num_blocks: u64) {
        self.height = BlockHeight(self.height.0 + num_blocks)
    }

    pub fn revoke_hardware(&mut self, hardware: hardware::PublicKey) {
        self.revocation_list.push(hardware);
    }
}

impl AccountState {
    pub fn update_ledger_state(
        &mut self,
        state_transition_proof: StateTransitionProof,
        accumulator: Accumulator,
    ) -> StateTransitionProof {
        assert!(state_transition_proof.verify());

        self.ledger_state = accumulator;

        StateTransitionProof::UpdateLedgerState
    }
}

#[derive(Debug, PartialEq, Clone, Copy, PartialOrd)]
pub struct Accumulator(u128);

impl Accumulator {
    pub fn add_tachygram(&mut self, tachygram: Tachygram) {}
}

#[derive(Debug, Clone, Copy)]
pub struct ValidatorSignature;

impl ValidatorSignature {
    pub fn verify(&self) -> bool {
        // TODO
        true
    }
}

impl State for Ledger {
    type Claim = Tachygram;
    type ValidityProof = ValidatorSignature;

    type Genesis = Self;
    type GenesisClaim = ();

    fn genesis(
        genesis_state: &Self::Genesis,
        genesis_claim: &Self::GenesisClaim,
        initial_state: &Self,
    ) -> Self::ValidityProof {
        ValidatorSignature
    }

    /// Updates state with a given claim, outputting a proof of update validity
    fn update(
        &mut self,
        tachygram: &Self::Claim,
        signature: &tachygram::Signature,
        ledger_validity_proof: &ValidatorSignature,
    ) -> Self::ValidityProof {
        assert!(ledger_validity_proof.verify());

        // - check tachygram has a valid signature
        assert!(tachygram.verify(signature));
        // // - check ω < ω_ledger, i.e. tachygram commits to an earlier ledger state
        // //   that is not from a different fork
        // FIXME define LessThan
        // assert!(tachygram.msg.0 <= self.accumulator.0);

        self.tachygrams.push((*tachygram, self.height));

        ValidatorSignature
    }

    fn prove_claim_inclusion(
        &self,
        tachygram: &Self::Claim,
    ) -> <Self::Claim as crate::claim::Claim>::InclusionProof {
        assert!(
            self.tachygrams
                .iter()
                .map(|tachygram| tachygram.0)
                .any(|t| t == *tachygram)
        );

        tachygram::InclusionProof {
            account_state_commitment: tachygram.msg,
            accumulator: self.accumulator,
        }
    }

    /// Prove uniqueness of tachygram.pubkey in ledger
    fn prove_claim_uniqueness(
        &self,
        pubkey: &PublicKey,
        old_pubkey: &PublicKey,
    ) -> <Self::Claim as crate::claim::Claim>::UniquenessProof {
        // - exists (σ^{old}.P, Comm(σ)) tachygram at time t_0
        let t0 = {
            self.tachygrams
                .iter()
                .filter_map(|tachygram| {
                    if tachygram.0.pubkey == *old_pubkey {
                        Some(tachygram.1)
                    } else {
                        None
                    }
                })
                .next()
                .unwrap()
        };

        // - exists (σ.P, Comm(σ')) tachygram at time t_1
        let t1 = {
            self.tachygrams
                .iter()
                .filter_map(|tachygram| {
                    if tachygram.0.pubkey == *pubkey {
                        Some(tachygram.1)
                    } else {
                        None
                    }
                })
                .next()
                .unwrap()
        };

        // - σ.P non-inclusion proof in ledger between t_0, t_1
        // - output σ'.uniqueness_proof
        tachygram::NonInclusionProof {
            t0,
            t1,
            pubkey: *pubkey,
            t1_accumulator: self.accumulator,
        }
    }
}
