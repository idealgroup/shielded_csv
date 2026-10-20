//! Protocol-wide constants (`protocol.md`, "System parameters").

/// The number of blocks within which a sigil's `anchor` must fall, relative
/// to the current chain tip.
pub const A: u32 = 100;

/// The number of blocks maintained by the Glass Coins consensus. Older
/// blocks are committed to in an MMR accumulator, but pruned from the
/// validator node's state.
pub const B: u32 = 10000;

/// A configured consensus window `B` not above [`A`].
///
/// A sigil may land up to `A - 1` blocks after its anchor, but the ratchet
/// relation rejects a gap of `B` or more: with `B <= A` a late-landing sigil is
/// accepted by the ledger and its wallet can never ratchet it. `B >= A` would
/// suffice; one block of margin is required on top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowTooSmall(pub u32);

impl std::fmt::Display for WindowTooSmall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "window {} must be above the anchor window A = {A}: a sigil that lands late would \
             be accepted but could never be ratcheted; set the window to at least {}",
            self.0,
            A + 1
        )
    }
}

impl std::error::Error for WindowTooSmall {}

/// Require `B > A` of a configured consensus window.
pub fn check_window(window: u32) -> Result<(), WindowTooSmall> {
    if window > A {
        Ok(())
    } else {
        Err(WindowTooSmall(window))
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
    fn a_window_must_be_strictly_above_the_anchor_window() {
        assert_eq!(check_window(A), Err(WindowTooSmall(A)));
        assert_eq!(check_window(A + 1), Ok(()));
        assert_eq!(check_window(B), Ok(()));
    }
}
