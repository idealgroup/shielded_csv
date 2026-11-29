//! A claim encapsulates a resource and expresses validity conditions for
//! spending the resource.
//!
//! It has a recipient and a serial number.
//! The recipient can only redeem each claim once.
//!
//! e.g. a note is a claim, its value is a resource
//!     - note nullifier: note ID
//!     - note validity proof
//! e.g. a sigil is a claim, its account id is a resource
//!     - state nullifier: pubkey
//!     - state validity proof: signature using pubkey
//!

pub mod coin;
pub mod deposit;
pub mod sigil;
pub mod withdrawal;

use crate::{resource::Resource, state::State};

pub trait Claim {
    /// The resource over which this claim is being made
    type Resource: Resource;

    /// The state in which this claim is recorded. The claim must be unique
    /// within the state.
    type State: State;

    type InclusionProof;
    type UniquenessProof;
    type UniquenessProofAux;
    type ValidityProof;
    type SerialNumber;
}
