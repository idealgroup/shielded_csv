//! A resource must be conserved relative to a state:
//! - value: account.balance, note.value
//! - identity: account.id, persistent id across account states,
//!             can only have one per ledger

use crate::{claim::Claim, state::State};

pub trait Resource {
    type Claim: Claim;
    type Owner;
    type State: State;

    fn create_claim(&self, state: &Self::State, recipient: &Self::Owner) -> Self::Claim;
}
