//! Coins: the value-bearing objects an account sends and receives.
//!
//! A coin has a unique `identifier` (derived from the sending account state),
//! a `recipient` [`Address`], and an `amount`. The account-side balance
//! mechanics live on [`AccountState`](crate::account::AccountState).

use crate::{
    hash::{Digest, hash_bytes},
    ledger::StateRoot,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Coin {
    pub identifier: CoinId,
    pub recipient: Address,
    pub amount: Value,
    /// The coin's *time*: the ledger root its sending account was finalised
    /// in, set when the account ratchets and the coin moves from `sentCoins`
    /// to `finalisedOutgoingCoins` — the spec's `c.anchor`. The empty root
    /// ([`StateRoot::empty`]) until then: no finalisation can name it, since
    /// finalising needs a published sigil and so a block.
    pub anchor: StateRoot,
}

/// The root of one of an account's coin accumulators (see
/// [`AccountState`](crate::account::AccountState)): what `cm(σ)` binds for
/// each of the three coin sets, and, for `finalisedOutgoingCoins`, the
/// public input a coin proof opens a leaf against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CoinAccumulatorRoot(pub Digest);

impl CoinAccumulatorRoot {
    /// The root of an empty accumulator: the all-zero digest, for the binary
    /// tree and the sparse Merkle tree alike.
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

    /// Whether the coin has been finalised — its anchor is a real root, not
    /// the empty one.
    pub fn is_finalised(&self) -> bool {
        self.anchor != StateRoot::empty()
    }

    /// The coin's bytes, the preimage of its accumulator leaf
    /// ([`Self::leaf`]):
    ///
    /// ```text
    /// identifier ‖ recipient ‖ amount_le ‖ anchor
    /// //  32     ‖ 32        ‖ 8         ‖ 32 (empty root until finalised)
    /// ```
    ///
    /// **This layout and its ordering are protocol format.** An account's
    /// coin accumulators hold these leaves, so
    /// [`AccountState::commit`](crate::account::AccountState::commit) binds
    /// every field of every coin into `cm(σ)` through their roots, the
    /// sigil that publishes a state signs its coins' payees, amounts and
    /// times along with it, and a coin proof that opens a leaf pins all
    /// four.
    pub fn to_bytes(&self) -> [u8; 104] {
        let mut bytes = [0u8; 104];
        bytes[..32].copy_from_slice(&self.identifier);
        bytes[32..64].copy_from_slice(&self.recipient.to_bytes());
        bytes[64..72].copy_from_slice(&self.amount.0.to_le_bytes());
        bytes[72..].copy_from_slice(&self.anchor.digest());
        bytes
    }

    /// The coin's leaf in an account's coin accumulators: the tagged hash of
    /// [`Self::to_bytes`]. Protocol format.
    pub fn leaf(&self) -> Digest {
        crate::hash::hash_bytes(&self.to_bytes())
    }

    /// This coin with its time set to `anchor` — what a ratchet finalises it
    /// as (`check_advance` in `crate::relations::state_transition`).
    pub fn anchored(&self, anchor: StateRoot) -> Coin {
        Coin { anchor, ..*self }
    }
}
