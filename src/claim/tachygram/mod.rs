use crate::{
    claim::{Claim, tachygram::deanonymise::Ciphertext},
    resource::id::{ID, IDSeed, PrivateKey, PublicKey},
    state::ledger::{Accumulator, BlockHeight, Ledger},
};

mod deanonymise;

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct AccountStateCommitment(pub u128);

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct Signature(u128);

/// An object that atomically:
/// - nullifies an old account state, and
/// - commits to a new account state.
#[derive(Debug, Clone, PartialEq, Copy)]
pub struct Tachygram {
    /// Ephemeral public key from nullified account state
    pub pubkey: PublicKey,
    /// Commitment to new account state
    pub msg: AccountStateCommitment,
    /// Signature used to deanonymise double-spends
    pub sig: Signature,
    /// Encryption of long-lived ID under ephemeral privkey
    pub enc_id: Ciphertext,
}

impl Tachygram {
    pub fn verify(&self, signature: &Signature) -> bool {
        // TODO
        true
    }
}

#[derive(Debug, Clone)]
pub struct InclusionProof {
    pub account_state_commitment: AccountStateCommitment,
    pub accumulator: Accumulator,
}

impl InclusionProof {
    pub fn verify(&self) -> bool {
        // TODO
        true
    }
}

impl Claim for Tachygram {
    type Resource = ID;
    type State = Ledger;

    type UniquenessProof = NonInclusionProof;
    type UniquenessProofAux = PublicKey;

    type ValidityProof = Signature;
    type SerialNumber = PublicKey;

    type InclusionProof = InclusionProof;
}

#[derive(Debug, Clone)]
pub struct NonInclusionProof {
    pub t0: BlockHeight,
    pub t1: BlockHeight,
    pub pubkey: PublicKey,
    pub t1_accumulator: Accumulator,
}

impl NonInclusionProof {
    pub fn verify(&self) -> bool {
        // TODO
        true
    }
}

impl PrivateKey {
    pub fn sign_account_state(
        &self,
        id: IDSeed,
        account_state_commitment: &AccountStateCommitment,
    ) -> (Tachygram, Signature) {
        let sig = Signature(self.0);

        (
            Tachygram {
                pubkey: self.derive_pubkey(),
                msg: account_state_commitment.clone(),
                sig,
                enc_id: Ciphertext(self.0 ^ id.0),
            },
            sig,
        )
    }
}
