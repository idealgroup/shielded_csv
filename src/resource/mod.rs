//! A resource must be conserved relative to a state:
//! - value: account.balance, note.value
//! - identity: account.id, persistent id across account states,
//!             can only have one per ledger
//!

pub mod id;
pub mod value;

use crate::{claim::Claim, state::State};

pub trait Resource {
    type Claim: Claim;
    type State: State;
    type Owner;
}
