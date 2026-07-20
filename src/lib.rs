//! The ledger's validators maintain the newest sigils in a window and
//! guarantee uniqueness of account state commitments within this window.
//!
//! For coins:
//! - resource: value
//!     - claim: Coin
//!         - validityProof: coin proof
//!         - nullifier: Coin.identifier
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
//!     - stateValidityRelation: all sigils are valid
//!     - stateValidityProof: consensus signature

#[allow(dead_code)]
#[allow(unused_variables)]
pub mod resource;

#[allow(dead_code)]
#[allow(unused_variables)]
pub mod claim;

pub mod config;

#[allow(dead_code)]
#[allow(unused_variables)]
pub mod state;

pub mod archive;
pub mod da;
pub mod ledger;

pub mod poseidon;

pub mod publisher;

pub mod transaction;

pub mod vrpc;

pub mod wallet;
