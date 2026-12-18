//! Receive (`docs/morps.md` §5): credit a coin to the receiving
//! account. The account proof is slot 0 and the coin's prepare proof slot
//! 1, so the receiver does the old coin proof's work itself.
//!
//! [`AccountProver::receive`](crate::relations::AccountProver::receive)
//! checks that `claimed` is `state` correctly credited with `coin`:
//!
//! - the account proof verifies and opens to `state`;
//! - the coin checks ([`SentCoin::check`]): its prepare proof verifies, it
//!   opens in the pending tree that proof states, and for a prepared sigil
//!   the sigil landed next after the statement's excluded point
//!   ([`next`](crate::relations::landing::next)); the coin's time `ℓ_c` is
//!   the landing's ledger;
//! - `c.recipient == H_ADDRESS(σ.identity ‖ blind)`: `blind` is supplied
//!   by the caller, `identity` read from `state`, so knowing another
//!   account's identity and blinds proves nothing here;
//! - `H_SEND(c.seed)` is absent from the received set: `absence` proves it,
//!   appending at the set's next index;
//! - `ℓ_c` and `σ.ledgerState` are on one chain, in the order `chain`
//!   gives ([`Chain`]), and `ledgerState :=` the newer;
//! - `balance + amount ≤ MAX_MONEY`;
//!
//! then `claimed` must equal `state` so credited, its mode none
//! ([`AccountRecord::receive`]), and nothing else changed. `anchor` carries
//! over: a receive that moves the ledger state past it means the next
//! Exclude reaches the new ledger state. No validator signature is read;
//! whether `ℓ_c` is a ledger the validator signed is the receiver's own
//! check ([`SentCoin::anchor_is_attested`]).

use crate::{
    account::{AccountRecord, BalanceError},
    claim::coin::Received,
    hash::Digest,
    ledger::{LedgerRef, accumulator::ReceivedAbsence},
    relations::{Chain, Mock, RelationError, coin::SentCoin, ensure, state_transition::Account},
};

/// The check [`Mock`]'s Receive makes.
pub(crate) fn check(
    state: &Account,
    claimed: &AccountRecord,
    coin: &SentCoin,
    blind: &Digest,
    absence: &ReceivedAbsence,
    chain: &Chain,
    prover: &Mock,
) -> Result<(), RelationError> {
    ensure(
        state.verify(prover),
        "account validity proof does not verify",
    )?;
    let time = coin.check(prover)?;
    credit(
        state,
        claimed,
        &Received::Sent(coin.coin),
        time,
        blind,
        absence,
        chain,
    )
}

