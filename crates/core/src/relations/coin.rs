//! Coin proofs: a coin is among the sending account's finalised sent coins,
//! and that account is itself valid.
//!
//! A [`CoinProof`] is the [`Coin`] as its sender appended it to its
//! sent-coin accumulator, the coin's opening in that accumulator at its
//! index, and the sender's [`AccountValidityProof`] — the recursive proof
//! that the account is valid, carrying as public inputs the account's
//! current anchor, its sent root, and how many leading sent coins it has
//! finalised. [`CoinProof::verify`] opens the leaf against the root and
//! checks the index is below the finalised count: the coin was in the
//! state a published sigil committed to, and the account ratcheted on that
//! publication. The leaf is the whole coin, so the opening binds its payee
//! and amount to the attested state, not to the sender's word.
//!
//! The coin's time is the sender's anchor ([`CoinProof::time`]): a root
//! containing the finalisation of every coin below the finalised index,
//! since the ratchet that finalised the coin verified its publication under
//! that anchor or an earlier one. [`CoinProof::credited`] is the coin so
//! timed — what a receiver holds. A finalisation older than the latest thus
//! carries a later time than the root it actually landed under; a fork
//! rollback that loses that later root rolls the coin back too, and the
//! sender can reissue its proof.
//!
//! What a receiver *can* check today is the anchor: that it is a root the
//! ledger's validator stands behind
//! ([`AccountValidityProof::anchor_is_attested`], a signature check made
//! outside the relations), and that it sits in the receiving account's own
//! history ([`super::state_transition::incoming_coin`] in the relation, the
//! wallet's `receive_proof` outside it, both hash-only).
//!
//! Coins drawn from the same account's sent coins are linkable: nothing here
//! hides which account a coin proof opens.

use serde::{Deserialize, Serialize};

use crate::{
    claim::coin::Coin,
    ledger::{
        StateRoot,
        mmr::{MmrAccumulator, MmrInclusionProof},
    },
    relations::state_transition::AccountValidityProof,
};

/// The spec's coin proof, as handed from a sender to a receiver.
///
/// Serialises to a hex string (like a coin code, just larger) for the
/// handoff; see the `Display`/`FromStr` impls below.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoinProof {
    /// The coin as its sender addressed it and appended it to its sent
    /// coins: untimed, the leaf the opening proves.
    pub coin: Coin,
    /// The coin's index in the sender's sent coins.
    pub index: u64,
    /// The MMR opening of `coin`'s leaf at `index` under
    /// `account.sent_root`.
    pub opening: MmrInclusionProof,
    /// The validity proof of the account that sent the coin, at its current
    /// anchor, sent root and finalised index.
    pub account: AccountValidityProof,
}

impl CoinProof {
    /// The coin's time: the sender's current anchor, a ledger state that
    /// contains the sender's finalisation of this coin.
    pub fn time(&self) -> StateRoot {
        self.account.anchor
    }

    /// The coin's `ledgerState` (the spec's Coin field): a ledger state that
    /// contains the sender's finalisation. Fork rollback — the field's
    /// consumer in the spec — waits on fork handling.
    pub fn ledger_state(&self) -> StateRoot {
        self.time()
    }

    /// The coin as a receiver credits and holds it: timed at
    /// [`Self::time`].
    pub fn credited(&self) -> Coin {
        self.coin.anchored(self.time())
    }

