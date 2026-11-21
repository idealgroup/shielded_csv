//! The `glass` command line: one binary, one subcommand per role.
//!
//! `glass wallet …` drives an account (see [`wallet`]); `glass node …` runs
//! the services (see [`glass_node::cli`]); `glass faucet …` pays new users
//! from a wallet of its own (see [`faucet`]). All take the same
//! `glass_coins.toml`.

pub mod faucet;
mod invites;
pub mod names;
pub mod profiles;
pub mod wallet;
