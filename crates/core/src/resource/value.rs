use std::ops::{AddAssign, SubAssign};

use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Eq, Default, Clone, Copy, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Value(pub u64);

impl Value {
    /// Add `rhs`, returning `None` if the sum wraps or exceeds
    /// [`MAX_MONEY`](crate::parameters::MAX_MONEY): a coin can never mint
    /// value out of an overflow, and no balance exceeds the supply bound.
    pub fn checked_add(self, rhs: Value) -> Option<Value> {
        self.0.checked_add(rhs.0).map(Value).filter(Value::in_range)
    }

    /// Whether the amount is within `[0, MAX_MONEY]`.
    pub fn in_range(&self) -> bool {
        self.0 <= crate::parameters::MAX_MONEY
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