    /// The spec's "recursively verify incoming coin proof π_c": the sender's
    /// account validity proof holds (the PCD stub), the coin's leaf opens at
    /// `index` against the sent root that proof carries
    /// ([`MmrAccumulator::verify_inclusion_at`]), and `index` is below the
    /// finalised index it carries, so the coin was finalised. All hash-only,
    /// so a relation can make them; whether the anchor is real is the
    /// receiver's check, out of circuit.
    pub fn verify(&self) -> bool {
        // The coin is handed over untimed, as its sender holds it; the leaf
        // carries no time either, and the proof supplies it.
        !self.coin.is_finalised()
            && self.account.verify()
            && self.index < self.account.finalised_index
            && MmrAccumulator::verify_inclusion_at(
                &self.account.sent_root.digest(),
                &self.coin.outgoing_leaf(),
                self.index,
                &self.opening,
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::Nullifier;
    use crate::{
        claim::coin::CoinAccumulatorRoot,
        ledger::accumulator::Accumulator,
        ledger::mmr::MmrConsistencyProof,
        relations::state_transition::{RelationProof, ratchet::RatchetProof},
        resource::{id::Address, value::Value},
        testing::{bundle, sigil, validator_key},
    };

    fn coin(i: u8) -> Coin {
        Coin {
            identifier: [i; 32],
            recipient: Address([3u8; 32]),
            amount: Value(u64::from(i)),
            anchor: StateRoot::empty(),
        }
    }

    /// A proof for `coins[index]`, sent by an account anchored at `anchor`
    /// that has finalised the first `finalised` of `coins`.
    fn proof_for(coins: &[Coin], index: usize, finalised: u64, anchor: StateRoot) -> CoinProof {
        let mut mmr = MmrAccumulator::new();
        mmr.batch_append(coins.iter().map(Coin::outgoing_leaf));
        CoinProof {
            coin: coins[index],
            index: index as u64,
            opening: mmr
                .inclusion_proof_as_of(index as u64, coins.len() as u64)
                .expect("in range"),
            account: AccountValidityProof {
                relation: RelationProof::Ratchet(RatchetProof),
                anchor,
                sent_root: CoinAccumulatorRoot(mmr.get_root()),
                finalised_index: finalised,
            },
        }
    }

    /// A proof for a coin finalised by an account anchored at `anchor`, the
    /// coin being the only one it has sent.
    fn proof_anchored_at(anchor: StateRoot) -> CoinProof {
        proof_for(&[coin(4)], 0, 1, anchor)
    }

    /// The coin has to open, as the untimed leaf it is, at the index the
    /// proof names, against the sent root the validity proof carries:
    /// another root, another index, or a coin with any term changed all
    /// fail.
    #[test]
    fn the_coin_opens_against_the_attested_sent_root() {
        let coins = [coin(5), coin(4), coin(6)];
        let proof = proof_for(&coins, 1, 3, StateRoot([2u8; 32]));
        assert!(proof.verify());

        let mut moved = proof.clone();
        moved.index = 0;
        assert!(!moved.verify());
        let mut swapped = proof.clone();
        swapped.coin = coins[0];
        assert!(!swapped.verify());
        let mut repriced = proof.clone();
        repriced.coin.amount = Value(70);
        assert!(!repriced.verify());
        let mut elsewhere = proof.clone();
        elsewhere.account.sent_root = CoinAccumulatorRoot([8u8; 32]);
        assert!(!elsewhere.verify());
        // A timed coin is not a leaf a sender's accumulator holds.
        let mut timed = proof.clone();
        timed.coin.anchor = StateRoot([9u8; 32]);
        assert!(!timed.verify());
    }

    /// Only a coin below the finalised index is finalised: the watermark is
    /// what says a published, ratcheted sigil committed to the coin.
    #[test]
    fn only_coins_below_the_finalised_index_are_finalised() {
        let coins = [coin(4), coin(5), coin(6)];
        // Two of three finalised: the third is still pending.
        assert!(proof_for(&coins, 0, 2, StateRoot([2u8; 32])).verify());
        assert!(proof_for(&coins, 1, 2, StateRoot([2u8; 32])).verify());
        assert!(!proof_for(&coins, 2, 2, StateRoot([2u8; 32])).verify());
        // Nothing finalised yet: no coin can be proven.
        assert!(!proof_for(&coins, 0, 0, StateRoot([2u8; 32])).verify());
        // An opening is made against one root: after a later append the
        // sender regenerates it against the new root, and the old one no
        // longer verifies there.
        let earlier = proof_for(&coins[..2], 0, 2, StateRoot([2u8; 32]));
        let mut stale = earlier.clone();
        stale.account.sent_root = proof_for(&coins, 0, 3, StateRoot([2u8; 32]))
            .account
            .sent_root;
        stale.account.finalised_index = 3;
        assert!(!stale.verify());
        assert!(proof_for(&coins, 0, 3, StateRoot([2u8; 32])).verify());
    }

    /// The coin a proof hands over is timed at the sender's anchor — a
    /// ledger state containing its finalisation — and that time is the
    /// coin's `ledgerState`.
    #[test]
    fn the_coin_is_timed_at_the_senders_anchor() {
        let anchor = StateRoot([2u8; 32]);
        let proof = proof_anchored_at(anchor);

        assert!(!proof.coin.is_finalised());
        assert_eq!(proof.time(), anchor);
        assert_eq!(proof.ledger_state(), anchor);
        assert_eq!(proof.credited(), proof.coin.anchored(anchor));
        assert!(proof.credited().is_finalised());
        assert!(proof.verify());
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
            &MmrConsistencyProof::identity()
        ));
        assert!(!proof.account.anchor_is_attested(
            &validator_key(6).public(),
            &at_anchor.signed_root,
            &MmrConsistencyProof::identity()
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
