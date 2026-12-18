//! A prover outside `glass-core` can implement [`AccountProver`] with the
//! crate's public API alone: this one wraps [`Mock`] in a newtype, converting
//! each statement to and from Mock's with the public constructors and
//! accessors a real prover would use.

use glass_core::{
    account::AccountRecord,
    claim::coin::Coin,
    hash::Digest,
    ledger::{
        LedgerRef, accumulator::Accumulator, accumulator::History, accumulator::ReceivedAbsence,
        genesis_leaf,
    },
    parameters::{NetworkId, SEND_SLOTS},
    relations::{
        AccountProver, Chain, Mock, RelationError,
        coin::SentCoin,
        landing::Landing,
        prepare::{PrepareWitness, Prepared},
        state_transition::{
            Account, AccountValidityProof, deposit::DepositCoin, disprove::Disproof,
            exclude::Exclusion,
        },
    },
    resource::id::{ID, IDSeed},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Wrapped(Mock);

type MockAccountProof = <Mock as AccountProver>::AccountProof;
type MockPrepareProof = <Mock as AccountProver>::PrepareProof;

fn to_mock(account: &Account<Wrapped>) -> Account<Mock> {
    let proof = account
        .proof
        .with_relation::<Mock>(*account.proof.relation());
    Account::new(account.state.clone(), account.blind(), proof)
}

/// A wrapping prover's results are built with the public transition
/// constructor, as a prover with its own proof type would build them.
fn from_mock(account: Account<Mock>) -> Account<Wrapped> {
    Account::from_transition(
        account.state.clone(),
        account.blind(),
        *account.proof.relation(),
        account.proof.uniqueness_window,
    )
}

fn prepared_to<From, To>(prepared: &Prepared<From>) -> Prepared<To>
where
    From: AccountProver<PrepareProof = MockPrepareProof>,
    To: AccountProver<PrepareProof = MockPrepareProof>,
{
    Prepared {
        statement: prepared.statement,
        uniqueness_window: prepared.uniqueness_window,
        proof: prepared.proof,
    }
}

impl AccountProver for Wrapped {
    type AccountProof = MockAccountProof;
    type PrepareProof = MockPrepareProof;

    fn genesis(
        &self,
        state: AccountRecord,
        blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        self.0.genesis(state, blind, seed).map(from_mock)
    }

    fn mint(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        self.0
            .mint(to_mock(&state), claimed, next_blind, seed)
            .map(from_mock)
    }

    fn send(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        coins: &[Coin; SEND_SLOTS],
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        self.0
            .send(to_mock(&state), claimed, coins, next_blind, seed)
            .map(from_mock)
    }

    fn exclude(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        step: &Exclusion,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        self.0
            .exclude(to_mock(&state), claimed, step, seed)
            .map(from_mock)
    }

    fn disprove(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        step: &Disproof,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        self.0
            .disprove(to_mock(&state), claimed, step, seed)
            .map(from_mock)
    }

    fn ratchet(
        &self,
        prepared: &Prepared<Self>,
        finalised: AccountRecord,
        blind: u128,
        ratcheted: AccountRecord,
        landing: &Landing,
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        self.0
            .ratchet(
                &prepared_to(prepared),
                finalised,
                blind,
                ratcheted,
                landing,
                next_blind,
                seed,
            )
            .map(from_mock)
    }

    fn receive(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        coin: &SentCoin<Self>,
        blind: Digest,
        absence: &ReceivedAbsence,
        chain: &Chain,
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        let coin = SentCoin {
            prepared: prepared_to(&coin.prepared),
            coin: coin.coin,
            opening: coin.opening.clone(),
            landing: coin.landing.clone(),
        };
        self.0
            .receive(
                to_mock(&state),
                claimed,
                &coin,
                blind,
                absence,
                chain,
                next_blind,
                seed,
            )
            .map(from_mock)
    }

    fn receive_deposit(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        deposit: &DepositCoin,
        blind: Digest,
        absence: &ReceivedAbsence,
        chain: &Chain,
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        self.0
            .receive_deposit(
                to_mock(&state),
                claimed,
                deposit,
                blind,
                absence,
                chain,
                next_blind,
                seed,
            )
            .map(from_mock)
    }

    fn prepare(
        &self,
        account: &Account<Self>,
        witness: &PrepareWitness,
        seed: [u8; 32],
    ) -> Result<Prepared<Self>, RelationError> {
        self.0
            .prepare(&to_mock(account), witness, seed)
            .map(|prepared| prepared_to(&prepared))
    }

    fn verify_account(&self, proof: &AccountValidityProof<Self>) -> bool {
        self.0
            .verify_account(&proof.with_relation::<Mock>(*proof.relation()))
    }

    fn verify_prepared(&self, prepared: &Prepared<Self>) -> bool {
        self.0.verify_prepared(&prepared_to(prepared))
    }
    fn uniqueness_window(&self) -> u32 {
        self.0.uniqueness_window
    }
}

#[test]
fn a_newtype_prover_proves_and_decides_a_genesis_account() {
    let window = glass_core::parameters::UNIQUENESS_WINDOW;
    let prover = Wrapped(Mock {
        uniqueness_window: window,
    });
    let seed = IDSeed([3u8; 32]);
    let mut history = History::default();
    history.append(genesis_leaf(&NetworkId(Digest::default())));
    let (root, n) = history.reference_at(1).unwrap();
    let ledger = LedgerRef { root, n };
    let id = ID {
        randomness: seed,
        ledger,
    };
    let state = AccountRecord::genesis(&id);

    let account = prover.genesis(state, 12, [0; 32]).unwrap();
    assert!(account.verify(&prover));
    assert_eq!(account.blind(), 12);
    let witness = PrepareWitness::Sigil {
        sigil_anchor: ledger,
        k: id.mac_key(0),
    };
    let prepared = prover.prepare(&account, &witness, [0; 32]).unwrap();
    assert!(prover.verify_prepared(&prepared));

    let other_window = Wrapped(Mock {
        uniqueness_window: window + 1,
    });
    assert!(!account.verify(&other_window));
    assert!(!other_window.verify_prepared(&prepared));
}
