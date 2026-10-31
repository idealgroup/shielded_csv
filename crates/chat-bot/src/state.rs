//! The bot's own state, next to the keyfile: nothing the protocol needs,
//! everything the chat side needs to remember between runs. See
//! `docs/chat-wallet.md` ("Bot state").

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

/// What the bot knows about one sent payment.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Payment {
    /// The payee's invite link, from the request's `reply` record; `None`
    /// when the request named none, so the proof cannot go out by chat.
    pub reply: Option<String>,
    /// The proof message was sent and the wallet marked the payment
    /// delivered.
    pub sent: bool,
}

/// Another bot this one has a chat with, keyed by its address.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Peer {
    /// What the owner sees: the name given with `--peer`, else the
    /// contact's display name.
    pub name: String,
    /// The 1:1 chat with that bot.
    pub chat: u32,
    /// The invite link joined through.
    pub link: String,
}

/// A payment request another bot sent, waiting for the owner.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxEntry {
    pub id: u64,
    /// The peer's name, for the app.
    pub from: String,
    /// The peer's address, to answer it.
    pub from_addr: String,
    pub request: String,
    pub amount: Option<u64>,
    pub memo: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// The owner: the one contact whose app updates are acted on.
    pub principal: Option<u32>,
    /// The 1:1 chat with the owner.
    pub owner_chat: Option<u32>,
    /// The mini-app message in that chat, the instance the bot listens to.
    pub app_msg: Option<u32>,
    /// The last status update serial handled on that instance.
    pub last_serial: u32,
    /// This bot's invite link, fixed on first run so every request it ever
    /// issued keeps pointing at the same code.
    pub invite: Option<String>,
    /// Payment requests issued ahead, handed to the app's Request screen.
    pub pool: Vec<String>,
    /// Sent payments by wallet history id.
    pub payments: BTreeMap<u64, Payment>,
    /// Other bots, by address.
    pub peers: BTreeMap<String, Peer>,
    /// Requests other bots sent, oldest first.
    pub inbox: Vec<InboxEntry>,
    pub next_inbox: u64,
}

/// The state and the file it lives in.
#[derive(Debug)]
pub struct Store {
    path: PathBuf,
    pub state: State,
}

impl Store {
    pub fn open(path: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let path = path.into();
        let state = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("reading bot state {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self { path, state })
    }

    /// Write the state whole, through a temporary file and a rename.
    pub fn save(&self) -> anyhow::Result<()> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&self.state)?)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

/// The `n=` display name in a Delta Chat invite link, percent-decoded: what
/// a wallet met through a request is called before it says anything.
pub fn name_of(link: &str) -> Option<String> {
    let fragment = link.split_once('#')?.1;
    fragment
        .split('&')
        .find_map(|kv| kv.strip_prefix("n="))
        .map(percent_decode)
        .filter(|n| !n.is_empty())
}

/// An `https://i.delta.chat/#…` invite as the `OPENPGP4FPR:` link Delta Chat
/// Desktop registers a URL handler for: the prefix swapped and the first `&`
/// of the fragment turned into `#`, as core's own decoder does in reverse.
pub fn openpgp4fpr_of(link: &str) -> Option<String> {
    let fragment = link
        .strip_prefix("https://i.delta.chat/#")
        .or_else(|| link.strip_prefix("https://i.delta.chat#"))?;
    Some(format!("OPENPGP4FPR:{}", fragment.replacen('&', "#", 1)))
}

/// The `a=` address in a Delta Chat invite link, percent-decoded: what
/// identifies a peer across the link's changing auth codes.
pub fn addr_of(link: &str) -> Option<String> {
    let fragment = link.split_once('#')?.1;
    fragment
        .split('&')
        .find_map(|kv| kv.strip_prefix("a="))
        .map(percent_decode)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_links_name_their_address() {
        assert_eq!(
            addr_of(
                "https://i.delta.chat/#ABCD&v=3&i=x&s=y&a=bot%40nine.testrun.org&n=Bob%27s+wallet"
            ),
            Some("bot@nine.testrun.org".into())
        );
        assert_eq!(addr_of("https://example.org/"), None);
    }

    #[test]
    fn invite_links_convert_to_the_desktop_scheme() {
        assert_eq!(
            openpgp4fpr_of("https://i.delta.chat/#ABCD&v=3&i=x&s=y&a=bot%40nine.testrun.org&n=Bob"),
            Some("OPENPGP4FPR:ABCD#v=3&i=x&s=y&a=bot%40nine.testrun.org&n=Bob".into())
        );
        assert_eq!(openpgp4fpr_of("https://example.org/#x&y"), None);
    }
}
