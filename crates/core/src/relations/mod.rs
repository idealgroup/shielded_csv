//! Relation checkers. Each takes the witnesses a prover would present — the
//! claimed output state included — and constrains them against each other,
//! returning the first violated constraint as a [`RelationError`].
//!
//! The recursive `*Proof::verify` step is the one stub; every other check
//! here — signatures, Merkle and MMR openings, hash derivations — is real.

pub mod coin;

pub mod exclusion;

pub mod publication;

pub mod state_transition;

/// A relation's constraint does not hold for the witnesses it was given.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RelationError {
    /// The sigil landed more than `B` blocks after the last block its exclusion
    /// evidence covered. Evidence ending at a later root, closer to where the
    /// sigil landed, can still compose with the publication.
    StaleExclusion,
    /// Any other constraint, named by its message.
    Violated(&'static str),
}

impl std::fmt::Display for RelationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StaleExclusion => f.write_str(
                "publication landed more than B blocks after the exclusion proof's range",
            ),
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
