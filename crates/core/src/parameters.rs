//! Protocol-wide constants (`protocol.md`, "System parameters").
//!
//! A network is identified by its [`Consensus`]: the [`CONSENSUS_VERSION`]
//! plus its `A`, `B` and [`Sequencing`] mode. Any change to a hash preimage, wire or persistence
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
// Version 9 keeps deferred replay inside the configured scan origin.
// Versions 7 and 8 were already used by prepared-payment and withdrawal
// networks with the earlier replay rule and cannot identify this one.
// Version 6 preserves replay-chain identity and stable publication metadata.
// Version 5 removes cache-dependent candidate selection. Version 4 adds sequencing to the consensus wire identity and validator
// batches as an alternative ingest rule; version 3 introduced counted MMR roots.
// Version 10 adds prepared sigils and binds their anchors to exclusion endpoints.
// Version 11 adds withdrawal commitments, claims and bridge acknowledgements.
// Version 12 adds typed onchain/Lightning withdrawal openings and the
// Lightning invoice commitment domain. Existing onchain hashes are unchanged.
// Version 13 carries each validator-sequenced block in a batch as a signed
// bundle with its root, under a validator signature over the whole block.
pub const CONSENSUS_VERSION: u32 = 14;

// The defaults are one network's parameters, so they pass `Consensus::check_bounds`.
const _: () = assert!(MAX_ANCHOR_AGE <= UNIQUENESS_WINDOW);

/// Who orders sigils into ledger (L2) blocks: a network's sequencing mode,
/// fixed per deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Sequencing {
    /// The L1 block producers: a ledger block is the sigils accepted from
    /// one DA block's bundles, so ledger blocks come no faster than DA
    /// blocks. The publisher signs receipts.
    #[default]
    L1,
    /// The validator: it orders admitted sigils into ledger blocks at its
    /// own pace, signs each root at once, and posts the blocks to the DA
    /// layer afterwards in batches (`ledger::batch`). It signs receipts.
    Validator,
}

impl Sequencing {
    /// The name configuration files and `/status` use.
    pub const fn name(self) -> &'static str {
        match self {
            Sequencing::L1 => "l1",
            Sequencing::Validator => "validator",
        }
    }
}

impl std::str::FromStr for Sequencing {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "l1" => Ok(Sequencing::L1),
            "validator" => Ok(Sequencing::Validator),
            other => Err(format!(
                "sequencing must be \"l1\" or \"validator\", not \"{other}\""
            )),
        }
    }
}

impl std::fmt::Display for Sequencing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// The consensus a node or wallet runs: the rules' version and the network's
/// `A`, `B` and sequencing mode. Two parties agree on which sigils the
/// ledger accepts, and so on every root, only if they run the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consensus {
    pub version: u32,
    pub max_anchor_age: u32,
    pub uniqueness_window: u32,
    pub sequencing: Sequencing,
}

impl Consensus {
    /// This build's version with the default `A` and `B`.
    pub const DEFAULT: Self = Self::new(MAX_ANCHOR_AGE, UNIQUENESS_WINDOW);

    /// This build's version with a network's `A` and `B`, under L1
    /// sequencing.
    pub const fn new(max_anchor_age: u32, uniqueness_window: u32) -> Self {
        Self {
            version: CONSENSUS_VERSION,
            max_anchor_age,
            uniqueness_window,
            sequencing: Sequencing::L1,
        }
    }

    /// This consensus under `sequencing`.
    pub const fn with_sequencing(self, sequencing: Sequencing) -> Self {
        Self { sequencing, ..self }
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
            "(version {}, A={}, B={}, {} sequencing)",
            self.version, self.max_anchor_age, self.uniqueness_window, self.sequencing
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
    fn a_consensus_is_the_same_only_in_version_a_b_and_sequencing() {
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
                "consensus (version {CONSENSUS_VERSION}, A=100, B=200, l1 sequencing) but the \
                 peer runs (version {}, A=100, B=200, l1 sequencing)",
                CONSENSUS_VERSION + 1
            )
        );
        assert!(ours.same_as(&Consensus::new(99, 200)).is_err());
        assert!(ours.same_as(&Consensus::new(100, 201)).is_err());
        assert!(
            ours.same_as(&ours.with_sequencing(Sequencing::Validator))
                .is_err()
        );
    }

    #[test]
    fn sequencing_names_round_trip() {
        for mode in [Sequencing::L1, Sequencing::Validator] {
            assert_eq!(mode.name().parse::<Sequencing>(), Ok(mode));
        }
        assert!("l2".parse::<Sequencing>().is_err());
        assert_eq!(Sequencing::default(), Sequencing::L1);
    }
}
