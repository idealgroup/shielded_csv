//! Relation checkers. Each takes the witnesses a prover would present — the
//! claimed output state included — and constrains them against each other,
//! returning the first violated constraint as a [`RelationError`].
//!
//! The recursive proofs are the one stub; every other check here — Merkle
//! and MMR openings, hash derivations — is real. No relation verifies a
//! signature, reads a receipt or attestation, or takes a vRPC response:
//! those checks are its callers' (`docs/relations.md`).
//!
//! This is the proof system's seam: [`AccountProver`], one method per
//! relation where a proof is made and one per statement where one is
//! decided. [`Mock`] implements it by checking each relation in the clear;
//! a real prover and decider implement the trait instead.

pub mod coin;

pub mod exclusion;

mod mock;

pub use mock::Mock;

pub mod prepare_sigil;

pub mod publication;

pub mod state_transition;

use std::fmt;

use serde::{Serialize, de::DeserializeOwned};

use crate::{
    account::AccountState,
    claim::{coin::Coin, sigil::Sigil},
    hash::Digest,
    ledger::{
        RangeNonInclusion, SigilInclusion, StateRoot, mmr::MmrConsistencyProof,
        smt::CompiledNonInclusionProof,
    },
};

use self::{
    coin::{CoinProof, CoinWitness},
    prepare_sigil::PreparedSigil,
    state_transition::{Account, AccountValidityProof},
};

/// The proof system for the account relations (`docs/relations.md`): one
/// prove method per spec relation, each taking its witnesses and returning
/// its output statement, and one decide method per statement. A prover holds
/// its own public parameters — the consensus window `B` for [`Mock`] — so no
/// method takes them. The associated types are the proofs the statements
/// carry; a relation that consumes a predecessor statement decides it with
/// the same prover. A refused witness is the first violated constraint.
///
/// A prover computes no state. The next account state is its caller's to
/// compute (the [`AccountState`] methods) and to pass in as the claimed
/// state; a state transition returns that same state, unchanged, with the
/// proof of it. The prover's own bounds let the generic statements and the
/// wallet derive theirs.
pub trait AccountProver: Sized + Clone + fmt::Debug + PartialEq + Eq {
    /// The proof an [`AccountValidityProof`] carries.
    type AccountProof: Clone + fmt::Debug + Eq + Serialize + DeserializeOwned;
    /// The proof a [`PreparedSigil`] carries.
    type SigilProof: Clone + fmt::Debug + Eq + Serialize + DeserializeOwned;
    /// The proof a [`CoinProof`] carries.
    type CoinProof: Clone + fmt::Debug + Eq + Serialize + DeserializeOwned;

    /// Genesis ([`state_transition::genesis`]).
    fn genesis(
        &self,
        salt: Digest,
        state: AccountState,
        blind: u128,
    ) -> Result<Account<Self>, RelationError>;
    /// Update ledgerState ([`state_transition::update_ledger_state`]).
    fn update_ledger(
        &self,
        prior: Account<Self>,
        claimed: AccountState,
        consistency: impl Into<MmrConsistencyProof>,
    ) -> Result<Account<Self>, RelationError>;
    /// Update the outgoing coin accumulator
    /// ([`state_transition::outgoing_coin`]).
    fn send(
        &self,
        state: Account<Self>,
        claimed: AccountState,
        coin: Coin,
    ) -> Result<Account<Self>, RelationError>;
    /// Update the incoming coin accumulator
    /// ([`state_transition::incoming_coin`]).
    #[allow(clippy::too_many_arguments)]
    fn receive(
        &self,
        state: Account<Self>,
        claimed: AccountState,
        coin_proof: CoinProof<Self>,
        blind: Digest,
        absence: CompiledNonInclusionProof,
        ledger_consistency: impl Into<MmrConsistencyProof>,
    ) -> Result<Account<Self>, RelationError>;
    /// Ratchet ([`state_transition::ratchet`]).
    #[allow(clippy::too_many_arguments)]
    fn ratchet(
        &self,
        finalised: Account<Self>,
        ratcheted: AccountState,
        blind: u128,
        prepared: &PreparedSigil<Self>,
        publication: &SigilInclusion,
        sigil_chain: impl Into<MmrConsistencyProof>,
        ledger_consistency: impl Into<MmrConsistencyProof>,
    ) -> Result<Account<Self>, RelationError>;
    /// PrepareSigil ([`prepare_sigil`]).
    fn prepare_sigil(
        &self,
        account: &Account<Self>,
        blind: u128,
        sigil: Sigil,
        end: StateRoot,
        range: &RangeNonInclusion,
        ledger_consistency: &MmrConsistencyProof,
    ) -> Result<PreparedSigil<Self>, RelationError>;
    /// The account coin case ([`coin`]).
    fn coin_proof(&self, witness: CoinWitness<Self>) -> Result<CoinProof<Self>, RelationError>;

    /// Decide an account proof's statement. [`Account::verify`] adds the
    /// checks of the state against it.
    fn verify_account(&self, proof: &AccountValidityProof<Self>) -> bool;
    /// Decide a prepared sigil.
    fn verify_prepared(&self, prepared: &PreparedSigil<Self>) -> bool;
    /// Decide a coin proof. Whether its anchor is real is the receiver's
    /// check, out of circuit.
    fn verify_coin(&self, proof: &CoinProof<Self>) -> bool;
}

/// A relation's constraint does not hold for the witnesses it was given,
/// named by its message.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RelationError {
    Violated(&'static str),
}

impl fmt::Display for RelationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Violated(message) => f.write_str(message),
        }
    }
}

// The message alone, so an unwrapped error panics with the constraint it
// names.
impl fmt::Debug for RelationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for RelationError {}

/// `Ok` if `holds`, else the constraint `message` names as violated.
fn ensure(holds: bool, message: &'static str) -> Result<(), RelationError> {
    if holds {
        Ok(())
    } else {
        Err(RelationError::Violated(message))
    }
}
