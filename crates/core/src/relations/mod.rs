//! Relation checkers. Each takes the witnesses a prover would present — the
//! claimed output state included — and constrains them against each other,
//! returning the first violated constraint as a [`RelationError`].
//!
//! The recursive `*Proof::verify` step is the one stub; every other check
//! here — Merkle and MMR openings, hash derivations — is real. No relation
//! verifies a signature, reads a receipt or attestation, or takes a vRPC
//! response: those checks are its callers' (`docs/relations.md`).

pub mod coin;

pub mod exclusion;

pub mod prepare_sigil;

pub mod publication;

pub mod state_transition;

/// A relation's constraint does not hold for the witnesses it was given,
/// named by its message.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RelationError {
    Violated(&'static str),
}

impl std::fmt::Display for RelationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Violated(message) => f.write_str(message),
        }
    }
}

// The message alone, so an unwrapped error panics with the constraint it
// names.
impl std::fmt::Debug for RelationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for RelationError {}

/// `Ok` if `holds`, else the constraint `message` names as violated.
fn ensure(holds: bool, message: &'static str) -> Result<(), RelationError> {
    if holds {
        Ok(())
    } else {
        Err(RelationError::Violated(message))
    }
}
