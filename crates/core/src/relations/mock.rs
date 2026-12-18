//! The mock prover: every relation checked in the clear, each proof a stub
//! marker (`docs/relations.md`, Proof boundary). Each relation's constraints
//! are documented in its module.

use crate::{
    account::AccountRecord,
    claim::coin::Coin,
    hash::Digest,
    ledger::accumulator::ReceivedAbsence,
    parameters::SEND_SLOTS,
    relations::{
        AccountProver, Chain, RelationError,
        coin::SentCoin,
        landing::Landing,
        prepare::{self, PrepareProof, PrepareWitness, Prepared},
        state_transition::{
            self, Account, AccountValidityProof, RelationProof, deposit, deposit::DepositCoin,
            disprove, disprove::Disproof, exclude, exclude::Exclusion, genesis, incoming_coin,
            outgoing_coin, ratchet,
        },
    },
};

/// The test prover and decider: it checks each relation's witnesses and
/// returns its statement with a stub proof, which it decides by the
/// statement's window alone (and a prepare proof by the digest it holds).
/// It holds the consensus uniqueness window `B`, the one public input the
/// relations take, and ignores every seed. Outside tests this type is
/// uninhabited. Its associated proof types still describe serialized data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mock {
    pub uniqueness_window: u32,
    #[cfg(not(any(test, feature = "testing")))]
    _test_only: std::convert::Infallible,
}

impl Mock {
    /// `claimed`, opened by `blind`, with the stub of `relation`.
    fn output(&self, claimed: AccountRecord, blind: u128, relation: RelationProof) -> Account {
        Account::from_transition(claimed, blind, relation, self.uniqueness_window)
    }
}

impl AccountProver for Mock {
    type AccountProof = RelationProof;
    type PrepareProof = PrepareProof;

    fn genesis(
        &self,
        state: AccountRecord,
        blind: u128,
        _seed: [u8; 32],
    ) -> Result<Account, RelationError> {
        genesis::check(&state, self)?;
        Ok(self.output(state, blind, RelationProof::Genesis))
    }

    fn mint(
        &self,
        state: Account,
        claimed: AccountRecord,
        next_blind: u128,
        _seed: [u8; 32],
    ) -> Result<Account, RelationError> {
        state_transition::check_mint(&state, &claimed, self)?;
        Ok(self.output(claimed, next_blind, RelationProof::Mint))
    }

    fn send(
        &self,
        state: Account,
        claimed: AccountRecord,
        coins: &[Coin; SEND_SLOTS],
        next_blind: u128,
        _seed: [u8; 32],
    ) -> Result<Account, RelationError> {
        outgoing_coin::check(&state, &claimed, coins, self)?;
        Ok(self.output(claimed, next_blind, RelationProof::Send))
    }

    fn exclude(
        &self,
        state: Account,
        claimed: AccountRecord,
        step: &Exclusion,
        _seed: [u8; 32],
    ) -> Result<Account, RelationError> {
        exclude::check(&state, &claimed, step, self)?;
        Ok(self.output(claimed, state.blind, RelationProof::Exclude))
    }

    fn disprove(
        &self,
        state: Account,
        claimed: AccountRecord,
        step: &Disproof,
        _seed: [u8; 32],
    ) -> Result<Account, RelationError> {
        disprove::check(&state, &claimed, step, self)?;
        Ok(self.output(claimed, state.blind, RelationProof::Disprove))
    }

    fn ratchet(
        &self,
        prepared: &Prepared,
        finalised: AccountRecord,
        blind: u128,
        ratcheted: AccountRecord,
        landing: &Landing,
        next_blind: u128,
        _seed: [u8; 32],
    ) -> Result<Account, RelationError> {
        ratchet::check(prepared, &finalised, blind, &ratcheted, landing, self)?;
        Ok(self.output(ratcheted, next_blind, RelationProof::Ratchet))
    }

    fn receive(
        &self,
        state: Account,
        claimed: AccountRecord,
        coin: &SentCoin,
        blind: Digest,
        absence: &ReceivedAbsence,
        chain: &Chain,
        next_blind: u128,
        _seed: [u8; 32],
    ) -> Result<Account, RelationError> {
        incoming_coin::check(&state, &claimed, coin, &blind, absence, chain, self)?;
        Ok(self.output(claimed, next_blind, RelationProof::Receive))
    }

    fn receive_deposit(
        &self,
        state: Account,
        claimed: AccountRecord,
        deposit: &DepositCoin,
        blind: Digest,
        absence: &ReceivedAbsence,
        chain: &Chain,
        next_blind: u128,
        _seed: [u8; 32],
    ) -> Result<Account, RelationError> {
        deposit::check(&state, &claimed, deposit, &blind, absence, chain, self)?;
        Ok(self.output(claimed, next_blind, RelationProof::ReceiveDeposit))
    }

    fn prepare(
        &self,
        account: &Account,
        witness: &PrepareWitness,
        _seed: [u8; 32],
    ) -> Result<Prepared, RelationError> {
        let statement = prepare::check(account, witness, self)?;
        Ok(Prepared {
            statement,
            uniqueness_window: self.uniqueness_window,
            proof: PrepareProof(statement.digest()),
        })
    }

    fn uniqueness_window(&self) -> u32 {
        self.uniqueness_window
    }

    /// The statement's window is this one, and positive.
    fn verify_account(&self, proof: &AccountValidityProof) -> bool {
        proof.uniqueness_window == self.uniqueness_window && self.uniqueness_window != 0
    }

    /// The statement's window is this one, and positive, and the stub holds
    /// the statement's digest.
    fn verify_prepared(&self, prepared: &Prepared) -> bool {
        prepared.uniqueness_window == self.uniqueness_window
            && self.uniqueness_window != 0
            && prepared.proof.0 == prepared.statement.digest()
    }
}
