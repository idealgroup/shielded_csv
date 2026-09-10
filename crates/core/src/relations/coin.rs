//! Coin proofs: a coin is among the sending account's finalised outgoing
//! coins, and that account is itself valid.
//!
//! A [`CoinProof`] is the finalised [`Coin`] — plaintext, its time set —
//! and the sender's [`AccountValidityProof`]: the recursive proof that the
//! account which finalised the coin is valid, carrying that account's current
//! anchor. The coin's time is the ledger root the sender was finalised in by
//! the ratchet that moved the coin into `finalisedOutgoingCoins`. The account
//! has ratcheted zero or more times since, so its anchor is that root or a
//! later one, and the proof carries the MMR consistency proof between the two
//! ([`CoinProof::anchor_consistency`]) — hash-only, checked by
//! [`CoinProof::verify`].
//!
//! The coin is opened in the sender's `finalisedOutgoingCoins`: the validity
//! proof carries that accumulator's root as a public input
//! ([`AccountValidityProof::finalised_root`]), and the coin proof carries
//! the Merkle path from the coin's leaf ([`Coin::leaf`]) to it
//! ([`CoinProof::opening`]), which [`CoinProof::verify`] checks. The leaf is
//! the whole coin, so the opening binds its payee, amount and time to the
//! attested state, not to the sender's word.
//!
//! What a receiver *can* check today is the anchors: that the account's is a
//! root the ledger's validator stands behind
//! ([`AccountValidityProof::anchor_is_attested`], a signature check made
//! outside the relations — the coin's follows, being an ancestor), and that
//! the coin's sits in the receiving account's own history
//! ([`super::state_transition::incoming_coin`] in the relation,
//! [`Wallet::receive_proof`](crate::wallet::Wallet::receive_proof) in the
//! wallet, both hash-only).
//!
//! Coins drawn from the same account's `finalisedOutgoingCoins` are linkable:
//! nothing here hides which account a coin proof opens.

use serde::{Deserialize, Serialize};

use crate::{
    claim::coin::Coin,
    ledger::{
        StateRoot,
        mmr::{MmrAccumulator, MmrConsistencyProof},
    },
    merkle::MerkleProof,
    relations::state_transition::AccountValidityProof,
};

/// The spec's coin proof, as handed from a sender to a receiver.
///
/// Serialises to a hex string (like a coin code, just larger) for the
/// handoff; see the `Display`/`FromStr` impls in [`crate::wallet`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoinProof {
    /// The coin as its sender addressed it and finalised it: `anchor` is its
    /// time, the root the sender was finalised in when the coin moved into
    /// its `finalisedOutgoingCoins`.
    pub coin: Coin,
    /// The Merkle path from `coin`'s leaf to `account.finalised_root`: the
    /// coin's place in the sender's `finalisedOutgoingCoins` as the validity
    /// proof attests it.
    pub opening: MerkleProof,
    /// Proves `account.anchor` an append-only extension of `coin.anchor` —
    /// the identity proof when the two are the same root, the coin having
    /// been finalised by the sender's latest ratchet.
    pub anchor_consistency: MmrConsistencyProof,
    /// The validity proof of the account that finalised the coin, at its
    /// current anchor.
    pub account: AccountValidityProof,
}

impl CoinProof {
    /// The coin's `ledgerState` (the spec's Coin field): a ledger state that
    /// contains the sender's finalisation. Fork rollback — the field's
    /// consumer in the spec — waits on fork handling.
    pub fn ledger_state(&self) -> StateRoot {
        self.coin.anchor
    }

