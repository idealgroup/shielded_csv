//! Protocol-wide constants (`protocol.md`, "System parameters").
//!
//! A network is identified by its [`Consensus`]: the [`CONSENSUS_VERSION`]
//! plus its `A` and `B`. Any change to a hash preimage, wire or persistence
//! format, ingest rule or relation bumps [`CONSENSUS_VERSION`].

use serde::{Deserialize, Serialize};

/// The maximum age, in Shielded CSV blocks, of a sigil's `anchor`: ingest
/// accepts an anchor only among the last `A` roots of its own history. The
/// default; each network configures its own.
pub const MAX_ANCHOR_AGE: u32 = 100;

/// The nullifier uniqueness window `B`, in nullifier-bearing blocks: a
/// nullifier is admitted into block `n` only if it is in none of blocks
/// `(n - B, n]`. Identical on every node and wallet; a node's retention `B'`
/// is a separate, per-node bound. The default; each network configures its own.
pub const UNIQUENESS_WINDOW: u32 = 10000;

/// The version of the consensus rules this build runs.
pub const CONSENSUS_VERSION: u32 = 2;

// The defaults are one network's parameters, so they pass `Consensus::check_bounds`.
const _: () = assert!(MAX_ANCHOR_AGE <= UNIQUENESS_WINDOW);

/// The consensus a node or wallet runs: the rules' version and the network's
/// `A` and `B`. Two parties agree on which sigils the ledger accepts, and so
/// on every root, only if they run the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consensus {
    pub version: u32,
    pub max_anchor_age: u32,
    pub uniqueness_window: u32,
}

impl Consensus {
    /// This build's version with the default `A` and `B`.
    pub const DEFAULT: Self = Self::new(MAX_ANCHOR_AGE, UNIQUENESS_WINDOW);

    /// This build's version with a network's `A` and `B`.
    pub const fn new(max_anchor_age: u32, uniqueness_window: u32) -> Self {
        Self {
            version: CONSENSUS_VERSION,
            max_anchor_age,
            uniqueness_window,
        }
    }

    /// Require `1 <= A <= B`.
    pub fn check_bounds(&self) -> Result<(), InvalidWindowBounds> {
        if 1 <= self.max_anchor_age && self.max_anchor_age <= self.uniqueness_window {
            Ok(())
        } else {
            Err(InvalidWindowBounds {
                max_anchor_age: self.max_anchor_age,
                uniqueness_window: self.uniqueness_window,
            })
        }
    }

    /// Require `other`, a peer's consensus, to be this one.
    pub fn same_as(&self, other: &Consensus) -> Result<(), ConsensusMismatch> {
        if self == other {
            Ok(())
        } else {
            Err(ConsensusMismatch {
                ours: *self,
                theirs: *other,
            })
        }
    }
}

impl std::fmt::Display for Consensus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "(version {}, A={}, B={})",
            self.version, self.max_anchor_age, self.uniqueness_window
        )
    }
}

/// A peer running another [`Consensus`] than ours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsensusMismatch {
    pub ours: Consensus,
    pub theirs: Consensus,
}

impl std::fmt::Display for ConsensusMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "consensus {} but the peer runs {}",
            self.ours, self.theirs
        )
    }
}

impl std::error::Error for ConsensusMismatch {}

/// A configured maximum anchor age `A` and uniqueness window `B` outside
/// `1 <= A <= B`.
///
/// Lifetime uniqueness never depends on `A`, but two other rules need
/// `A <= B`. A bundle from block `n`, anchored at `a`, scanned again at `n'`
/// after a DA reorganisation is refused as spent while `n' - n < B` and as
/// stale once `n' - a > A`, which covers every `n'` only if `A <= B`. And a
/// sigil anchored at the root `t` its exclusion evidence ends at is ingested
/// while `n - t <= A` but ratchetable with that exclusion evidence only
/// while `n - t <= B`; a later landing may need fresher evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidWindowBounds {
    pub max_anchor_age: u32,
    pub uniqueness_window: u32,
}

impl std::fmt::Display for InvalidWindowBounds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "maximum anchor age {} and uniqueness window {} must satisfy 1 <= A <= B: with A \
             above B, a bundle scanned again after a DA reorganisation could be accepted \
             twice, and a sigil could land too late to ratchet with the exclusion evidence \
             its wallet stored",
            self.max_anchor_age, self.uniqueness_window
        )
    }
}

impl std::error::Error for InvalidWindowBounds {}

/// The largest amount, in satoshis, a balance or a coin may hold: every
/// amount the relations produce is range-checked against it, on top of
/// integer arithmetic that never wraps.
pub const MAX_MONEY: u64 = 21_000_000 * 100_000_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_max_anchor_age_may_reach_but_not_exceed_the_uniqueness_window() {
        assert_eq!(Consensus::new(200, 200).check_bounds(), Ok(()));
        assert_eq!(
            Consensus::new(201, 200).check_bounds(),
            Err(InvalidWindowBounds {
                max_anchor_age: 201,
                uniqueness_window: 200
            })
        );
        assert!(Consensus::new(0, 200).check_bounds().is_err());
        assert_eq!(Consensus::DEFAULT.check_bounds(), Ok(()));
    }

    #[test]
    fn a_consensus_is_the_same_only_in_version_a_and_b() {
        let ours = Consensus::new(100, 200);
        assert_eq!(ours.same_as(&Consensus::new(100, 200)), Ok(()));
        let theirs = Consensus {
            version: CONSENSUS_VERSION + 1,
            ..ours
        };
        let mismatch = ours.same_as(&theirs).unwrap_err();
        assert_eq!(mismatch, ConsensusMismatch { ours, theirs });
        assert_eq!(
            mismatch.to_string(),
            format!(
                "consensus (version {CONSENSUS_VERSION}, A=100, B=200) but the peer runs \
                 (version {}, A=100, B=200)",
                CONSENSUS_VERSION + 1
            )
        );
        assert!(ours.same_as(&Consensus::new(99, 200)).is_err());
        assert!(ours.same_as(&Consensus::new(100, 201)).is_err());
    }
}
