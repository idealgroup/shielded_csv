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

pub mod resource;

pub mod claim;

pub mod cli;
pub mod config;

pub mod state;
pub use state::account;

pub mod archive;
pub mod da;
pub mod ledger;

pub mod merkle;

pub mod hash;

pub mod parameters;

pub mod publisher;

pub mod relations;

pub mod rpc;

pub mod transaction;

pub mod vrpc;

pub mod wire;

pub mod wallet;

#[cfg(test)]
mod testing;
