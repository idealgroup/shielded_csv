//! `glass-bridge`: a stateless Delta Chat bot for wallets that run inside
//! their owner's chat app (the bridge variant of the chat wallet, see
//! `docs/chat-wallet.md`). Anyone can host one. It does two things and keeps
//! nothing of its own:
//!
//! - **Proxy.** A wallet mini-app has no network. Its HTTP calls to the node
//!   (publisher, vRPC, archive, validator) arrive as webxdc status updates
//!   and are made here, against an allowlist from `glass_coins.toml`.
//! - **Relay.** Requests, proofs and contact cards go from one owner's app to
//!   another's by Delta Chat address, with a clickable line in the chat.
//!
//! Everything it needs it reads from its own Delta Chat account: which chats
//! it is in, which calls it already answered (its replies sit next to the
//! requests), who is behind an address. No keys, no wallet state, no file.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, bail};
use base64::Engine as _;
use clap::Parser;
use deltachat::chat::{self, Chat, ChatId, ChatItem};
use deltachat::config::Config;
use deltachat::constants::Chattype;
use deltachat::contact::{Contact, ContactId, Origin};
use deltachat::context::{Context, ContextBuilder};
use deltachat::message::{Message, MsgId, Viewtype};
use deltachat::webxdc::StatusUpdateSerial;
use deltachat::{EventEmitter, EventType, securejoin};
use glass_cli::wallet::{NetworkOverrides, network_from};
use glass_wallet::request::PaymentRequest;
use serde::Deserialize;
use serde_json::{Value, json};

const SETUP_TIMEOUT: Duration = Duration::from_secs(180);
/// What a contact card looks like; parsed back when an owner forwards one.
const CARD_PREFIX: &str = "Shielded Wallet contact:";
const WELCOME: &str = "This is your Shielded Wallet. Open the app above to create your wallet; \
    it stays on this device, and the bridge only carries its messages.";

#[derive(Parser, Debug)]
#[command(
    name = "glass-bridge",
    about = "A stateless bridge for Shielded Wallets that run inside Delta Chat"
)]
struct Args {
    /// `glass_coins.toml`: the node whose services the bridge proxies (its
    /// `[wallet]` endpoints, or the service sections), as for `glass wallet`.
    #[arg(long)]
    config: Option<PathBuf>,
    /// The bridge's Delta Chat account directory.
    #[arg(long, default_value = ".data/bridge.dc")]
    dc_dir: PathBuf,
    /// The bridge's display name in Delta Chat.
    #[arg(long, default_value = "Shielded Wallet")]
    name: String,
    /// A `dcaccount:` URL of a chatmail relay, used on the first run.
    #[arg(long, default_value = "dcaccount:https://nine.testrun.org/new")]
    chatmail: String,
    /// The bridge variant of the mini-app, sent into every new chat.
    #[arg(long, default_value = "web/dist-xdc-bridge/shielded-wallet-bridge.xdc")]
    xdc: PathBuf,
}

struct Bridge {
    ctx: Context,
    xdc: PathBuf,
    /// Base URLs the proxy may call.
    allow: Vec<String>,
    http: reqwest::Client,
    /// Per app message: the status update serials already seen, so a call is
    /// answered once. Rebuilt from the chat after a restart.
    seen: HashMap<u32, (u32, HashSet<String>)>,
    /// Per chat: the app message in it (derivable, cached).
    apps: HashMap<u32, MsgId>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let file = glass_node::config::Config::load(args.config.as_deref())?;
    let network = network_from(&file, NetworkOverrides::default())?;
    let allow: Vec<String> = [
        Some(network.publisher.clone()),
        network.vrpc.clone(),
        network.archive.clone(),
        network.validator_url.clone(),
    ]
    .into_iter()
    .flatten()
    .map(|u| u.trim_end_matches('/').to_owned())
    .collect();
    if !args.xdc.is_file() {
        bail!(
            "no mini-app at {}: build it with `npm run build:xdc-bridge` in web/, or pass --xdc",
            args.xdc.display()
        );
    }

