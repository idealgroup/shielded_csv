//! The ledger's validators maintain the newest sigils in a window and
//! guarantee uniqueness of account state commitments within this window.
//!
//! For coins:
//! - resource: value
//!     - claim: Coin
//!         - validityProof: the sender's prepare proof
//!         - nullifier: Coin::id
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

pub mod courier;

pub mod date;

pub mod names;

pub mod state;
pub use state::account;

pub mod archive;
pub mod backup;
pub mod ledger;

pub mod hash;

pub mod lightning;

pub mod parameters;

pub mod relations;

pub mod service_url;

pub mod transaction;

pub mod validator;

pub mod vrpc;

pub mod wire;

pub mod xmss;

#[cfg(any(test, feature = "testing"))]
pub mod testing;
