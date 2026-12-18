//! ReceiveDeposit (`docs/spec.md`, "Receive deposit"): Receive with the
//! coin checked from public data in place of a prepare proof. The deposit
//! account has no proof, so the account proof is the one predecessor.
//!
//! [`AccountProver::receive_deposit`](crate::relations::AccountProver::receive_deposit)
//! checks that `claimed` is `state` credited with `deposit`:
//!
//! - the account proof verifies and opens to `state`;
//! - the deposit coin checks ([`DepositCoin::check`]): `ℓ` holds a block
//!   (`ℓ.N ≥ 1`), the deposit sigil
//!   computed from `ℓ` and `(R, N)` is in the newest block of `ℓ_pub`, the
//!   coin opens in `(R, N)` below `N`, and its value is within
//!   `MAX_MONEY`; the coin's time is `ℓ_pub`;
//! - then Receive's credit ([`super::incoming_coin`]) with the coin's ID
//!   `H_DEP(seed)`: the address opening, the received-set insert, the
//!   ledger chain, the balance bound, and `claimed` the credited state.
//!
//! The relation does not tie `ℓ` to the deposit block: a wrong `ℓ` or
//! `(R, N)` gives a sigil consensus never inserted.

use serde::{Deserialize, Serialize};

use crate::{
    account::AccountRecord,
    claim::{
        coin::{Coin, PendingRoot, Received},
        deposit,
    },
    hash::Digest,
    ledger::{
        LedgerRef, SigilInclusion, StateRoot,
        accumulator::{PendingOpening, ReceivedAbsence},
    },
    relations::{
        Chain, Mock, RelationError, ensure,
        state_transition::{Account, incoming_coin},
    },
};

/// A deposit coin as its receiver presents it: the ledger `ℓ` the deposit
/// sigil is anchored at, the deposit tree `(R, N)`, the coin and its opening
/// there, and the deposit sigil's inclusion in its block, the newest of the
/// coin's time `ℓ_pub`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepositCoin {
    pub ledger: LedgerRef,
    pub deposits: PendingRoot,
    pub coin: Coin,
    pub opening: PendingOpening,
    pub inclusion: SigilInclusion,
}

impl DepositCoin {
    /// Check the deposit coin (see the module docs); its time `ℓ_pub`.
    pub fn check(&self) -> Result<LedgerRef, RelationError> {
        ensure(self.ledger.n >= 1, "deposit anchor holds no block")?;
        ensure(
            self.inclusion.record == deposit::record(&self.ledger, &self.deposits),
            "publication is not of the deposit sigil",
        )?;
        let time = self.inclusion.block.ledger();
        ensure(
            self.inclusion.opens(&StateRoot::of(&time)),
            "deposit sigil is not in the ledger",
        )?;
        ensure(
            self.deposits
                .opens(&self.coin.outgoing_leaf(), &self.opening),
            "coin does not open in the deposit tree",
        )?;
        ensure(self.coin.amount.in_range(), "deposit value out of range")?;
        Ok(time)
    }
}

