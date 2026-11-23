//! Update outgoing coin accumulator: debit a coin from the sending
//! account.

use crate::{
    account::AccountState,
    claim::coin::{Coin, coin_identifier},
    relations::{RelationError, ensure},
};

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

/// Check that `claimed` is `state` correctly debited by `coin`. The
/// constraints are checked directly rather than through
/// [`AccountState::send`], which would fold the checks and the construction
/// into one opaque call:
///
/// - `σ.balance >= c.value`.
/// - `c.identifier = H(account_state_hash ‖ index_be ‖ recipient ‖
///   amount_le)` ([`coin_identifier`]), where the state hashed is the one the
///   debit produces and `index` is this state's outgoing coin count so far.
///
/// then `claimed` must equal `state` with `σ.balance -= c.value` (checked
/// subtraction) and `σ.sentCoins.push(c)` applied — the coin in the clear,
/// so the committed list binds the payee and amount a receiver later
/// credits — and nothing else changed.
///
/// `c.anchor` is set only once `state` itself finalises — see
/// [`super::ratchet`].
pub fn update_outgoing_coin_accumulator(
    state: super::Account,
    claimed: AccountState,
    coin: Coin,
    uniqueness_window: u32,
) -> Result<super::Account, RelationError> {
    ensure(
        state.verify(uniqueness_window),
        "account validity proof does not verify",
    )?;
    ensure(coin.amount.in_range(), "coin value out of range")?;
    ensure(state.state.balance >= coin.amount, "insufficient balance")?;
    // A coin's anchor is set by the ratchet that finalises it, so an outgoing
    // one has none yet. `coin_identifier` does not cover the anchor but the
    // committed list does, so without this a fabricated anchor would ride
    // into `sentCoins` — and into the sigil that publishes this state.
    ensure(
        !coin.is_finalised(),
        "an outgoing coin already carries an anchor",
    )?;

    let index = state.state.sent_count();

    let mut expected = state.state;
    expected.balance = expected
        .balance
        .checked_sub(coin.amount)
        .expect("insufficient balance");
    // The identifier hashes the account state *after* the debit — the coin is
    // named by the state it leaves behind, not the one it was drawn from.
    ensure(
        coin.identifier == coin_identifier(expected.hash(), index, coin.recipient, coin.amount),
        "coin identifier does not match its derivation",
    )?;
    // The leaf joins the sent accumulator through its peaks: the one
    // append this relation makes, and the only way the sent root moves.
    expected.sent = expected.sent.append(&coin.outgoing_leaf());
    ensure(
        claimed == expected,
        "claimed state does not match the outgoing-coin update",
    )?;

    Ok(super::Account::from_transition(
        claimed,
        state.blind,
        super::RelationProof::OutgoingCoin(OutgoingCoinProof),
        uniqueness_window,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        hash::ZERO_DIGEST,
        relations::state_transition::Account,
        resource::{id::Address, value::Value},
    };

    const B: u32 = crate::parameters::UNIQUENESS_WINDOW;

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

        let account = update_outgoing_coin_accumulator(state, claimed.clone(), coin, B).unwrap();

        assert!(account.proof.verify(B));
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

        update_outgoing_coin_accumulator(state, claimed, coin, B).unwrap();
    }

    /// `coin_identifier` covers the payee and amount but not the anchor, so
    /// only this check keeps a coin claiming a finalisation time it has not
    /// had out of `sentCoins`.
    #[test]
    #[should_panic(expected = "already carries an anchor")]
    fn rejects_an_outgoing_coin_that_claims_a_finalisation_time() {
        let mut state = account();
        state.state.mint(Value(10)).unwrap();

        let recipient = Address(ZERO_DIGEST);
        let mut claimed = state.state.clone();
        let sent = claimed.send(recipient, Value(4)).unwrap();
        // Never finalised, but claims to have been.
        let coin = Coin {
            anchor: crate::ledger::StateRoot([3u8; 32]),
            ..sent
        };

        update_outgoing_coin_accumulator(state, claimed, coin, B).unwrap();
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

        update_outgoing_coin_accumulator(state, claimed, coin, B).unwrap();
    }
}