    std::fs::create_dir_all(&args.dc_dir)?;
    let ctx = ContextBuilder::new(args.dc_dir.join("dc.sqlite"))
        .open()
        .await
        .context("opening the Delta Chat account")?;
    let emitter = ctx.get_event_emitter();
    ctx.set_config(Config::Bot, Some("1")).await?;
    ctx.set_config(Config::Displayname, Some(&args.name))
        .await?;
    if !ctx.is_configured().await? {
        eprintln!("bridge: creating the account on {}", args.chatmail);
        ctx.add_transport_from_qr(&args.chatmail)
            .await
            .context("creating the account on the chatmail relay")?;
        wait_for(&emitter, SETUP_TIMEOUT, |e| match e {
            EventType::ConfigureProgress { progress: 1000, .. } => Some(Ok(())),
            EventType::ConfigureProgress {
                progress: 0,
                comment,
            } => Some(Err(anyhow::anyhow!(
                "account creation failed: {}",
                comment.clone().unwrap_or_default()
            ))),
            _ => None,
        })
        .await??;
    }
    ctx.start_io().await;
    let addr = ctx.get_primary_self_addr().await?;
    let invite = securejoin::get_securejoin_qr(&ctx, None).await?;
    eprintln!("bridge: this bridge is {addr}");
    eprintln!("bridge: invite link (anyone who joins gets a wallet): {invite}");
    eprintln!("bridge: proxying {}", allow.join(", "));

    let mut bridge = Bridge {
        ctx,
        xdc: args.xdc,
        allow,
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()?,
        seen: HashMap::new(),
        apps: HashMap::new(),
    };
    while let Some(event) = emitter.recv().await {
        bridge.on_event(event.typ).await;
    }
    Ok(())
}

impl Bridge {
    async fn on_event(&mut self, event: EventType) {
        match event {
            EventType::IncomingMsg { chat_id, msg_id } => {
                if let Err(e) = self.on_incoming(chat_id, msg_id).await {
                    eprintln!("bridge: incoming message: {e}");
                }
            }
            EventType::WebxdcStatusUpdate { msg_id, .. } => {
                if let Err(e) = self.on_updates(msg_id).await {
                    eprintln!("bridge: app updates: {e}");
                }
            }
            // Someone joined through the invite: they get the app at once.
            EventType::SecurejoinInviterProgress {
                contact_id,
                chat_id,
                ..
            } if contact_id != ContactId::SELF => {
                if let Err(e) = self.ensure_app(chat_id).await {
                    eprintln!("bridge: sending the app: {e}");
                }
            }
            EventType::Error(e) => eprintln!("bridge: core error: {e}"),
            _ => {}
        }
    }

    /// The owner of a 1:1 chat with the bridge.
    async fn peer_of(&self, chat_id: ChatId) -> anyhow::Result<Contact> {
        let id = chat::get_chat_contacts(&self.ctx, chat_id)
            .await?
            .into_iter()
            .find(|c| *c != ContactId::SELF)
            .context("the chat has no contact")?;
        Contact::get_by_id(&self.ctx, id).await
    }

    /// The app message in a chat, sent now if there is none: the one webxdc
    /// message from the bridge itself.
    async fn ensure_app(&mut self, chat_id: ChatId) -> anyhow::Result<MsgId> {
        if let Some(id) = self.apps.get(&chat_id.to_u32()) {
            return Ok(*id);
        }
        for item in chat::get_chat_msgs(&self.ctx, chat_id).await? {
            if let ChatItem::Message { msg_id } = item
                && let Ok(msg) = Message::load_from_db(&self.ctx, msg_id).await
                && msg.get_viewtype() == Viewtype::Webxdc
                && msg.get_from_id() == ContactId::SELF
            {
                self.apps.insert(chat_id.to_u32(), msg_id);
                return Ok(msg_id);
            }
        }
        let mut msg = Message::new(Viewtype::Webxdc);
        msg.set_file_and_deduplicate(&self.ctx, &self.xdc, Some("shielded-wallet.xdc"), None)
            .with_context(|| format!("reading the mini-app {}", self.xdc.display()))?;
        msg.set_text(WELCOME.to_owned());
        let msg_id = chat::send_msg(&self.ctx, chat_id, &mut msg).await?;
        self.apps.insert(chat_id.to_u32(), msg_id);
        // The app needs to know its owner's address: it stamps requests with it.
        let peer = self.peer_of(chat_id).await?;
        self.push(
            msg_id,
            json!({ "me": peer.get_addr(), "name": peer.get_display_name() }),
            None,
        )
        .await;
        eprintln!("bridge: app sent to {}", peer.get_addr());
        Ok(msg_id)
    }

