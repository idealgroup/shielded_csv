//! The account transitions: each makes an account proof `A` over the claimed
//! output state (`docs/morps.md` §5). Each module holds
//! one transition's check, which [`Mock`] runs.

pub mod deposit;
pub mod disprove;
pub mod exclude;
pub mod genesis;
pub mod incoming_coin;
pub mod outgoing_coin;
pub mod ratchet;

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{
    account::AccountRecord,
    claim::sigil::AccountStateCommitment,
    relations::{AccountProver, Mock, RelationError, ensure},
};

/// [`Mock`]'s account proof: the stub of whichever transition last advanced
/// an account. Which transition ran is part of the proof, so a later relation
/// checking it can see the shape of what it is trusting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelationProof {
    Genesis,
    Mint,
    Send,
    Exclude,
    Ratchet,
    Receive,
    ReceiveDeposit,
    Disprove,
}

/// An account proof and its public statement: the one digest it exposes,
/// the commitment to the transition's complete output state, and the
/// consensus uniqueness window `B` the chain of proofs was checked under,
/// which a verifier checks against its own rather than reading `B` off the
/// proof. The state and its blind are the prover's private witnesses; a
/// successor opens the commitment with them ([`Account::verify`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct AccountValidityProof<P: AccountProver = Mock> {
    pub(crate) relation: P::AccountProof,
    /// Commitment to the complete output state of the transition.
    pub commitment: AccountStateCommitment,
    /// The consensus uniqueness window the proof chain was verified under.
    pub uniqueness_window: u32,
}

impl<P: AccountProver> AccountValidityProof<P> {
    /// The prover's proof of the statement: what
    /// [`AccountProver::verify_account`] decides.
    pub fn relation(&self) -> &P::AccountProof {
        &self.relation
    }

    /// The same statement carrying `relation`, another prover's proof: for
    /// a prover that wraps or converts another's proofs.
    pub fn with_relation<Q: AccountProver>(
        &self,
        relation: Q::AccountProof,
    ) -> AccountValidityProof<Q> {
        AccountValidityProof {
            relation,
            commitment: self.commitment,
            uniqueness_window: self.uniqueness_window,
        }
    }
}

/// The private state and opening that a relation uses with its account proof.
#[derive(Clone)]
pub struct Account<P: AccountProver = Mock> {
    pub state: AccountRecord,
    pub proof: AccountValidityProof<P>,
    pub(crate) blind: u128,
}

impl<P: AccountProver> fmt::Debug for Account<P> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Account")
            .field("state", &self.state)
            .field("proof", &self.proof)
            .finish_non_exhaustive()
    }
}

impl<P: AccountProver> Account<P> {
    /// Assemble the private witness and its proof, for example on wallet
    /// reload. [`Self::verify`] checks the two belong together.
    pub fn new(state: AccountRecord, blind: u128, proof: AccountValidityProof<P>) -> Self {
        Self {
            state,
            proof,
            blind,
        }
    }

    /// Assemble the output of a state transition a prover has just proved:
    /// `state` opened by `blind`, with the statement derived from `state`
    /// and `relation` as the prover's proof. Provers outside this crate
    /// build their [`AccountProver`] results with this.
    pub fn from_transition(
        state: AccountRecord,
        blind: u128,
        relation: P::AccountProof,
        uniqueness_window: u32,
    ) -> Self {
        let proof = AccountValidityProof {
            relation,
            commitment: state.commit(blind),
            uniqueness_window,
        };
        Self::new(state, blind, proof)
    }

    /// The opening of [`AccountValidityProof::commitment`]: a private
    /// witness the prover needs when this account is a relation's
    /// predecessor. Never log it.
    pub fn blind(&self) -> u128 {
        self.blind
    }

    /// Decide the proof with `prover` ([`AccountProver::verify_account`])
    /// and open its commitment with the state and blind: what every
    /// transition consuming this account checks of it.
    pub fn verify(&self, prover: &P) -> bool {
        prover.verify_account(&self.proof) && self.proof.commitment == self.state.commit(self.blind)
    }
}

/// Mint, the demo's unbacked issuance: `claimed` is `state` with a balance
/// no lower, within `MAX_MONEY`, the mode none, and nothing else changed. No
/// spec relation; a real prover refuses it.
pub(crate) fn check_mint(
    state: &Account,
    claimed: &AccountRecord,
    prover: &Mock,
) -> Result<(), RelationError> {
    ensure(
        state.verify(prover),
        "account validity proof does not verify",
    )?;
    ensure(
        claimed.balance >= state.state.balance && claimed.balance.in_range(),
        "minted balance out of range",
    )?;
    let mut expected = state.state.clone();
    expected.balance = claimed.balance;
    expected.mode = crate::account::Mode::None;
    ensure(
        *claimed == expected,
        "claimed state changes a field other than the balance",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::value::Value;
    use crate::testing::{MOCK, SEED, genesis_account};

    /// A mint credits the balance and nothing else; an account proof is
    /// opened by its own state and blind only.
    #[test]
    fn a_mint_moves_the_balance_alone() {
        let account = genesis_account();
        let mut claimed = account.state.clone();
        claimed.mint(Value(10)).unwrap();
        let minted = MOCK
            .mint(account.clone(), claimed.clone(), account.blind, SEED)
            .unwrap();
        assert!(minted.verify(&MOCK));
        assert_eq!(minted.state, claimed);

        let mut lowered = minted.clone();
        lowered.state.balance = Value(0);
        assert!(!lowered.verify(&MOCK));
        let mut reblinded = minted.clone();
        reblinded.blind += 1;
        assert!(!reblinded.verify(&MOCK));
        let mut window = minted.clone();
        window.proof.uniqueness_window += 1;
        assert!(!window.verify(&MOCK));

        let refused = |state: Account, claimed: AccountRecord| {
            let blind = state.blind;
            MOCK.mint(state, claimed, blind, SEED)
                .map(|_| ())
                .unwrap_err()
        };
        assert_eq!(
            refused(lowered, claimed.clone()),
            RelationError::Violated("account validity proof does not verify")
        );
        let mut less = claimed.clone();
        less.balance = Value(0);
        assert_eq!(
            refused(minted.clone(), less),
            RelationError::Violated("minted balance out of range")
        );
        let mut over = claimed.clone();
        over.balance = Value(crate::parameters::MAX_MONEY + 1);
        assert_eq!(
            refused(minted.clone(), over),
            RelationError::Violated("minted balance out of range")
        );
        let mut moved = claimed;
        moved.next_slot = [1; 32];
        assert_eq!(
            refused(minted, moved),
            RelationError::Violated("claimed state changes a field other than the balance")
        );
    }
}
