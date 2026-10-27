//! Coins: the value-bearing objects an account sends and receives.
//!
//! A coin has two forms, the spec's two sides of one object. As its sender
//! holds it, a [`Coin`] is the immutable outgoing leaf `(coinTag, value,
//! recipient)`: a 32-byte `tag` the sender chose, an `amount`, and the
//! recipient [`Address`]. As its receiver credits it, a [`ReceivedCoin`] is
//! that coin under its `coin_id` — derived from the tag by the coin proof
//! under a domain separator naming the kind of coin ([`send_coin_id`],
//! [`deposit_coin_id`]) — timed at the `anchor` the proof supplied. The
//! account-side balance mechanics live on
//! [`AccountState`](crate::account::AccountState).
//!
//! The split is the spec's: the tag is the sender's to choose, and the
//! receiver never sees it bare — the coin proof's statement carries the
//! derived ID, and the receiver keys its received coins by that. The two
//! derivations are disjoint, so a coin an account sends never carries a
//! deposit coin's ID whatever tag its sender chose, and a pending deposit
//! cannot be pre-empted by a payment under its name.

use crate::{
    hash::{Digest, hash_bytes},
    ledger::StateRoot,
    resource::{
        id::{Address, tag},
        value::Value,
    },
};

/// The spec's `coinTag`: the 32 bytes a sender names a coin by in its
/// outgoing leaf. Its choice is the sender's; see [`coin_tag`] for this
/// implementation's.
pub type CoinTag = Digest;

/// The spec's `coinID`: the identifier a receiver records a coin under,
/// derived from its tag by the coin proof ([`send_coin_id`],
/// [`deposit_coin_id`]).
pub type CoinId = Digest;

/// This wallet's choice of tag for a coin it sends: a hash of the sending
/// account state, the coin's index within that state's outgoing coins, and
/// the payee and amount,
///
/// ```text
/// tag = H(0x22 ‖ account_state_hash ‖ index_be64 ‖ recipient ‖ amount_le)
/// //       1  ‖ 32                 ‖ 8          ‖ 32        ‖ 8
/// ```
///
/// Deterministic, so a seed-only recovery reproduces it; distinct per coin,
/// since the index moves with every send and the state hash with every
/// balance; and unpredictable to anyone without the account's state, which
/// is what keeps a third party from pre-empting the coin by sending the same
/// tag to the same payee first. **This is wallet policy, not protocol
/// format**: the spec leaves the tag to the sender, with uniqueness among the
/// coins it sends to one recipient as the sender's own responsibility, and no
/// relation checks how a tag was chosen. Another wallet may choose
/// differently; what every wallet must share is the leaf layout
/// ([`Coin::outgoing_leaf`]) and the ID derivation ([`send_coin_id`]).
pub fn coin_tag(
    account_state_hash: Digest,
    index: u64,
    recipient: Address,
    amount: Value,
) -> CoinTag {
    let mut preimage = [0u8; 81];
    preimage[0] = tag::COIN_TAG;
    preimage[1..33].copy_from_slice(&account_state_hash);
    preimage[33..41].copy_from_slice(&index.to_be_bytes());
    preimage[41..73].copy_from_slice(&recipient.to_bytes());
    preimage[73..].copy_from_slice(&amount.0.to_le_bytes());
    hash_bytes(&preimage)
}

/// The spec's `H_send`: the ID of a coin an account sent, from its tag,
///
/// ```text
/// coin_id = H(0x31 ‖ tag)   // 1 + 32 = 33 bytes
/// ```
///
/// Derived inside the coin proof's account case
/// ([`crate::relations::coin::AccountCoinWitness`]), never supplied.
/// **Protocol format.**
pub fn send_coin_id(tag: &CoinTag) -> CoinId {
    domain_coin_id(tag::SEND_COIN_ID, tag)
}

/// The spec's `H_dep`: the ID of a deposit coin, from its tag,
///
/// ```text
/// coin_id = H(0x32 ‖ tag)   // 1 + 32 = 33 bytes
/// ```
///
/// Derived inside the coin proof's deposit case
/// ([`crate::relations::coin::DepositCoinWitness`]), never supplied. The
/// domain is disjoint from [`send_coin_id`]'s, so no sent coin's ID is a
/// deposit's. **Protocol format.**
pub fn deposit_coin_id(tag: &CoinTag) -> CoinId {
    domain_coin_id(tag::DEPOSIT_COIN_ID, tag)
}

fn domain_coin_id(domain: u8, tag: &CoinTag) -> CoinId {
    let mut preimage = [0u8; 33];
    preimage[0] = domain;
    preimage[1..].copy_from_slice(tag);
    hash_bytes(&preimage)
}

/// A coin as its sender holds it: the spec's immutable outgoing leaf
/// `(coinTag, value, recipient)`. It carries neither an ID nor a time; the
/// coin proof derives the one and supplies the other ([`ReceivedCoin`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Coin {
    /// The sender's tag for the coin ([`coin_tag`] here; any 32 bytes in the
    /// spec).
    pub tag: CoinTag,
    pub recipient: Address,
    pub amount: Value,
}

