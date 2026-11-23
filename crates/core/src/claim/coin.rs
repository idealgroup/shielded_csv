//! Coins: the value-bearing objects an account sends and receives.
//!
//! A coin has a unique `identifier` (derived from the sending account state),
//! a `recipient` [`Address`], and an `amount`. The account-side balance
//! mechanics live on [`AccountState`](crate::account::AccountState).

use crate::{
    hash::{Digest, hash_bytes},
    ledger::StateRoot,
    resource::{
        id::{Address, tag},
        value::Value,
    },
};

/// A coin's unique identifier (a 32-byte digest).
pub type CoinId = Digest;

/// Derive an account coin's identifier from the post-debit state hash, the
/// zero-based index at which the coin will be appended, and the payment terms.
///
/// ```text
/// hash_bytes(0x22 ‖ account_state_hash ‖ index_be64 ‖ recipient ‖ amount_le)
/// ```
///
/// This preimage is protocol format. The Send relation recomputes it before
/// appending the coin. [`AccountState::hash`](crate::account::AccountState::hash)
/// binds the sender identity, balance and current public key. The sender
/// identity distinguishes accounts and the append index distinguishes sends
/// along one account history, even when the payment terms match.
///
/// The coin proof opens the immutable leaf, binding the same identifier,
/// recipient and amount across all proofs of that leaf. The sender's account
/// proof certifies the derivation using the private account state.
pub fn coin_identifier(
    account_state_hash: Digest,
    index: u64,
    recipient: Address,
    amount: Value,
) -> CoinId {
    let mut preimage = [0u8; 81];
    preimage[0] = tag::COIN_IDENTIFIER;
    preimage[1..33].copy_from_slice(&account_state_hash);
    preimage[33..41].copy_from_slice(&index.to_be_bytes());
    preimage[41..73].copy_from_slice(&recipient.to_bytes());
    preimage[73..].copy_from_slice(&amount.0.to_le_bytes());
    hash_bytes(&preimage)
}

/// A coin: `amount` sent to `recipient`, identified by `identifier`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Coin {
    pub identifier: CoinId,
    pub recipient: Address,
    pub amount: Value,
    /// The coin's *time*: a ledger root containing the finalisation of the
    /// account that sent it — the spec's `c.anchor`. In the sender's
    /// sent-coin accumulator every coin is untimed (the empty root,
    /// [`StateRoot::empty`]): a leaf never changes once appended, and
    /// finalisation is recorded by the account's finalised index instead. A
    /// coin proof times the coin with the sender's current anchor, and that
    /// is the form a receiver credits and holds.
    pub anchor: StateRoot,
}

/// The root of one of an account's coin accumulators (see
/// [`AccountState`](crate::account::AccountState)): what `cm(σ)` binds for
/// each coin set, and, for the sent coins, the public input a coin proof
/// opens a leaf against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CoinAccumulatorRoot(pub Digest);

impl CoinAccumulatorRoot {
    /// The root of an empty accumulator: the all-zero digest, for the MMR
    /// and the sparse Merkle tree alike.
    pub fn empty() -> Self {
        Self(crate::hash::ZERO_DIGEST)
    }

    pub fn digest(&self) -> Digest {
        self.0
    }
}

impl Coin {
    pub fn recipient(&self) -> Address {
        self.recipient
    }

    /// Whether the coin carries a time — a real root, not the empty one. A
    /// coin as a receiver holds it does; a coin in its sender's accumulator
    /// never does.
    pub fn is_finalised(&self) -> bool {
        self.anchor != StateRoot::empty()
    }

    /// The coin's bytes as a receiver holds it, the preimage of its leaf in
    /// the received-coins accumulator ([`Self::received_leaf`]):
    ///
    /// ```text
    /// identifier ‖ recipient ‖ amount_le ‖ anchor
    /// //  32     ‖ 32        ‖ 8         ‖ 32 (the coin's time)
    /// ```
    ///
    /// **This layout and its ordering are protocol format.** The received
    /// root binds every field of every received coin, time included, so
    /// [`AccountState::commit`](crate::account::AccountState::commit) does
    /// too.
    pub fn to_bytes(&self) -> [u8; 104] {
        let mut bytes = [0u8; 104];
        bytes[..32].copy_from_slice(&self.identifier);
        bytes[32..64].copy_from_slice(&self.recipient.to_bytes());
        bytes[64..72].copy_from_slice(&self.amount.0.to_le_bytes());
        bytes[72..].copy_from_slice(&self.anchor.digest());
        bytes
    }

    /// The coin's leaf in its receiver's accumulator: the hash of
    /// [`Self::to_bytes`] under [`tag::RECEIVED_LEAF`],
    ///
    /// ```text
    /// H(0x23 ‖ identifier ‖ recipient ‖ amount_le ‖ anchor)
    /// ```
    ///
    /// **Protocol format.**
    pub fn received_leaf(&self) -> Digest {
        let mut preimage = [0u8; 105];
        preimage[0] = tag::RECEIVED_LEAF;
        preimage[1..].copy_from_slice(&self.to_bytes());
        hash_bytes(&preimage)
    }

    /// The coin's immutable leaf in its sender's accumulator: the hash,
    /// under [`tag::OUTGOING_LEAF`], of
    ///
    /// ```text
    /// 0x24 ‖ identifier ‖ recipient ‖ amount_le
    /// // 1 ‖  32        ‖ 32        ‖ 8
    /// ```
    ///
    /// with no time, which a coin proof supplies instead. **Protocol
    /// format.** The sent root binds every sent coin's terms, so
    /// [`AccountState::commit`](crate::account::AccountState::commit) does
    /// too, and a coin proof that opens a leaf pins all three.
    pub fn outgoing_leaf(&self) -> Digest {
        let mut bytes = [0u8; 73];
        bytes[0] = tag::OUTGOING_LEAF;
        bytes[1..33].copy_from_slice(&self.identifier);
        bytes[33..65].copy_from_slice(&self.recipient.to_bytes());
        bytes[65..].copy_from_slice(&self.amount.0.to_le_bytes());
        hash_bytes(&bytes)
    }

    /// This coin with its time set to `anchor` — what a ratchet finalises it
    /// as (`check_advance` in `crate::relations::state_transition`).
    pub fn anchored(&self, anchor: StateRoot) -> Coin {
        Coin { anchor, ..*self }
    }
}