    /// A status update into an app: `payload` under `push`, with an optional
    /// `info` line the owner sees in the chat and can click to open the app.
    async fn push(&self, app: MsgId, payload: Value, info: Option<String>) {
        let mut update = json!({ "payload": { "push": payload } });
        if let Some(info) = info {
            update["info"] = Value::String(info);
        }
        if let Err(e) = self
            .ctx
            .send_webxdc_status_update(app, &update.to_string())
            .await
        {
            eprintln!("bridge: sending an update: {e}");
        }
    }

    async fn reply(&self, app: MsgId, req: &Value, result: Result<Value, String>) {
        let payload = match result {
            Ok(ok) => json!({ "res": req, "ok": ok }),
            Err(err) => json!({ "res": req, "err": err }),
        };
        if let Err(e) = self
            .ctx
            .send_webxdc_status_update(app, &json!({ "payload": payload }).to_string())
            .await
        {
            eprintln!("bridge: answering a call: {e}");
        }
    }

    /// Answer every call in an app instance that has no answer of ours yet.
    async fn on_updates(&mut self, app: MsgId) -> anyhow::Result<()> {
        let msg = Message::load_from_db(&self.ctx, app).await?;
        if msg.get_viewtype() != Viewtype::Webxdc || msg.get_from_id() != ContactId::SELF {
            return Ok(());
        }
        let chat_id = msg.get_chat_id();
        let chat = Chat::load_from_db(&self.ctx, chat_id).await?;
        if chat.typ != Chattype::Single {
            return Ok(());
        }
        self.apps.insert(chat_id.to_u32(), app);
        #[derive(Deserialize)]
        struct Item {
            serial: u32,
            payload: Value,
        }
        // Cold cache: read everything and note which calls we answered.
        let (from, mut answered) = self.seen.remove(&app.to_u32()).unwrap_or_default();
        let updates = self
            .ctx
            .get_webxdc_status_updates(app, StatusUpdateSerial::new(from))
            .await?;
        let items: Vec<Item> = serde_json::from_str(&updates)?;
        let mut last = from;
        if from == 0 {
            for item in &items {
                if let Some(res) = item.payload.get("res") {
                    answered.insert(res.to_string());
                }
            }
        }
        let peer = self.peer_of(chat_id).await?;
        for item in &items {
            last = last.max(item.serial);
            let Some(req) = item.payload.get("req") else {
                continue;
            };
            if !answered.insert(req.to_string()) {
                continue;
            }
            let call = item.payload["call"].as_str().unwrap_or_default().to_owned();
            let args = item.payload["args"].as_array().cloned().unwrap_or_default();
            let result = self.dispatch(&call, &args, &peer, app).await;
            eprintln!(
                "bridge: {} {call} → {}",
                peer.get_addr(),
                match &result {
                    Ok(_) => "ok".to_owned(),
                    Err(e) => format!("error: {e}"),
                }
            );
            self.reply(app, req, result).await;
        }
        self.seen.insert(app.to_u32(), (last, answered));
        Ok(())
    }

