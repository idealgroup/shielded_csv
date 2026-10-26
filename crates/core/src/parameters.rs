//! Protocol-wide constants (`protocol.md`, "System parameters").

/// The maximum age, in Shielded CSV blocks, of a sigil's `anchor`: ingest
/// accepts an anchor only among the last `A` roots of its own history. The
/// default; each network configures its own.
pub const MAX_ANCHOR_AGE: u32 = 100;

/// The nullifier uniqueness window `B`, in nullifier-bearing blocks: a
/// nullifier is admitted into block `n` only if it is in none of blocks
/// `(n - B, n]`. Identical on every node and wallet; a node's retention `B'`
/// is a separate, per-node bound. The default; each network configures its own.
pub const UNIQUENESS_WINDOW: u32 = 10000;

// The defaults are one network's parameters, so they pass `check_window_bounds`.
const _: () = assert!(MAX_ANCHOR_AGE <= UNIQUENESS_WINDOW);

/// A configured maximum anchor age `A` and uniqueness window `B` outside
/// `1 <= A <= B`.
///
/// Lifetime uniqueness never depends on `A`, but two other rules need
/// `A <= B`. A bundle from block `n`, anchored at `a`, scanned again at `n'`
/// after a DA reorganisation is refused as spent while `n' - n < B` and as
/// stale once `n' - a > A`, which covers every `n'` only if `A <= B`. And a
/// sigil anchored at the root `t` its exclusion evidence ends at is ingested
/// while `n - t <= A` but ratchetable only while `n - t <= B`.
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
             above B a bundle scanned again after a DA reorganisation could be accepted twice, \
             and a sigil could land that its wallet can never ratchet",
            self.max_anchor_age, self.uniqueness_window
        )
    }
}

impl std::error::Error for InvalidWindowBounds {}

/// Require `1 <= A <= B` of a configured maximum anchor age and uniqueness
/// window.
pub fn check_window_bounds(
    max_anchor_age: u32,
    uniqueness_window: u32,
) -> Result<(), InvalidWindowBounds> {
    if 1 <= max_anchor_age && max_anchor_age <= uniqueness_window {
        Ok(())
    } else {
        Err(InvalidWindowBounds {
            max_anchor_age,
            uniqueness_window,
        })
    }
}

/// The largest amount, in satoshis, a balance or a coin may hold: every
/// amount the relations produce is range-checked against it, on top of
/// integer arithmetic that never wraps.
pub const MAX_MONEY: u64 = 21_000_000 * 100_000_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_max_anchor_age_may_reach_but_not_exceed_the_uniqueness_window() {
        assert_eq!(check_window_bounds(200, 200), Ok(()));
        assert_eq!(
            check_window_bounds(201, 200),
            Err(InvalidWindowBounds {
                max_anchor_age: 201,
                uniqueness_window: 200
            })
        );
        assert!(check_window_bounds(0, 200).is_err());
        assert_eq!(
            check_window_bounds(MAX_ANCHOR_AGE, UNIQUENESS_WINDOW),
            Ok(())
        );
    }
}
