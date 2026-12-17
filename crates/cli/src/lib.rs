//! The `shielded_csv` command line: one binary, one subcommand per role.
//!
//! `shielded_csv wallet …` drives an account (see [`wallet`]); `shielded_csv node …` runs
//! the services (see [`shielded_csv_node::cli`]); `shielded_csv faucet …` pays new users
//! from a wallet of its own (see [`faucet`]); `shielded_csv lightning …` pays Lightning
//! for Shielded CSV coins (see [`lightning`]). All take the same
//! `shielded_csv.toml`.

pub mod faucet;
pub mod lightning;
pub mod morps;
pub mod names;
mod own_wallet;
pub mod profiles;
pub mod wallet;
