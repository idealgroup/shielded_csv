use crate::{
    claim::{Claim, tachygram::AccountStateCommitment},
    resource::id::ID,
    state::hardware::{Hardware, PublicKey, Signature},
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Nonce(u64);

impl Nonce {
    pub fn inner(&self) -> u64 {
        self.0
    }

    /// FIXME should be a private function
    pub fn increment(&mut self) {
        self.0 += 1;
    }
}

pub struct HardwareClaim {
    nonce: Nonce,
    pub account_state_cm: AccountStateCommitment,
}

/// Zero-knowledge proof of hardware claim, concealing the pubkey.
pub struct HardwareClaimProof {
    pub signature: Signature,
    pub pubkey: PublicKey,
    pub nonce: Nonce,
}

impl Claim for HardwareClaim {
    type Resource = ID;
    type State = Hardware;

    type UniquenessProof = HardwareClaimProof;
    type UniquenessProofAux = ();

    type ValidityProof = HardwareClaimProof;
    type SerialNumber = Nonce;

    type InclusionProof = HardwareClaimProof;
}