    async fn dispatch(
        &mut self,
        call: &str,
        args: &[Value],
        peer: &Contact,
        app: MsgId,
    ) -> Result<Value, String> {
        match call {
            "http" => self.proxy(args.first().unwrap_or(&Value::Null)).await,
            "me" => Ok(json!({ "addr": peer.get_addr(), "name": peer.get_display_name() })),
            "card" => Ok(Value::from(card(peer.get_display_name(), peer.get_addr()))),
            "relay" => {
                let a = args.first().unwrap_or(&Value::Null);
                let to = a["to"].as_str().ok_or("relay needs `to`")?.to_owned();
                let payload = a.get("payload").cloned().ok_or("relay needs `payload`")?;
                self.relay(peer, &to, payload).await?;
                Ok(Value::Bool(true))
            }
            "ping" => {
                let _ = app;
                Ok(Value::Bool(true))
            }
            other => Err(format!("unknown call {other}")),
        }
    }

    /// One HTTP call to the node on the app's behalf.
    async fn proxy(&self, a: &Value) -> Result<Value, String> {
        let url = a["url"].as_str().ok_or("http needs `url`")?;
        if !self
            .allow
            .iter()
            .any(|base| url == base || url.starts_with(&format!("{base}/")))
        {
            return Err(format!("{url} is not one of this bridge's node services"));
        }
        let method = a["method"].as_str().unwrap_or("GET").to_uppercase();
        let method: reqwest::Method = method.parse().map_err(|_| "bad method")?;
        let mut req = self.http.request(method, url);
        if let Some(headers) = a["headers"].as_object() {
            for (k, v) in headers {
                if let Some(v) = v.as_str()
                    && k.eq_ignore_ascii_case("content-type")
                {
                    req = req.header(k, v);
                }
            }
        }
        if let Some(body) = a["body"].as_str() {
            req = req.body(body.to_owned());
        } else if let Some(b64) = a["body_b64"].as_str() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| e.to_string())?;
            req = req.body(bytes);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        let mut out = json!({ "status": status, "content_type": content_type });
        match std::str::from_utf8(&bytes) {
            Ok(text) if !content_type.starts_with("application/octet-stream") => {
                out["body"] = Value::String(text.to_owned());
            }
            _ => {
                out["body_b64"] =
                    Value::String(base64::engine::general_purpose::STANDARD.encode(&bytes));
            }
        }
        Ok(out)
    }

    /// Deliver a payload from one owner's app to another's, by address.
    async fn relay(&mut self, from: &Contact, to: &str, payload: Value) -> Result<(), String> {
        let contact = Contact::lookup_id_by_addr(&self.ctx, to, Origin::Unknown)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("that person has no wallet on this bridge")?;
        let chat_id = ChatId::lookup_by_contact(&self.ctx, contact)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("that person has no wallet on this bridge")?;
        let app = self.ensure_app(chat_id).await.map_err(|e| e.to_string())?;
        let name = from.get_display_name().to_owned();
        let amount = payload["amount"]
            .as_u64()
            .map_or("any amount".to_owned(), |a| a.to_string());
        let info = if payload.get("request").is_some() {
            Some(format!("{name} asks for {amount}"))
        } else if payload.get("proof").is_some() {
            Some(format!("{name} paid you {amount}"))
        } else if payload.get("contact").is_some() {
            Some(format!("{name} added you as a contact"))
        } else {
            None
        };
        let mut pushed = payload;
        pushed["from"] = Value::String(from.get_addr().to_owned());
        pushed["name"] = Value::String(name);
        self.push(app, pushed, info).await;
        Ok(())
    }

    /// A message from an owner in their chat: a forwarded contact card or
    /// request goes to their app; so does a proof file from a CLI user.
    async fn on_incoming(&mut self, chat_id: ChatId, msg_id: MsgId) -> anyhow::Result<()> {
        let msg = Message::load_from_db(&self.ctx, msg_id).await?;
        if msg.get_from_id() == ContactId::SELF {
            return Ok(());
        }
        let chat = Chat::load_from_db(&self.ctx, chat_id).await?;
        if chat.typ != Chattype::Single {
            return Ok(());
        }
        if chat.is_contact_request() {
            chat_id.accept(&self.ctx).await?;
        }
        let app = self.ensure_app(chat_id).await?;
        let text = match msg.get_file(&self.ctx) {
            Some(path)
                if msg
                    .get_filename()
                    .is_some_and(|n| n.ends_with(".glassproof") || n.ends_with(".proof")) =>
            {
                std::fs::read_to_string(path)?
            }
            Some(_) => return Ok(()),
            None => msg.get_text(),
        };
        if let Some((name, addr)) = parse_card(&text) {
            self.push(
                app,
                json!({ "contact": { "addr": addr, "name": name } }),
                Some(format!("{name} is now a contact")),
            )
            .await;
            return Ok(());
        }
        if let Some(request) = find_request(&text) {
            let amount = request
                .amount
                .map_or("any amount".to_owned(), |a| a.0.to_string());
            self.push(
                app,
                json!({ "request": request.encode()?, "amount": request.amount.map(|a| a.0) }),
                Some(format!("A request for {amount} was forwarded to you")),
            )
            .await;
            return Ok(());
        }
        let t = text.trim();
        if t.len() >= 64 && t.chars().all(|c| c.is_ascii_hexdigit()) {
            self.push(
                app,
                json!({ "proof": t }),
                Some("A coin proof arrived".to_owned()),
            )
            .await;
        }
        Ok(())
    }
}

