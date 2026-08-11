//! Coins: the value-bearing objects an account sends and receives.
//!
//! Adopts the ZKCoins model: a coin has a unique `identifier` (derived from the
//! sending account state), a `recipient` [`Address`], and an `amount`. The
//! account-side balance mechanics live on [`AccountState`]; the proofs here are
//! placeholders for the eventual client-side circuit.

use crate::{
    account::AccountState,
    claim::Claim,
    hash::{Digest, hash_bytes},
    resource::{id::Address, value::Value},
};

/// A coin's unique identifier (a 32-byte digest).
pub type CoinId = Digest;

/// Derive a coin's identifier from the sending account state, the coin's index
/// within that state's outgoing coins, and **the payee and amount**:
///
/// ```text
/// identifier = H(account_state_hash ‖ index_be ‖ recipient ‖ amount_le)
///            //  32                 ‖ 4        ‖ 32        ‖ 8
/// ```
///
/// **This preimage and its ordering are protocol format** — a future circuit
/// must recompute it — so it is documented here rather than left implicit.
///
/// # Why recipient and amount are in the preimage
///
/// The identifier is what lands in the sender's `sent_coins`, which
/// [`AccountState::commit`] binds into `cm(σ)` and the sigil signs onto the DA
/// layer. Folding the payee and amount in therefore makes the *published*
/// sigil transitively commit to them, so the eventual coin proof (inclusion of
/// the coin in the sender's outgoing set, opened against `cm(σ)`) enforces both
/// for free. Without it a future circuit would have nothing to check them
/// against: the recipient and amount would remain purely receiver-asserted.
///
/// The base construction is ZKCoins' (`hash(account_state_hash ‖ index)`),
/// extended here. Note the spec instead calls a coinID a "random string" whose
/// "construction does not need to be checked by the circuit"; deriving it is a
/// deliberate departure — it is what carries the payee binding, and the
/// per-state `index` keeps identifiers distinct within one account state.
pub fn coin_identifier(
    account_state_hash: Digest,
    index: u32,
    recipient: Address,
    amount: Value,
) -> CoinId {
    let mut preimage = [0u8; 76];
    preimage[..32].copy_from_slice(&account_state_hash);
    preimage[32..36].copy_from_slice(&index.to_be_bytes());
    preimage[36..68].copy_from_slice(&recipient.to_bytes());
    preimage[68..].copy_from_slice(&amount.0.to_le_bytes());
    hash_bytes(&preimage)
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

// Seam-only (maintainer): this proof appears just in `ValidityProof::Receive`
// and as `Coin`'s `Claim::InclusionProof` assoc type; the shipping binaries
// never construct it. Kept for the future PCD circuits built on the seam.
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
    /// Not implemented yet: still a `u128` placeholder. Eventually this should
    /// be an SMT Merkle non-inclusion proof against the account's coin-history
    /// SMT.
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
    /// been received before by this account, plus the **blind opening its
    /// address** as the receiving account's own — the spec's transition-4
    /// witness ("verify recipient: Address belongs to current account").
    ///
    /// Carrying the blind here rather than inferring the payee is what makes the
    /// check an identity equality against the account being credited: the
    /// identity half comes from that account's own state, so a caller supplying
    /// someone else's blind proves nothing. See
    /// [`AccountState::receive`](crate::account::AccountState::receive).
    Receive(
        crate::state::account::StateTransitionProof,
        InclusionProof,
        NonInclusionProof,
        Digest,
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

// Open question (maintainer): whether `Claim::InclusionProof` is really
// applicable to a coin — part of the deliberately kept trait seam.
impl Claim for Coin {
    type Resource = Value;
    type State = AccountState;

    type UniquenessProof = NonInclusionProof;
    type UniquenessProofAux = ();

    type ValidityProof = ValidityProof;
    type SerialNumber = CoinId;

    type InclusionProof = InclusionProof;
}