/// The check [`Mock`]'s ReceiveDeposit makes.
pub(crate) fn check(
    state: &Account,
    claimed: &AccountRecord,
    deposit: &DepositCoin,
    blind: &Digest,
    absence: &ReceivedAbsence,
    chain: &Chain,
    prover: &Mock,
) -> Result<(), RelationError> {
    ensure(
        state.verify(prover),
        "account validity proof does not verify",
    )?;
    let time = deposit.check()?;
    incoming_coin::credit(
        state,
        claimed,
        &Received::Deposit(deposit.coin),
        time,
        blind,
        absence,
        chain,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::AccountState;
    use crate::claim::deposit::GenesisDeposit;
    use crate::ledger::{Archival, Ledger, LedgerConfig};
    use crate::parameters::UNIQUENESS_WINDOW;
    use crate::relations::AccountProver;
    use crate::resource::{
        id::{Address, IDSeed},
        value::Value,
    };
    use crate::testing::{MOCK, SEED, chain_between, genesis_account_at, refresh_account_stub};

    /// The receiver, at the genesis ledger, and the blind of its address 0.
    fn receiver() -> (Account, AccountState, Digest) {
        let seed = IDSeed([4; 32]);
        let (_, account) = genesis_account_at(seed, LedgerRef::genesis());
        let state =
            AccountState::new(account.state.clone(), Vec::new(), Vec::new(), Vec::new()).unwrap();
        (account, state, seed.address_blind(0))
    }

    /// A ledger whose genesis deposit pays `recipient` `amount`, and the
    /// deposit coin as its receiver presents it.
    fn deposited(recipient: Address, amount: u64) -> (Ledger<Archival>, DepositCoin) {
        let deposit = GenesisDeposit {
            recipient,
            amount: Value(amount),
        };
        let mut ledger = Ledger::<Archival>::new(LedgerConfig {
            genesis_deposit: Some(deposit),
            ..LedgerConfig::new(UNIQUENESS_WINDOW)
        });
        // Block 1 is the first DA block scanned.
        ledger.ingest_block(5, std::iter::empty::<Vec<u8>>());
        let network = ledger.network();
        let at = LedgerRef::genesis_of(&network);
        let (deposits, opening) = deposit.tree(&network);
        let inclusion = ledger
            .prove_nullifier_inclusion(&crate::claim::deposit::nullifier(&at))
            .expect("block 1 holds the deposit sigil");
        let coin = DepositCoin {
            ledger: at,
            deposits,
            coin: deposit.coin(&network),
            opening,
            inclusion,
        };
        (ledger, coin)
    }

    fn address() -> Address {
        let (account, _, blind) = receiver();
        Address::open(&account.state.identity, &blind)
    }

    /// The genesis deposit is credited at block 1's ledger.
    #[test]
    fn credits_the_genesis_deposit_at_block_one() {
        let (ledger, deposit) = deposited(address(), 70);
        let (account, mut state, blind) = receiver();
        let time = deposit.check().unwrap();
        assert_eq!(time.n, 2, "block 1 is the second block");
        let absence = state.receive_deposit(&deposit.coin, &blind, time).unwrap();
        let next_blind = account.blind;
        let credited = MOCK
            .receive_deposit(
                account,
                state.record().clone(),
                &deposit,
                blind,
                &absence,
                &chain_between(&ledger, &LedgerRef::genesis(), &time),
                next_blind,
                SEED,
            )
            .unwrap();
        assert!(credited.verify(&MOCK));
        assert_eq!(credited.state.balance, Value(70));
        assert_eq!(credited.state.ledger_state, time);
        assert!(state.has_received(&crate::claim::coin::Received::Deposit(deposit.coin).id()));
        assert!(!state.has_received(&deposit.coin.id()));
    }

    /// Each constraint refuses the witness that breaks it alone.
    #[test]
    fn refuses_each_violating_witness() {
        let (ledger, deposit) = deposited(address(), 70);
        let (account, state, blind) = receiver();
        let time = deposit.check().unwrap();
        let chain = chain_between(&ledger, &LedgerRef::genesis(), &time);
        let mut credited = state.clone();
        let absence = credited
            .receive_deposit(&deposit.coin, &blind, time)
            .unwrap();
        let claimed = credited.record().clone();
        let refused = |account: &Account, deposit: &DepositCoin, blind: &Digest| {
            MOCK.receive_deposit(
                account.clone(),
                claimed.clone(),
                deposit,
                *blind,
                &absence,
                &chain,
                account.blind,
                SEED,
            )
            .map(|_| ())
            .unwrap_err()
        };
        let violated = RelationError::Violated;

        let mut wrong_ledger = deposit.clone();
        wrong_ledger.ledger.n += 1;
        assert_eq!(
            refused(&account, &wrong_ledger, &blind),
            violated("publication is not of the deposit sigil")
        );
        let mut no_block = deposit.clone();
        no_block.ledger.n = 0;
        assert_eq!(
            refused(&account, &no_block, &blind),
            violated("deposit anchor holds no block")
        );
        let mut wrong_tree = deposit.clone();
        wrong_tree.deposits.n = 2;
        assert_eq!(
            refused(&account, &wrong_tree, &blind),
            violated("publication is not of the deposit sigil")
        );
        let mut outside = deposit.clone();
        outside.coin.amount = Value(71);
        assert_eq!(
            refused(&account, &outside, &blind),
            violated("coin does not open in the deposit tree")
        );
        // A deposit tree consensus never inserted, its sigil opened on the
        // real one's path.
        let (_, forged) = deposited(address(), 71);
        let mut unpublished = forged;
        unpublished.inclusion.block_proof = deposit.inclusion.block_proof.clone();
        unpublished.inclusion.block = deposit.inclusion.block.clone();
        assert_eq!(
            refused(&account, &unpublished, &blind),
            violated("deposit sigil is not in the ledger")
        );
        assert_eq!(
            refused(&account, &deposit, &[0; 32]),
            violated("coin is not addressed to this account")
        );
        // A deposit to another address, on its own ledger.
        let (other, elsewhere) = deposited(Address([9; 32]), 70);
        let mut paid = state.clone();
        let time = elsewhere.check().unwrap();
        let mut record = state.record().clone();
        record.ledger_state = time;
        assert_eq!(
            paid.receive_deposit(&elsewhere.coin, &blind, time),
            Err(crate::account::BalanceError::WrongRecipient)
        );
        assert_eq!(
            MOCK.receive_deposit(
                account.clone(),
                record,
                &elsewhere,
                blind,
                &absence,
                &chain_between(&other, &LedgerRef::genesis(), &time),
                account.blind,
                SEED,
            )
            .map(|_| ())
            .unwrap_err(),
            violated("coin is not addressed to this account")
        );
        // A deposit already received, by an account still at the genesis
        // ledger.
        let mut received = account.clone();
        received.state = credited.record().clone();
        received.state.ledger_state = LedgerRef::genesis();
        refresh_account_stub(&mut received);
        assert_eq!(
            refused(&received, &deposit, &blind),
            violated("coin is not proven unreceived")
        );
        let mut stale = account.clone();
        stale.state.balance = Value(1);
        assert_eq!(
            refused(&stale, &deposit, &blind),
            violated("account validity proof does not verify")
        );
    }
}
