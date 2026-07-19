//! The ledger's validators maintain the newest tachygrams in a window and
//! guarantee uniqueness of account state commitments within this window.
//!
//! For notes:
//! - resource: value
//!     - claim: Note
//!         - validityProof: note proof
//!         - nullifier: Note.SerialNumber
//!         - uniquenessProof: relative to account
//!
//! For accounts:
//! - resource: ID
//!     - claim: (PubKey, AccountStateCommitment)
//!         - validityProof: signature
//!         - nullifier: Pubkey
//!         - uniquenessProof: relative to ledger
//! - state
//!     - stateValidityRelation:
//!         - all notes valid
//!         - updated received note set
//!         - updated balance
//!     - stateValidityProof:
//!         - client side pcd proof
//!
//! For ledgers:
//! - state
//!     - stateValidityRelation: all tachygrams are valid
//!     - stateValidityProof: consensus signature

#[allow(dead_code)]
#[allow(unused_variables)]
pub mod resource;

#[allow(dead_code)]
#[allow(unused_variables)]
pub mod claim;

#[allow(dead_code)]
#[allow(unused_variables)]
pub mod state;

pub mod da;
#[allow(dead_code)]
#[allow(unused_variables)]
pub mod full_node;

pub mod poseidon;

pub mod publisher;

pub mod transaction;

#[allow(dead_code)]
#[allow(unused_variables)]
pub mod wallet;