/// The credit Receive and ReceiveDeposit share, once the coin is checked
/// and its time is `time`: the steps after the coin's check in the module
/// docs, with the coin's ID its kind's ([`Received::id`]).
pub(super) fn credit(
    state: &Account,
    claimed: &AccountRecord,
    coin: &Received,
    time: LedgerRef,
    blind: &Digest,
    absence: &ReceivedAbsence,
    chain: &Chain,
) -> Result<(), RelationError> {
    let newer = chain
        .newer(&state.state.ledger_state, &time)
        .ok_or(RelationError::Violated(
            "coin's time is not on the account's chain",
        ))?;
    let mut expected = state.state.clone();
    expected.credit(coin, blind, absence, newer).map_err(|e| {
        RelationError::Violated(match e {
            BalanceError::WrongRecipient => "coin is not addressed to this account",
            BalanceError::NotProvenUnreceived => "coin is not proven unreceived",
            _ => "balance out of range",
        })
    })?;
    ensure(
        *claimed == expected,
        "claimed state does not match the incoming-coin update",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::AccountState;
    use crate::ledger::LedgerRef;
    use crate::relations::AccountProver;
    use crate::resource::{id::IDSeed, value::Value};
    use crate::testing::{MOCK, SEED, chain_between, genesis_account_at, payment};

    /// The receiver, at the genesis ledger, and the address blind of its
    /// address 0.
    fn receiver() -> (Account, AccountState, Digest) {
        let seed = IDSeed([4; 32]);
        let (_, account) = genesis_account_at(seed, LedgerRef::genesis());
        let state =
            AccountState::new(account.state.clone(), Vec::new(), Vec::new(), Vec::new()).unwrap();
        (account, state, seed.address_blind(0))
    }

    fn address() -> crate::resource::id::Address {
        let (account, _, blind) = receiver();
        crate::resource::id::Address::open(&account.state.identity, &blind)
    }

    /// `pay`'s coin in `slot` re-delivered under the prepare proof of its
    /// finalisation, with no landing.
    fn finalised_coin(pay: &crate::testing::Payment, slot: usize) -> SentCoin {
        let published = pay.landing.published_at;
        let mut sender = pay.state.clone();
        sender
            .ratchet(([1; 32], [1; 32]), [9; 32], published)
            .unwrap();
        let mut finalised = pay.sender.clone();
        finalised.state = sender.record().clone();
        crate::testing::refresh_account_stub(&mut finalised);
        let witness = crate::relations::prepare::PrepareWitness::Finalised {
            finalisation: sender.finalisations()[0],
            opening: sender.finalisation_opening(0).unwrap(),
        };
        SentCoin {
            prepared: MOCK.prepare(&finalised, &witness, SEED).unwrap(),
            coin: pay.coins[slot],
            opening: sender.sent_opening(slot as u64).unwrap(),
            landing: None,
        }
    }

    #[test]
    fn credits_a_landed_coin_and_moves_onto_its_time() {
        let pay = payment(&[(address(), Value(5))]);
        let (account, mut state, blind) = receiver();
        let coin = pay.coin(0);
        let time = coin.check(&MOCK).unwrap();
        let absence = state.receive(&coin.coin, &blind, time).unwrap();
        let next_blind = account.blind;
        let credited = MOCK
            .receive(
                account,
                state.record().clone(),
                &coin,
                blind,
                &absence,
                &chain_between(&pay.vrpc, &LedgerRef::genesis(), &time),
                next_blind,
                SEED,
            )
            .unwrap();
        assert!(credited.verify(&MOCK));
        assert_eq!(credited.state.balance, Value(5));
        assert_eq!(credited.state.ledger_state, time);
        assert_eq!(credited.state.anchor, LedgerRef::genesis());
    }

    /// A coin re-delivered under the prepare proof of its finalisation
    /// carries no landing and is credited at the finalisation's ledger, the
    /// mode set to none.
    #[test]
    fn credits_a_finalised_coin() {
        let pay = payment(&[(address(), Value(5))]);
        let published = pay.landing.published_at;
        let coin = finalised_coin(&pay, 0);
        let (mut account, mut state, blind) = receiver();
        account
            .state
            .disprove([1; 32], [2; 32], crate::account::Mode::Own);
        crate::testing::refresh_account_stub(&mut account);
        state.disprove([1; 32], [2; 32], crate::account::Mode::Own);
        let absence = state.receive(&coin.coin, &blind, published).unwrap();
        let next_blind = account.blind;
        let credited = MOCK
            .receive(
                account,
                state.record().clone(),
                &coin,
                blind,
                &absence,
                &chain_between(&pay.vrpc, &LedgerRef::genesis(), &published),
                next_blind,
                SEED,
            )
            .unwrap();
        assert_eq!(credited.state.balance, Value(5));
        assert_eq!(credited.state.ledger_state, published);
        assert_eq!(credited.state.mode, crate::account::Mode::None);
    }

    /// Each constraint refuses the witness that breaks it alone.
    #[test]
    fn refuses_each_violating_witness() {
        let pay = payment(&[(address(), Value(5)), (address(), Value(6))]);
        let (account, state, blind) = receiver();
        let coin = finalised_coin(&pay, 0);
        let time = coin.check(&MOCK).unwrap();
        let chain = chain_between(&pay.vrpc, &LedgerRef::genesis(), &time);
        let mut credited = state.clone();
        let absence = credited.receive(&coin.coin, &blind, time).unwrap();
        let claimed = credited.record().clone();
        let refused = |account: &Account,
                       claimed: &AccountRecord,
                       coin: &SentCoin,
                       blind: &Digest,
                       absence: &ReceivedAbsence,
                       chain: &Chain| {
            MOCK.receive(
                account.clone(),
                claimed.clone(),
                coin,
                *blind,
                absence,
                chain,
                account.blind,
                SEED,
            )
            .map(|_| ())
            .unwrap_err()
        };
        let violated = RelationError::Violated;

        let mut stale = account.clone();
        stale.state.balance = Value(1);
        assert_eq!(
            refused(&stale, &claimed, &coin, &blind, &absence, &chain),
            violated("account validity proof does not verify")
        );
        let mut unlanded = pay.coin(0);
        unlanded.landing = None;
        assert_eq!(
            refused(&account, &claimed, &unlanded, &blind, &absence, &chain),
            violated("coin's landing is missing")
        );
        let mut swapped = coin.clone();
        swapped.coin = pay.coins[1];
        assert_eq!(
            refused(&account, &claimed, &swapped, &blind, &absence, &chain),
            violated("coin does not open in the prepared pending tree")
        );
        let unchained = chain_between(&pay.vrpc, &time, &time);
        assert_eq!(
            refused(&account, &claimed, &coin, &blind, &absence, &unchained),
            violated("coin's time is not on the account's chain")
        );
        assert_eq!(
            refused(&account, &claimed, &coin, &[0; 32], &absence, &chain),
            violated("coin is not addressed to this account")
        );
        // The proof of another coin's insert, and a receive of a coin
        // already received.
        let other = state.received_absence(&pay.coins[1].id()).unwrap();
        assert_eq!(
            refused(&account, &claimed, &coin, &blind, &other, &chain),
            violated("coin is not proven unreceived")
        );
        let mut received = account.clone();
        received.state = credited.record().clone();
        crate::testing::refresh_account_stub(&mut received);
        let at_time = chain_between(&pay.vrpc, &time, &time);
        assert_eq!(
            refused(&received, &claimed, &coin, &blind, &absence, &at_time),
            violated("coin is not proven unreceived")
        );
        // A balance at MAX_MONEY takes no further coin.
        let mut rich = account.clone();
        rich.state.balance = Value(crate::parameters::MAX_MONEY);
        crate::testing::refresh_account_stub(&mut rich);
        assert_eq!(
            refused(&rich, &claimed, &coin, &blind, &absence, &chain),
            violated("balance out of range")
        );
        let mut uncredited = claimed.clone();
        uncredited.balance = Value(0);
        assert_eq!(
            refused(&account, &uncredited, &coin, &blind, &absence, &chain),
            violated("claimed state does not match the incoming-coin update")
        );
        // The mode left as it was.
        let mut owned = account.clone();
        owned
            .state
            .disprove([1; 32], [2; 32], crate::account::Mode::Own);
        crate::testing::refresh_account_stub(&mut owned);
        let mut kept = claimed.clone();
        kept.disprove([1; 32], [2; 32], crate::account::Mode::Own);
        assert_eq!(
            refused(&owned, &kept, &coin, &blind, &absence, &chain),
            violated("claimed state does not match the incoming-coin update")
        );
    }
}
