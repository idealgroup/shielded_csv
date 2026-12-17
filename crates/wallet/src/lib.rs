//! The Shielded CSV wallet: the account state machine ([`Wallet`]), the
//! clients it talks to (publisher, vRPC, archive), and [`WalletService`],
//! which drives the payment flows over a platform-supplied
//! [`Transport`](transport::Transport) and [`Storage`](storage::Storage).

pub mod archive;
pub mod bridge;
pub mod contacts;
pub mod courier;
pub mod faucet_tokens;
pub mod history;
pub mod lightning;
pub mod message;
pub mod names;
pub mod publisher;
pub mod request;
pub mod rpc;
pub mod service;
pub mod storage;
pub mod transport;
pub mod validator;
pub mod vrpc;
mod wallet;
pub mod withdrawal_tokens;

pub use service::{Network, WalletService};
pub use wallet::*;
