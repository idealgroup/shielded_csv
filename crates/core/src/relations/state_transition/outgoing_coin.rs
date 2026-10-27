//! Update outgoing coin accumulator: debit a coin from the sending
//! account.

use crate::{
    account::AccountState,
    claim::coin::Coin,
    relations::{RelationError, ensure},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OutgoingCoinProof;

impl OutgoingCoinProof {
    pub fn verify(&self) -> bool {
        true
    }
}

/// Check that `claimed` is `state` correctly debited by `coin`. The
/// constraints are checked directly rather than through
/// [`AccountState::send`], which would fold the checks and the construction
/// into one opaque call:
///
/// - `0 <= c.value <= MAX_MONEY` and `σ.balance >= c.value`.
///
/// then `claimed` must equal `state` with `σ.balance -= c.value` (checked
/// subtraction) and `σ.sentCoins.push(c)` applied — the coin's leaf in the
/// clear, so the committed list binds the tag, payee and amount a receiver
/// later credits — and nothing else changed.
///
/// The tag is the sender's to choose, as the spec has it: no derivation is
/// checked here, and keeping tags distinct among the coins sent to one
/// recipient is the wallet's job ([`crate::claim::coin::coin_tag`] is this
/// implementation's). A [`Coin`] carries no anchor — the spec's "check that
/// `c.anchor` is unset" is the type's shape — and gets its time from the
/// ratchet that finalises it ([`super::ratchet`]).
pub fn update_outgoing_coin_accumulator(
    state: super::Account,
    claimed: AccountState,
    coin: Coin,
) -> Result<super::Account, RelationError> {
    ensure(state.verify(), "account validity proof does not verify")?;
    ensure(coin.amount.in_range(), "coin value out of range")?;
    ensure(state.state.balance >= coin.amount, "insufficient balance")?;

    let mut expected = state.state;
    expected.balance = expected
        .balance
        .checked_sub(coin.amount)
        .expect("insufficient balance");
    // The leaf joins the sent accumulator through its peaks: the one
    // append this relation makes, and the only way the sent root moves.
    expected.sent = expected.sent.append(&coin.outgoing_leaf());
    ensure(
        claimed == expected,
        "claimed state does not match the outgoing-coin update",
    )?;

    // Appending a coin moves the sent root, the one public input this
    // relation changes.
    let sent_root = claimed.sent_root();
    Ok(super::Account {
        state: claimed,
        proof: state.proof.with_sent_root(
            super::RelationProof::OutgoingCoin(OutgoingCoinProof),
            sent_root,
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        hash::ZERO_DIGEST,
        relations::state_transition::Account,
        resource::{id::Address, value::Value},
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

        let account = update_outgoing_coin_accumulator(state, claimed.clone(), coin).unwrap();

        assert!(account.proof.verify());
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
    }

    #[test]
    #[should_panic(expected = "insufficient balance")]
    fn rejects_an_overspend() {
        let state = account();
        let recipient = Address(ZERO_DIGEST);
        // The account holds nothing, so the debit itself is what fails.
        let coin = Coin {
            tag: [1u8; 32],
            recipient,
            amount: Value(1),
        };
        let mut claimed = state.state.clone();
        claimed.balance = Value(0);
        claimed.sent = claimed.sent.append(&coin.outgoing_leaf());

        update_outgoing_coin_accumulator(state, claimed, coin).unwrap();
    }

    /// The tag is the sender's: a coin tagged any way the sender likes is
    /// appended as long as the debit and the leaf are right. Keeping tags
    /// distinct is wallet policy, not a relation constraint.
    #[test]
    fn accepts_any_tag_the_sender_chooses() {
        let mut state = account();
        state.state.mint(Value(10)).unwrap();

        let recipient = Address(ZERO_DIGEST);
        let coin = Coin {
            tag: [0xffu8; 32],
            recipient,
            amount: Value(4),
        };
        let mut claimed = state.state.clone();
        claimed.balance = Value(6);
        claimed.sent = claimed.sent.append(&coin.outgoing_leaf());

        let account = update_outgoing_coin_accumulator(state, claimed.clone(), coin).unwrap();
        assert_eq!(account.state, claimed);
    }

    /// The committed leaf is the coin's tag, payee and amount: a claim that
    /// appended a leaf for other terms than the coin's does not match.
    #[test]
    #[should_panic(expected = "does not match")]
    fn rejects_a_claim_whose_leaf_is_not_the_coins() {
        let mut state = account();
        state.state.mint(Value(10)).unwrap();

        let recipient = Address(ZERO_DIGEST);
        let mut claimed = state.state.clone();
        let sent = claimed.send(recipient, Value(4)).unwrap();
        let other = Coin {
            amount: Value(5),
            ..sent
        };

        update_outgoing_coin_accumulator(state, claimed, other).unwrap();
    }
}
