//! `glass-bridge`: a stateless Delta Chat bot for wallets that run inside
//! their owner's chat app (the bridge variant of the chat wallet, see
//! `docs/chat-wallet.md`). Anyone can host one. It does two things and keeps
//! nothing of its own:
//!
//! - **Proxy.** A wallet mini-app has no network. Its HTTP calls to the node
//!   (publisher, vRPC, archive, validator) arrive as webxdc status updates
//!   and are made here, against an allowlist from `glass_coins.toml`.
//! - **Relay.** Encrypted payloads go from one owner's app to another's by
//!   Delta Chat address, here or through the recipient's own bridge, with a
//!   clickable line in the chat that names only the kind of payload.
//!
//! Everything it needs it reads from its own Delta Chat account: which chats
//! it is in, which calls were already answered (any bridge's replies sit next
//! to the requests), who is behind an address. No keys, no wallet state, no
//! file. Several bridges can share one group with an owner: the first to
//! answer a call wins, the others skip it.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, bail};
use base64::Engine as _;
use clap::Parser;
use deltachat::chat::{self, Chat, ChatId, ChatItem};
use deltachat::chatlist::Chatlist;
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
/// A payload handed from one bridge to another, as a text message.
const ENVELOPE_PREFIX: &str = "glass-bridge/1 ";
/// The owner's backup, as the app names it: the keyfile encrypted under
/// the 12 words, kept in the wallet chat; Restore asks for the latest.
const BACKUP_NAME: &str = "shielded-wallet-backup.enc";
const BACKUP_TEXT: &str = "Shielded Wallet backup. It opens only with the 12 words; Restore in the app \
    finds the latest one here.";
const WELCOME: &str = "This is your Shielded Wallet. Open the app above to create your wallet; \
    it stays on this device, and the bridge only carries its messages.";
/// The group an owner's wallet lives in, made by the bridge on first contact.
const WALLET_GROUP: &str = "Shielded Wallet";
/// Said once in the owner's own chat with the bridge, when the group is made.
const GROUP_NOTE: &str = "Your wallet is in our group \"Shielded Wallet\": that chat is yours, and \
    stays with you whatever happens to me. Forward contact cards and payment requests there, \
    or to me here. Send /wallet for a fresh wallet.";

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

/// A payload for an owner on another bridge, waiting for that bridge's
/// handshake.
struct Handoff {
    envelope: String,
}

