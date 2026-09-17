//! The `glass` command line: one binary, one subcommand per role.
//!
//! `glass wallet …` drives an account (see [`wallet`]); `glass node …` runs
//! the services (see [`glass_node::cli`]). Both take the same `glass_coins.toml`.

pub mod wallet;
