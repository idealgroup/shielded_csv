//! Coins: the value-bearing objects an account sends and receives.
//!
//! Adopts the ZKCoins model: a coin has a unique `identifier` (derived from the
//! sending account state), a `recipient` [`Address`], and an `amount`. The
//! account-side balance mechanics live on [`AccountState`]; the proofs here are
//! placeholders for the eventual client-side circuit.

use bitcoin::hashes::{Hash, sha256};
use rand::{RngExt, rngs::StdRng};

use crate::{
    claim::Claim,
    resource::{id::Address, value::Value},
    state::account::AccountState,
};

/// A coin's unique identifier (a 32-byte hash).
pub type CoinId = [u8; 32];

/// Derive a coin's identifier from the sending account-state hash and the
/// coin's index within that state's outgoing coins (ZKCoins construction:
/// `hash(account_state_hash || index)`).
pub fn coin_identifier(account_state_hash: [u8; 32], index: u32) -> CoinId {
    let mut preimage = [0u8; 36];
    preimage[..32].copy_from_slice(&account_state_hash);
    preimage[32..].copy_from_slice(&index.to_be_bytes());
    sha256::Hash::hash(&preimage).to_byte_array()
}

/// A coin: `amount` sent to `recipient`, identified by `identifier`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coin {
    pub identifier: CoinId,
    pub recipient: Address,
    pub amount: Value,
}

impl Coin {
    pub fn recipient(&self) -> Address {
        self.recipient
    }
}

/// A random serial-number placeholder retained for the [`Claim`] scaffolding.
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct SerialNumber(u128);

impl SerialNumber {
    pub fn random(rng: &mut StdRng) -> Self {
        Self(rng.random())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct InclusionProof(pub u128);

impl InclusionProof {
    pub fn verify(&self) -> bool {
        // TODO: real client-side proof.
        true
    }
}

#[derive(Debug, Clone, Copy)]
pub enum NonInclusionProof {
    Dummy,
    Proof(u128),
}

impl NonInclusionProof {
    pub fn verify(&self) -> bool {
        // TODO: real client-side proof.
        true
    }
}

#[derive(Debug, Clone)]
pub enum ValidityProof {
    /// Proof that a coin was minted on the ledger and not received before by
    /// this account.
    Mint(NonInclusionProof),
    /// Proof that a coin came from a valid account's outgoing coins and has not
    /// been received before by this account.
    Receive(
        crate::state::account::StateTransitionProof,
        InclusionProof,
        NonInclusionProof,
    ),
    /// Dummy proof for spending a coin held by this account.
    Spend,
}

impl ValidityProof {
    pub fn verify(&self) -> bool {
        // TODO: real client-side proof.
        true
    }
}

impl Claim for Coin {
    type Resource = Value;
    type State = AccountState;

    type UniquenessProof = NonInclusionProof;
    type UniquenessProofAux = ();

    type ValidityProof = ValidityProof;
    type SerialNumber = CoinId;

    type InclusionProof = InclusionProof;
}
