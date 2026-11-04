//! The Telegram wallet's relay bot (docs/telegram-wallet.md): the pieces with
//! no network, so they can be tested alone. `main.rs` serves them and talks
//! to Telegram.
//!
//! - [`verify_init_data`]: who is calling, from the Mini App's `initData`,
//!   signed by Telegram under the bot's token.
//! - [`Store`]: one mailbox of sealed messages per Telegram account, oldest
//!   first, each with an id that only grows, kept in a file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// The largest payload a relay may carry: a sealed card, request, ask or
/// proof is well under it.
pub const MAX_PAYLOAD: usize = 16 * 1024;
/// The most messages one mailbox holds before relays to it are refused.
pub const MAX_MAILBOX: usize = 500;

/// The Telegram account behind a Mini App call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub id: i64,
    pub name: String,
}

impl Caller {
    /// The address wallets know this account by.
    pub fn addr(&self) -> String {
        format!("tg:{}", self.id)
    }
}

#[derive(Deserialize)]
struct InitUser {
    id: i64,
    #[serde(default)]
    first_name: String,
    #[serde(default)]
    last_name: String,
}

/// Check `init_data` (the Mini App's `Telegram.WebApp.initData`, a query
/// string) as Telegram documents it: every field but `hash`, sorted, as
/// `key=value` lines, under HMAC-SHA256 keyed by HMAC-SHA256("WebAppData",
/// token). Signed at most `max_age` seconds before `now`.
pub fn verify_init_data(init_data: &str, token: &str, now: u64, max_age: u64) -> Result<Caller> {
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in form_urlencoded::parse(init_data.as_bytes()) {
        fields.insert(k.into_owned(), v.into_owned());
    }
    let hash = fields.remove("hash").context("initData has no hash")?;
    let check = fields
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut secret = HmacSha256::new_from_slice(b"WebAppData").expect("any key length");
    secret.update(token.as_bytes());
    let secret = secret.finalize().into_bytes();
    let mut mac = HmacSha256::new_from_slice(&secret).expect("any key length");
    mac.update(check.as_bytes());
    let expected = hex::decode(&hash).context("initData hash is not hex")?;
    mac.verify_slice(&expected)
        .ok()
        .context("initData is not signed for this bot")?;
    let signed: u64 = fields
        .get("auth_date")
        .context("initData has no auth_date")?
        .parse()
        .context("auth_date")?;
    if now.saturating_sub(signed) > max_age {
        bail!("initData is too old: open the wallet again");
    }
    let user: InitUser =
        serde_json::from_str(fields.get("user").context("initData names no user")?)
            .context("initData user")?;
    let name = [user.first_name, user.last_name]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Caller { id: user.id, name })
}

/// What a notification says for a relayed message: its kind (the one part
/// of a payload the bot reads) and the sender's Telegram name; never an
/// amount, which is sealed. `None` for a message that needs no one's
/// attention (the last step of pairing). Telegram reads these texts, so they
/// tell it who pays and asks whom.
pub fn notice(kind: &str, name: &str) -> Option<String> {
    let who = if name.is_empty() { "Someone" } else { name };
    Some(match kind {
        "pending" => format!("{who} is paying you."),
        "proof" => format!("{who} paid you. Open your wallet to receive it."),
        "request" => format!("{who} asks you for a payment."),
        "ask" => format!("{who} wants to pay you. Open your wallet so it can answer."),
        "hello" => format!("{who} wants to add you as a contact. Open your wallet to accept."),
        // The wallet finishes the pairing whenever it is next open; nothing
        // to do for it.
        "hello_card" => format!("{who} accepted: you are contacts."),
        "hello_done" => return None,
        "gone" => {
            format!("{who} deleted their wallet. Payments to them stop until they add you again.")
        }
        _ => "Something new in your wallet.".to_owned(),
    })
}

/// What the one adding someone sends them when the bot cannot reach them
/// (they never started it): a line and the inviter's invite link.
pub fn invite_text(link: &str) -> String {
    format!(
        "Try my Shielded Wallet in Telegram (test coins only). Tap the link and create your wallet: I'll be in your contacts. {link}"
    )
}

