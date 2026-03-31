use std::ops::{AddAssign, SubAssign};

use crate::{
    claim::note::Note,
    resource::{Resource, id::ID},
    state::account::AccountState,
};

#[derive(Debug, PartialEq, Default, Clone, Copy, PartialOrd)]
pub struct Value(pub u64);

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

impl Resource for Value {
    type Claim = Note;
    type State = AccountState;
    type Owner = ID;
}
