//! The `glass` command line: one binary, one subcommand per role.
//!
//! `glass wallet …` drives an account (see [`wallet`]); `glass node …` runs
//! the services (see [`glass_node::cli`]); `glass faucet …` pays new users
//! from a wallet of its own (see [`faucet`]); `glass lightning …` pays Lightning
//! for Glass coins (see [`lightning`]). All take the same
//! `glass_coins.toml`.

pub mod faucet;
pub mod lightning;
pub mod morps;
pub mod names;
mod own_wallet;
pub mod profiles;
pub mod wallet;
