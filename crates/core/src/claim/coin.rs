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

/// Derive a coin's identifier from the sending account state, the coin's index
/// within that state's outgoing coins, and **the payee and amount**:
///
/// ```text
/// identifier = H(account_state_hash ‖ index_be64 ‖ recipient ‖ amount_le)
///            //  32                 ‖ 8          ‖ 32        ‖ 8
/// ```
///
/// **This preimage and its ordering are protocol format** — a future circuit
/// must recompute it — so it is documented here rather than left implicit.
///
/// # Why recipient and amount are in the preimage
///
/// The identifier names the coin in the sender's `sent_coins`, which
/// [`AccountState::commit`](crate::account::AccountState::commit) binds into
/// `cm(σ)` and the sigil signs onto the DA layer. Folding the payee and
/// amount in ties the name to its terms, so the eventual coin proof (inclusion
/// of the coin in the sender's outgoing set, opened against `cm(σ)`) enforces
/// both for free. Without it a future circuit would have nothing to check them
/// against: the recipient and amount would remain purely receiver-asserted.
///
/// The base construction is `hash(account_state_hash ‖ index)`, extended here
/// with the payee and amount. Note the spec instead calls a coinID a "random
/// string" whose
/// "construction does not need to be checked by the circuit"; deriving it is a
/// deliberate departure — it is what carries the payee binding, and the
/// per-state `index` keeps identifiers distinct within one account state.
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
