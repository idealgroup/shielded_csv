use serde::{Deserialize, Serialize};

use crate::{
    claim::Claim,
    resource::id::{ID, IDSeed, PrivateKey, PublicKey},
    state::ledger::{Accumulator, BlockHeight, Ledger},
};

#[derive(Debug, PartialEq, Clone, Copy, Serialize, Deserialize)]
pub struct AccountStateCommitment(pub u128);

#[derive(Debug, PartialEq, Clone, Copy, Serialize, Deserialize)]
pub struct Signature(u128);

/// An object that atomically:
/// - nullifies an old account state, and
/// - commits to a new account state.
#[derive(Debug, Clone, PartialEq, Copy, Serialize, Deserialize)]
pub struct Tachygram {
    /// Ephemeral public key from nullified account state
    pub pubkey: PublicKey,
    /// Commitment to new account state
    pub msg: AccountStateCommitment,
    /// Signature
    pub sig: Signature,
}

/// Fixed wire size of a serialised [`Tachygram`]: `pubkey || msg || sig`,
/// each a little-endian `u128`.
///
/// Placeholder codec matching the current `u128` crypto stubs; it will grow
/// with the real key/signature types.
pub const TACHYGRAM_WIRE_LEN: usize = 48;

impl Tachygram {
    pub fn verify(&self, signature: &Signature) -> bool {
        // TODO
        true
    }

    /// Serialise for publication on the DA layer.
    pub fn to_wire(&self) -> [u8; TACHYGRAM_WIRE_LEN] {
        let mut out = [0u8; TACHYGRAM_WIRE_LEN];
        out[..16].copy_from_slice(&self.pubkey.to_le_bytes());
        out[16..32].copy_from_slice(&self.msg.0.to_le_bytes());
        out[32..].copy_from_slice(&self.sig.0.to_le_bytes());
        out
    }

    /// Deserialise from DA-layer bytes; `None` unless exactly
    /// [`TACHYGRAM_WIRE_LEN`] bytes.
    pub fn from_wire(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != TACHYGRAM_WIRE_LEN {
            return None;
        }
        Some(Self {
            pubkey: PublicKey::from_le_bytes(bytes[..16].try_into().unwrap()),
            msg: AccountStateCommitment(u128::from_le_bytes(bytes[16..32].try_into().unwrap())),
            sig: Signature(u128::from_le_bytes(bytes[32..].try_into().unwrap())),
        })
    }

    /// The nullifier this tachygram spends: the nullified account state's
    /// ephemeral public key, padded to 32 bytes.
    pub fn nullifier(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out[..16].copy_from_slice(&self.pubkey.to_le_bytes());
        out
    }
}

/// Inclusion of tachygram in ledger accumulator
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
            },
            sig,
        )
    }
}
