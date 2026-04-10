use crate::{
    claim::Claim,
    resource::id::ID,
    state::hardware::{Hardware, PublicKey, Signature},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Nonce(u64);

impl Nonce {
    pub fn inner(&self) -> u64 {
        self.0
    }

    pub fn increment(&mut self) {
        self.0 += 1;
    }
}

impl Claim for Nonce {
    type Resource = ID;
    type State = Hardware;

    type UniquenessProof = (Signature, PublicKey, Nonce);
    type UniquenessProofAux = ();

    type ValidityProof = (Signature, PublicKey, Nonce);
    type SerialNumber = Nonce;

    type InclusionProof = (Signature, PublicKey, Nonce);
}
