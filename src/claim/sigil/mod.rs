use bitcoin::hashes::{Hash, sha256};
use secp256k1::{Message, SECP256K1, schnorr};
use serde::{Deserialize, Serialize};

use crate::{
    claim::Claim,
    ledger::{
        BlockHeight, StateRoot,
        accumulator::{InclusionAccumulator, NonInclusionAccumulator},
        mmr::{MmrAccumulator, MmrInclusionProof},
        smt::{SmtAccumulator, SmtNonInclusionProof, key_of},
    },
    poseidon::Digest,
    resource::id::{ID, PrivateKey, PublicKey},
    state::ledger::Validator,
};

/// A Poseidon commitment to an account state (see
/// [`AccountState::commit`](crate::account::AccountState::commit)):
/// binds the owner, the current public key, the balance, both coin lists, and
/// the ledger anchor, hidden by the account's blinding factor.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub struct AccountStateCommitment(pub Digest);

impl AccountStateCommitment {
    /// A distinct throwaway commitment per `i` — a test fixture, not a real
    /// account-state binding.
    #[cfg(test)]
    pub(crate) fn dummy(i: u128) -> Self {
        Self(crate::poseidon::hash_bytes(&i.to_le_bytes()))
    }
}

/// A BIP340 Schnorr signature over the account-state commitment, made with the
/// nullified state's ephemeral key.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub struct Signature(pub schnorr::Signature);

/// The BIP340 message signed by / verified against a sigil: a 32-byte SHA-256
/// digest of the account-state commitment (hashed rather than signed raw, to
/// domain-separate sigil signatures from any other signature over a digest).
fn signing_message(commitment: &AccountStateCommitment) -> Message {
    let digest = sha256::Hash::hash(&commitment.0);
    Message::from_digest(digest.to_byte_array())
}

/// An object that atomically:
/// - nullifies an old account state, and
/// - commits to a new account state.
#[derive(Debug, Clone, PartialEq, Copy, Serialize, Deserialize)]
pub struct Sigil {
    /// Ephemeral public key from nullified account state
    pub pubkey: PublicKey,
    /// Commitment to new account state
    pub msg: AccountStateCommitment,
    /// Signature
    pub sig: Signature,
}

impl Sigil {
    /// Whether `signature` is a valid Schnorr signature by this sigil's public
    /// key over its account-state commitment.
    pub fn verify(&self, signature: &Signature) -> bool {
        SECP256K1
            .verify_schnorr(&signature.0, &signing_message(&self.msg), &self.pubkey.0)
            .is_ok()
    }

    /// The nullifier this sigil spends: the nullified account state's ephemeral
    /// public key (a 32-byte x-only key).
    pub fn nullifier(&self) -> [u8; 32] {
        self.pubkey.to_bytes()
    }
}

/// Serialise a bundle of sigils for publication on the DA layer.
pub fn encode_bundle(sigils: &[Sigil]) -> Vec<u8> {
    bincode::serde::encode_to_vec(sigils, bincode::config::standard()).expect("sigils serialise")
}

/// Deserialise a DA-layer bundle back into its sigils; `None` unless `bytes` is
/// exactly a bincode-encoded sequence of sigils with no trailing data.
pub fn decode_bundle(bytes: &[u8]) -> Option<Vec<Sigil>> {
    let (sigils, read): (Vec<Sigil>, usize) =
        bincode::serde::decode_from_slice(bytes, bincode::config::standard()).ok()?;
    (read == bytes.len()).then_some(sigils)
}

/// Inclusion of a sigil's nullifier in the ledger's inclusion (MMR)
/// accumulator, against a committed [`StateRoot`].
#[derive(Debug, Clone)]
pub struct InclusionProof {
    pub nullifier: Digest,
    pub proof: MmrInclusionProof,
    pub root: StateRoot,
}

impl InclusionProof {
    pub fn verify(&self) -> bool {
        self.root.inclusion.is_some_and(|root| {
            MmrAccumulator::verify_inclusion(&root, &self.nullifier, &self.proof)
        })
    }
}

impl Claim for Sigil {
    type Resource = ID;
    // Open question (maintainer): `Validator` as the sigil's `State` may be
    // the wrong fit — part of the deliberately kept trait seam, revisit there.
    type State = Validator;

    type UniquenessProof = NonInclusionProof;
    type UniquenessProofAux = PublicKey;

    type ValidityProof = Signature;
    type SerialNumber = PublicKey;

    type InclusionProof = InclusionProof;
}

/// Non-inclusion of a sigil's nullifier in the ledger's non-inclusion (SMT)
/// accumulator over the window of blocks `(t0, t1]`, against a committed
/// [`StateRoot`].
#[derive(Debug, Clone)]
pub struct NonInclusionProof {
    pub t0: BlockHeight,
    pub t1: BlockHeight,
    // The nullifier IS the x-only pubkey — serialized to its 32 bytes, i.e.
    // its `Digest` representation, which is what the accumulators key on.
    pub nullifier: Digest,
    pub proof: SmtNonInclusionProof,
    pub root: StateRoot,
}

impl NonInclusionProof {
    pub fn verify(&self) -> bool {
        self.root.non_inclusion.is_some_and(|root| {
            SmtAccumulator::verify_non_inclusion(&root, &key_of(&self.nullifier), &self.proof)
        })
    }
}

impl PrivateKey {
    /// Sign an account-state commitment, producing the [`Sigil`] that carries
    /// the nullifier (this key's x-only pubkey), the commitment, and the
    /// Schnorr signature over it.
    pub fn sign_account_state(&self, account_state_commitment: &AccountStateCommitment) -> Sigil {
        let message = signing_message(account_state_commitment);
        let sig = Signature(SECP256K1.sign_schnorr_no_aux_rand(&message, &self.keypair()));
        Sigil {
            pubkey: self.derive_pubkey(),
            msg: *account_state_commitment,
            sig,
        }
    }
}
