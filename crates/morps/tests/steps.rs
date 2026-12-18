//! Every transition of three wallet histories (`tests/history`), filled as
//! a MORPS step from glass-core's witnesses (`glass_morps::step`): each
//! fills exactly where Mock accepts, its `σ` glass-core's statement, and a
//! witness made false by one edit is refused by both. No key is generated.

use std::cell::RefCell;
use std::sync::OnceLock;

use glass_core::{
    account::AccountRecord,
    claim::coin::Coin,
    hash::Digest,
    ledger::accumulator::ReceivedAbsence,
    parameters::{SEND_SLOTS, UNIQUENESS_WINDOW},
    relations::{
        AccountProver, Chain, Mock, RelationError,
        coin::SentCoin,
        landing::Landing,
        prepare::{Form, PrepareStatement, PrepareWitness, Prepared},
        state_transition::{
            Account, AccountValidityProof, deposit::DepositCoin, disprove::Disproof,
            exclude::Exclusion,
        },
    },
    resource::value::Value,
};
use glass_morps::step;
use morps_scsv::{Network, Params};

mod history;

const B: u32 = UNIQUENESS_WINDOW;
const MOCK: Mock = Mock {
    uniqueness_window: B,
};

/// What the steps are filled under: the network of window `B`.
fn rules() -> &'static step::Rules {
    static RULES: OnceLock<step::Rules> = OnceLock::new();
    RULES.get_or_init(|| step::Rules {
        params: Params::default(),
        net: Network::new(B.into()).unwrap(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Genesis,
    Send,
    Exclude,
    Disprove,
    Ratchet,
    Receive,
    ReceiveFinalised,
    ReceiveDeposit,
    PrepareFirst,
    PrepareWithin,
    PrepareFinalised,
}

thread_local! {
    /// The steps this test's thread filled, in order.
    static FILLED: RefCell<Vec<Kind>> = const { RefCell::new(Vec::new()) };
}

/// The honest witness fills exactly where Mock accepts it, and the
/// tampered one is refused by both.
fn judged<T, U>(
    kind: Kind,
    mock: &Result<T, RelationError>,
    honest: Result<U, RelationError>,
    mock_tampered: Result<T, RelationError>,
    tampered: Result<U, RelationError>,
) {
    match (mock, &honest) {
        (Ok(_), Err(e)) => panic!("{kind:?}: Mock accepts what MORPS refuses: {e}"),
        (Err(e), Ok(_)) => panic!("{kind:?}: MORPS fills what Mock refuses ({e})"),
        (Ok(_), Ok(_)) => FILLED.with(|f| f.borrow_mut().push(kind)),
        (Err(_), Err(_)) => {}
    }
    assert!(
        mock_tampered.is_err(),
        "{kind:?}: Mock accepts a tampered witness"
    );
    assert!(tampered.is_err(), "{kind:?}: a tampered witness fills");
}

/// Mock, with every witness also filled as a MORPS step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shadow;

type MockProof = <Mock as AccountProver>::AccountProof;
type MockPrepare = <Mock as AccountProver>::PrepareProof;

fn to_mock(account: &Account<Shadow>) -> Account<Mock> {
    let proof = account
        .proof
        .with_relation::<Mock>(*account.proof.relation());
    Account::new(account.state.clone(), account.blind(), proof)
}

fn from_mock(account: Account<Mock>) -> Account<Shadow> {
    Account::from_transition(
        account.state.clone(),
        account.blind(),
        *account.proof.relation(),
        B,
    )
}

fn prepared_to<F, T>(prepared: &Prepared<F>) -> Prepared<T>
where
    F: AccountProver<PrepareProof = MockPrepare>,
    T: AccountProver<PrepareProof = MockPrepare>,
{
    Prepared {
        statement: prepared.statement,
        uniqueness_window: prepared.uniqueness_window,
        proof: prepared.proof,
    }
}

fn coin_to(coin: &SentCoin<Shadow>) -> SentCoin<Mock> {
    SentCoin {
        prepared: prepared_to(&coin.prepared),
        coin: coin.coin,
        opening: coin.opening.clone(),
        landing: coin.landing.clone(),
    }
}

/// `account` opened by another blind.
fn reblinded(account: &Account<Shadow>) -> Account<Shadow> {
    Account::new(
        account.state.clone(),
        account.blind() + 1,
        account.proof.clone(),
    )
}

impl AccountProver for Shadow {
    type AccountProof = MockProof;
    type PrepareProof = MockPrepare;

    fn genesis(
        &self,
        state: AccountRecord,
        blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        let result = MOCK.genesis(state.clone(), blind, seed);
        let mut other = state.clone();
        other.c_cur[0] ^= 1;
        judged(
            Kind::Genesis,
            &result,
            step::genesis(rules(), &state, blind),
            MOCK.genesis(other.clone(), blind, seed),
            step::genesis(rules(), &other, blind),
        );
        result.map(from_mock)
    }

    fn mint(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        next_blind: u128,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        MOCK.mint(to_mock(&state), claimed, next_blind, seed)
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
        let mock = |c: &[Coin; SEND_SLOTS]| {
            MOCK.send(to_mock(&state), claimed.clone(), c, next_blind, seed)
        };
        let mut more = *coins;
        more[0].amount = Value(more[0].amount.0 + 1);
        let result = mock(coins);
        judged(
            Kind::Send,
            &result,
            step::send(rules(), &state, &claimed, coins, next_blind),
            mock(&more),
            step::send(rules(), &state, &claimed, &more, next_blind),
        );
        result.map(from_mock)
    }

    fn exclude(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        step: &Exclusion,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        let mock = |s: &Exclusion| MOCK.exclude(to_mock(&state), claimed.clone(), s, seed);
        let mut moved = step.clone();
        moved.tiles[2].smt_proof.key[31] ^= 1;
        let result = mock(step);
        judged(
            Kind::Exclude,
            &result,
            step::exclude(rules(), &state, &claimed, step),
            mock(&moved),
            step::exclude(rules(), &state, &claimed, &moved),
        );
        result.map(from_mock)
    }

    fn disprove(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        step: &Disproof,
        seed: [u8; 32],
    ) -> Result<Account<Self>, RelationError> {
        let mock = |s: &Disproof| MOCK.disprove(to_mock(&state), claimed.clone(), s, seed);
        let mut other = step.clone();
        other.k[0] ^= 1;
        let result = mock(step);
        judged(
            Kind::Disprove,
            &result,
            step::disprove(rules(), &state, &claimed, step),
            mock(&other),
            step::disprove(rules(), &state, &claimed, &other),
        );
        result.map(from_mock)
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
        let mock = |f: &AccountRecord| {
            let (p, r) = (prepared_to(prepared), ratcheted.clone());
            MOCK.ratchet(&p, f.clone(), blind, r, landing, next_blind, seed)
        };
        let fill = |f: &AccountRecord| {
            step::ratchet(
                rules(),
                &prepared.statement,
                f,
                blind,
                &ratcheted,
                landing,
                next_blind,
            )
        };
        let mut richer = finalised.clone();
        richer.balance = Value(richer.balance.0 + 1);
        let result = mock(&finalised);
        judged(
            Kind::Ratchet,
            &result,
            fill(&finalised),
            mock(&richer),
            fill(&richer),
        );
        result.map(from_mock)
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
        let mock = |b: Digest| {
            let (s, c) = (to_mock(&state), coin_to(coin));
            MOCK.receive(s, claimed.clone(), &c, b, absence, chain, next_blind, seed)
        };
        let fill = |b: &Digest| {
            step::receive(
                rules(),
                &state,
                &claimed,
                coin,
                b,
                absence,
                chain,
                next_blind,
            )
        };
        let mut other = blind;
        other[0] ^= 1;
        let result = mock(blind);
        let kind = match coin.prepared.statement {
            PrepareStatement::Finalised(_) => Kind::ReceiveFinalised,
            PrepareStatement::Sigil { .. } => Kind::Receive,
        };
        judged(kind, &result, fill(&blind), mock(other), fill(&other));
        result.map(from_mock)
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
        let mock = |d: &DepositCoin| {
            let s = to_mock(&state);
            MOCK.receive_deposit(
                s,
                claimed.clone(),
                d,
                blind,
                absence,
                chain,
                next_blind,
                seed,
            )
        };
        let fill = |d: &DepositCoin| {
            step::receive_deposit(
                rules(),
                &state,
                &claimed,
                d,
                &blind,
                absence,
                chain,
                next_blind,
            )
        };
        let mut elsewhere = deposit.clone();
        elsewhere.opening.path.index ^= 1;
        let result = mock(deposit);
        judged(
            Kind::ReceiveDeposit,
            &result,
            fill(deposit),
            mock(&elsewhere),
            fill(&elsewhere),
        );
        result.map(from_mock)
    }

    fn prepare(
        &self,
        account: &Account<Self>,
        witness: &PrepareWitness,
        seed: [u8; 32],
    ) -> Result<Prepared<Self>, RelationError> {
        let result = MOCK.prepare(&to_mock(account), witness, seed);
        let honest = step::prepare(rules(), account, witness);
        if let (Ok(prepared), Ok((statement, _))) = (&result, &honest) {
            assert_eq!(prepared.statement, *statement, "the statements differ");
        }
        let kind = match witness {
            PrepareWitness::Finalised { .. } => Kind::PrepareFinalised,
            PrepareWitness::Sigil { .. } => match &result {
                Ok(Prepared {
                    statement:
                        PrepareStatement::Sigil {
                            form: Form::Within, ..
                        },
                    ..
                }) => Kind::PrepareWithin,
                _ => Kind::PrepareFirst,
            },
        };
        judged(
            kind,
            &result,
            honest,
            MOCK.prepare(&to_mock(&reblinded(account)), witness, seed),
            step::prepare(rules(), &reblinded(account), witness),
        );
        result.map(|p| prepared_to(&p))
    }

    fn verify_account(&self, proof: &AccountValidityProof<Self>) -> bool {
        MOCK.verify_account(&proof.with_relation::<Mock>(*proof.relation()))
    }

    fn verify_prepared(&self, prepared: &Prepared<Self>) -> bool {
        MOCK.verify_prepared(&prepared_to(prepared))
    }

    fn uniqueness_window(&self) -> u32 {
        B
    }
}

/// Every kind of `kinds` filled at least once on this test's thread.
fn filled(kinds: &[Kind]) {
    let filled = FILLED.with(|f| f.borrow().clone());
    for kind in kinds {
        assert!(filled.contains(kind), "{kind:?} never filled: {filled:?}");
    }
}

/// The transitions every history runs.
const COMMON: [Kind; 6] = [
    Kind::Genesis,
    Kind::ReceiveDeposit,
    Kind::Send,
    Kind::Exclude,
    Kind::Receive,
    Kind::Ratchet,
];

/// (a) The uncontested history fills every transition as glass-core
/// states it, the finalised Prepare after the Ratchet and the Receive of
/// the coin it re-delivers among them.
/// The Send that fills the pending tree's last position fills as Mock
/// accepts it, and the Send after it is refused by both.
#[test]
fn a_send_filling_the_pending_tree_fills_as_glass_core_states_it() {
    let capacity = 1 << (2 * glass_core::parameters::PENDING_DEPTH);
    assert_eq!(history::filled_pending(&Shadow, B), capacity);
    let sends = FILLED.with(|f| f.borrow().iter().filter(|k| **k == Kind::Send).count());
    assert_eq!(sends as u64, capacity / SEND_SLOTS as u64);
}

#[test]
fn an_uncontested_history_fills_as_glass_core_states_it() {
    let outcome = history::uncontested(&Shadow, B);
    let ([sigil, finalised], [to_bob, to_carol]) =
        (outcome.prepared.as_slice(), outcome.received.as_slice())
    else {
        panic!("two prepare proofs and two coins")
    };
    assert!(matches!(
        finalised.statement,
        PrepareStatement::Finalised(_)
    ));
    assert_eq!((&to_bob.prepared, &to_carol.prepared), (sigil, finalised));
    filled(&COMMON);
    filled(&[
        Kind::PrepareFirst,
        Kind::PrepareFinalised,
        Kind::ReceiveFinalised,
    ]);
}

/// (b) Spam in an earlier block: Disprove, Exclude past it, the same sigil
/// prepared again and received.
#[test]
fn spam_in_an_earlier_block_is_disproved_and_the_sigil_prepared_again() {
    history::spam_before(&Shadow, B);
    filled(&COMMON);
    filled(&[Kind::Disprove, Kind::PrepareFirst]);
}

/// (c) Spam ahead of the sigil in its own block: Disprove with `own`, the
/// `within` form, received and ratcheted.
#[test]
fn spam_ahead_in_its_own_block_is_disproved_into_the_within_form() {
    history::spam_within(&Shadow, B);
    filled(&COMMON);
    filled(&[Kind::Disprove, Kind::PrepareWithin]);
}
