//! Relation checkers. Each takes the witnesses a prover would present — the
//! claimed output state included — and constrains them against each other,
//! panicking on the first violated constraint.
//!
//! The recursive `*Proof::verify` step is the one stub; every other check
//! here — signatures, Merkle and MMR openings, hash derivations — is real.

pub mod coin;

pub mod exclusion;

pub mod publication;

pub mod state_transition;
