//! The wallet-to-publisher transaction: a [`Sigil`] plus its validity
//! proof.
//!
//! A client (wallet) builds a [`Transaction`], serialises it, and posts it to
//! a publisher, which strips the sigil and feeds it to
//! [`Publisher::submit`]. The proof is a placeholder ([`TxProof`]) matching the
//! current all-stub crypto: it will grow into the real client-side PCD proof
//! that the account-state transition is valid.
//!
//! [`Publisher::submit`]: crate::publisher::Publisher::submit

use serde::{Deserialize, Serialize};

use crate::claim::sigil::Sigil;
use crate::vrpc::NonInclusionResponse;

/// Placeholder validity proof carried alongside a sigil.
///
/// Real transactions will carry the client-side proof that the new
/// account-state commitment is a valid transition from the nullified one;
/// today it is an empty stub whose [`verify`](TxProof::verify) is always true,
/// mirroring the other `verify() -> true` proof stubs in the crate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxProof;

impl TxProof {
    /// Whether the proof is valid. Always `true` while proofs are stubbed.
    pub fn verify(&self) -> bool {
        // TODO: verify the real client-side PCD proof.
        true
    }
}

/// A transaction submitted by a wallet to a publisher: the sigil that
/// nullifies the old account state and commits to the new one, plus its
/// validity proof and (optionally) a uniqueness proof.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transaction {
    /// The account-state transition being published.
    pub sigil: Sigil,
    /// Proof that the transition is valid (placeholder).
    pub proof: TxProof,
    /// A vRPC non-inclusion proof that the sigil's nullifier is unspent in the
    /// served window, signed by the validator. `None` when the wallet did not
    /// consult a vRPC; a publisher configured with a trusted validator key
    /// requires and re-checks it (see [`Publisher::submit`]).
    ///
    /// [`Publisher::submit`]: crate::publisher::Publisher::submit
    pub uniqueness: Option<NonInclusionResponse>,
}

impl Transaction {
    /// A transaction with no uniqueness proof (the wallet did not consult a
    /// vRPC). Use [`Transaction::with_uniqueness`] to attach one.
    pub fn new(sigil: Sigil, proof: TxProof) -> Self {
        Self {
            sigil,
            proof,
            uniqueness: None,
        }
    }

    /// Attach a vRPC uniqueness proof to this transaction.
    pub fn with_uniqueness(mut self, uniqueness: NonInclusionResponse) -> Self {
        self.uniqueness = Some(uniqueness);
        self
    }

    /// Serialise for transport to a publisher (bincode).
    pub fn to_bytes(&self) -> Vec<u8> {
        bincode::serde::encode_to_vec(self, bincode::config::standard())
            .expect("Transaction serialises")
    }

    /// Deserialise a transaction received by a publisher; `Err` on malformed
    /// bytes or any trailing data after the transaction.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let (tx, read) = bincode::serde::decode_from_slice(bytes, bincode::config::standard())
            .map_err(|e| e.to_string())?;
        if read != bytes.len() {
            return Err(format!(
                "{} trailing byte(s) after transaction",
                bytes.len() - read
            ));
        }
        Ok(tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::AccountStateCommitment;
    use crate::resource::id::IDSeed;

    fn sample_tx(secret: u128) -> Transaction {
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(&secret.to_le_bytes());
        let seed = IDSeed(bytes);
        let sigil = seed
            .derive_privkey()
            .sign_account_state(&AccountStateCommitment::dummy(secret));
        Transaction::new(sigil, TxProof)
    }

    #[test]
    fn bincode_round_trips() {
        let tx = sample_tx(42);
        let bytes = tx.to_bytes();
        assert_eq!(Transaction::from_bytes(&bytes).unwrap(), tx);
    }

    #[test]
    fn from_bytes_rejects_garbage() {
        assert!(Transaction::from_bytes(&[0xff; 3]).is_err());
    }

    #[test]
    fn from_bytes_rejects_trailing_data() {
        let mut bytes = sample_tx(42).to_bytes();
        bytes.push(0x00);
        assert!(Transaction::from_bytes(&bytes).is_err());
    }
}
