use std::ops::{AddAssign, SubAssign};

use serde::{Deserialize, Serialize};

use crate::{
    account::AccountState,
    claim::coin::Coin,
    resource::{Resource, id::ID},
};

#[derive(Debug, PartialEq, Eq, Default, Clone, Copy, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Value(pub u64);

impl Value {
    /// Add `rhs`, returning `None` on overflow (a coin can never mint value out
    /// of an overflow).
    pub fn checked_add(self, rhs: Value) -> Option<Value> {
        self.0.checked_add(rhs.0).map(Value)
    }

    /// Subtract `rhs`, returning `None` if the balance is too small — the guard
    /// that prevents spending more than you hold.
    pub fn checked_sub(self, rhs: Value) -> Option<Value> {
        self.0.checked_sub(rhs.0).map(Value)
    }
}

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
    type Claim = Coin;
    type State = AccountState;
    type Owner = ID;
}
