use crate::{claim::nonce::Nonce, state::State};

pub struct Hardware {
    signing_key: PrivateKey,
    nonce: Nonce,
}

impl Hardware {
    pub fn sign_nonce(&self) -> Signature {
        Signature(0)
    }
}

impl State for Hardware {
    type Genesis = Self;
    type GenesisClaim = ();

    type Claim = Nonce;
    type ValidityProof = Signature;

    fn genesis(
        genesis_state: &Self::Genesis,
        genesis_claim: &Self::GenesisClaim,
        initial_state: &Self,
    ) -> Self::ValidityProof {
        initial_state.sign_nonce()
    }

    fn update(
        &mut self,
        claim: &Self::Claim,
        claim_validity_proof: &<Self::Claim as crate::claim::Claim>::ValidityProof,
        state_validity_proof: &Self::ValidityProof,
    ) -> Self::ValidityProof {
        self.nonce.increment();
        self.sign_nonce()
    }

    fn prove_claim_inclusion(
        &self,
        claim: &Self::Claim,
    ) -> <Self::Claim as crate::claim::Claim>::InclusionProof {
        assert!(*claim <= self.nonce);
        let sig = self.sign_nonce();

        (sig, self.signing_key.derive_pubkey(), self.nonce)
    }

    fn prove_claim_uniqueness(
        &self,
        claim: &<Self::Claim as crate::claim::Claim>::SerialNumber,
        aux: &<Self::Claim as crate::claim::Claim>::UniquenessProofAux,
    ) -> <Self::Claim as crate::claim::Claim>::UniquenessProof {
        assert!(claim.inner() - 1 == self.nonce.inner());

        let sig = self.sign_nonce();

        (sig, self.signing_key.derive_pubkey(), self.nonce)
    }
}

pub struct PrivateKey(pub u128);
pub struct PublicKey(pub u128);
pub struct Signature(pub u128);

impl Signature {
    pub fn verify(&self, pubkey: PublicKey, nonce: Nonce) -> bool {
        true
    }
}

impl PrivateKey {
    pub fn derive_pubkey(&self) -> PublicKey {
        PublicKey(self.0)
    }
}
