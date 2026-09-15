//! The wallet's transfer history: one record per payment sent or coin
//! received, persisted with the wallet.

use serde::{Deserialize, Serialize};

use crate::CoinCode;
use glass_core::claim::sigil::Nullifier;
use glass_core::resource::{id::Address, value::Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Sent,
    Received,
}

/// Where a transfer stands. A received coin is `Confirmed` at once: it is
/// credited only against a verified proof. A sent payment starts `Pending`
/// (the coin is in `sentCoins`, its finalisation not yet accepted by the
/// publisher), becomes `Published` once the publisher holds the sigil that
/// finalises it, and `Confirmed` once the account has ratcheted on that
/// sigil's publication — the coin is timed and provable from then on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Pending,
    Published,
    Confirmed,
}

/// One transfer. A sent record carries everything `coin-proof` needs, so
/// the payment can be proven later without the user re-supplying the code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transfer {
    /// Position in the history, stable across reloads.
    pub id: u64,
    pub direction: Direction,
    pub amount: Value,
    /// The payee (sent) or the address of ours the coin was paid to
    /// (received).
    pub counterparty: Address,
    pub coin: [u8; 32],
    /// For a sent payment, the key the finalising sigil exposes — fixed
    /// from the moment the coin is sent, since the key only rotates at the
    /// ratchet — so a `sync` can look the publication up. Payments sent
    /// between two ratchets share one. `None` for a received coin.
    pub nullifier: Option<Nullifier>,
    pub status: Status,
    /// Unix seconds, if the platform supplied a clock.
    pub timestamp: Option<u64>,
}

impl Transfer {
    /// The handoff code for a sent payment.
    pub fn coin_code(&self) -> CoinCode {
        CoinCode {
            identifier: self.coin,
            recipient: self.counterparty.0,
            amount: self.amount.0,
        }
    }
}
