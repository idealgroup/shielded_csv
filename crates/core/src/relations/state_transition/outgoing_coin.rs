//! Send (`docs/morps.md` §5): debit sixteen coin
//! slots from the sending account and append their leaves to its pending
//! tree.
//!
//! [`AccountProver::send`](crate::relations::AccountProver::send) checks that
//! `claimed` is `state` correctly debited by `coins`:
//!
//! - the account proof verifies and opens to `state`;
//! - the pending count is a multiple of [`SEND_SLOTS`]: Sends append whole
//!   batches;
//! - each slot's `amount ≤ MAX_MONEY` and `balance ≥ amount`, then
//!   `balance −= amount`;
//!
//! then `claimed` must equal `state` with the balance debited and the
//! slots' outgoing leaves
//! ([`Coin::outgoing_leaf`](crate::claim::coin::Coin::outgoing_leaf): seed,
//! recipient and amount) appended to the pending tree and the mode none
//! (`docs/shielded-csv-sigil-mac.md` §6.6), built by
//! [`AccountRecord::send`] — and nothing else changed. A Send past the
//! pending tree's capacity is refused.
//!
//! An unused slot holds a filler ([`Coin::filler`](crate::claim::coin::Coin::filler)).
//! The seed is free: the relation does not check how the wallet picked it.
//! The leaf has no time, so `c.anchor` is not read.

use crate::{
    account::{AccountRecord, BalanceError},
    claim::coin::Coin,
    parameters::SEND_SLOTS,
    relations::{Mock, RelationError, ensure, state_transition::Account},
};

/// The check [`Mock`]'s Send makes.
pub(crate) fn check(
    state: &Account,
    claimed: &AccountRecord,
    coins: &[Coin; SEND_SLOTS],
    prover: &Mock,
) -> Result<(), RelationError> {
    ensure(
        state.verify(prover),
        "account validity proof does not verify",
    )?;
    ensure(
        state.state.pending_root().n % SEND_SLOTS as u64 == 0,
        "pending count is not a whole number of Sends",
    )?;
    let mut expected = state.state.clone();
    expected.send(coins).map_err(|e| {
        RelationError::Violated(match e {
            BalanceError::Overflow => "coin value out of range",
            BalanceError::InsufficientBalance => "insufficient balance",
            _ => "pending tree is full",
        })
    })?;
    ensure(
        *claimed == expected,
        "claimed state does not match the outgoing-coin update",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relations::AccountProver;
    use crate::resource::{id::Address, value::Value};
    use crate::testing::{MOCK, SEED, genesis_account, refresh_account_stub};

    fn funded() -> Account {
        let account = genesis_account();
        let mut claimed = account.state.clone();
        claimed.mint(Value(10)).unwrap();
        let blind = account.blind;
        MOCK.mint(account, claimed, blind, SEED).unwrap()
    }

    #[test]
    fn debits_and_appends_sixteen_slots() {
        let state = funded();
        let coins = state
            .state
            .coins_for(&[(Address([2; 32]), Value(3)), (Address([3; 32]), Value(4))]);
        let mut claimed = state.state.clone();
        claimed.send(&coins).unwrap();
        let blind = state.blind;
        let sent = MOCK
            .send(state, claimed.clone(), &coins, blind, SEED)
            .unwrap();
        assert_eq!(sent.state.balance, Value(3));
        assert_eq!(sent.state.pending_root().n, SEND_SLOTS as u64);
        assert!(sent.verify(&MOCK));
    }

    /// Each constraint refuses the witness that breaks it alone.
    #[test]
    fn refuses_each_violating_witness() {
        let state = funded();
        let pay = |amount| state.state.coins_for(&[(Address([2; 32]), Value(amount))]);
        let refused = |state: &Account, claimed: &AccountRecord, coins: &[Coin; SEND_SLOTS]| {
            MOCK.send(state.clone(), claimed.clone(), coins, state.blind, SEED)
                .map(|_| ())
                .unwrap_err()
        };
        let violated = RelationError::Violated;
        let coins = pay(3);
        let mut claimed = state.state.clone();
        claimed.send(&coins).unwrap();

        let mut stale = state.clone();
        stale.state.balance = Value(11);
        assert_eq!(
            refused(&stale, &claimed, &coins),
            violated("account validity proof does not verify")
        );
        // A pending tree holding part of a batch is no Send's.
        let mut odd = state.clone();
        odd.state.pending = odd
            .state
            .pending
            .append(&Coin::filler().outgoing_leaf())
            .unwrap();
        refresh_account_stub(&mut odd);
        assert_eq!(
            refused(&odd, &claimed, &coins),
            violated("pending count is not a whole number of Sends")
        );
        assert_eq!(
            refused(&state, &claimed, &pay(crate::parameters::MAX_MONEY + 1)),
            violated("coin value out of range")
        );
        assert_eq!(
            refused(&state, &claimed, &pay(11)),
            violated("insufficient balance")
        );
        // A claim keeping the balance, or another coin's leaf.
        assert_eq!(
            refused(&state, &state.state, &coins),
            violated("claimed state does not match the outgoing-coin update")
        );
        let mut other = claimed.clone();
        other.pending = state.state.pending.clone();
        other.send(&pay(0)).unwrap();
        assert_eq!(
            refused(&state, &other, &coins),
            violated("claimed state does not match the outgoing-coin update")
        );
        // The mode left as it was: a send changes the core.
        let mut owned = state.clone();
        owned
            .state
            .disprove([1; 32], [2; 32], crate::account::Mode::Own);
        refresh_account_stub(&mut owned);
        let mut kept = claimed.clone();
        kept.disprove([1; 32], [2; 32], crate::account::Mode::Own);
        assert_eq!(
            refused(&owned, &kept, &coins),
            violated("claimed state does not match the outgoing-coin update")
        );
        // A full pending tree takes no further Send.
        let mut full = state.clone();
        let fillers = [Coin::filler(); SEND_SLOTS];
        while full.state.send(&fillers).is_ok() {}
        refresh_account_stub(&mut full);
        assert_eq!(
            refused(&full, &claimed, &fillers),
            violated("pending tree is full")
        );
    }
}