/// Where the invite button goes: the chat with `username`, the invite
/// typed in (`t.me/<username>?text=`), so one tap on Send sends it; with no
/// username, Telegram's share sheet with the same text, to pick their chat.
pub fn invite_button_url(username: Option<&str>, link: &str) -> String {
    let encode = |text: &str| {
        // Spaces as %20: `+` is not read as a space everywhere.
        form_urlencoded::byte_serialize(text.as_bytes())
            .collect::<String>()
            .replace('+', "%20")
    };
    match username
        .filter(|u| !u.is_empty() && u.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    {
        Some(user) => format!("https://t.me/{user}?text={}", encode(&invite_text(link))),
        None => format!(
            "https://t.me/share/url?url={}&text={}",
            encode(link),
            encode(
                "Try my Shielded Wallet in Telegram (test coins only). Tap the link and create your wallet: I'll be in your contacts."
            )
        ),
    }
}

/// How long an invite link works.
pub const INVITE_LIFETIME: u64 = 7 * 24 * 3600;

fn invite_mac(token: &str, inviter: i64, expires: u64) -> String {
    // A key of its own, derived from the bot's token: only this bot makes
    // or checks invites, and nothing else is signed under it.
    let mut key = HmacSha256::new_from_slice(b"shielded-wallet invite").expect("any key length");
    key.update(token.as_bytes());
    let mut mac = HmacSha256::new_from_slice(&key.finalize().into_bytes()).expect("any key length");
    mac.update(format!("{inviter}:{expires}").as_bytes());
    hex::encode(&mac.finalize().into_bytes()[..8])
}

/// An open invite from `inviter`, good until `expires` (unix seconds): the
/// `start` parameter of a `t.me/<bot>?start=` link, so at most 64 of
/// `A-Za-z0-9_-`. Whoever starts the bot with it gets the inviter as a
/// contact. `i<inviter>_<expires, base 36>_<signature, 16 hex>`.
pub fn make_invite(token: &str, inviter: i64, expires: u64) -> String {
    let mut n = expires;
    let mut base36 = String::new();
    loop {
        base36.insert(0, char::from_digit((n % 36) as u32, 36).expect("a digit"));
        n /= 36;
        if n == 0 {
            break;
        }
    }
    format!(
        "i{inviter}_{base36}_{}",
        invite_mac(token, inviter, expires)
    )
}

/// The inviter an invite names, if this bot signed it and it has not
/// expired by `now`.
pub fn read_invite(token: &str, code: &str, now: u64) -> Option<i64> {
    let mut parts = code.strip_prefix('i')?.split('_');
    let (inviter, expires, mac) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || inviter.is_empty() || !inviter.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let inviter: i64 = inviter.parse().ok()?;
    let expires = u64::from_str_radix(expires, 36).ok()?;
    let expected = invite_mac(token, inviter, expires);
    let good = expected.len() == mac.len()
        && expected
            .bytes()
            .zip(mac.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0;
    (good && now <= expires).then_some(inviter)
}

/// The account a `tg:<id>` address names.
pub fn parse_addr(addr: &str) -> Option<i64> {
    let id = addr.strip_prefix("tg:")?;
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse().ok()
}

/// One message in a mailbox: who sent it (`tg:<id>`, or `bot` for what the
/// bot itself puts there), the name Telegram gives them, the sealed payload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Item {
    pub id: u64,
    pub from: String,
    pub name: String,
    pub payload: Value,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    next_id: u64,
    boxes: BTreeMap<i64, Vec<Item>>,
}

/// The mailboxes, written whole to `path` (through a temporary file) after
/// every change, so a restart loses nothing and ids keep growing.
pub struct Store {
    path: PathBuf,
    saved: Saved,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let saved = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("reading {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Saved::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self {
            path: path.to_owned(),
            saved,
        })
    }

    fn save(&self) -> Result<()> {
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&self.saved)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// Put a message in `to`'s mailbox; its id.
    pub fn push(&mut self, to: i64, from: String, name: String, payload: Value) -> Result<u64> {
        let size = serde_json::to_vec(&payload)?.len();
        if size > MAX_PAYLOAD {
            bail!("payload too large ({size} bytes)");
        }
        let mailbox = self.saved.boxes.entry(to).or_default();
        if mailbox.len() >= MAX_MAILBOX {
            bail!("that mailbox is full");
        }
        self.saved.next_id += 1;
        let id = self.saved.next_id;
        mailbox.push(Item {
            id,
            from,
            name,
            payload,
        });
        self.save()?;
        Ok(id)
    }

    pub fn inbox(&self, of: i64) -> Vec<Item> {
        self.saved.boxes.get(&of).cloned().unwrap_or_default()
    }

    /// Drop handled messages from `of`'s mailbox; how many went.
    pub fn ack(&mut self, of: i64, ids: &[u64]) -> Result<usize> {
        let Some(mailbox) = self.saved.boxes.get_mut(&of) else {
            return Ok(0);
        };
        let before = mailbox.len();
        mailbox.retain(|item| !ids.contains(&item.id));
        let gone = before - mailbox.len();
        if mailbox.is_empty() {
            self.saved.boxes.remove(&of);
        }
        if gone > 0 {
            self.save()?;
        }
        Ok(gone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TOKEN: &str = "123456:TEST-token";

    // initData as Telegram would sign it.
    fn signed(fields: &[(&str, &str)], token: &str) -> String {
        let mut sorted: Vec<_> = fields.to_vec();
        sorted.sort();
        let check = sorted
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut secret = HmacSha256::new_from_slice(b"WebAppData").unwrap();
        secret.update(token.as_bytes());
        let mut mac = HmacSha256::new_from_slice(&secret.finalize().into_bytes()).unwrap();
        mac.update(check.as_bytes());
        let hash = hex::encode(mac.finalize().into_bytes());
        let mut query = form_urlencoded::Serializer::new(String::new());
        for (k, v) in fields {
            query.append_pair(k, v);
        }
        query.append_pair("hash", &hash);
        query.finish()
    }

    #[test]
    fn init_data_signed_for_this_bot_names_its_user() {
        let user = r#"{"id":42,"first_name":"Alice","last_name":"Liddell"}"#;
        let data = signed(
            &[("auth_date", "1000"), ("query_id", "q"), ("user", user)],
            TOKEN,
        );
        let caller = verify_init_data(&data, TOKEN, 1100, 3600).unwrap();
        assert_eq!(
            caller,
            Caller {
                id: 42,
                name: "Alice Liddell".into()
            }
        );
        assert_eq!(caller.addr(), "tg:42");
    }

    #[test]
    fn init_data_from_another_bot_or_changed_or_old_is_refused() {
        let user = r#"{"id":42,"first_name":"Alice"}"#;
        let data = signed(&[("auth_date", "1000"), ("user", user)], TOKEN);
        assert!(verify_init_data(&data, "999:other", 1100, 3600).is_err());
        let changed = data.replace("%22id%22%3A42", "%22id%22%3A43");
        assert_ne!(changed, data);
        assert!(verify_init_data(&changed, TOKEN, 1100, 3600).is_err());
        assert!(verify_init_data(&data, TOKEN, 1000 + 3601, 3600).is_err());
        assert!(verify_init_data("user=x", TOKEN, 0, 10).is_err());
    }

    #[test]
    fn notices_name_the_sender_and_the_kind_and_no_amount() {
        assert_eq!(
            notice("proof", "Alice").as_deref(),
            Some("Alice paid you. Open your wallet to receive it.")
        );
        assert_eq!(
            notice("pending", "").as_deref(),
            Some("Someone is paying you.")
        );
        assert_eq!(notice("hello_done", "Alice"), None);
        assert_eq!(
            notice("hello_card", "Rhubarb").as_deref(),
            Some("Rhubarb accepted: you are contacts.")
        );
        assert_eq!(
            notice("gone", "Alice").as_deref(),
            Some("Alice deleted their wallet. Payments to them stop until they add you again.")
        );
        assert_eq!(
            notice("other", "Alice").as_deref(),
            Some("Something new in your wallet.")
        );
    }

    #[test]
    fn the_invite_button_types_the_invite_into_their_chat_or_shares_it() {
        let link = "https://t.me/test_bot?start=i101_x_y";
        let url = invite_button_url(Some("dan_k"), link);
        assert!(url.starts_with("https://t.me/dan_k?text=Try%20my%20Shielded%20Wallet"));
        assert!(url.ends_with("https%3A%2F%2Ft.me%2Ftest_bot%3Fstart%3Di101_x_y"));
        assert!(!url.contains('+') && !url.contains(' '));
        // No username, or one that is not one: the share sheet.
        for name in [None, Some(""), Some("dan k/../x")] {
            assert!(invite_button_url(name, link).starts_with(
                "https://t.me/share/url?url=https%3A%2F%2Ft.me%2Ftest_bot%3Fstart%3Di101_x_y&text=Try%20my"
            ));
        }
    }

    #[test]
    fn an_invite_names_its_inviter_until_it_expires_and_cannot_be_forged() {
        let code = make_invite(TOKEN, 101, 2_000_000_000);
        assert!(
            code.len() <= 64
                && code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );
        assert_eq!(read_invite(TOKEN, &code, 1_999_999_999), Some(101));
        assert_eq!(read_invite(TOKEN, &code, 2_000_000_001), None, "expired");
        assert_eq!(read_invite("999:other", &code, 0), None, "another bot's");
        let forged = code.replacen("i101_", "i102_", 1);
        assert_eq!(read_invite(TOKEN, &forged, 0), None, "another inviter");
        // The same signature on a later expiry.
        let parts: Vec<&str> = code.split('_').collect();
        let later = make_invite(TOKEN, 101, 2_100_000_000);
        let stretched = format!(
            "{}_{}_{}",
            parts[0],
            later.split('_').nth(1).unwrap(),
            parts[2]
        );
        assert_eq!(read_invite(TOKEN, &stretched, 0), None, "a longer life");
        assert_eq!(read_invite(TOKEN, "hello", 0), None);
    }

    #[test]
    fn addresses_are_telegram_ids() {
        assert_eq!(parse_addr("tg:42"), Some(42));
        assert_eq!(parse_addr("tg:"), None);
        assert_eq!(parse_addr("tg:-1"), None);
        assert_eq!(parse_addr("bob@example.org"), None);
    }

    #[test]
    fn a_mailbox_keeps_messages_until_acked_and_across_a_restart() {
        let dir = std::env::temp_dir().join(format!("tg-relay-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("store.json");
        let _ = std::fs::remove_file(&path);
        let mut store = Store::open(&path).unwrap();
        let a = store
            .push(
                7,
                "tg:1".into(),
                "Alice".into(),
                json!({ "kind": "proof", "box": "x" }),
            )
            .unwrap();
        let b = store
            .push(
                7,
                "tg:1".into(),
                "Alice".into(),
                json!({ "kind": "ask", "box": "y" }),
            )
            .unwrap();
        assert!(b > a);
        assert_eq!(store.inbox(7).len(), 2);
        assert!(store.inbox(8).is_empty());
        assert_eq!(store.ack(7, &[a]).unwrap(), 1);
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(
            store.inbox(7).iter().map(|i| i.id).collect::<Vec<_>>(),
            vec![b]
        );
        let c = store
            .push(
                9,
                "bot".into(),
                String::new(),
                json!({ "picked": { "id": "tg:7" } }),
            )
            .unwrap();
        assert!(c > b, "ids keep growing after a restart");
        assert!(
            store
                .push(
                    9,
                    "tg:1".into(),
                    String::new(),
                    json!({ "box": "z".repeat(MAX_PAYLOAD) })
                )
                .is_err()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
