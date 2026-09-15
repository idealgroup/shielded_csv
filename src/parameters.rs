//! Protocol-wide constants (`protocol.md`, "System parameters").

/// The number of blocks within which a sigil's `anchor` must fall, relative
/// to the current chain tip.
pub const A: u32 = 100;

/// The number of blocks maintained by the Glass Coins consensus. Older
/// blocks are committed to in an MMR accumulator, but pruned from the
/// validator node's state.
pub const B: u32 = 10000;
