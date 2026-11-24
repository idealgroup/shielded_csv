//! Update outgoing coin accumulator: debit a coin from the sending
//! account.
//!
//! [`AccountProver::send`](crate::relations::AccountProver::send) checks that
//! `claimed` is `state` correctly debited by `coin`. The constraints are
//! checked directly rather than through
//! [`AccountState::send`](crate::account::AccountState::send), which would
//! fold the checks and the construction into one opaque call:
//!
//! - `σ.balance >= c.value`.
//! - `c.identifier = H(account_state_hash ‖ index_be ‖ recipient ‖
//!   amount_le)` ([`coin_identifier`](crate::claim::coin::coin_identifier)),
//!   where the state hashed is the one the debit produces and `index` is
//!   this state's outgoing coin count so far.
//!
//! then `claimed` must equal `state` with `σ.balance -= c.value` (checked
//! subtraction) and the coin's outgoing leaf appended to `σ.sentCoins`
//! ([`Coin::outgoing_leaf`](crate::claim::coin::Coin::outgoing_leaf):
//! identifier, recipient and amount), so the committed accumulator binds the
//! payee and amount a receiver later credits — and nothing else changed.
//!
//! The leaf has no anchor, so `c.anchor` is not read: whatever it holds
//! reaches neither the output state nor the sigil that commits to it. A
//! coin's time is supplied by its coin proof
//! ([`CoinProof::time`](crate::relations::coin::CoinProof::time)).

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OutgoingCoinProof;

impl OutgoingCoinProof {
    pub fn verify(
        &self,
        _commitment: crate::claim::sigil::AccountStateCommitment,
        _ledger_state: crate::ledger::StateRoot,
        uniqueness_window: u32,
    ) -> bool {
        uniqueness_window != 0
    }
}

#[cfg(test)]
mod tests {
    use crate::claim::coin::Coin;
    use crate::relations::{AccountProver, Mock};
    use crate::{
        hash::ZERO_DIGEST,
        relations::state_transition::Account,
        resource::{id::Address, value::Value},
    };

    const B: u32 = crate::parameters::UNIQUENESS_WINDOW;
    const MOCK: Mock = Mock {
        uniqueness_window: B,
    };

    fn account() -> Account {
        crate::testing::genesis_account_at(
            crate::resource::id::IDSeed([6u8; 32]),
            crate::ledger::StateRoot::empty(),
        )
        .1
    }

    #[test]
    fn debits_balance_and_returns_the_coin() {
        let mut state = account();
        state.state.mint(Value(10)).unwrap();

        let recipient = Address(ZERO_DIGEST);
        let mut claimed = state.state.clone();
        let coin = claimed.send(recipient, Value(4)).unwrap();

        let account = MOCK.send(state, claimed.clone(), coin).unwrap();

        assert!(MOCK.verify_account(&account.proof));
        assert_eq!(account.state, claimed);
        assert_eq!(claimed.balance, Value(6));
        assert_eq!(claimed.sent_count(), 1);
        assert_eq!(
            claimed.sent_root().digest(),
            crate::ledger::accumulator::Accumulator::get_root(
                &crate::state::account::account_state::sent_coins_mmr(&[coin])
            )
        );
        assert_eq!(account.proof.sent_root, claimed.sent_root());
        assert_eq!(account.proof.ledger_state, claimed.ledger_state);
        assert_eq!(account.proof.commitment, claimed.commit(account.blind));
    }

    #[test]
    #[should_panic(expected = "insufficient balance")]
    fn rejects_an_overspend() {
        let state = account();
        let recipient = Address(ZERO_DIGEST);
        // The account holds nothing, so the debit itself is what fails.
        let coin = Coin {
            identifier: [1u8; 32],
            recipient,
            amount: Value(1),
            anchor: crate::ledger::StateRoot::empty(),
        };
        let mut claimed = state.state.clone();
        claimed.balance = Value(0);
        claimed.sent = claimed.sent.append(&coin.outgoing_leaf());

        MOCK.send(state, claimed, coin).unwrap();
    }

    /// The outgoing leaf is `(identifier, recipient, amount)`. The witness
    /// coin's `anchor` field is in neither the identifier nor the leaf, so
    /// the relation does not read it: it cannot change the output state.
    #[test]
    fn the_output_state_does_not_depend_on_the_witness_coins_anchor() {
        let mut state = account();
        state.state.mint(Value(10)).unwrap();

        let recipient = Address(ZERO_DIGEST);
        let mut claimed = state.state.clone();
        let sent = claimed.send(recipient, Value(4)).unwrap();
        let timed = Coin {
            anchor: crate::ledger::StateRoot([3u8; 32]),
            ..sent
        };
        assert_eq!(timed.outgoing_leaf(), sent.outgoing_leaf());

        let from_untimed = MOCK.send(state.clone(), claimed.clone(), sent).unwrap();
        let from_timed = MOCK.send(state, claimed, timed).unwrap();
        assert_eq!(from_timed.state, from_untimed.state);
        assert_eq!(from_timed.proof.commitment, from_untimed.proof.commitment);
    }

    #[test]
    #[should_panic(expected = "does not match its derivation")]
    fn rejects_a_coin_with_the_wrong_identifier() {
        let mut state = account();
        state.state.mint(Value(10)).unwrap();

        let recipient = Address(ZERO_DIGEST);
        let amount = Value(4);
        let coin = Coin {
            identifier: [0xffu8; 32],
            recipient,
            amount,
            anchor: crate::ledger::StateRoot::empty(),
        };
        let mut claimed = state.state.clone();
        claimed.balance = Value(6);
        claimed.sent = claimed.sent.append(&coin.outgoing_leaf());

        MOCK.send(state, claimed, coin).unwrap();
    }
}