/// The contact card an owner shares into a chat; the recipient forwards it
/// to their own wallet chat.
fn card(name: &str, addr: &str) -> String {
    format!(
        "{CARD_PREFIX} {name} <{addr}>. Forward this message to your Shielded Wallet chat \
         to add them as a contact."
    )
}

/// `(name, address)` from a card, if the text is one.
fn parse_card(text: &str) -> Option<(String, String)> {
    let rest = text.trim().strip_prefix(CARD_PREFIX)?.trim_start();
    let (name, tail) = rest.split_once('<')?;
    let (addr, _) = tail.split_once('>')?;
    let (name, addr) = (name.trim(), addr.trim());
    if name.is_empty() || !addr.contains('@') {
        return None;
    }
    Some((name.to_owned(), addr.to_owned()))
}

/// The first payment request in a message, if any.
fn find_request(text: &str) -> Option<PaymentRequest> {
    text.split_whitespace().find_map(|word| {
        let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != ':' && c != '+');
        let word = word
            .strip_prefix("web+scsv:")
            .or_else(|| word.strip_prefix("scsv:"))
            .unwrap_or(word);
        let lower = word.to_ascii_lowercase();
        if !(lower.starts_with("scsv1")
            || lower.starts_with("tscsv1")
            || lower.starts_with("rscsv1"))
        {
            return None;
        }
        PaymentRequest::decode(word).ok()
    })
}

/// Consume events until `pick` returns something, or `timeout` passes.
async fn wait_for<T>(
    emitter: &EventEmitter,
    timeout: Duration,
    mut pick: impl FnMut(&EventType) -> Option<T>,
) -> anyhow::Result<T> {
    tokio::time::timeout(timeout, async {
        while let Some(event) = emitter.recv().await {
            if let Some(t) = pick(&event.typ) {
                return Ok(t);
            }
        }
        bail!("the event stream ended")
    })
    .await
    .context("timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cards_round_trip() {
        let text = card("Alice", "alice@nine.testrun.org");
        assert_eq!(
            parse_card(&text),
            Some(("Alice".into(), "alice@nine.testrun.org".into()))
        );
        assert_eq!(parse_card("hello"), None);
        assert_eq!(parse_card("Shielded Wallet contact: <x>"), None);
    }

    #[test]
    fn requests_are_found() {
        use glass_core::resource::id::Address;
        use glass_wallet::request::Chain;
        let r = PaymentRequest::new(Chain::Test, Address([1; 32]));
        let s = r.encode().unwrap();
        assert_eq!(find_request(&format!("pay me: scsv:{s}")), Some(r));
        assert_eq!(find_request("nothing here"), None);
    }
}