    /// The spec's "recursively verify incoming coin proof π_c": the coin is
    /// finalised, the sender's account validity proof holds (the PCD stub),
    /// the coin's leaf opens against the finalised-coins root that proof
    /// carries ([`crate::merkle::verify`]), and the account's anchor is the
    /// coin's or extends it ([`MmrAccumulator::verify_consistency`]). All
    /// hash-only, so a relation can make them; whether the anchors are real
    /// is the receiver's check, out of circuit.
    pub fn verify(&self) -> bool {
        // A coin's time is a finalisation root, and no finalisation can be at
        // the empty root: a sender must be finalised before its coins can be
        // received. The opening implies it for an honest tree, but the leaf
        // is what the sender put there, so the check stays explicit.
        self.coin.is_finalised()
            && self.account.verify()
            && crate::merkle::verify(
                &self.account.finalised_root.digest(),
                &self.coin.leaf(),
                &self.opening,
            )
            && MmrAccumulator::verify_consistency(
                &self.account.anchor.digest(),
                &self.coin.anchor.digest(),
                &self.anchor_consistency,
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::Nullifier;
    use crate::{
        claim::coin::CoinAccumulatorRoot,
        relations::state_transition::{RelationProof, ratchet::RatchetProof},
        resource::{id::Address, value::Value},
        testing::{bundle, sigil, validator_key},
    };

    /// A proof for a coin finalised at `anchor`, by an account still anchored
    /// there, the coin being the only one it has finalised.
    fn proof_anchored_at(anchor: StateRoot) -> CoinProof {
        let coin = Coin {
            identifier: [4u8; 32],
            recipient: Address([3u8; 32]),
            amount: Value(7),
            anchor,
        };
        CoinProof {
            coin,
            opening: crate::merkle::prove(&[coin.leaf()], 0).expect("in range"),
            anchor_consistency: MmrConsistencyProof::identity(),
            account: AccountValidityProof {
                relation: RelationProof::Ratchet(RatchetProof),
                anchor,
                finalised_root: CoinAccumulatorRoot(coin.leaf()),
            },
        }
    }

    /// The coin has to open, as the leaf it is, at the position the path
    /// names, against the root the validity proof carries: another root,
    /// another position, or a coin with any term changed all fail.
    #[test]
    fn the_coin_opens_against_the_attested_finalised_root() {
        let anchor = StateRoot([2u8; 32]);
        let other = Coin {
            identifier: [5u8; 32],
            recipient: Address([3u8; 32]),
            amount: Value(1),
            anchor,
        };
        let mut proof = proof_anchored_at(anchor);
        // A two-leaf tree with the coin second.
        let leaves = [other.leaf(), proof.coin.leaf()];
        proof.account.finalised_root = CoinAccumulatorRoot(crate::merkle::root(&leaves));
        assert!(!proof.verify(), "the one-leaf opening is stale");
        proof.opening = crate::merkle::prove(&leaves, 1).expect("in range");
        assert!(proof.verify());

        let mut moved = proof.clone();
        moved.opening.index = 0;
        assert!(!moved.verify());
        let mut retimed = proof.clone();
        retimed.coin.anchor = StateRoot([9u8; 32]);
        assert!(!retimed.verify());
        let mut repriced = proof.clone();
        repriced.coin.amount = Value(70);
        assert!(!repriced.verify());
        let mut elsewhere = proof.clone();
        elsewhere.account.finalised_root = CoinAccumulatorRoot([8u8; 32]);
        assert!(!elsewhere.verify());
    }

    /// The coin a proof hands over is the finalised form — time set — whose
    /// form the sender's account holds; that time is the coin's
    /// `ledgerState`.
    #[test]
    fn the_coin_carries_its_time() {
        let anchor = StateRoot([2u8; 32]);
        let proof = proof_anchored_at(anchor);

        assert!(proof.coin.is_finalised());
        assert_eq!(proof.coin.anchor, anchor);
        assert_eq!(proof.ledger_state(), anchor);
        assert!(proof.verify());
    }

    /// A coin timed at the empty root was never finalised — no finalisation
    /// can be there — so even a proof whose account is likewise unanchored
    /// (a sender that never published) is refused.
    #[test]
    fn a_coin_from_an_unfinalised_sender_is_refused() {
        let proof = proof_anchored_at(StateRoot::empty());
        assert!(!proof.coin.is_finalised());
        assert!(!proof.verify());
    }

    /// An account that ratcheted again after finalising the coin carries a
    /// later anchor, and the proof has to chain the coin's to it.
    #[test]
    fn the_accounts_anchor_must_be_the_coins_or_extend_it() {
        let mut vrpc = crate::testing::test_vrpc();
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);
        let at_coin = vrpc.non_inclusion(Nullifier::RESERVED);
        vrpc.ingest_block(2, [bundle(&[sigil(2)])]);
        let at_account = vrpc.non_inclusion(Nullifier::RESERVED);
        let consistency = vrpc
            .root_consistency_between(&at_coin.signed_root.root, &at_account.signed_root.root)
            .expect("a real gap");

        let mut proof = proof_anchored_at(at_coin.signed_root.root);
        proof.account.anchor = at_account.signed_root.root;

        // Different roots with nothing chaining them.
        assert!(!proof.verify());
        // The real extension.
        proof.anchor_consistency = consistency.proof.clone();
        assert!(proof.verify());
        assert_eq!(proof.coin.anchor, at_coin.signed_root.root);
        // The wrong way round: the coin cannot be later than the account.
        let mut reversed = proof.clone();
        std::mem::swap(&mut reversed.coin.anchor, &mut reversed.account.anchor);
        assert!(!reversed.verify());
        // A coin anchor the ledger never had.
        let mut forged = proof.clone();
        forged.coin.anchor = StateRoot([0xab; 32]);
        assert!(!forged.verify());
    }

    /// A receiver holds roots, not their points, and asks the ledger for a
    /// consistency proof by root: a root the ledger has had is answered with
    /// the proof that attests it, and one it never had is not.
    #[test]
    fn a_consistency_proof_is_served_by_root() {
        let key = validator_key(5);
        let vpub = key.public();
        let mut vrpc = crate::vrpc::FullVrpc::new(
            crate::vrpc::VrpcConfig {
                window_blocks: 4,
                retention_blocks: 8,
            },
            key,
        );
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);
        vrpc.ingest_block(2, [bundle(&[sigil(2)])]);
        let at_anchor = vrpc.non_inclusion(Nullifier::RESERVED);
        vrpc.ingest_block(3, [bundle(&[sigil(3)])]);
        let tip = vrpc.non_inclusion(Nullifier::RESERVED);
        let proof = proof_anchored_at(at_anchor.signed_root.root);

        let served = vrpc
            .root_consistency_between(&proof.account.anchor, &tip.signed_root.root)
            .expect("the anchor is in this ledger's history");
        assert!(
            proof
                .account
                .anchor_is_attested(&vpub, &tip.signed_root, &served.proof)
        );

        // The same root twice is the identity.
        let same = vrpc
            .root_consistency_between(&tip.signed_root.root, &tip.signed_root.root)
            .expect("a root chains to itself");
        assert_eq!(same.proof, MmrConsistencyProof::identity());

        // A root the ledger never had cannot be chained, and the order is
        // fixed.
        assert!(
            vrpc.root_consistency_between(&StateRoot([0xab; 32]), &tip.signed_root.root)
                .is_none()
        );
        assert!(
            vrpc.root_consistency_between(&tip.signed_root.root, &proof.account.anchor)
                .is_none()
        );
    }

