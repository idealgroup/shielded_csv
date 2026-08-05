use crate::claim::Claim;

pub mod account;
pub mod ledger;

// This `State`/`Claim`/`Resource` trait triangle is the intended seam for the
// future client-side PCD circuits (deriving chain/transition proofs): a state
// is updated by a claim and emits a validity proof. It is intentionally kept
// even though the shipping binaries (`node`, `wallet`) don't drive it yet — the
// recursive circuits will be built against it. The live account struct
// ([`crate::account::AccountState`]) lives outside this module; only its
// trait-model wiring (`impl State`, [`crate::state::ledger::Validator`], the
// stub proofs) lives here.
pub trait State {
    type Genesis;
    type GenesisClaim;
    type Claim: Claim;
    type ValidityProof;

    fn genesis(
        genesis_state: &Self::Genesis,
        genesis_claim: &Self::GenesisClaim,
        initial_state: &Self,
    ) -> Self::ValidityProof;

    /// Updates state with a given claim, outputting a proof of update validity
    fn update(
        &mut self,
        claim: &Self::Claim,
        claim_validity_proof: &<Self::Claim as Claim>::ValidityProof,
        state_validity_proof: &Self::ValidityProof,
    ) -> Self::ValidityProof;

    /// Prove inclusion of a claim in this state.
    fn prove_claim_inclusion(&self, claim: &Self::Claim) -> <Self::Claim as Claim>::InclusionProof;

    /// Prove uniqueness of a claim in this state.
    fn prove_claim_uniqueness(
        &self,
        claim: &<Self::Claim as Claim>::SerialNumber,
        aux: &<Self::Claim as Claim>::UniquenessProofAux,
    ) -> <Self::Claim as Claim>::UniquenessProof;
}
