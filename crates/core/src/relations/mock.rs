//! The mock prover: every relation checked in the clear, each proof a stub
//! marker (`docs/relations.md`, Proof boundary). Each relation's constraints
//! are documented in its module.

use crate::{
    account::AccountState,
    claim::{
        coin::{Coin, CoinAccumulatorRoot, coin_identifier},
        sigil::Sigil,
    },
    hash::Digest,
    ledger::{
        RangeNonInclusion, SigilInclusion, StateRoot,
        mmr::{MmrAccumulator, MmrConsistencyProof},
        smt::{CompiledNonInclusionProof, SmtAccumulator, key_of},
    },
    relations::{
        AccountProver, RelationError,
        coin::{CoinProof, CoinRelationProof, CoinWitness},
        ensure,
        exclusion::check_exclusion,
        prepare_sigil::{PrepareSigilProof, PreparedSigil, verify_sigil},
        state_transition::{
            Account, AccountValidityProof, RelationProof, check_advance,
            genesis::GenesisProof,
            incoming_coin::{IncomingCoinProof, check_coin_anchor},
            outgoing_coin::OutgoingCoinProof,
            ratchet::RatchetProof,
            update_ledger_state::{UpdateLedgerStateProof, check_ledger_state_advance},
        },
    },
    resource::{
        id::{Address, identity},
        value::Value,
    },
};

/// The mock prover and decider: it checks each relation's witnesses and
/// returns its statement with a stub proof, which it decides by the
/// statement's window alone. It holds the consensus uniqueness window `B`,
/// the one public input the relations take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mock {
    pub uniqueness_window: u32,
}

impl AccountProver for Mock {
    type AccountProof = RelationProof;
    type SigilProof = PrepareSigilProof;
    type CoinProof = CoinRelationProof;

    fn genesis(
        &self,
        salt: Digest,
        state: AccountState,
        blind: u128,
    ) -> Result<Account, RelationError> {
        ensure(
            self.uniqueness_window != 0,
            "consensus uniqueness window is zero",
        )?;
        ensure(
            state.anchor == state.ledger_state,
            "σ.anchor is not σ.ledgerState",
        )?;
        ensure(
            state.identity == identity(&state.anchor.digest(), &state.pubkey, &salt),
            "σ.identity does not bind σ.anchor and σ.pubkey",
        )?;
        ensure(state.balance == Value::default(), "genesis balance != 0")?;
        ensure(
            state.received == CoinAccumulatorRoot::empty(),
            "genesis account has received coins",
        )?;
        ensure(state.sent_count() == 0, "genesis account has sent coins")?;
        ensure(
            state.finalised_index == 0,
            "genesis account has finalised coins",
        )?;

        Ok(Account::from_transition(
            state,
            blind,
            RelationProof::Genesis(GenesisProof),
            self.uniqueness_window,
        ))
    }

    fn update_ledger(
        &self,
        prior: Account,
        claimed: AccountState,
        consistency: impl Into<MmrConsistencyProof>,
    ) -> Result<Account, RelationError> {
        ensure(
            prior.verify(self),
            "prior account validity proof does not verify",
        )?;
        let advanced = check_ledger_state_advance(
            prior.state.ledger_state,
            claimed.ledger_state,
            &consistency.into(),
        )?;

        let mut expected = prior.state;
        expected.update_ledger_state(advanced);
        ensure(
            claimed == expected,
            "claimed state changes a field other than ledgerState",
        )?;

        Ok(Account::from_transition(
            claimed,
            prior.blind,
            RelationProof::UpdateLedgerState(UpdateLedgerStateProof),
            self.uniqueness_window,
        ))
    }

