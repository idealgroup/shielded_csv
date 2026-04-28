use rand::{RngExt, rngs::StdRng};

use crate::{
    claim::{Claim, note},
    resource::{id::ID, value::Value},
    state::{
        account::{self, AccountState},
        ledger,
    },
};

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct SerialNumber(u128);

impl SerialNumber {
    pub fn random(rng: &mut StdRng) -> Self {
        Self(rng.random())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct InclusionProof(pub u128);

impl InclusionProof {
    pub fn verify(&self) -> bool {
        // TODO
        true
    }
}

#[derive(Debug, Clone, Copy)]
pub enum NonInclusionProof {
    Dummy,
    Proof(u128),
}

impl NonInclusionProof {
    pub fn verify(&self) -> bool {
        // TODO
        true
    }
}

#[derive(Debug, Clone)]
pub enum ValidityProof {
    /// Proof that note was minted on the ledger (?) and has not been received
    /// before by this account
    Mint(note::NonInclusionProof),
    /// Proof that note was from `outgoing_notes` of a valid account and has
    /// not been received before by this account
    Receive(
        account::StateTransitionProof,
        note::InclusionProof,
        note::NonInclusionProof,
    ),
    /// Dummy proof for spending a note that belongs to this account
    Spend,
}

impl ValidityProof {
    pub fn verify(&self) -> bool {
        // TODO
        true
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Note {
    pub owner: ID,
    pub value: Value,
    pub serial_number: SerialNumber,
    pub ledger_state: Option<ledger::Accumulator>,
}

impl Claim for Note {
    type Resource = Value;
    type State = AccountState;

    type UniquenessProof = NonInclusionProof;
    type UniquenessProofAux = ();

    type ValidityProof = ValidityProof;
    type SerialNumber = SerialNumber;

    type InclusionProof = InclusionProof;
}

impl Note {
    pub fn owner(&self) -> ID {
        self.owner
    }
}
