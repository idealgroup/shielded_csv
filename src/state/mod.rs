use crate::claim::Claim;

pub mod account;
pub mod hardware;
pub mod ledger;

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
