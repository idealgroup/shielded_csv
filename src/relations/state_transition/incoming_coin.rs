//! Update incoming coin accumulator: credit a coin to the receiving
//! account.

use crate::{
    account::AccountState,
    hash::Digest,
    ledger::smt::{CompiledNonInclusionProof, SmtAccumulator, key_of},
    ledger::{
        StateRoot,
        mmr::{MmrAccumulator, MmrConsistencyProof},
    },
    relations::coin::CoinProof,
    resource::id::Address,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IncomingCoinProof;

impl IncomingCoinProof {
    pub fn verify(&self) -> bool {
        true
    }
}

/// Tie `coin_anchor` — the ledger root the coin's sender was finalised at —
/// to the ledger state the receiver holds, and return the state it ends at.
///
/// One root is an append-only extension of the other, and which one decides
/// whether the receiver advances or stays put:
///
/// - the receiver is ahead, so `consistency` extends `coin_anchor` to
///   `ledger_state`, placing the coin's anchor inside the receiver's
///   own history; the receiver's ledger state stands. Checked here, since
///   [`super::update_ledger_state::check_ledger_state_advance`] only proves
///   moves forward.
/// - otherwise the receiver is at or behind the coin's anchor and moves onto
///   it, on exactly the terms of any other ledger-state advance — that same
///   subroutine, including its no-move case.
///
/// Both directions are [`MmrAccumulator::verify_consistency`] — hash
/// operations only, the identity proof when the receiver already sits at the
/// coin's anchor. No validator signature is checked: `coin_anchor` is carried by the sender's validity proof, and what
/// places it in real history is the receiver's own ledger state, whose
/// provenance is the receiving account's affair rather than this coin's.
fn check_coin_anchor(
    ledger_state: StateRoot,
    coin_anchor: StateRoot,
    consistency: &MmrConsistencyProof,
) -> StateRoot {
    let receiver_is_ahead = coin_anchor != ledger_state
        && MmrAccumulator::verify_consistency(
            &ledger_state.digest(),
            &coin_anchor.digest(),
            consistency,
        );
    if receiver_is_ahead {
        return ledger_state;
    }
    super::update_ledger_state::check_ledger_state_advance(ledger_state, coin_anchor, consistency)
}

/// Check that `claimed` is `state` correctly credited with the coin
/// `coin_proof` proves.
///
/// The coin is read off the proof: as the sender addressed and finalised it,
/// its time set, opened against the finalised-coins root the sender's
/// validity proof carries ([`CoinProof::verify`]).
///
/// The constraints are checked directly rather than through
/// [`AccountState::receive`], which would fold them into one opaque
/// check-and-mutate call:
///
/// - `coin_proof` recursively verifies: the stub, plus the hash-only chain
///   from the coin's anchor to the sender's.
/// - `c.recipient == H(0x04 ‖ σ.identity ‖ blind)` ([`Address::derive`]).
///   `blind` is supplied by the caller; `identity` is read from `state`, the
///   account being credited — so knowing another account's identity and
///   blinds proves nothing here.
/// - `c ∉ σ.receivedCoins`, by identifier: `absence` proves
///   `key_of(c.identifier)` unset in the received-coins accumulator under
///   the root `σ` commits to
///   ([`SmtAccumulator::verify_compiled_non_inclusion`]) — the recipient is
///   not double-receiving, whatever time or address the coin is presented
///   with.
/// - `c.anchor` sits in the receiver's own ledger history, in whichever
///   direction — see `check_coin_anchor`. This is the relation's only tie
///   to the ledger, and it is hash-only: no validator signature is verified
///   here, or anywhere else in this module. Whether the anchor is a root the
///   validator signed is the recipient's own check, made outside this
///   relation
///   ([`AccountValidityProof::anchor_is_attested`](super::AccountValidityProof::anchor_is_attested)).
///
/// then `claimed` must equal `state` with `σ.receivedCoins.push(c)` — the
/// coin as proven, time included — and `σ.balance += c.value`, and nothing
/// else changed.
///
/// A ledger-state update can happen at any time, including on receipt, so a
/// receiver behind the coin's anchor advances onto it in the same step.
pub fn update_incoming_coin_accumulator(
    state: super::Account,
    claimed: AccountState,
    coin_proof: CoinProof,
    blind: Digest,
    absence: CompiledNonInclusionProof,
    ledger_consistency: impl Into<MmrConsistencyProof>,
) -> super::Account {
    assert!(state.verify(), "account validity proof does not verify");
    assert!(coin_proof.verify(), "coin proof does not verify");
    let coin = coin_proof.coin;

    assert_eq!(
        coin.recipient,
        Address::derive(&state.state.identity, &blind),
        "coin is not addressed to this account"
    );
    assert!(
        SmtAccumulator::verify_compiled_non_inclusion(
            &state.state.received_root().digest(),
            &key_of(&coin.identifier),
            &absence,
        ),
        "coin already received"
    );

    let mut expected = state.state;
    expected.ledger_state = check_coin_anchor(
        expected.ledger_state,
        coin.anchor,
        &ledger_consistency.into(),
    );
    expected.received_coins.push(coin);
    expected.balance = expected
        .balance
        .checked_add(coin.amount)
        .expect("balance overflow");
    assert_eq!(
        claimed, expected,
        "claimed state does not match the incoming-coin update"
    );

    super::Account {
        state: claimed,
        proof: state
            .proof
            .advanced_by(super::RelationProof::IncomingCoin(IncomingCoinProof)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::Nullifier;
    use crate::{
        claim::coin::Coin,
        relations::state_transition::{
            Account, AccountValidityProof, RelationProof, ratchet::RatchetProof,
        },
        resource::{id::IDSeed, value::Value},
        vrpc::FullVrpc,
    };

    /// A vRPC two nullifier-bearing blocks in, so there are two real roots to
    /// place a coin's anchor against and a real consistency proof between
    /// them.
    fn ledger() -> (FullVrpc, StateRoot, StateRoot) {
        let mut vrpc = crate::testing::test_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[crate::testing::sigil(5)])]);
        let first = vrpc.non_inclusion(Nullifier::RESERVED).signed_root.root;
        vrpc.ingest_block(2, [crate::testing::bundle(&[crate::testing::sigil(6)])]);
        let second = vrpc.non_inclusion(Nullifier::RESERVED).signed_root.root;
        (vrpc, first, second)
    }

    /// An account holding `ledger_state` — a well-formed genesis account at
    /// that root.
    fn account_at(ledger_state: StateRoot) -> Account {
        crate::testing::genesis_account_at(IDSeed([6u8; 32]), ledger_state).1
    }

    /// A coin proof as a receiver gets it: the code as the sender addressed
    /// it, around the sender's validity proof anchored at `anchor` — the
    /// root the sender was finalised in, and so the coin's time. These tests
    /// exercise the *receiving*-side checks, so the sender is otherwise
    /// irrelevant.
    fn proof(recipient: Address, anchor: StateRoot) -> CoinProof {
        let coin = Coin {
            identifier: [3u8; 32],
            recipient,
            amount: Value(5),
            anchor,
        };
        CoinProof {
            coin,
            opening: crate::merkle::prove(&[coin.leaf()], 0).expect("in range"),
            anchor_consistency: crate::ledger::mmr::MmrConsistencyProof::identity(),
            account: AccountValidityProof {
                relation: RelationProof::Ratchet(RatchetProof),
                anchor,
                // The sender's only finalised coin: a one-leaf tree.
                finalised_root: crate::claim::coin::CoinAccumulatorRoot(coin.leaf()),
            },
        }
    }

    /// The coin as the relation credits it.
    fn coin(proof: &CoinProof) -> Coin {
        proof.coin
    }

    /// The receiver's witness that it has not received the proof's coin.
    fn absence(state: &Account, proof: &CoinProof) -> CompiledNonInclusionProof {
        state
            .state
            .received_absence(&proof.coin.identifier)
            .expect("not yet received")
    }

    /// The receiver stands exactly where the coin was finalised: the anchor
    /// check has nothing to prove and the ledger state does not move.
    #[test]
    fn credits_a_coin_anchored_at_the_held_ledger_state() {
        let (_vrpc, first, _second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let proof = proof(Address::derive(&state.state.identity, &blind), first);
        let coin = coin(&proof);

        let mut claimed = state.state.clone();
        claimed.received_coins.push(coin);
        claimed.balance = Value(5);

        let bare = Coin {
            anchor: StateRoot::empty(),
            ..proof.coin
        };
        let absence = absence(&state, &proof);
        let account = update_incoming_coin_accumulator(
            state,
            claimed.clone(),
            proof,
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        );

        assert!(account.proof.verify());
        assert_eq!(account.state, claimed);
        assert_eq!(account.state.balance, Value(5));
        // What is credited is the finalised coin — time set — not the bare
        // code's.
        assert_eq!(coin.anchor, first);
        assert_eq!(account.state.received_coins, vec![coin]);
        assert_ne!(coin, bare);
        assert_eq!(account.state.ledger_state, first);
        // The receiver's own anchor is untouched: only a publication of this
        // account's own sigil moves that.
        assert_eq!(account.state.anchor, first);
        assert_eq!(account.proof.anchor, first);
    }

    /// The receiver is behind the coin's anchor, so it advances onto it on a
    /// hash-only consistency proof.
    #[test]
    fn advances_a_receiver_that_is_behind_the_coins_anchor() {
        let (vrpc, first, second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let proof = proof(Address::derive(&state.state.identity, &blind), second);
        let consistency = vrpc
            .root_consistency_between(&first, &second)
            .expect("a real gap to prove consistency over");

        let mut claimed = state.state.clone();
        claimed.received_coins.push(coin(&proof));
        claimed.balance = Value(5);
        claimed.ledger_state = second;

        let absence = absence(&state, &proof);
        let account = update_incoming_coin_accumulator(
            state,
            claimed.clone(),
            proof,
            blind,
            absence,
            consistency,
        );

        assert_eq!(account.state, claimed);
        assert_eq!(account.state.ledger_state, second);
    }

    /// The receiver is ahead of the coin's anchor. The same proof places that
    /// anchor inside the receiver's own history, and the ledger state stays
    /// where it is.
    #[test]
    fn keeps_the_ledger_state_of_a_receiver_ahead_of_the_coins_anchor() {
        let (vrpc, first, second) = ledger();
        let state = account_at(second);
        let blind = [1u8; 32];
        let proof = proof(Address::derive(&state.state.identity, &blind), first);
        let consistency = vrpc
            .root_consistency_between(&first, &second)
            .expect("a real gap to prove consistency over");

        let mut claimed = state.state.clone();
        claimed.received_coins.push(coin(&proof));
        claimed.balance = Value(5);

        let absence = absence(&state, &proof);
        let account = update_incoming_coin_accumulator(
            state,
            claimed.clone(),
            proof,
            blind,
            absence,
            consistency,
        );

        assert_eq!(account.state, claimed);
        assert_eq!(account.state.ledger_state, second);
    }

    /// The sender has ratcheted again since finalising the coin, so its
    /// proof's anchor is later than the coin's. The coin keeps its own time,
    /// the proof chains the two, and it is the coin's anchor the receiver's
    /// ledger state is placed against.
    #[test]
    fn ties_the_ledger_state_to_the_coins_own_anchor_not_the_senders_later_one() {
        let (vrpc, first, second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let mut proof = proof(Address::derive(&state.state.identity, &blind), first);
        let consistency = vrpc
            .root_consistency_between(&first, &second)
            .expect("a real gap to prove consistency over");
        proof.account.anchor = second;
        proof.anchor_consistency = consistency.proof.clone();
        let coin = coin(&proof);
        assert_eq!(coin.anchor, first);

        // The receiver sits at the coin's anchor: nothing to prove, and no
        // move — despite the sender being further on.
        let mut claimed = state.state.clone();
        claimed.received_coins.push(coin);
        claimed.balance = Value(5);

        let absence = absence(&state, &proof);
        let account = update_incoming_coin_accumulator(
            state,
            claimed.clone(),
            proof,
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        );
        assert_eq!(account.state, claimed);
        assert_eq!(account.state.ledger_state, first);
    }

    /// A proof whose account anchor is not the coin's, with nothing chaining
    /// the two, does not verify.
    #[test]
    #[should_panic(expected = "coin proof does not verify")]
    fn rejects_a_senders_anchor_that_does_not_chain_to_the_coins() {
        let (_vrpc, first, second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let mut proof = proof(Address::derive(&state.state.identity, &blind), first);
        proof.account.anchor = second;

        let mut claimed = state.state.clone();
        claimed.received_coins.push(coin(&proof));
        claimed.balance = Value(5);

        let absence = absence(&state, &proof);
        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        );
    }

    /// An account whose proof names a different anchor than its state is not
    /// one any relation produced, and is refused before anything else.
    #[test]
    #[should_panic(expected = "account validity proof does not verify")]
    fn rejects_an_account_whose_proof_anchor_is_not_its_states() {
        let (_vrpc, first, second) = ledger();
        let mut state = account_at(first);
        state.proof.anchor = second;
        let blind = [1u8; 32];
        let proof = proof(Address::derive(&state.state.identity, &blind), first);
        let claimed = state.state.clone();

        let absence = absence(&state, &proof);
        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        );
    }

    /// A receiver that has never advanced holds the genesis root and moves
    /// onto the coin's anchor by a consistency proof from it, like any other
    /// receiver behind the coin's time.
    #[test]
    fn moves_a_receiver_at_genesis_onto_the_coins_anchor() {
        let (vrpc, first, _second) = ledger();
        let state = account_at(StateRoot::genesis());
        let blind = [1u8; 32];
        let proof = proof(Address::derive(&state.state.identity, &blind), first);
        let consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &first)
            .expect("a proof from the genesis root");

        let mut claimed = state.state.clone();
        claimed.received_coins.push(coin(&proof));
        claimed.balance = Value(5);
        claimed.ledger_state = first;

        let absence = absence(&state, &proof);
        let account = update_incoming_coin_accumulator(
            state,
            claimed.clone(),
            proof,
            blind,
            absence,
            consistency,
        );

        assert_eq!(account.state, claimed);
        assert_eq!(account.state.ledger_state, first);
    }

    /// An anchor the receiver cannot place in its own history — neither
    /// direction verifies — is what a fabricated root looks like now that no
    /// signature is checked.
    #[test]
    #[should_panic(expected = "does not extend the account's ledger state")]
    fn rejects_an_anchor_outside_the_receivers_history() {
        let (vrpc, first, second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let proof = proof(
            Address::derive(&state.state.identity, &blind),
            StateRoot([0xab; 32]),
        );
        let consistency = vrpc
            .root_consistency_between(&first, &second)
            .expect("a real gap to prove consistency over");

        let mut claimed = state.state.clone();
        claimed.received_coins.push(coin(&proof));
        claimed.balance = Value(5);

        let absence = absence(&state, &proof);
        update_incoming_coin_accumulator(state, claimed, proof, blind, absence, consistency);
    }

    /// The identity proof chains nothing: a receiver behind the coin's anchor
    /// cannot move onto it without a real consistency proof.
    #[test]
    #[should_panic(expected = "does not extend the account's ledger state")]
    fn rejects_a_moved_anchor_with_only_the_identity_proof() {
        let (_vrpc, first, second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let proof = proof(Address::derive(&state.state.identity, &blind), second);

        let mut claimed = state.state.clone();
        claimed.received_coins.push(coin(&proof));
        claimed.balance = Value(5);
        claimed.ledger_state = second;

        let absence = absence(&state, &proof);
        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        );
    }

    /// The coin credited is the one the proof names, time included: a claim
    /// that pushes the bare code's coin, or credits a different
    /// amount, does not match.
    #[test]
    #[should_panic(expected = "does not match")]
    fn rejects_a_claim_that_credits_the_coin_without_its_time() {
        let (_vrpc, first, _second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let proof = proof(Address::derive(&state.state.identity, &blind), first);

        let mut claimed = state.state.clone();
        let bare = Coin {
            anchor: StateRoot::empty(),
            ..proof.coin
        };
        claimed.received_coins.push(bare);
        claimed.balance = Value(5);

        let absence = absence(&state, &proof);
        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        );
    }

    #[test]
    #[should_panic(expected = "not addressed to this account")]
    fn rejects_a_coin_addressed_elsewhere() {
        let (_vrpc, first, _second) = ledger();
        let state = account_at(first);
        let proof = proof(Address([0u8; 32]), first);

        let mut claimed = state.state.clone();
        claimed.received_coins.push(coin(&proof));
        claimed.balance = Value(5);

        let absence = absence(&state, &proof);
        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            [9u8; 32],
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        );
    }

    #[test]
    #[should_panic(expected = "already received")]
    fn rejects_a_coin_already_received() {
        let (_vrpc, first, _second) = ledger();
        let mut state = account_at(first);
        let blind = [1u8; 32];
        let proof = proof(Address::derive(&state.state.identity, &blind), first);
        // The only absence witness there is comes from before the coin was
        // received; it does not verify under the root that now holds it.
        let absence = absence(&state, &proof);
        state.state.received_coins.push(coin(&proof));
        assert_eq!(state.state.received_absence(&proof.coin.identifier), None);

        let mut claimed = state.state.clone();
        claimed.balance = Value(5);

        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        );
    }

    #[test]
    #[should_panic(expected = "does not match")]
    fn rejects_a_claimed_state_with_the_wrong_balance() {
        let (_vrpc, first, _second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let proof = proof(Address::derive(&state.state.identity, &blind), first);

        let mut claimed = state.state.clone();
        claimed.received_coins.push(coin(&proof));
        claimed.balance = Value(999); // should be 5

        let absence = absence(&state, &proof);
        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        );
    }
}
