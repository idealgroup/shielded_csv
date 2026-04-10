//! A claim encapsulates a resource and expresses validity conditions for
//! spending the resource.
//!
//! It has a recipient and a serial number.
//! The recipient can only redeem each claim once.
//!
//! e.g. a note is a claim, its value is a resource
//!     - note nullifier: note ID
//!     - note validity proof
//! e.g. a tachygram is a claim, its account id is a resource
//!     - state nullifier: pubkey
//!     - state validity proof: signature using pubkey
//!

pub mod nonce;
pub mod note;
pub mod tachygram;

use crate::{resource::Resource, state::State};

pub trait Claim {
    type Resource: Resource;
    type State: State;
    type InclusionProof;
    type UniquenessProof;
    type UniquenessProofAux;
    type ValidityProof;
    type SerialNumber;
}
