//! The wallet as the mini-app reads it: the shapes `web/client/src/chat-main.jsx`
//! consumes from `client-wallet.js`, produced here instead of in the browser.

use glass_wallet::service::{Receipts, WalletService};
use glass_wallet::{Direction, Status, Transfer};
use serde_json::{Value, json};

/// `getBalance()`.
pub fn balance(wallet: &WalletService) -> Value {
    let available = wallet.balance().0;
    json!({ "available": available, "owned": available, "incoming": 0 })
}

/// One history row. `courier` is what the row shows as the proof's way to
/// the payee: for a payment the bot delivers by chat, the payee's invite
/// link (any non-null value keeps the app from offering "Share the proof").
pub fn transfer(t: &Transfer, holds_receipt: bool, courier: Option<&str>) -> Value {
    let (direction, courier) = match t.direction {
        Direction::Sent => ("OUTGOING", courier.map(str::to_owned)),
        Direction::Received => ("INCOMING", None),
    };
    let status = match t.status {
        Status::Confirmed | Status::Delivered | Status::DeliveryFailed => "COMPLETED",
        Status::Pending | Status::Published => "PENDING",
    };
    let memo = match t.status {
        Status::DeliveryFailed => Some("Not delivered"),
        Status::Published if holds_receipt => Some("Preconfirmed"),
        _ => None,
    };
    json!({
        "id": t.id.to_string(),
        "direction": direction,
        "amount": t.amount.0,
        "status": status,
        "courier": courier,
        "counterparty": hex::encode(t.counterparty.to_bytes()),
        "nullifier": t.nullifier.as_ref().map(|n| n.to_string()),
        "type": "TRANSFER",
        "created": t.timestamp.map(iso),
        "memo": memo,
        "recipient": Value::Null,
    })
}

/// `receive()` / `importProof()`.
pub fn receipts(receipts: &Receipts, holds_receipt: bool) -> Value {
    json!({
        "received": receipts.received.iter().map(|r| json!({
            "amount": r.amount.0,
            "balance": r.balance.0,
            "transfer": transfer(&r.transfer, holds_receipt, None),
        })).collect::<Vec<_>>(),
        "rejected": receipts.rejected,
        "deferred": receipts.deferred,
    })
}

/// Unix seconds as `YYYY-MM-DDTHH:MM:SS.000Z`, what `Date.parse` reads.
pub fn iso(unix: u64) -> String {
    let days = unix / 86_400;
    let secs = unix % 86_400;
    let (y, m, d) = civil_from_days(days as i64);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000Z",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

/// Howard Hinnant's days-since-epoch to civil date.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_dates() {
        assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(1_793_318_400), "2026-10-30T00:00:00.000Z");
        assert_eq!(iso(951_782_400 + 3661), "2000-02-29T01:01:01.000Z");
    }
}