    /// The account's anchor is attested once a root the pinned validator
    /// signed either is that anchor or provably extends it; a forged anchor,
    /// a stranger's signature, or a missing consistency proof all fail.
    #[test]
    fn the_anchor_is_attested_by_a_signed_root_that_contains_it() {
        let key = validator_key(5);
        let vpub = key.public();
        let mut vrpc = crate::vrpc::FullVrpc::new(
            crate::vrpc::VrpcConfig {
                window_blocks: 4,
                retention_blocks: 8,
            },
            key,
        );
        vrpc.ingest_block(1, [bundle(&[sigil(1)])]);
        let at_anchor = vrpc.non_inclusion(Nullifier::RESERVED);
        let proof = proof_anchored_at(at_anchor.signed_root.root);

        // The anchor is the signed root itself.
        assert!(proof.account.anchor_is_attested(
            &vpub,
            &at_anchor.signed_root,
            &crate::ledger::mmr::MmrConsistencyProof::identity()
        ));
        assert!(!proof.account.anchor_is_attested(
            &validator_key(6).public(),
            &at_anchor.signed_root,
            &crate::ledger::mmr::MmrConsistencyProof::identity()
        ));

        // The ledger moves on: the tip is signed, and extends the anchor.
        vrpc.ingest_block(2, [bundle(&[sigil(2)])]);
        let tip = vrpc.non_inclusion(Nullifier::RESERVED).signed_root;
        let consistency = vrpc
            .root_consistency_between(&at_anchor.signed_root.root, &tip.root)
            .expect("a real gap");
        let identity = MmrConsistencyProof::identity();
        assert!(
            proof
                .account
                .anchor_is_attested(&vpub, &tip, &consistency.proof)
        );
        assert!(!proof.account.anchor_is_attested(&vpub, &tip, &identity));

        // An anchor the ledger never had is not extended by any real proof.
        let forged = proof_anchored_at(StateRoot([0xab; 32]));
        assert!(
            !forged
                .account
                .anchor_is_attested(&vpub, &tip, &consistency.proof)
        );
    }
}

/// The handoff was not a hex-encoded coin proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseCoinProofError;
impl std::fmt::Display for ParseCoinProofError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not a valid coin proof")
    }
}
impl std::error::Error for ParseCoinProofError {}

impl std::fmt::Display for CoinProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = bincode::serde::encode_to_vec(self, bincode::config::standard())
            .expect("coin proof serialises");
        f.write_str(&hex::encode(bytes))
    }
}

impl std::str::FromStr for CoinProof {
    type Err = ParseCoinProofError;

    fn from_str(s: &str) -> Result<Self, ParseCoinProofError> {
        let bytes = hex::decode(s.trim()).map_err(|_| ParseCoinProofError)?;
        crate::wire::decode_exact(&bytes).ok_or(ParseCoinProofError)
    }
}