/// A coin as its receiver credits and holds it: the spec's `Coin` with its
/// `coinID` and `anchor` set, as the coin proof's public statement carries
/// it ([`crate::relations::coin::CoinStatement`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReceivedCoin {
    /// The identifier the receiver records the coin under: the tag's ID in
    /// the domain of the case that proved it.
    pub coin_id: CoinId,
    pub recipient: Address,
    pub amount: Value,
    /// The coin's *time*: a ledger root containing the finalisation that
    /// covers it — the spec's `c.anchor`, supplied by the coin proof.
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

    /// The coin's immutable leaf in its sender's accumulator: the hash,
    /// under [`tag::OUTGOING_LEAF`], of
    ///
    /// ```text
    /// 0x24 ‖ tag ‖ recipient ‖ amount_le
    /// // 1 ‖ 32  ‖ 32        ‖ 8
    /// ```
    ///
    /// with no ID and no time, which a coin proof derives and supplies.
    /// **Protocol format.** The sent root binds every sent coin's terms, so
    /// [`AccountState::commit`](crate::account::AccountState::commit) does
    /// too, and a coin proof that opens a leaf pins all three.
    pub fn outgoing_leaf(&self) -> Digest {
        let mut bytes = [0u8; 73];
        bytes[0] = tag::OUTGOING_LEAF;
        bytes[1..33].copy_from_slice(&self.tag);
        bytes[33..65].copy_from_slice(&self.recipient.to_bytes());
        bytes[65..].copy_from_slice(&self.amount.0.to_le_bytes());
        hash_bytes(&bytes)
    }

    /// This coin as a payee receives it from the account that sent it: under
    /// its send-domain ID ([`send_coin_id`]), timed at `anchor` — what the
    /// account case of a coin proof states.
    pub fn sent(&self, anchor: StateRoot) -> ReceivedCoin {
        ReceivedCoin {
            coin_id: send_coin_id(&self.tag),
            recipient: self.recipient,
            amount: self.amount,
            anchor,
        }
    }
}

impl ReceivedCoin {
    pub fn recipient(&self) -> Address {
        self.recipient
    }

    /// The coin's bytes as a receiver holds it, the preimage of its leaf in
    /// the received-coins accumulator ([`Self::received_leaf`]):
    ///
    /// ```text
    /// coin_id ‖ recipient ‖ amount_le ‖ anchor
    /// // 32   ‖ 32        ‖ 8         ‖ 32 (the coin's time)
    /// ```
    ///
    /// **This layout and its ordering are protocol format.** The received
    /// root binds every field of every received coin, time included, so
    /// [`AccountState::commit`](crate::account::AccountState::commit) does
    /// too.
    pub fn to_bytes(&self) -> [u8; 104] {
        let mut bytes = [0u8; 104];
        bytes[..32].copy_from_slice(&self.coin_id);
        bytes[32..64].copy_from_slice(&self.recipient.to_bytes());
        bytes[64..72].copy_from_slice(&self.amount.0.to_le_bytes());
        bytes[72..].copy_from_slice(&self.anchor.digest());
        bytes
    }

    /// The coin's leaf in its receiver's accumulator: the hash of
    /// [`Self::to_bytes`] under [`tag::RECEIVED_LEAF`],
    ///
    /// ```text
    /// H(0x23 ‖ coin_id ‖ recipient ‖ amount_le ‖ anchor)
    /// ```
    ///
    /// **Protocol format.**
    pub fn received_leaf(&self) -> Digest {
        let mut preimage = [0u8; 105];
        preimage[0] = tag::RECEIVED_LEAF;
        preimage[1..].copy_from_slice(&self.to_bytes());
        hash_bytes(&preimage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two ID domains are disjoint: one tag gives two different IDs, and
    /// neither is the tag or a bare hash of it.
    #[test]
    fn the_coin_id_domains_are_disjoint() {
        let tag = [7u8; 32];
        let sent = send_coin_id(&tag);
        let deposited = deposit_coin_id(&tag);
        assert_ne!(sent, deposited);
        assert_ne!(sent, tag);
        assert_ne!(deposited, tag);
        assert_ne!(sent, hash_bytes(&tag));
        assert_ne!(deposited, hash_bytes(&tag));
        assert_ne!(send_coin_id(&[8u8; 32]), sent);
    }

    /// A sent coin's received form carries its send-domain ID, its terms and
    /// the time it was handed over at; the leaf layouts are protocol format,
    /// so their digests are pinned.
    #[test]
    fn the_coin_forms_and_derivations_are_pinned() {
        let coin = Coin {
            tag: [1u8; 32],
            recipient: Address([2u8; 32]),
            amount: Value(3),
        };
        let received = coin.sent(StateRoot([4u8; 32]));
        assert_eq!(received.coin_id, send_coin_id(&coin.tag));
        assert_eq!(
            (received.recipient, received.amount),
            (coin.recipient, coin.amount)
        );
        assert_eq!(received.anchor, StateRoot([4u8; 32]));

        let hex = |bytes: &[u8]| hex::encode(bytes);
        assert_eq!(
            hex(&send_coin_id(&coin.tag)),
            "fec1a45da1c3d8226442e4f4869aa321e19b8ef1e984acbce404ab3ba3e5a31c"
        );
        assert_eq!(
            hex(&deposit_coin_id(&coin.tag)),
            "b120de748c4325fa72b5db0233421c5ad83835a25cd0fd4677f257b44a964591"
        );
        assert_eq!(
            hex(&coin.outgoing_leaf()),
            "af020b826fb0f9609e0284fdfffd58c270782588c2e8a705a8ce225d3a31d8b7"
        );
        assert_eq!(
            hex(&received.received_leaf()),
            "0717ed69452c311f09c7d40fc7adf7b741914cced946fafa43d2cc6ffaf672fc"
        );
        assert_eq!(
            hex(&coin_tag([5u8; 32], 6, Address([2u8; 32]), Value(3))),
            "a930ed47176408984403aecde7f839593194aa596ec4e52592e36861e742349b"
        );
    }
}