    fn send(
        &self,
        state: Account,
        claimed: AccountState,
        coin: Coin,
    ) -> Result<Account, RelationError> {
        ensure(state.verify(self), "account validity proof does not verify")?;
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

        Ok(Account::from_transition(
            claimed,
            state.blind,
            RelationProof::OutgoingCoin(OutgoingCoinProof),
            self.uniqueness_window,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn receive(
        &self,
        state: Account,
        claimed: AccountState,
        coin_proof: CoinProof,
        blind: Digest,
        absence: CompiledNonInclusionProof,
        ledger_consistency: impl Into<MmrConsistencyProof>,
    ) -> Result<Account, RelationError> {
        ensure(state.verify(self), "account validity proof does not verify")?;
        ensure(self.verify_coin(&coin_proof), "coin proof does not verify")?;
        let coin = coin_proof.credited();

        ensure(
            coin.recipient == Address::open(&state.state.identity, &blind),
            "coin is not addressed to this account",
        )?;
        ensure(
            SmtAccumulator::verify_compiled_non_inclusion(
                &state.state.received_root().digest(),
                &key_of(&coin.identifier),
                &absence,
            ),
            "coin is not proven unreceived",
        )?;

        let mut expected = state.state;
        expected.update_ledger_state(check_coin_anchor(
            expected.ledger_state,
            coin.anchor,
            &ledger_consistency.into(),
        )?);
        // The same proof that showed the identifier absent yields the root with
        // the coin's leaf inserted: the one way the received root moves.
        expected.received = CoinAccumulatorRoot(
            SmtAccumulator::root_after_insert(
                &expected.received.digest(),
                &key_of(&coin.identifier),
                &coin.received_leaf(),
                &absence,
            )
            .expect("verified above"),
        );
        ensure(coin.amount.in_range(), "coin value out of range")?;
        expected.balance = expected
            .balance
            .checked_add(coin.amount)
            .ok_or(RelationError::Violated("balance out of range"))?;
        ensure(
            claimed == expected,
            "claimed state does not match the incoming-coin update",
        )?;

        Ok(Account::from_transition(
            claimed,
            state.blind,
            RelationProof::IncomingCoin(IncomingCoinProof),
            self.uniqueness_window,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn ratchet(
        &self,
        finalised: Account,
        ratcheted: AccountState,
        blind: u128,
        prepared: &PreparedSigil,
        publication: &SigilInclusion,
        sigil_chain: impl Into<MmrConsistencyProof>,
        ledger_consistency: impl Into<MmrConsistencyProof>,
    ) -> Result<Account, RelationError> {
        ensure(
            finalised.verify(self),
            "finalised account validity proof does not verify",
        )?;

        check_advance(
            &finalised.state,
            &ratcheted,
            prepared,
            publication,
            blind,
            &sigil_chain.into(),
            &ledger_consistency.into(),
            self,
        )?;
        Ok(Account::from_transition(
            ratcheted,
            finalised.blind,
            RelationProof::Ratchet(RatchetProof),
            self.uniqueness_window,
        ))
    }

    fn prepare_sigil(
        &self,
        account: &Account,
        blind: u128,
        sigil: Sigil,
        end: StateRoot,
        range: &RangeNonInclusion,
        ledger_consistency: &MmrConsistencyProof,
    ) -> Result<PreparedSigil, RelationError> {
        ensure(
            account.verify(self),
            "account validity proof does not verify",
        )?;
        let state = &account.state;
        // Established first, so the evidence below is about this state's own key
        // rather than whatever key the sigil happens to name.
        ensure(
            sigil.pubkey == state.pubkey,
            "sigil does not nullify this state",
        )?;
        ensure(
            sigil.msg == state.commit(blind),
            "sigil's commitment does not open to the finalised state",
        )?;
        ensure(
            sigil.anchor == end.digest(),
            "sigil anchor is not the exclusion endpoint",
        )?;
        let end_ordinal = check_exclusion(
            state.pubkey,
            state.anchor,
            end,
            range,
            self.uniqueness_window,
        )?;
        ensure(
            MmrAccumulator::verify_consistency(
                &end.digest(),
                &state.ledger_state.digest(),
                ledger_consistency,
            ),
            "exclusion root does not extend the account's ledger state",
        )?;
        Ok(PreparedSigil {
            sigil,
            end,
            end_ordinal,
            sent_root: state.sent_root(),
            sent_count: state.sent_count(),
            uniqueness_window: self.uniqueness_window,
            proof: PrepareSigilProof,
        })
    }

    fn coin_proof(&self, witness: CoinWitness) -> Result<CoinProof, RelationError> {
        let CoinWitness {
            prepared,
            publication,
            published_at,
            chain,
            coin,
            index,
            opening,
        } = witness;
        verify_sigil(&prepared, &publication, &published_at, &chain, self)?;
        let proof = CoinProof {
            coin,
            index,
            opening,
            sent_root: prepared.sent_root,
            sent_count: prepared.sent_count,
            anchor: published_at,
            uniqueness_window: self.uniqueness_window,
            proof: CoinRelationProof,
        };
        ensure(
            proof.opens(),
            "coin does not open below the prepared sigil's sent count",
        )?;
        Ok(proof)
    }

    /// The statement's window is this one, and the stub of the relation that
    /// made it holds: a statement for another window, or a zero window, is
    /// rejected.
    fn verify_account(&self, proof: &AccountValidityProof) -> bool {
        proof.uniqueness_window == self.uniqueness_window
            && proof
                .relation
                .verify(proof.commitment, proof.ledger_state, self.uniqueness_window)
    }

    /// The public anchor/endpoint equality, the statement's window against
    /// this one, and the stub. [`verify_sigil`] makes this check first, so
    /// every relation taking a prepared predecessor runs it.
    fn verify_prepared(&self, prepared: &PreparedSigil) -> bool {
        prepared.uniqueness_window == self.uniqueness_window
            && prepared.sigil.anchor == prepared.end.digest()
            && prepared.proof.verify(prepared, self.uniqueness_window)
    }

    /// The spec's "recursively verify incoming coin proof π_c": the stub
    /// holds, the statement's window is this one, and the coin's leaf opens
    /// at `index` against the sent root below the count the statement
    /// carries ([`MmrAccumulator::verify_inclusion_at`]). All hash-only, so a
    /// relation can make them.
    fn verify_coin(&self, proof: &CoinProof) -> bool {
        proof.uniqueness_window == self.uniqueness_window
            && proof.proof.verify(self.uniqueness_window)
            && proof.opens()
    }
}
