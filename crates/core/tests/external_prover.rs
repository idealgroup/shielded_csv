//! A prover outside `glass-core` can implement [`AccountProver`] with the
//! crate's public API alone: this one wraps [`Mock`] in a newtype, converting
//! each statement to and from Mock's with the public constructors and
//! accessors a real prover would use.

use glass_core::{
    account::AccountRecord,
    claim::{coin::Coin, sigil::Sigil},
    hash::Digest,
    ledger::{
        RangeNonInclusion, SigilInclusion, StateRoot, mmr::MmrConsistencyProof,
        smt::CompiledNonInclusionProof,
    },
    parameters::NetworkId,
    relations::{
        AccountProver, Mock, RelationError,
        coin::{CoinProof, CoinWitness},
        prepare_sigil::PreparedSigil,
        state_transition::{Account, AccountValidityProof},
    },
    resource::id::{ID, IDSeed},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Wrapped(Mock);

type MockAccountProof = <Mock as AccountProver>::AccountProof;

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

fn sigil_to<From: AccountProver, To: AccountProver>(
    prepared: &PreparedSigil<From>,
    proof: To::SigilProof,
) -> PreparedSigil<To> {
    PreparedSigil {
        sigil: prepared.sigil,
        end: prepared.end,
        end_ordinal: prepared.end_ordinal,
        sent_root: prepared.sent_root,
        sent_count: prepared.sent_count,
        uniqueness_window: prepared.uniqueness_window,
        proof,
    }
}

fn coin_to<From: AccountProver, To: AccountProver>(
    coin: &CoinProof<From>,
    proof: To::CoinProof,
) -> CoinProof<To> {
    CoinProof {
        coin: coin.coin,
        index: coin.index,
        opening: coin.opening.clone(),
        sent_root: coin.sent_root,
        sent_count: coin.sent_count,
        anchor: coin.anchor,
        uniqueness_window: coin.uniqueness_window,
        proof,
    }
}

impl AccountProver for Wrapped {
    type AccountProof = MockAccountProof;
    type SigilProof = <Mock as AccountProver>::SigilProof;
    type CoinProof = <Mock as AccountProver>::CoinProof;

    fn genesis(
        &self,
        salt: Digest,
        state: AccountRecord,
        blind: u128,
    ) -> Result<Account<Self>, RelationError> {
        self.0.genesis(salt, state, blind).map(from_mock)
    }

    fn update_ledger(
        &self,
        prior: Account<Self>,
        claimed: AccountRecord,
        consistency: impl Into<MmrConsistencyProof>,
    ) -> Result<Account<Self>, RelationError> {
        self.0
            .update_ledger(to_mock(&prior), claimed, consistency)
            .map(from_mock)
    }

    fn send(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        coin: Coin,
    ) -> Result<Account<Self>, RelationError> {
        self.0.send(to_mock(&state), claimed, coin).map(from_mock)
    }

    fn receive(
        &self,
        state: Account<Self>,
        claimed: AccountRecord,
        coin_proof: CoinProof<Self>,
        blind: Digest,
        absence: CompiledNonInclusionProof,
        ledger_consistency: impl Into<MmrConsistencyProof>,
    ) -> Result<Account<Self>, RelationError> {
        let coin_proof = coin_to::<Self, Mock>(&coin_proof, coin_proof.proof);
        self.0
            .receive(
                to_mock(&state),
                claimed,
                coin_proof,
                blind,
                absence,
                ledger_consistency,
            )
            .map(from_mock)
    }

    fn ratchet(
        &self,
        finalised: Account<Self>,
        ratcheted: AccountRecord,
        blind: u128,
        prepared: &PreparedSigil<Self>,
        publication: &SigilInclusion,
        sigil_chain: impl Into<MmrConsistencyProof>,
        ledger_consistency: impl Into<MmrConsistencyProof>,
    ) -> Result<Account<Self>, RelationError> {
        self.0
            .ratchet(
                to_mock(&finalised),
                ratcheted,
                blind,
                &sigil_to::<Self, Mock>(prepared, prepared.proof),
                publication,
                sigil_chain,
                ledger_consistency,
            )
            .map(from_mock)
    }

    fn prepare_sigil(
        &self,
        account: &Account<Self>,
        blind: u128,
        sigil: Sigil,
        end: StateRoot,
        range: &RangeNonInclusion,
        ledger_consistency: &MmrConsistencyProof,
    ) -> Result<PreparedSigil<Self>, RelationError> {
        self.0
            .prepare_sigil(
                &to_mock(account),
                blind,
                sigil,
                end,
                range,
                ledger_consistency,
            )
            .map(|prepared| sigil_to::<Mock, Self>(&prepared, prepared.proof))
    }

    fn coin_proof(&self, witness: CoinWitness<Self>) -> Result<CoinProof<Self>, RelationError> {
        let witness = CoinWitness {
            prepared: sigil_to::<Self, Mock>(&witness.prepared, witness.prepared.proof),
            publication: witness.publication,
            published_at: witness.published_at,
            chain: witness.chain,
            coin: witness.coin,
            index: witness.index,
            opening: witness.opening,
        };
        self.0
            .coin_proof(witness)
            .map(|proof| coin_to::<Mock, Self>(&proof, proof.proof))
    }

    fn verify_account(&self, proof: &AccountValidityProof<Self>) -> bool {
        self.0
            .verify_account(&proof.with_relation::<Mock>(*proof.relation()))
    }

    fn verify_prepared(&self, prepared: &PreparedSigil<Self>) -> bool {
        self.0
            .verify_prepared(&sigil_to::<Self, Mock>(prepared, prepared.proof))
    }

    fn verify_coin(&self, proof: &CoinProof<Self>) -> bool {
        self.0
            .verify_coin(&coin_to::<Self, Mock>(proof, proof.proof))
    }
}

#[test]
fn a_newtype_prover_proves_and_decides_a_genesis_account() {
    let window = glass_core::parameters::UNIQUENESS_WINDOW;
    let prover = Wrapped(Mock {
        uniqueness_window: window,
    });
    let seed = IDSeed([3u8; 32]);
    let ledger_state = StateRoot::genesis_of(&NetworkId(Digest::default()));
    let id = ID {
        randomness: seed,
        ledger_accumulator: ledger_state.digest(),
    };
    let state = AccountRecord::genesis(
        id.identity(),
        id.genesis_privkey().derive_pubkey(),
        id.ephemeral_privkey(1).derive_pubkey(),
        ledger_state,
    );

    let account = prover.genesis(seed.salt(), state, 12).unwrap();
    assert!(account.verify(&prover));
    assert_eq!(account.blind(), 12);
    assert_eq!(account.proof.anchor(), account.state.anchor);
    assert_eq!(account.proof.sent_root(), account.state.sent_root());
    assert_eq!(
        account.proof.finalised_index(),
        account.state.finalised_index
    );

    let other_window = Wrapped(Mock {
        uniqueness_window: window + 1,
    });
    assert!(!account.verify(&other_window));
}
