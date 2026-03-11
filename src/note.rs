use std::ops::{AddAssign, SubAssign};

use crate::{
    account::{Account, ID},
    claim::Claim,
    ledger,
    resource::Resource,
};

#[derive(Debug, PartialEq, Default, Clone, Copy, PartialOrd)]
pub struct Value(u64);

impl From<u64> for Value {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl AddAssign for Value {
    fn add_assign(&mut self, rhs: Self) {
        self.0 += rhs.0;
    }
}

impl SubAssign for Value {
    fn sub_assign(&mut self, rhs: Self) {
        self.0 -= rhs.0;
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct SerialNumber(u128);

impl Resource for Value {
    type Claim = Note;
    type Owner = ID;
    type State = Account;

    fn create_claim(&self, state: &Self::State, recipient: &Self::Owner) -> Self::Claim {
        let note = Note {
            owner: *recipient,
            value: *self,
            // FIXME random SerialNumber
            serial_number: SerialNumber(0),
            // FIXME is this right?
            ledger_state: state.ledger_state(),
        };

        note
    }
}

#[derive(Debug, PartialEq)]
pub struct NonInclusionProof;

#[derive(Debug, PartialEq)]
pub struct ValidityProof;

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct Note {
    owner: ID,
    value: Value,
    serial_number: SerialNumber,
    ledger_state: ledger::Accumulator,
}

impl Claim for Note {
    type State = Account;
    type UniquenessProof = NonInclusionProof;
    type ValidityProof = ValidityProof;
    type SerialNumber = SerialNumber;
}

impl Note {
    pub fn owner(&self) -> ID {
        self.owner
    }
}
