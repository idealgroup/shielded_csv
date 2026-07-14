use crate::{
    claim::sigil::{self, Sigil},
    resource::id::PublicKey,
    state::{
        State,
        account::{AccountState, StateTransitionProof},
    },
};

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct BlockHeight(u64);

pub struct Ledger {
    height: BlockHeight,
    accumulator: Accumulator,
    sigils: Vec<(Sigil, BlockHeight)>,
    signature: ValidatorSignature,
}

impl Ledger {
    pub fn new() -> Self {
        Self {
            height: BlockHeight(0),
            accumulator: Accumulator(0),
            sigils: vec![],
            signature: ValidatorSignature,
        }
    }

    pub fn accumulator(&self) -> Accumulator {
        self.accumulator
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
    pub fn add_sigil(&mut self, sigil: Sigil) {}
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
    type Claim = Sigil;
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
        sigil: &Self::Claim,
        signature: &sigil::Signature,
        ledger_validity_proof: &ValidatorSignature,
    ) -> Self::ValidityProof {
        assert!(ledger_validity_proof.verify());

        // - check sigil has a valid signature
        assert!(sigil.verify(signature));

        self.sigils.push((*sigil, self.height));

        ValidatorSignature
    }

    fn prove_claim_inclusion(
        &self,
        sigil: &Self::Claim,
    ) -> <Self::Claim as crate::claim::Claim>::InclusionProof {
        assert!(
            self.sigils
                .iter()
                .map(|sigil| sigil.0)
                .any(|t| t == *sigil)
        );

        sigil::InclusionProof {
            account_state_commitment: sigil.msg,
            accumulator: self.accumulator,
        }
    }

    /// Prove uniqueness of sigil.pubkey in ledger
    fn prove_claim_uniqueness(
        &self,
        pubkey: &PublicKey,
        old_pubkey: &PublicKey,
    ) -> <Self::Claim as crate::claim::Claim>::UniquenessProof {
        // - exists (σ^{old}.P, Comm(σ)) sigil at time t_0
        let t0 = {
            self.sigils
                .iter()
                .filter_map(|sigil| {
                    if sigil.0.pubkey == *old_pubkey {
                        Some(sigil.1)
                    } else {
                        None
                    }
                })
                .next()
                .unwrap()
        };

        // - exists (σ.P, Comm(σ')) sigil at time t_1
        let t1 = {
            self.sigils
                .iter()
                .filter_map(|sigil| {
                    if sigil.0.pubkey == *pubkey {
                        Some(sigil.1)
                    } else {
                        None
                    }
                })
                .next()
                .unwrap()
        };

        // - σ.P non-inclusion proof in ledger between t_0, t_1
        // - output σ'.uniqueness_proof
        sigil::NonInclusionProof {
            t0,
            t1,
            pubkey: *pubkey,
            t1_accumulator: self.accumulator,
        }
    }
}
