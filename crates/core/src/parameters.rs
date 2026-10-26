//! Protocol-wide constants (`protocol.md`, "System parameters").

/// The maximum age, in Shielded CSV blocks, of a sigil's `anchor`: ingest
/// accepts an anchor only among the last `A` roots of its own history.
pub const MAX_ANCHOR_AGE: u32 = 100;

/// The nullifier uniqueness window `B`, in nullifier-bearing blocks: a
/// nullifier is admitted into block `n` only if it is in none of blocks
/// `(n - B, n]`. Identical on every node and wallet; a node's retention `B'`
/// is a separate, per-node bound.
pub const UNIQUENESS_WINDOW: u32 = 10000;

/// A configured uniqueness window `B` not above [`MAX_ANCHOR_AGE`] `A`.
///
/// A sigil may land up to `A - 1` blocks after its anchor, but the ratchet
/// relation rejects a gap of `B` or more: with `B <= A` a late-landing sigil is
/// accepted by the ledger and its wallet can never ratchet it. `B >= A` would
/// suffice; one block of margin is required on top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UniquenessWindowTooSmall(pub u32);

impl std::fmt::Display for UniquenessWindowTooSmall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "uniqueness window {} must be above the maximum anchor age A = {MAX_ANCHOR_AGE}: a \
             sigil that lands late would be accepted but could never be ratcheted; set the \
             uniqueness window to at least {}",
            self.0,
            MAX_ANCHOR_AGE + 1
        )
    }
}

impl std::error::Error for UniquenessWindowTooSmall {}

/// Require `B > A` of a configured uniqueness window.
pub fn check_uniqueness_window(uniqueness_window: u32) -> Result<(), UniquenessWindowTooSmall> {
    if uniqueness_window > MAX_ANCHOR_AGE {
        Ok(())
    } else {
        Err(UniquenessWindowTooSmall(uniqueness_window))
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
    fn a_uniqueness_window_must_be_strictly_above_the_max_anchor_age() {
        assert_eq!(
            check_uniqueness_window(MAX_ANCHOR_AGE),
            Err(UniquenessWindowTooSmall(MAX_ANCHOR_AGE))
        );
        assert_eq!(check_uniqueness_window(MAX_ANCHOR_AGE + 1), Ok(()));
        assert_eq!(check_uniqueness_window(UNIQUENESS_WINDOW), Ok(()));
    }
}
