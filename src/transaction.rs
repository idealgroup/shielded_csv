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

/// Placeholder validity proof carried alongside a sigil.
///
/// Real transactions will carry the client-side PCD proof that the new
/// account-state commitment is a valid transition from the nullified one —
/// including the nullifier's uniqueness, which the PCD proves internally rather
/// than shipping alongside. Today it is an empty stub whose
/// [`verify`](TxProof::verify) is always true, mirroring the other
/// `verify() -> true` proof stubs in the crate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxProof;

impl TxProof {
    /// Whether the proof is valid. Always `true` while proofs are stubbed.
    pub fn verify(&self) -> bool {
        // TODO: verify the real client-side PCD proof.
        true
    }
}

/// A transaction submitted by a wallet to a publisher: the sigil that nullifies
/// the old account state and commits to the new one, plus its validity proof.
///
/// The wallet still consults a vRPC before publishing — to advance its trusted
/// anchor and check its nullifier is unspent — but that non-inclusion proof is
/// *not* carried here: in the real protocol it is folded into the PCD, and the
/// publisher enforces uniqueness from its own consensus view
/// ([`Publisher::submit`]'s `is_spent` check), not from a transported proof.
///
/// [`Publisher::submit`]: crate::publisher::Publisher::submit
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transaction {
    /// The account-state transition being published.
    pub sigil: Sigil,
    /// Proof that the transition is valid (placeholder).
    pub proof: TxProof,
}

impl Transaction {
    pub fn new(sigil: Sigil, proof: TxProof) -> Self {
        Self { sigil, proof }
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

    fn sample_tx(secret: u128) -> Transaction {
        Transaction::new(crate::testing::sigil(secret), TxProof)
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
