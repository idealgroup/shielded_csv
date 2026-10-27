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
    relations::{RelationError, coin::CoinProof, ensure},
    resource::id::{Address, PublicKey},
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
/// coin's anchor. No validator signature is checked: `coin_anchor` is the
/// coin proof's statement, and what places it in real history is the
/// receiver's own ledger state, whose provenance is the receiving account's
/// affair rather than this coin's.
fn check_coin_anchor(
    ledger_state: StateRoot,
    coin_anchor: StateRoot,
    consistency: &MmrConsistencyProof,
) -> Result<StateRoot, RelationError> {
    let receiver_is_ahead = coin_anchor != ledger_state
        && MmrAccumulator::verify_consistency(
            &ledger_state.digest(),
            &coin_anchor.digest(),
            consistency,
        );
    if receiver_is_ahead {
        return Ok(ledger_state);
    }
    super::update_ledger_state::check_ledger_state_advance(ledger_state, coin_anchor, consistency)
}

/// Check that `claimed` is `state` correctly credited with the coin
/// `coin_proof` proves.
///
/// The coin is read off the proof's public statement, and only that: once
/// [`CoinProof::verify`] holds — the witness proves the statement, whichever
/// of the two cases it is — the relation reads the coin the statement
/// carries (ID, value, recipient, anchor;
/// [`CoinStatement`](crate::relations::coin::CoinStatement)), timed at the
/// root the finalising sigil's publication verified under, and never the
/// witness, as it would with an opaque wrapper proof.
///
/// The constraints are checked directly rather than through
/// [`AccountState::receive`], which would fold them into one opaque
/// check-and-mutate call:
///
/// - `coin_proof` recursively verifies: the stub, plus the hash-only
///   opening of the coin below the sent count its statement carries, or
///   the deposit case in full.
/// - `c.recipient == H_addr(Q, H_bid(σ.identity, blind))` ([`Address::open`]).
///   `Q` and `blind` are supplied by the caller; `identity` is read from
///   `state`, the account being credited — so knowing another account's
///   identity and blinds proves nothing here. `Q` is a free witness that is
///   only hashed: no curve operation, and nothing ties it to the account
///   beyond the address itself.
/// - `c ∉ σ.receivedCoins`, by ID: `absence` proves
///   `key_of(c.coin_id)` unset in the received-coins accumulator under
///   the root `σ` commits to
///   ([`SmtAccumulator::verify_compiled_non_inclusion`]) — the recipient is
///   not double-receiving, whatever time or address the coin is presented
///   with.
/// - `c.anchor` sits in the receiver's own ledger history, in whichever
///   direction — see `check_coin_anchor`. This is the relation's only tie
///   to the ledger, and it is hash-only: no validator signature is verified
///   here, or anywhere else in this module. Whether the anchor is a root the
///   validator signed is the recipient's own check, made outside this
///   relation ([`CoinProof::anchor_is_attested`]).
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
    key: PublicKey,
    blind: Digest,
    absence: CompiledNonInclusionProof,
    ledger_consistency: impl Into<MmrConsistencyProof>,
) -> Result<super::Account, RelationError> {
    ensure(state.verify(), "account validity proof does not verify")?;
    ensure(coin_proof.verify(), "coin proof does not verify")?;
    // From here on only the public statement is read: the witness is the
    // prover's, and an opaque proof could stand in its place.
    let coin = coin_proof.statement.coin;

    ensure(
        coin.recipient == Address::open(&key, &state.state.identity, &blind),
        "coin is not addressed to this account",
    )?;
    ensure(
        SmtAccumulator::verify_compiled_non_inclusion(
            &state.state.received_root().digest(),
            &key_of(&coin.coin_id),
            &absence,
        ),
        "coin is not proven unreceived",
    )?;

    let mut expected = state.state;
    expected.ledger_state = check_coin_anchor(
        expected.ledger_state,
        coin.anchor,
        &ledger_consistency.into(),
    )?;
    // The same proof that showed the ID absent yields the root with
    // the coin's leaf inserted: the one way the received root moves.
    expected.received = crate::claim::coin::CoinAccumulatorRoot(
        SmtAccumulator::root_after_insert(
            &expected.received.digest(),
            &key_of(&coin.coin_id),
            &coin.received_leaf(),
            &absence,
        )
        .expect("verified above"),
    );
    ensure(coin.amount.in_range(), "coin value out of range")?;
    expected.balance = expected
        .balance
        .checked_add(coin.amount)
        .ok_or(RelationError::Violated("balance out of range"))?;
    ensure(
        claimed == expected,
        "claimed state does not match the incoming-coin update",
    )?;

    Ok(super::Account {
        state: claimed,
        proof: state
            .proof
            .advanced_by(super::RelationProof::IncomingCoin(IncomingCoinProof)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::Nullifier;
    use crate::ledger::accumulator::Accumulator;
    use crate::relations::coin::CoinWitness;
    use crate::state::account::account_state::{received_coin_absence, received_coins_smt};
    use crate::{
        claim::coin::{Coin, ReceivedCoin},
        relations::{
            coin::{CoinOpening, CoinRelationProof, CoinStatement},
            state_transition::Account,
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
        let first = vrpc.non_inclusion(Nullifier::RESERVED).root;
        vrpc.ingest_block(2, [crate::testing::bundle(&[crate::testing::sigil(6)])]);
        let second = vrpc.non_inclusion(Nullifier::RESERVED).root;
        (vrpc, first, second)
    }

    /// The address key the receiving tests address coins under.
    fn key() -> PublicKey {
        IDSeed([6u8; 32]).address_key(0).derive_pubkey()
    }

    /// An account holding `ledger_state` — a well-formed genesis account at
    /// that root.
    fn account_at(ledger_state: StateRoot) -> Account {
        crate::testing::genesis_account_at(IDSeed([6u8; 32]), ledger_state).1
    }

    /// A coin proof as a receiver gets it: the coin as the sender addressed
    /// it, opened under the sender's sent coins, timed at `anchor`. These
    /// tests exercise the *receiving*-side checks, so the sender is otherwise
    /// irrelevant: one sent coin, finalised. The statement is written
    /// directly — the relation proof is a stub — rather than proved from a
    /// landed sigil, which [`crate::relations::coin`]'s tests cover.
    fn proof(recipient: Address, anchor: StateRoot) -> CoinProof {
        use crate::ledger::accumulator::Accumulator;
        let coin = Coin {
            tag: [3u8; 32],
            recipient,
            amount: Value(5),
        };
        let mut mmr = crate::ledger::mmr::MmrAccumulator::new();
        mmr.append(coin.outgoing_leaf());
        CoinProof {
            statement: CoinStatement {
                coin: coin.sent(anchor),
                sent_root: crate::claim::coin::CoinAccumulatorRoot(mmr.get_root()),
                sent_count: 1,
            },
            witness: CoinWitness::Account(CoinOpening {
                coin,
                index: 0,
                opening: mmr.inclusion_proof_as_of(0, 1).expect("in range"),
            }),
            proof: CoinRelationProof,
        }
    }

    /// The coin as the relation credits it: the statement, timed at the
    /// sender's anchor.
    fn coin(proof: &CoinProof) -> ReceivedCoin {
        proof.statement.coin
    }

    /// The receiver's witness that it has not received the proof's coin,
    /// from the coins it holds.
    fn absence(received: &[ReceivedCoin], proof: &CoinProof) -> CompiledNonInclusionProof {
        received_coin_absence(received, &proof.statement.coin.coin_id).expect("not yet received")
    }

    /// The receiver stands exactly where the coin was finalised: the anchor
    /// check has nothing to prove and the ledger state does not move.
    #[test]
    fn credits_a_coin_anchored_at_the_held_ledger_state() {
        let (_vrpc, first, _second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let proof = proof(Address::open(&key(), &state.state.identity, &blind), first);
        let coin = coin(&proof);

        let mut claimed = state.state.clone();
        claimed
            .receive(&coin, &key(), &blind, &absence(&[], &proof))
            .unwrap();

        let absence = absence(&[], &proof);
        let account = update_incoming_coin_accumulator(
            state,
            claimed.clone(),
            proof,
            key(),
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();

        assert!(account.proof.verify());
        assert_eq!(account.state, claimed);
        assert_eq!(account.state.balance, Value(5));
        // What is credited is the finalised coin — time set — not the bare
        // code's.
        assert_eq!(coin.anchor, first);
        assert_eq!(
            account.state.received_root().digest(),
            received_coins_smt(&[coin]).get_root()
        );
        assert_eq!(account.state.ledger_state, first);
        // The receiver's own anchor is untouched: only a publication of this
        // account's own sigil moves that.
        assert_eq!(account.state.anchor, first);
        assert_eq!(account.proof.anchor, first);
    }

    /// The relation takes the coin-proof wrapper whole: a deposit coin,
    /// proved through its block's deposit sigil, is credited on the same
    /// terms as a payment, timed at the deposit sigil's publication root,
    /// with the receiver placing that root in its history as for any coin.
    #[test]
    fn credits_a_deposit_coin_through_its_deposit_sigil() {
        use crate::claim::deposit::{DepositOutput, deposit_key};
        use crate::relations::coin::DepositCoinWitness;

        let (vrpc, first, _second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let deposits = vec![
            DepositOutput {
                txid: [0xa1; 32],
                vout: 0,
                value: Value(9),
                recipient: Address([0x99; 32]),
            },
            DepositOutput {
                txid: [0xa1; 32],
                vout: 1,
                value: Value(5),
                recipient: Address::open(&key(), &state.state.identity, &blind),
            },
        ];
        let mut vrpc = vrpc;
        let before = vrpc.non_inclusion(Nullifier::RESERVED).root;
        vrpc.ingest_block_with_deposits(3, &deposits, Vec::<Vec<u8>>::new());
        let publication = vrpc
            .inclusion(deposit_key(&before))
            .expect("consensus inserted the deposit sigil");
        let publication_root = publication.root;
        let proof = CoinProof::prove_deposit(
            DepositCoinWitness::new(before, deposits.clone(), 1, publication).expect("in range"),
        )
        .unwrap();
        assert!(proof.verify());
        let coin = coin(&proof);
        assert_eq!(coin.anchor, publication_root);
        let consistency = vrpc
            .root_consistency_between(&first, &publication_root)
            .expect("the receiver is behind the deposit's block");

        let mut claimed = state.state.clone();
        claimed
            .receive(&coin, &key(), &blind, &absence(&[], &proof))
            .unwrap();
        claimed.ledger_state = publication_root;

        let absence = absence(&[], &proof);
        let account = update_incoming_coin_accumulator(
            state,
            claimed.clone(),
            proof,
            key(),
            blind,
            absence,
            consistency,
        )
        .unwrap();
        assert_eq!(account.state, claimed);
        assert_eq!(account.state.balance, Value(5));
        assert_eq!(account.state.ledger_state, publication_root);
        assert_eq!(
            account.state.received_root().digest(),
            received_coins_smt(&[deposits[1].received(publication_root)]).get_root()
        );
    }

    /// A deposit addressed elsewhere is refused by the recipient check, like
    /// any coin: the deposit account is public, but crediting its coins is
    /// not.
    #[test]
    #[should_panic(expected = "not addressed to this account")]
    fn rejects_a_deposit_addressed_elsewhere() {
        use crate::claim::deposit::{DepositOutput, deposit_key};
        use crate::relations::coin::DepositCoinWitness;

        let (mut vrpc, first, _second) = ledger();
        let state = account_at(first);
        let deposits = vec![DepositOutput {
            txid: [0xa1; 32],
            vout: 0,
            value: Value(9),
            recipient: Address([0x99; 32]),
        }];
        let before = vrpc.non_inclusion(Nullifier::RESERVED).root;
        vrpc.ingest_block_with_deposits(3, &deposits, Vec::<Vec<u8>>::new());
        let publication = vrpc.inclusion(deposit_key(&before)).expect("inserted");
        let proof = CoinProof::prove_deposit(
            DepositCoinWitness::new(before, deposits, 0, publication).expect("in range"),
        )
        .unwrap();
        let claimed = state.state.clone();
        let absence = absence(&[], &proof);
        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            key(),
            [1u8; 32],
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
    }

    /// The receiver is behind the coin's anchor, so it advances onto it on a
    /// hash-only consistency proof.
    #[test]
    fn advances_a_receiver_that_is_behind_the_coins_anchor() {
        let (vrpc, first, second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let proof = proof(Address::open(&key(), &state.state.identity, &blind), second);
        let consistency = vrpc
            .root_consistency_between(&first, &second)
            .expect("a real gap to prove consistency over");

        let mut claimed = state.state.clone();
        claimed
            .receive(&coin(&proof), &key(), &blind, &absence(&[], &proof))
            .unwrap();
        claimed.ledger_state = second;

        let absence = absence(&[], &proof);
        let account = update_incoming_coin_accumulator(
            state,
            claimed.clone(),
            proof,
            key(),
            blind,
            absence,
            consistency,
        )
        .unwrap();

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
        let proof = proof(Address::open(&key(), &state.state.identity, &blind), first);
        let consistency = vrpc
            .root_consistency_between(&first, &second)
            .expect("a real gap to prove consistency over");

        let mut claimed = state.state.clone();
        claimed
            .receive(&coin(&proof), &key(), &blind, &absence(&[], &proof))
            .unwrap();

        let absence = absence(&[], &proof);
        let account = update_incoming_coin_accumulator(
            state,
            claimed.clone(),
            proof,
            key(),
            blind,
            absence,
            consistency,
        )
        .unwrap();

        assert_eq!(account.state, claimed);
        assert_eq!(account.state.ledger_state, second);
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
        let proof = proof(Address::open(&key(), &state.state.identity, &blind), first);
        let claimed = state.state.clone();

        let absence = absence(&[], &proof);
        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            key(),
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
    }

    /// A receiver that has never advanced holds the genesis root and moves
    /// onto the coin's anchor by a consistency proof from it, like any other
    /// receiver behind the coin's time.
    #[test]
    fn moves_a_receiver_at_genesis_onto_the_coins_anchor() {
        let (vrpc, first, _second) = ledger();
        let state = account_at(StateRoot::genesis());
        let blind = [1u8; 32];
        let proof = proof(Address::open(&key(), &state.state.identity, &blind), first);
        let consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &first)
            .expect("a proof from the genesis root");

        let mut claimed = state.state.clone();
        claimed
            .receive(&coin(&proof), &key(), &blind, &absence(&[], &proof))
            .unwrap();
        claimed.ledger_state = first;

        let absence = absence(&[], &proof);
        let account = update_incoming_coin_accumulator(
            state,
            claimed.clone(),
            proof,
            key(),
            blind,
            absence,
            consistency,
        )
        .unwrap();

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
            Address::open(&key(), &state.state.identity, &blind),
            StateRoot([0xab; 32]),
        );
        let consistency = vrpc
            .root_consistency_between(&first, &second)
            .expect("a real gap to prove consistency over");

        let mut claimed = state.state.clone();
        claimed
            .receive(&coin(&proof), &key(), &blind, &absence(&[], &proof))
            .unwrap();

        let absence = absence(&[], &proof);
        update_incoming_coin_accumulator(state, claimed, proof, key(), blind, absence, consistency)
            .unwrap();
    }

    /// The identity proof chains nothing: a receiver behind the coin's anchor
    /// cannot move onto it without a real consistency proof.
    #[test]
    #[should_panic(expected = "does not extend the account's ledger state")]
    fn rejects_a_moved_anchor_with_only_the_identity_proof() {
        let (_vrpc, first, second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let proof = proof(Address::open(&key(), &state.state.identity, &blind), second);

        let mut claimed = state.state.clone();
        claimed
            .receive(&coin(&proof), &key(), &blind, &absence(&[], &proof))
            .unwrap();
        claimed.ledger_state = second;

        let absence = absence(&[], &proof);
        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            key(),
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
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
        let proof = proof(Address::open(&key(), &state.state.identity, &blind), first);

        let mut claimed = state.state.clone();
        let bare = ReceivedCoin {
            anchor: StateRoot::empty(),
            ..proof.statement.coin
        };
        claimed
            .receive(&bare, &key(), &blind, &absence(&[], &proof))
            .unwrap();

        let absence = absence(&[], &proof);
        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            key(),
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
    }

    #[test]
    #[should_panic(expected = "not addressed to this account")]
    fn rejects_a_coin_addressed_elsewhere() {
        let (_vrpc, first, _second) = ledger();
        let state = account_at(first);
        let proof = proof(Address([0u8; 32]), first);
        let claimed = state.state.clone();

        let absence = absence(&[], &proof);
        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            key(),
            [9u8; 32],
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
    }

    /// The key is part of the address: the right identity and blind under
    /// another key open a different address, so the coin is not credited.
    #[test]
    #[should_panic(expected = "not addressed to this account")]
    fn rejects_an_opening_under_another_key() {
        let (_vrpc, first, _second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let proof = proof(Address::open(&key(), &state.state.identity, &blind), first);
        let mut claimed = state.state.clone();
        claimed
            .receive(&coin(&proof), &key(), &blind, &absence(&[], &proof))
            .unwrap();

        let other = IDSeed([6u8; 32]).address_key(1).derive_pubkey();
        let absence = absence(&[], &proof);
        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            other,
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
    }

    #[test]
    #[should_panic(expected = "not proven unreceived")]
    fn rejects_a_coin_already_received() {
        let (_vrpc, first, _second) = ledger();
        let mut state = account_at(first);
        let blind = [1u8; 32];
        let proof = proof(Address::open(&key(), &state.state.identity, &blind), first);
        // The only absence witness there is comes from before the coin was
        // received; it does not verify under the root that now holds it.
        let absence = absence(&[], &proof);
        state
            .state
            .receive(&coin(&proof), &key(), &blind, &absence)
            .unwrap();
        assert_eq!(
            received_coin_absence(&[coin(&proof)], &proof.statement.coin.coin_id),
            None
        );
        let claimed = state.state.clone();

        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            key(),
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
    }

    #[test]
    #[should_panic(expected = "does not match")]
    fn rejects_a_claimed_state_with_the_wrong_balance() {
        let (_vrpc, first, _second) = ledger();
        let state = account_at(first);
        let blind = [1u8; 32];
        let proof = proof(Address::open(&key(), &state.state.identity, &blind), first);

        let mut claimed = state.state.clone();
        claimed
            .receive(&coin(&proof), &key(), &blind, &absence(&[], &proof))
            .unwrap();
        claimed.balance = Value(999); // should be 5

        let absence = absence(&[], &proof);
        update_incoming_coin_accumulator(
            state,
            claimed,
            proof,
            key(),
            blind,
            absence,
            crate::ledger::mmr::MmrConsistencyProof::identity(),
        )
        .unwrap();
    }
}
