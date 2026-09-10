//! The Glass Coins wallet: the account state machine ([`Wallet`]) and the
//! clients it talks to — publisher, vRPC, and archive.

pub mod archive;
pub mod publisher;
pub mod rpc;
pub mod vrpc;
mod wallet;

pub use wallet::*;