struct Bridge {
    ctx: Context,
    xdc: PathBuf,
    /// This bridge's own invite link: in every owner's first push, so their
    /// requests can say which bridge reaches them.
    invite: String,
    /// This bridge's own address: the card is a `mailto:` to it, so its
    /// reader's click opens a chat with the bridge, the card as the draft.
    addr: String,
    /// Base URLs the proxy may call.
    allow: Vec<String>,
    http: reqwest::Client,
    /// Per app message: the last serial read and the calls already answered
    /// (by anyone). Rebuilt from the chat after a restart.
    seen: HashMap<u32, (u32, HashSet<String>)>,
    /// Per chat: the app message in it (derivable, cached).
    apps: HashMap<u32, MsgId>,
    /// Per owner: the chat their wallet lives in (derivable, cached).
    wallets: HashMap<ContactId, ChatId>,
    /// Messaging keys seen in clear on relays and cards, by owner: a relay
    /// to an address that has moved still finds its wallet by `to_key`.
    /// Rebuilt from the apps' update streams after a restart.
    keys: HashMap<String, ContactId>,
    /// Per app: the owner address it was last told (`push.me`), so a
    /// changed address is pushed again.
    told: HashMap<u32, String>,
    /// Other bridges whose invites were joined this run and whose handshake
    /// has not finished, by the chat the join created, with what waits.
    joining: HashMap<ChatId, (String, Vec<Handoff>)>,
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
        invite,
        addr,
        allow,
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()?,
        seen: HashMap::new(),
        apps: HashMap::new(),
        wallets: HashMap::new(),
        keys: HashMap::new(),
        told: HashMap::new(),
        joining: HashMap::new(),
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
            // Someone joined through the invite: they get their wallet group
            // and the app in it at once.
            EventType::SecurejoinInviterProgress {
                contact_id,
                chat_id,
                progress: 1000,
                ..
            } if contact_id != ContactId::SELF => {
                if let Err(e) = self.welcome(chat_id).await {
                    eprintln!("bridge: sending the app: {e}");
                }
            }
            // Another bridge's invite we joined is through: send what waited.
            EventType::SecurejoinJoinerProgress {
                contact_id,
                progress: 1000,
            } => {
                if let Ok(Some(chat_id)) = ChatId::lookup_by_contact(&self.ctx, contact_id).await
                    && let Some((_, waiting)) = self.joining.remove(&chat_id)
                {
                    for handoff in waiting {
                        if let Err(e) =
                            chat::send_text_msg(&self.ctx, chat_id, handoff.envelope).await
                        {
                            eprintln!("bridge: handing a payload to another bridge: {e}");
                        }
                    }
                }
            }
            EventType::Error(e) => eprintln!("bridge: core error: {e}"),
            _ => {}
        }
    }

    /// The person in a chat with the bridge: the one member who is not a bot.
    /// A group is accepted when it has exactly one such member, so several
    /// bridges can serve one owner together.
    async fn peer_of(&self, chat_id: ChatId) -> anyhow::Result<Contact> {
        let mut people = Vec::new();
        for id in chat::get_chat_contacts(&self.ctx, chat_id).await? {
            if id == ContactId::SELF {
                continue;
            }
            let contact = Contact::get_by_id(&self.ctx, id).await?;
            if !contact.is_bot() {
                people.push(contact);
            }
        }
        match people.len() {
            1 => Ok(people.pop().expect("one")),
            0 => bail!("the chat has no person in it"),
            n => bail!("the chat has {n} people; a wallet chat has one owner"),
        }
    }

    /// A person who just reached the bridge through its invite: their wallet
    /// group, made now if they have none, with the app in it, and a word in
    /// their own chat with the bridge saying where the wallet is.
    async fn welcome(&mut self, chat_id: ChatId) -> anyhow::Result<()> {
        let owner = self.peer_of(chat_id).await?;
        let (home, made) = self.wallet_chat(&owner).await?;
        self.ensure_app(home).await?;
        if made {
            chat::send_text_msg(&self.ctx, chat_id, GROUP_NOTE.to_owned()).await?;
        }
        Ok(())
    }

    /// The chat an owner's wallet lives in, and whether it was made just now:
    /// a group of the owner and bots. The bridge makes it on first contact;
    /// the owner can make one too, and add bridges to it or drop them, and
    /// it stays theirs when a bridge goes. Among their chats, the most
    /// recently active group with an app wins, then their own chat with the
    /// bridge when the app is there (wallets from before groups), then a
    /// group of theirs still waiting for an app.
    async fn wallet_chat(&mut self, owner: &Contact) -> anyhow::Result<(ChatId, bool)> {
        if let Some(home) = self.wallets.get(&owner.id).copied()
            && self.peer_of(home).await.is_ok_and(|p| p.id == owner.id)
        {
            return Ok((home, false));
        }
        let list = Chatlist::try_load(&self.ctx, 0, None, Some(owner.id)).await?;
        let (mut single, mut empty_group) = (None, None);
        for i in 0..list.len() {
            let chat_id = list.get_chat_id(i)?;
            let chat = Chat::load_from_db(&self.ctx, chat_id).await?;
            if !matches!(chat.typ, Chattype::Single | Chattype::Group)
                || !self.peer_of(chat_id).await.is_ok_and(|p| p.id == owner.id)
            {
                continue;
            }
            let has_app = self.find_app(chat_id).await?.is_some();
            match (chat.typ, has_app) {
                (Chattype::Group, true) => {
                    self.wallets.insert(owner.id, chat_id);
                    return Ok((chat_id, false));
                }
                (Chattype::Single, true) => single.get_or_insert(chat_id),
                (Chattype::Group, false) => empty_group.get_or_insert(chat_id),
                _ => continue,
            };
        }
        if let Some(home) = single.or(empty_group) {
            self.wallets.insert(owner.id, home);
            return Ok((home, false));
        }
        Ok((self.make_group(owner).await?, true))
    }

    /// A wallet group for an owner, made now.
    async fn make_group(&mut self, owner: &Contact) -> anyhow::Result<ChatId> {
        let home = chat::create_group(&self.ctx, WALLET_GROUP).await?;
        if let Err(e) = chat::add_contact_to_chat(&self.ctx, home, owner.id).await {
            // Not left behind empty.
            let _ = home.delete(&self.ctx).await;
            return Err(e);
        }
        self.wallets.insert(owner.id, home);
        eprintln!("bridge: wallet group made for {}", owner.get_addr());
        Ok(home)
    }

    /// The app message in a chat: the latest webxdc from any bot (another
    /// bridge's counts, in a shared group; after `/wallet`, the fresh one).
    async fn find_app(&self, chat_id: ChatId) -> anyhow::Result<Option<MsgId>> {
        let mut found = None;
        for item in chat::get_chat_msgs(&self.ctx, chat_id).await? {
            if let ChatItem::Message { msg_id } = item
                && let Ok(msg) = Message::load_from_db(&self.ctx, msg_id).await
                && msg.get_viewtype() == Viewtype::Webxdc
                && self.sent_by_a_bot(&msg).await
            {
                found = Some(msg_id);
            }
        }
        Ok(found)
    }

    /// The app message in a chat, sent now if there is none.
    async fn ensure_app(&mut self, chat_id: ChatId) -> anyhow::Result<MsgId> {
        if let Some(id) = self.apps.get(&chat_id.to_u32()) {
            return Ok(*id);
        }
        if let Some(msg_id) = self.find_app(chat_id).await? {
            self.apps.insert(chat_id.to_u32(), msg_id);
            return Ok(msg_id);
        }
        self.send_app(chat_id).await
    }

    /// A fresh app into a chat, whatever is there already: each instance is
    /// its own wallet, so this is what `/wallet` asks for.
    async fn send_app(&mut self, chat_id: ChatId) -> anyhow::Result<MsgId> {
        let mut msg = Message::new(Viewtype::Webxdc);
        msg.set_file_and_deduplicate(&self.ctx, &self.xdc, Some("shielded-wallet.xdc"), None)
            .with_context(|| format!("reading the mini-app {}", self.xdc.display()))?;
        msg.set_text(WELCOME.to_owned());
        let msg_id = chat::send_msg(&self.ctx, chat_id, &mut msg).await?;
        self.apps.insert(chat_id.to_u32(), msg_id);
        self.seen.remove(&msg_id.to_u32());
        // The app needs its owner's address (it stamps requests with it) and
        // this bridge's invite (so others can reach the owner through it).
        let peer = self.peer_of(chat_id).await?;
        self.push(
            msg_id,
            json!({
                "me": peer.get_addr(),
                "name": peer.get_display_name(),
                "bridge": self.invite,
            }),
            None,
        )
        .await;
        eprintln!("bridge: app sent to {}", peer.get_addr());
        Ok(msg_id)
    }

    async fn sent_by_a_bot(&self, msg: &Message) -> bool {
        let from = msg.get_from_id();
        if from == ContactId::SELF {
            return true;
        }
        Contact::get_by_id(&self.ctx, from)
            .await
            .is_ok_and(|c| c.is_bot())
    }

    /// A status update into an app: `payload` under `push`, with an optional
    /// `info` line the owner sees in the chat and can click to open the app.
    /// The line also goes as a plain text message, which is what raises a
    /// notification on the owner's device; an info line alone does not.
    async fn push(&self, app: MsgId, payload: Value, info: Option<String>) {
        let mut update = json!({ "payload": { "push": payload } });
        if let Some(info) = &info {
            update["info"] = Value::String(info.clone());
        }
        if let Err(e) = self
            .ctx
            .send_webxdc_status_update(app, &update.to_string())
            .await
        {
            eprintln!("bridge: sending an update: {e}");
        }
        if let Some(info) = info
            && let Ok(msg) = Message::load_from_db(&self.ctx, app).await
            && let Err(e) = chat::send_text_msg(&self.ctx, msg.get_chat_id(), info).await
        {
            eprintln!("bridge: sending the notice: {e}");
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

    /// Answer every call in an app instance that nobody has answered yet.
    async fn on_updates(&mut self, app: MsgId) -> anyhow::Result<()> {
        let msg = Message::load_from_db(&self.ctx, app).await?;
        if msg.get_viewtype() != Viewtype::Webxdc || !self.sent_by_a_bot(&msg).await {
            return Ok(());
        }
        let chat_id = msg.get_chat_id();
        let chat = Chat::load_from_db(&self.ctx, chat_id).await?;
        if !matches!(chat.typ, Chattype::Single | Chattype::Group) {
            return Ok(());
        }
        self.apps.insert(chat_id.to_u32(), app);
        #[derive(Deserialize)]
        struct Item {
            serial: u32,
            payload: Value,
        }
        let (from, mut answered) = self.seen.remove(&app.to_u32()).unwrap_or_default();
        let updates = self
            .ctx
            .get_webxdc_status_updates(app, StatusUpdateSerial::new(from))
            .await?;
        let items: Vec<Item> = serde_json::from_str(&updates)?;
        let mut last = from;
        // Replies from any bridge in the chat count as answered.
        for item in &items {
            if let Some(res) = item.payload.get("res") {
                answered.insert(res.to_string());
            }
        }
        let peer = self.peer_of(chat_id).await?;
        for item in &items {
            last = last.max(item.serial);
            if let Some(me) = item.payload["push"]["me"].as_str() {
                self.told.insert(app.to_u32(), me.to_owned());
            }
            let Some(req) = item.payload.get("req") else {
                continue;
            };
            if let Some(key) = item.payload["args"][0]["payload"]["from_key"].as_str() {
                self.keys.insert(key.to_owned(), peer.id);
            }
            if !answered.insert(req.to_string()) {
                continue;
            }
            let call = item.payload["call"].as_str().unwrap_or_default().to_owned();
            let args = item.payload["args"].as_array().cloned().unwrap_or_default();
            let result = self.dispatch(&call, &args, &peer).await;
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
        // The owner's address moved (their key stayed): the app is told, so
        // its requests and cards name the address that reaches them now.
        if self
            .told
            .get(&app.to_u32())
            .is_some_and(|was| was != peer.get_addr())
        {
            eprintln!("bridge: {} moved; the app is told", peer.get_addr());
            self.told.insert(app.to_u32(), peer.get_addr().to_owned());
            self.push(
                app,
                json!({
                    "me": peer.get_addr(),
                    "name": peer.get_display_name(),
                    "bridge": self.invite,
                }),
                None,
            )
            .await;
        }
        Ok(())
    }

    async fn dispatch(
        &mut self,
        call: &str,
        args: &[Value],
        peer: &Contact,
    ) -> Result<Value, String> {
        let a = args.first().cloned().unwrap_or(Value::Null);
        match call {
            "http" => self.proxy(&a).await,
            "me" => Ok(json!({
                "addr": peer.get_addr(),
                "name": peer.get_display_name(),
                "bridge": self.invite,
            })),
            "card" => {
                let key = a["key"].as_str().ok_or("card needs the wallet's `key`")?;
                let to = a["to"].as_str();
                if key.len() != 64 || !key.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err("`key` is not a 32-byte hex public key".into());
                }
                self.keys.insert(key.to_owned(), peer.id);
                let text = card(
                    peer.get_display_name(),
                    peer.get_addr(),
                    key,
                    &self.invite,
                    to,
                );
                // Forwardable as it is (every Delta Chat), and with a link
                // that drafts it into the reader's bridge chat where
                // `mailto:` links open in the app (Desktop).
                Ok(Value::from(format!(
                    "{text}\nOr tap, on a computer: {}",
                    mailto(&self.addr, &text)
                )))
            }
            "relay" => {
                let to = a["to"].as_str().ok_or("relay needs `to`")?.to_owned();
                let to_key = a["to_key"].as_str().map(str::to_owned);
                let via = a["via"].as_str().map(str::to_owned);
                let payload = a.get("payload").cloned().ok_or("relay needs `payload`")?;
                self.relay(peer, &to, to_key.as_deref(), via.as_deref(), payload)
                    .await?;
                Ok(Value::Bool(true))
            }
            // The backup, into the wallet chat as a file: no chat to pick,
            // and every device of the owner has it. The bridge keeps only
            // what it cannot read.
            "backup" => {
                let b64 = a["base64"].as_str().ok_or("backup needs `base64`")?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|e| format!("backup is not base64: {e}"))?;
                if bytes.len() > 1 << 20 {
                    return Err("backup is too large".into());
                }
                let (home, _) = self.wallet_chat(peer).await.map_err(|e| e.to_string())?;
                let mut msg = Message::new(Viewtype::File);
                msg.set_file_from_bytes(&self.ctx, BACKUP_NAME, &bytes, None)
                    .map_err(|e| e.to_string())?;
                msg.set_text(BACKUP_TEXT.to_owned());
                chat::send_msg(&self.ctx, home, &mut msg)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(Value::Bool(true))
            }
            // The latest backup in the wallet chat, or null.
            "backup_latest" => {
                let (home, _) = self.wallet_chat(peer).await.map_err(|e| e.to_string())?;
                let items = chat::get_chat_msgs(&self.ctx, home)
                    .await
                    .map_err(|e| e.to_string())?;
                for item in items.into_iter().rev() {
                    if let ChatItem::Message { msg_id } = item
                        && let Ok(msg) = Message::load_from_db(&self.ctx, msg_id).await
                        && msg.get_filename().as_deref() == Some(BACKUP_NAME)
                        && let Some(path) = msg.get_file(&self.ctx)
                        && let Ok(bytes) = std::fs::read(path)
                    {
                        return Ok(json!({
                            "base64": base64::engine::general_purpose::STANDARD.encode(bytes),
                        }));
                    }
                }
                Ok(Value::Null)
            }
            "ping" => Ok(Value::Bool(true)),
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

    /// The line the recipient sees in their chat: the kind of payload and who
    /// sent it, never its contents (the box is encrypted to them).
    fn info_line(name: &str, payload: &Value) -> Option<String> {
        match payload["kind"].as_str() {
            Some("request") => Some(format!("{name} sent you a payment request")),
            Some("proof") => Some(format!("{name} paid you")),
            Some("ask") => Some(format!("{name} sent you a payment")),
            Some("card") => Some(format!("{name} added you as a contact")),
            _ => None,
        }
    }

    /// Deliver a payload from one owner's app to another's, by address: into
    /// their app when they are on this bridge, else handed to their bridge
    /// (`via`, its invite link) as a text envelope.
    async fn relay(
        &mut self,
        from: &Contact,
        to: &str,
        to_key: Option<&str>,
        via: Option<&str>,
        payload: Value,
    ) -> Result<(), String> {
        let name = from.get_display_name().to_owned();
        if let Some(key) = payload["from_key"].as_str() {
            self.keys.insert(key.to_owned(), from.id);
        }
        let mut owner = self.owner_by_addr(to).await;
        if owner.is_none()
            && let Some(id) = to_key.and_then(|k| self.keys.get(k)).copied()
            && let Ok(contact) = Contact::get_by_id(&self.ctx, id).await
        {
            eprintln!(
                "bridge: {to} has moved; found by key at {}",
                contact.get_addr()
            );
            owner = Some(contact);
        }
        if let Some(owner) = owner {
            let (home, _) = self.wallet_chat(&owner).await.map_err(|e| e.to_string())?;
            let app = self.ensure_app(home).await.map_err(|e| e.to_string())?;
            self.deliver(app, from.get_addr(), &name, payload).await;
            return Ok(());
        }
        // Not ours: their bridge, through its invite.
        let via = via.ok_or("that person has no wallet on this bridge, and no bridge was named")?;
        if !via.starts_with("https://i.delta.chat/#") {
            return Err("`via` is not a Delta Chat invite link".into());
        }
        let kind = payload["kind"].as_str().unwrap_or("payload").to_owned();
        let envelope = format!(
            "{ENVELOPE_PREFIX}{}",
            json!({ "to": to, "from": from.get_addr(), "name": name, "payload": payload })
        );
        let peer_addr = via
            .split('&')
            .find_map(|kv| kv.strip_prefix("a="))
            .map(|a| a.replace("%40", "@"))
            .ok_or("`via` names no address")?;
        if let Ok(Some(contact)) =
            Contact::lookup_id_by_addr(&self.ctx, &peer_addr, Origin::Unknown).await
            && let Ok(Some(chat_id)) = ChatId::lookup_by_contact(&self.ctx, contact).await
            && !self.joining.contains_key(&chat_id)
        {
            chat::send_text_msg(&self.ctx, chat_id, envelope)
                .await
                .map_err(|e| e.to_string())?;
            eprintln!("bridge: handed a {kind} to {peer_addr}");
            return Ok(());
        }
        if let Some((_, waiting)) = self.joining.values_mut().find(|(link, _)| link == via) {
            waiting.push(Handoff { envelope });
            return Ok(());
        }
        let chat_id = securejoin::join_securejoin(&self.ctx, via)
            .await
            .map_err(|e| format!("joining the other bridge: {e}"))?;
        eprintln!("bridge: joining {peer_addr} to hand over a {kind}");
        self.joining
            .insert(chat_id, (via.to_owned(), vec![Handoff { envelope }]));
        Ok(())
    }

    /// A person on this bridge, by address: one who has reached it, so has
    /// a chat with it, and is not a bot.
    /// A person is their key: the key-contact at that address (a chat is
    /// with a key), else the address alone.
    async fn owner_by_addr(&self, addr: &str) -> Option<Contact> {
        let mut ids = Contact::get_all(&self.ctx, 0, Some(addr))
            .await
            .unwrap_or_default();
        ids.extend(
            Contact::lookup_id_by_addr(&self.ctx, addr, Origin::Unknown)
                .await
                .ok()
                .flatten(),
        );
        for id in ids {
            if let Ok(contact) = Contact::get_by_id(&self.ctx, id).await
                && contact.get_addr().eq_ignore_ascii_case(addr)
                && !contact.is_bot()
                && ChatId::lookup_by_contact(&self.ctx, id)
                    .await
                    .is_ok_and(|c| c.is_some())
            {
                return Some(contact);
            }
        }
        None
    }

    /// A payload into a local owner's app, with the chat line.
    async fn deliver(&self, app: MsgId, from_addr: &str, name: &str, payload: Value) {
        let info = Self::info_line(name, &payload);
        let mut pushed = payload;
        pushed["from"] = Value::String(from_addr.to_owned());
        pushed["name"] = Value::String(name.to_owned());
        self.push(app, pushed, info).await;
    }

    /// A message in a chat: an envelope from another bridge goes to the owner
    /// it names; an owner's forwarded card or request goes to their app; so
    /// does a proof file from a CLI user.
    async fn on_incoming(&mut self, chat_id: ChatId, msg_id: MsgId) -> anyhow::Result<()> {
        let msg = Message::load_from_db(&self.ctx, msg_id).await?;
        if msg.get_from_id() == ContactId::SELF {
            return Ok(());
        }
        let chat = Chat::load_from_db(&self.ctx, chat_id).await?;
        if !matches!(chat.typ, Chattype::Single | Chattype::Group) {
            return Ok(());
        }
        if chat.is_contact_request() {
            chat_id.accept(&self.ctx).await?;
        }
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
        // Another bridge handing over a payload for one of our owners.
        if let Some(envelope) = text.trim().strip_prefix(ENVELOPE_PREFIX) {
            if !self.sent_by_a_bot(&msg).await {
                return Ok(());
            }
            let env: Value = serde_json::from_str(envelope).context("envelope")?;
            let to = env["to"].as_str().context("envelope without `to`")?;
            let owner = self
                .owner_by_addr(to)
                .await
                .context("the envelope names nobody here")?;
            let (home, _) = self.wallet_chat(&owner).await?;
            let app = self.ensure_app(home).await?;
            let payload = env.get("payload").cloned().unwrap_or(Value::Null);
            let from = env["from"].as_str().unwrap_or_default();
            let name = env["name"].as_str().unwrap_or("someone");
            eprintln!(
                "bridge: delivered a {} handed over for {to}",
                payload["kind"].as_str().unwrap_or("payload")
            );
            self.deliver(app, from, name, payload).await;
            return Ok(());
        }
        // An owner's chat with us, their own or their wallet group: things
        // they forward to their wallet go to the wallet, wherever it is.
        let Ok(peer) = self.peer_of(chat_id).await else {
            return Ok(());
        };
        if msg.get_from_id() != peer.id {
            return Ok(());
        }
        let (home, _) = self.wallet_chat(&peer).await?;
        // `/wallet`: the app again, a fresh instance (a new wallet; the old
        // one, if any, stays in its own message), in the owner's group: a
        // wallet still in their chat with the bridge moves to one.
        if text.trim().eq_ignore_ascii_case("/wallet") {
            let mut home = home;
            if Chat::load_from_db(&self.ctx, home).await?.typ == Chattype::Single {
                home = self.make_group(&peer).await?;
                chat::send_text_msg(&self.ctx, chat_id, GROUP_NOTE.to_owned()).await?;
            }
            self.send_app(home).await?;
            return Ok(());
        }
        let app = self.ensure_app(home).await?;
        if let Some(contact) = parse_card(&text) {
            if contact.addr.eq_ignore_ascii_case(peer.get_addr()) {
                chat::send_text_msg(
                    &self.ctx,
                    chat_id,
                    "That is your own card: share it with someone else, who forwards it to their \
                     Shielded Wallet."
                        .to_owned(),
                )
                .await?;
                return Ok(());
            }
            let name = contact.name.clone();
            self.push(
                app,
                json!({ "contact": {
                    "addr": contact.addr, "name": contact.name,
                    "key": contact.key, "bridge": contact.bridge,
                    "request": contact.request,
                } }),
                Some(format!("{name} is now a contact")),
            )
            .await;
            return Ok(());
        }
        if let Some(request) = find_request(&text) {
            self.push(
                app,
                json!({ "request": request.encode()?, "forwarded": true }),
                Some("A payment request was forwarded to you".to_owned()),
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

/// A contact card: who, where, their messaging key, and the bridge that
/// reaches them. Shared by its owner into a chat; the recipient forwards it
/// to their own wallet chat.
fn card(name: &str, addr: &str, key: &str, bridge: &str, to: Option<&str>) -> String {
    let greeting = match to.map(str::trim).filter(|t| !t.is_empty()) {
        Some(to) => format!("Hi {to}, please"),
        None => "Hi, please".to_owned(),
    };
    format!(
        "{greeting} forward this to your Shielded Wallet to add me as a contact.\n\
         {CARD_PREFIX} {name} <{addr}> key={key} bridge={bridge}"
    )
}

/// The card as a `mailto:` link to the bridge with the card as the body:
/// shared into a chat, its reader clicks it, Delta Chat opens their chat
/// with the bridge with the card drafted, and one tap sends it. Nothing to
/// forward, nothing to copy.
fn mailto(bridge_addr: &str, body: &str) -> String {
    let mut out = String::with_capacity(body.len() * 3);
    for b in body.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    format!("mailto:{bridge_addr}?body={out}")
}

#[derive(Debug, PartialEq, Eq)]
struct Card {
    name: String,
    addr: String,
    key: Option<String>,
    bridge: Option<String>,
    /// A standing request of theirs (`pay=`), so the reader can pay them
    /// while their wallet is closed.
    request: Option<String>,
}

/// The card in a message, if the text is one.
fn parse_card(text: &str) -> Option<Card> {
    // The card line may follow a greeting.
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with(CARD_PREFIX))?;
    let rest = line[CARD_PREFIX.len()..].trim_start();
    let (name, tail) = rest.split_once('<')?;
    let (addr, tail) = tail.split_once('>')?;
    let (name, addr) = (name.trim(), addr.trim());
    if name.is_empty() || !addr.contains('@') {
        return None;
    }
    let first_line = tail.lines().next().unwrap_or_default();
    let field = |k: &str| {
        first_line
            .split_whitespace()
            .find_map(|w| w.strip_prefix(k))
            .map(str::to_owned)
    };
    Some(Card {
        name: name.to_owned(),
        addr: addr.to_owned(),
        key: field("key=").filter(|k| k.len() == 64),
        bridge: field("bridge=").filter(|b| b.starts_with("https://i.delta.chat/#")),
        request: field("pay=").filter(|r| find_request(r).is_some()),
    })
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

    const INVITE: &str =
        "https://i.delta.chat/#ABCD&v=3&i=x&s=y&a=bridge%40nine.testrun.org&n=Shielded+Wallet";

    #[test]
    fn cards_round_trip() {
        let key = "ab".repeat(32);
        let text = card("Alice", "alice@nine.testrun.org", &key, INVITE, Some("Bob"));
        assert!(text.starts_with("Hi Bob, please forward this to your Shielded Wallet"));
        assert!(card("Alice", "a@x.org", &key, INVITE, None).starts_with("Hi, please forward"));
        assert_eq!(
            parse_card(&text),
            Some(Card {
                name: "Alice".into(),
                addr: "alice@nine.testrun.org".into(),
                key: Some(key),
                bridge: Some(INVITE.into()),
                request: None,
            })
        );
        // Older cards without key and bridge still parse.
        assert_eq!(
            parse_card("Shielded Wallet contact: Bob <bob@x.org>. Forward this."),
            Some(Card {
                name: "Bob".into(),
                addr: "bob@x.org".into(),
                key: None,
                bridge: None,
                request: None,
            })
        );
        assert_eq!(parse_card("hello"), None);
        assert_eq!(parse_card("Shielded Wallet contact: <x>"), None);
    }

    #[test]
    fn mailto_cards_carry_the_card() {
        let link = mailto(
            "bridge@x.org",
            "Hi, please forward.\nShielded Wallet contact: A <a@x.org> key=k bridge=https://i.delta.chat/#X&v=3",
        );
        assert!(link.starts_with("mailto:bridge@x.org?body=Hi%2C%20please%20forward.%0AShielded%20Wallet%20contact%3A%20A%20%3Ca%40x.org%3E"));
        assert!(!link.contains('&') && !link.contains('#'));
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

    #[test]
    fn info_lines_name_only_the_kind() {
        let line = Bridge::info_line("Alice", &json!({ "kind": "proof", "box": "…" }));
        assert_eq!(line.as_deref(), Some("Alice paid you"));
        assert_eq!(
            Bridge::info_line("Alice", &json!({ "kind": "other" })),
            None
        );
    }
}
