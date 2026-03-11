use crate::claim::Claim;

pub trait State {
    type Claim: Claim;

    fn check_claim(&self, claim: &Self::Claim);

    fn prove_validity(&self, claim: &Self::Claim) -> <Self::Claim as Claim>::ValidityProof;

    /// Prove uniqueness of a claim in the context of a given state
    fn prove_uniqueness(&self, claim: &Self::Claim) -> <Self::Claim as Claim>::UniquenessProof;
}
