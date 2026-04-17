use rand::{RngExt, rngs::StdRng};

use crate::{
    claim::{
        hardware::{HardwareClaim, HardwareClaimProof, Nonce},
        tachygram::AccountStateCommitment,
    },
    state::State,
};

/// TODO revocation; use some global checkpoint of blacklist?
/// Need to store incoming coin until it is finalised, so we can revert it
/// "Insurance" component for victims of double-spend?
/// Recipient has setting for maximum off-chain depth they would accept?
/// "Hybrid design", offline is for preconf, periodically settle online
pub struct Hardware {
    signing_key: PrivateKey,
    nonce: Nonce,
    account_state_cm: AccountStateCommitment,
}

impl Hardware {
    /// A new hardware wallet with nonce 0, initialised at the given
    /// account state commitment.
    pub fn new(account_state_cm: AccountStateCommitment) -> Self {
        let mut rng: StdRng = rand::make_rng();
        Self { signing_key: PrivateKey(rng.random()), nonce: Nonce::default(), account_state_cm }
    }

    /// Sign over the nonce and the account state commitment
    pub fn sign_nonce_and_state_cm(&self) -> Signature {
        let nonce: u128 = self.nonce.inner().into();

        Signature(nonce ^ self.account_state_cm.0)
    }
}

impl State for Hardware {
    type Genesis = AccountStateCommitment;
    type GenesisClaim = ();

    /// NB the tachygram pubkey is just fixed to the hardware pubkey
    type Claim = HardwareClaim;
    type ValidityProof = Signature;

    fn genesis(
        genesis_state: &Self::Genesis,
        genesis_claim: &Self::GenesisClaim,
        initial_state: &Self,
    ) -> Self::ValidityProof {
        initial_state.sign_nonce_and_state_cm()
    }

    fn update(
        &mut self,
        claim: &HardwareClaim,
        _claim_validity_proof: &<Self::Claim as crate::claim::Claim>::ValidityProof,
        state_validity_proof: &Signature,
    ) -> Signature {
        // Increment nonce
        self.nonce.increment();

        // Update account state commitment
        self.account_state_cm = claim.account_state_cm;

        self.sign_nonce_and_state_cm()
    }

    fn prove_claim_inclusion(
        &self,
        claim: &Self::Claim,
    ) -> <Self::Claim as crate::claim::Claim>::InclusionProof {
        let sig = self.sign_nonce_and_state_cm();

        HardwareClaimProof {
            signature: sig,
            pubkey: self.signing_key.derive_pubkey(),
            nonce: self.nonce,
        }
    }

    fn prove_claim_uniqueness(
        &self,
        claim: &<Self::Claim as crate::claim::Claim>::SerialNumber,
        aux: &<Self::Claim as crate::claim::Claim>::UniquenessProofAux,
    ) -> <Self::Claim as crate::claim::Claim>::UniquenessProof {
        let sig = self.sign_nonce_and_state_cm();

        HardwareClaimProof {
            signature: sig,
            pubkey: self.signing_key.derive_pubkey(),
            nonce: self.nonce,
        }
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
