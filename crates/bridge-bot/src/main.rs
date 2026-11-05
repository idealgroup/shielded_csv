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
/// A card whose link is a group's, kept in that group as the bridge's own
/// message (a member joining later never receives it): whoever joins gets
/// the card's owner as a contact, at every join and across restarts.
const OFFER_PREFIX: &str = "glass-bridge/offer ";
const WELCOME: &str = "This is your Shielded Wallet. Open the app above to create your wallet. \
    To use it on another device too, open the app there and enter your 12 words: it works on \
    whichever device you last opened it on. The bridge carries its messages, among them an \
    encrypted copy of your wallet that only the 12 words open. To start over, leave this \
    group: deleting the chat alone keeps you in it. A \"Shielded Wallet link\" chat you came \
    through can be deleted.";
/// The group an owner's wallet lives in, made by the bridge on first contact.
const WALLET_GROUP: &str = "Shielded Wallet";
/// A lobby behind a join link (the page's, a card's): a broadcast channel
/// of the bridge's, so whoever comes through it sees the bridge alone,
/// never one another, and leaves it for a wallet group of their own.
const LOBBY: &str = "Shielded Wallet link";
/// Said in a lobby as someone comes through it, just before they leave it:
/// a channel delivers a message only to whoever is subscribed when it goes
/// out, so it reaches them (and at most someone who joined in the same
/// instant), and names nobody.
const LOBBY_NOTE: &str = "Your wallet is in the \"Shielded Wallet\" chat. You can delete this one.";
/// Said once in the owner's own chat with the bridge, when the group is made.
const GROUP_NOTE: &str = "Your wallet is in our group \"Shielded Wallet\": that chat is yours, and \
    stays with you whatever happens to me. Forward contact cards and payment requests there, \
    or to me here.";
/// Said where a wallet was asked for in a chat that has one.
const HAS_WALLET: &str = "This chat has its wallet: open the Shielded Wallet app above. A fresh \
    wallet comes only with a fresh chat: leave this group and tap a wallet link again. To bring \
    an older wallet into the app, use Restore from backup on its first screen.";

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
    /// Serve the page that hands out wallet-group join links here, e.g.
    /// `127.0.0.1:8140`: a person joins their own "Shielded Wallet" group
    /// straight from it, with no chat to the bridge.
    #[arg(long)]
    listen: Option<String>,
    /// How many wallet groups, each with the app in it and a join link of
    /// its own, are kept ready for the page.
    #[arg(long, default_value_t = 3)]
    pool: usize,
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
    /// Messaging keys seen in clear on relays and cards: the owner and the
    /// app whose wallet holds each. A relay's `to_key` finds the wallet when
    /// the address has moved, and the right one of several at one address.
    /// Rebuilt from the apps' update streams after a restart.
    keys: HashMap<String, (ContactId, MsgId)>,
    /// Per app: the owner address it was last told (`push.me`), so a
    /// changed address is pushed again.
    told: HashMap<u32, String>,
    /// Other bridges whose invites were joined this run and whose handshake
    /// has not finished, by the chat the join created, with what waits.
    joining: HashMap<ChatId, (String, Vec<Handoff>)>,
    /// Wallet groups made ahead, each with the app in it and its own join
    /// link, oldest first: the page hands the first one out, and a group
    /// leaves the pool as someone joins it.
    pool: Vec<(ChatId, String)>,
    pool_size: usize,
    /// The pool as the page sees it: `(group id, link)` pairs.
    pool_view: tokio::sync::watch::Sender<Vec<(u32, String)>>,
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

    let (pool_view, pool_seen) = tokio::sync::watch::channel(Vec::new());
    let mut bridge = Bridge {
        ctx,
        xdc: args.xdc,
        invite,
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
        pool: Vec::new(),
        pool_size: if args.listen.is_some() { args.pool } else { 0 },
        pool_view,
    };
    if let Some(listen) = &args.listen {
        bridge.fill_pool().await;
        let listener = tokio::net::TcpListener::bind(listen)
            .await
            .with_context(|| format!("listening on {listen}"))?;
        eprintln!("bridge: wallet links at http://{listen}/");
        tokio::spawn(axum::serve(listener, link_page(pool_seen)).into_future());
    }
    bridge.relearn().await;
    while let Some(event) = emitter.recv().await {
        bridge.on_event(event.typ).await;
    }
    Ok(())
}

/// The page that hands out join links: `/` shows the first ready group's
/// link as a QR and a button, and moves on to the next once someone has
/// joined it; `/link` is that link as JSON, `{ group, link }`, or null. The
/// page fetches `link` relative to itself, so it serves under a prefix too
/// (the demo host's `/wallet/`).
fn link_page(pool: tokio::sync::watch::Receiver<Vec<(u32, String)>>) -> axum::Router {
    use axum::extract::State;
    use axum::response::{Html, Json};
    use axum::routing::get;
    async fn page() -> Html<&'static str> {
        Html(LINK_PAGE)
    }
    async fn link(
        State(pool): State<tokio::sync::watch::Receiver<Vec<(u32, String)>>>,
    ) -> Json<Value> {
        Json(match pool.borrow().first() {
            Some((group, link)) => json!({ "group": group, "link": link }),
            None => Value::Null,
        })
    }
    axum::Router::new()
        .route("/", get(page))
        .route("/link", get(link))
        .with_state(pool)
}

/// The link page: the QR encoder the app uses, inline, and a little script
/// that shows the current link and polls for the next.
const LINK_PAGE: &str = concat!(
    "<!doctype html><meta charset=utf-8><meta name=viewport content='width=device-width,initial-scale=1'>",
    "<title>Shielded Wallet</title>",
    "<style>body{margin:0;min-height:100vh;display:flex;flex-direction:column;align-items:center;justify-content:center;",
    "gap:18px;font:16px/1.4 system-ui,sans-serif;background:#f7f0ff;color:#2b1d3a;text-align:center;padding:24px}",
    "canvas{background:#fff;border:1px solid #4a2a5e;border-radius:12px;padding:12px;width:280px;height:280px}",
    "a.open{display:inline-block;padding:12px 20px;border:1px solid #4a2a5e;border-radius:10px;background:#fff;color:#2b1d3a;",
    "text-decoration:none;font-weight:600}p{max-width:360px;margin:0}#state{font-weight:600;min-height:1.4em}</style>",
    "<h1 style='margin:0;font-size:22px'>Get a Shielded Wallet</h1>",
    "<p>Scan with Delta Chat, or tap the button on your phone. A “Shielded Wallet” chat appears with the wallet in it.</p>",
    "<canvas id=qr width=560 height=560></canvas><a class=open id=open href='#'>Open in Delta Chat</a><div id=state></div>",
    "<script>",
    include_str!("../../../web/client/src/qr-encoder.js"),
    "</script><script>",
    "let shown=null;",
    "async function tick(){try{const r=await fetch('link',{cache:'no-store'});const cur=await r.json();",
    "if(!cur){document.getElementById('state').textContent='No wallet ready right now; one moment.';return;}",
    "if(shown&&shown.group!==cur.group){document.getElementById('state').textContent='Joined. Here is the next one.';}",
    "if(!shown||shown.group!==cur.group){shown=cur;QrCode.render({text:cur.link,size:560,ecLevel:'M',fill:'#2b1d3a',background:'#fff',quiet:1},document.getElementById('qr'));",
    "document.getElementById('open').href=cur.link;}}catch(e){document.getElementById('state').textContent='The bridge is not answering.';}}",
    "tick();setInterval(tick,3000);",
    "</script>",
);

impl Bridge {
    async fn on_event(&mut self, event: EventType) {
        match event {
            EventType::IncomingMsg { chat_id, msg_id } => {
                if let Err(e) = self.on_incoming(chat_id, msg_id).await {
                    eprintln!("bridge: incoming message: {e}");
                }
            }
            // A wallet group whose owner left (deleting the chat alone keeps
            // them in it): no longer their wallet, so a card link they tap
            // next gives them a fresh one.
            EventType::ChatModified(chat_id) => {
                if let Some((owner, _)) = self.wallets.iter().find(|(_, home)| **home == chat_id)
                    && !self.peer_of(chat_id).await.is_ok_and(|p| p.id == *owner)
                {
                    let owner = *owner;
                    self.wallets.remove(&owner);
                    self.apps.remove(&chat_id.to_u32());
                    eprintln!("bridge: a wallet group lost its owner; forgotten");
                }
            }
            EventType::WebxdcStatusUpdate { msg_id, .. } => {
                if let Err(e) = self.on_updates(msg_id).await {
                    eprintln!("bridge: app updates: {e}");
                }
            }
            // Someone joined, through the bridge's own invite or a wallet
            // group's link: they get their wallet group and the app in it.
            EventType::SecurejoinInviterProgress {
                contact_id,
                chat_id,
                chat_type,
                progress: 1000,
            } if contact_id != ContactId::SELF => {
                let joined = match chat_type {
                    Chattype::OutBroadcast => self.joined_lobby(contact_id, chat_id).await,
                    // A wallet group's own link, from before lobbies.
                    Chattype::Group => self.joined_group(contact_id, chat_id).await,
                    _ => self.welcome(chat_id).await,
                };
                if let Err(e) = joined {
                    eprintln!("bridge: sending the app: {e}");
                }
                self.fill_pool().await;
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

    /// A person who joined a wallet group through its link, from the page:
    /// the group is theirs, with the app already in it, and no word to
    /// anyone. A link that was used twice puts a second person in a group
    /// that has one: they are moved to a group of their own.
    async fn joined_group(&mut self, contact_id: ContactId, chat_id: ChatId) -> anyhow::Result<()> {
        self.pool.retain(|(id, _)| *id != chat_id);
        self.publish_pool();
        let offer = self.offer_in(chat_id).await?;
        let joiner = Contact::get_by_id(&self.ctx, contact_id).await?;
        let app = if let Some(home) = self.other_wallet(&joiner, chat_id).await? {
            // A wallet of theirs already: the link in a friend's card was
            // tapped by someone who has one. The group they joined is not
            // theirs; the card's sender becomes a contact where they are.
            // Said in the chat first, so the join and removal they see in
            // Delta Chat explain themselves.
            let where_to = "If you had deleted that chat, it is back in your list without the app: \
                            leave it there, then tap the link again for a fresh wallet. This chat \
                            can be deleted.";
            let why = match &offer {
                Some(card) => format!(
                    "You have a Shielded Wallet already, so this chat is not for you: open your \
                     \"Shielded Wallet\" chat, where {} is now a contact. {where_to}",
                    card.name
                ),
                None => format!(
                    "You have a Shielded Wallet already, so this chat is not for you: open your \
                     \"Shielded Wallet\" chat. {where_to}"
                ),
            };
            if let Err(e) = chat::send_text_msg(&self.ctx, chat_id, why).await {
                eprintln!("bridge: saying why a joiner is removed: {e}");
            }
            chat::remove_contact_from_chat(&self.ctx, chat_id, contact_id).await?;
            eprintln!(
                "bridge: {} has a wallet already; the group link only adds the contact",
                joiner.get_addr()
            );
            self.ensure_app(home).await?
        } else {
            match self.peer_of(chat_id).await {
                Ok(owner) if owner.id == contact_id => {
                    self.wallets.insert(contact_id, chat_id);
                    // The app is posted now that they are in: a message
                    // from before a member joined never reaches them.
                    let app = self.send_app(chat_id).await?;
                    eprintln!("bridge: {} joined their wallet group", joiner.get_addr());
                    app
                }
                _ => {
                    chat::remove_contact_from_chat(&self.ctx, chat_id, contact_id).await?;
                    let home = self.make_group(&joiner).await?;
                    eprintln!(
                        "bridge: {} joined a group already taken; moved to one of their own",
                        joiner.get_addr()
                    );
                    self.send_app(home).await?
                }
            }
        };
        if let Some(card) = offer {
            let card = self.current_card(card).await;
            let name = card.name.clone();
            self.push_contact(app, &card).await;
            eprintln!(
                "bridge: {} starts with {name} as a contact",
                joiner.get_addr()
            );
        }
        Ok(())
    }

    /// The card whose link is this group's, from the bridge's own message in
    /// it (`OFFER_PREFIX`), if any.
    async fn offer_in(&self, chat_id: ChatId) -> anyhow::Result<Option<Card>> {
        let mut found = None;
        for item in chat::get_chat_msgs(&self.ctx, chat_id).await? {
            if let ChatItem::Message { msg_id } = item
                && let Ok(msg) = Message::load_from_db(&self.ctx, msg_id).await
                && msg.get_from_id() == ContactId::SELF
                && let Some(line) = msg.get_text().strip_prefix(OFFER_PREFIX)
                && let Some(card) = parse_card(line)
            {
                found = Some(card);
            }
        }
        Ok(found)
    }

    /// The card to hand someone who came through a card's link: the card
    /// of its owner's newest wallet, which may not be the one that minted
    /// the link (a link outlives the wallet that made it: the owner took a
    /// fresh app, or a fresh group). A card for a key no wallet of theirs
    /// still holds would pair the joiner with nobody. Of the newest app, its
    /// latest link's card (it carries a spare request), else a card for the
    /// latest key it showed; the saved card when that is the same key, or
    /// when the bridge knows nothing newer.
    async fn current_card(&mut self, saved: Card) -> Card {
        let Some(owner) = self.owner_by_addr(&saved.addr).await else {
            return saved;
        };
        let Some(app) = self.newest_app(&owner).await else {
            return saved;
        };
        let Ok(updates) = self
            .ctx
            .get_webxdc_status_updates(app, StatusUpdateSerial::new(0))
            .await
        else {
            return saved;
        };
        let items: Vec<Value> = serde_json::from_str(&updates).unwrap_or_default();
        let name = saved.name.clone();
        let (card, swapped) = newest_card(&items, saved, &self.invite);
        if swapped {
            eprintln!(
                "bridge: {name}'s link is from an earlier wallet; their newest one's card goes instead"
            );
        }
        card
    }

    /// The owner's newest wallet: the latest app in their wallet chat, found
    /// as relays find it, without making a chat.
    async fn newest_app(&mut self, owner: &Contact) -> Option<MsgId> {
        if let Some(home) = self.wallets.get(&owner.id).copied()
            && self.peer_of(home).await.is_ok_and(|p| p.id == owner.id)
            && let Ok(Some(app)) = self.find_app(home).await
        {
            return Some(app);
        }
        let list = Chatlist::try_load(&self.ctx, 0, None, Some(owner.id))
            .await
            .ok()?;
        let mut single = None;
        for i in 0..list.len() {
            let chat_id = list.get_chat_id(i).ok()?;
            let Ok(chat) = Chat::load_from_db(&self.ctx, chat_id).await else {
                continue;
            };
            if !matches!(chat.typ, Chattype::Single | Chattype::Group)
                || !self.peer_of(chat_id).await.is_ok_and(|p| p.id == owner.id)
            {
                continue;
            }
            match (chat.typ, self.find_app(chat_id).await.ok().flatten()) {
                (Chattype::Group, Some(app)) => return Some(app),
                (Chattype::Single, Some(app)) => {
                    single.get_or_insert(app);
                }
                _ => {}
            }
        }
        single
    }

    /// A wallet group of the owner's other than `except`: one with an app,
    /// where they are the one person.
    async fn other_wallet(
        &mut self,
        owner: &Contact,
        except: ChatId,
    ) -> anyhow::Result<Option<ChatId>> {
        let list = Chatlist::try_load(&self.ctx, 0, None, Some(owner.id)).await?;
        for i in 0..list.len() {
            let chat_id = list.get_chat_id(i)?;
            if chat_id == except {
                continue;
            }
            let chat = Chat::load_from_db(&self.ctx, chat_id).await?;
            if chat.typ == Chattype::Group
                && self.peer_of(chat_id).await.is_ok_and(|p| p.id == owner.id)
                && self.find_app(chat_id).await?.is_some()
            {
                return Ok(Some(chat_id));
            }
        }
        Ok(None)
    }

    /// A card's owner pushed into an app as a contact, as a forwarded card is.
    async fn push_contact(&self, app: MsgId, card: &Card) {
        self.push(
            app,
            json!({ "contact": {
                "addr": card.addr, "name": card.name,
                "key": card.key, "bridge": card.bridge,
                "request": card.request,
            } }),
            Some(format!("{} is now a contact", card.name)),
        )
        .await;
    }

    /// A ready lobby for a card: the first in the pool, or one made now,
    /// the pool filled again after.
    async fn take_group(&mut self) -> anyhow::Result<(ChatId, String)> {
        if self.pool.is_empty() {
            let ready = self.make_ready().await?;
            self.pool.push(ready);
        }
        let taken = self.pool.remove(0);
        self.fill_pool().await;
        Ok(taken)
    }

    /// A lobby made ahead, with its join link: a channel, so its
    /// subscribers see the bridge alone.
    async fn make_ready(&mut self) -> anyhow::Result<(ChatId, String)> {
        let lobby = chat::create_broadcast(&self.ctx, LOBBY.to_owned()).await?;
        let link = securejoin::get_securejoin_qr(&self.ctx, Some(lobby)).await?;
        Ok((lobby, link))
    }

    /// Someone came through a lobby's link: out of the lobby at once, and
    /// into a wallet group of their own with the app, or, with a wallet
    /// already, only the card's owner as a contact there. A lobby is a
    /// channel, so they saw nobody in it but the bridge; its one message,
    /// the card, is the bridge's own and never reaches them.
    async fn joined_lobby(&mut self, contact_id: ContactId, lobby: ChatId) -> anyhow::Result<()> {
        self.pool.retain(|(id, _)| *id != lobby);
        self.publish_pool();
        if let Err(e) = chat::send_text_msg(&self.ctx, lobby, LOBBY_NOTE.to_owned()).await {
            eprintln!("bridge: the note in a lobby: {e}");
        }
        chat::remove_contact_from_chat(&self.ctx, lobby, contact_id).await?;
        let offer = self.offer_in(lobby).await?;
        let joiner = Contact::get_by_id(&self.ctx, contact_id).await?;
        let app = if let Some(home) = self.other_wallet(&joiner, lobby).await? {
            eprintln!(
                "bridge: {} has a wallet already; the link only adds the contact",
                joiner.get_addr()
            );
            self.ensure_app(home).await?
        } else {
            let home = self.make_group(&joiner).await?;
            let app = self.send_app(home).await?;
            eprintln!(
                "bridge: {} came through a link; wallet group made",
                joiner.get_addr()
            );
            app
        };
        if let Some(card) = offer {
            let card = self.current_card(card).await;
            let name = card.name.clone();
            self.push_contact(app, &card).await;
            eprintln!(
                "bridge: {} starts with {name} as a contact",
                joiner.get_addr()
            );
        }
        Ok(())
    }

    /// Lobbies kept ready for the page and for cards: each made and
    /// linked, until there are `pool_size` of them.
    async fn fill_pool(&mut self) {
        while self.pool.len() < self.pool_size {
            match self.make_ready().await {
                Ok(ready) => {
                    eprintln!("bridge: a lobby is ready for the page");
                    self.pool.push(ready);
                }
                Err(e) => {
                    eprintln!("bridge: making a lobby for the page: {e}");
                    break;
                }
            }
        }
        self.publish_pool();
    }

    fn publish_pool(&self) {
        let view = self
            .pool
            .iter()
            .map(|(id, link)| (id.to_u32(), link.clone()))
            .collect();
        let _ = self.pool_view.send(view);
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
        Ok(self.find_apps(chat_id).await?.pop())
    }

    /// Every app message a bot posted into a chat, oldest first: each is a
    /// wallet of its own (one from before a fresh app was asked for, or a
    /// bridge added to a group with one), and a relay to its key is its.
    async fn find_apps(&self, chat_id: ChatId) -> anyhow::Result<Vec<MsgId>> {
        let mut found = Vec::new();
        for item in chat::get_chat_msgs(&self.ctx, chat_id).await? {
            if let ChatItem::Message { msg_id } = item
                && let Ok(msg) = Message::load_from_db(&self.ctx, msg_id).await
                && msg.get_viewtype() == Viewtype::Webxdc
                && self.sent_by_a_bot(&msg).await
            {
                found.push(msg_id);
            }
        }
        Ok(found)
    }

    /// A wallet chat has one wallet: the app goes into a group that has
    /// none, and an owner who asks for one in a chat that has it is told
    /// where it is and that a fresh wallet comes with a fresh chat. (Each
    /// app message is a wallet of its own; a second one in the chat would
    /// be a second wallet at the same address.)
    async fn one_app(&mut self, home: ChatId, asked_in: ChatId) -> anyhow::Result<()> {
        if self.find_app(home).await?.is_some() {
            chat::send_text_msg(&self.ctx, asked_in, HAS_WALLET.to_owned()).await?;
            return Ok(());
        }
        self.send_app(home).await?;
        Ok(())
    }

    /// The app message posted into a chat, with nothing said to anyone yet
    /// (a pool group has no owner to tell).
    async fn post_app(&mut self, chat_id: ChatId) -> anyhow::Result<MsgId> {
        let mut msg = Message::new(Viewtype::Webxdc);
        msg.set_file_and_deduplicate(&self.ctx, &self.xdc, Some("shielded-wallet.xdc"), None)
            .with_context(|| format!("reading the mini-app {}", self.xdc.display()))?;
        msg.set_text(WELCOME.to_owned());
        let msg_id = chat::send_msg(&self.ctx, chat_id, &mut msg).await?;
        self.apps.insert(chat_id.to_u32(), msg_id);
        self.seen.remove(&msg_id.to_u32());
        Ok(msg_id)
    }

    /// The app in a chat told whose it is: its owner's address (it stamps
    /// requests with it) and this bridge's invite (so others can reach the
    /// owner through it). Nothing without an owner in the chat.
    async fn tell_owner(&mut self, chat_id: ChatId) {
        let (Some(app), Ok(peer)) = (
            self.apps.get(&chat_id.to_u32()).copied(),
            self.peer_of(chat_id).await,
        ) else {
            return;
        };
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
        eprintln!("bridge: app sent to {}", peer.get_addr());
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
        let msg_id = self.post_app(chat_id).await?;
        self.tell_owner(chat_id).await;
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
            for key in keys_in(&item.payload) {
                self.keys.insert(key, (peer.id, app));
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
                if key.len() != 64 || !key.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err("`key` is not a 32-byte hex public key".into());
                }
                Ok(Value::from(card(
                    peer.get_display_name(),
                    peer.get_addr(),
                    key,
                    &self.invite,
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
            // A join link for the owner's contact card: a wallet group made
            // ahead, which whoever has no wallet joins straight from the card
            // and finds the owner in as a contact.
            "link" => {
                let line = a["card"].as_str().ok_or("link needs the `card` line")?;
                let card = parse_card(line).ok_or("that is not a card line")?;
                let (home, link) = self.take_group().await.map_err(|e| e.to_string())?;
                chat::send_text_msg(&self.ctx, home, format!("{OFFER_PREFIX}{}", line.trim()))
                    .await
                    .map_err(|e| e.to_string())?;
                eprintln!("bridge: a group link went into {}'s card", card.name);
                Ok(Value::String(link))
            }
            // The app into the owner's wallet chat when it has none (what
            // `/wallet` does), asked from inside an app elsewhere; a chat
            // with a wallet keeps its one.
            "refresh" => {
                let (home, _) = self.wallet_chat(peer).await.map_err(|e| e.to_string())?;
                self.one_app(home, home).await.map_err(|e| e.to_string())?;
                Ok(Value::Bool(true))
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
            Some("pending") => Some(format!("{name} is paying you")),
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
        let known = to_key.and_then(|k| self.keys.get(k)).copied();
        let mut owner = self.owner_by_addr(to).await;
        if owner.is_none()
            && let Some((id, _)) = known
            && let Ok(contact) = Contact::get_by_id(&self.ctx, id).await
        {
            eprintln!(
                "bridge: {to} has moved; found by key at {}",
                contact.get_addr()
            );
            owner = Some(contact);
        }
        if let Some(owner) = owner {
            // The wallet that holds the key, while its app is in a group of
            // theirs: an owner with several wallets at one address (fresh
            // apps, old groups kept) gets a proof where it can be redeemed.
            let app = match known {
                Some((id, app)) if id == owner.id && self.app_of(app, &owner).await => app,
                _ => {
                    let (home, _) = self.wallet_chat(&owner).await.map_err(|e| e.to_string())?;
                    self.ensure_app(home).await.map_err(|e| e.to_string())?
                }
            };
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
        let peer_addr = invite_addr(via).ok_or("`via` names no address")?;
        if let Ok(me) = self.ctx.get_primary_self_addr().await
            && me.eq_ignore_ascii_case(&peer_addr)
        {
            // Their card names this bridge, and no wallet group here has
            // them: nothing to join, least of all ourselves.
            return Err(format!("{to} has no wallet on this bridge"));
        }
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

    /// A person on this bridge, by address: see [`person_by_addr`].
    async fn owner_by_addr(&self, addr: &str) -> Option<Contact> {
        person_by_addr(&self.ctx, addr).await
    }

    /// Whether an app message is still one of this owner's wallets: a
    /// webxdc in a chat they alone are the person in.
    async fn app_of(&self, app: MsgId, owner: &Contact) -> bool {
        match Message::load_from_db(&self.ctx, app).await {
            Ok(msg) if msg.get_viewtype() == Viewtype::Webxdc => self
                .peer_of(msg.get_chat_id())
                .await
                .is_ok_and(|p| p.id == owner.id),
            _ => false,
        }
    }

    /// At a start, every wallet app's stream is read, so what it shows (the
    /// keys its wallet holds, the calls answered, the address it was told)
    /// is known before the first relay comes, not only once that app speaks
    /// again: a relay to the key of a wallet that stays quiet would
    /// otherwise fall back to its owner's latest app.
    async fn relearn(&mut self) {
        let Ok(list) = Chatlist::try_load(&self.ctx, 0, None, None).await else {
            return;
        };
        let mut apps = 0;
        for i in 0..list.len() {
            let Ok(chat_id) = list.get_chat_id(i) else {
                continue;
            };
            // Every instance in the chat, oldest first, so the latest is
            // the chat's app afterwards and each one's keys are known.
            for app in self.find_apps(chat_id).await.unwrap_or_default() {
                apps += 1;
                if let Err(e) = self.on_updates(app).await {
                    eprintln!("bridge: reading an app's stream at start: {e}");
                }
            }
        }
        eprintln!(
            "bridge: {apps} wallet apps read; {} keys known",
            self.keys.len()
        );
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
            // A picture: a contact card is a QR, forwarded as the app sent it.
            Some(path) if msg.get_viewtype() == Viewtype::Image => match read_qr(&path) {
                Some(text) => text,
                None => return Ok(()),
            },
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
        // `/wallet`: the app into the owner's group when it has none (a
        // wallet still in their chat with the bridge moves to one); a group
        // with a wallet keeps its one.
        if text.trim().eq_ignore_ascii_case("/wallet") {
            let mut home = home;
            if Chat::load_from_db(&self.ctx, home).await?.typ == Chattype::Single {
                home = self.make_group(&peer).await?;
                chat::send_text_msg(&self.ctx, chat_id, GROUP_NOTE.to_owned()).await?;
            }
            self.one_app(home, chat_id).await?;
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
            // An old card, kept in a chat, may name an earlier wallet.
            let contact = self.current_card(contact).await;
            self.push_contact(app, &contact).await;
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

/// The text of the first QR code in a picture, if there is one it can read.
fn read_qr(path: &std::path::Path) -> Option<String> {
    let img = image::open(path).ok()?.to_luma8();
    let mut prepared = rqrr::PreparedImage::prepare(img);
    prepared
        .detect_grids()
        .into_iter()
        .find_map(|grid| grid.decode().ok().map(|(_, text)| text))
}

/// A contact card: a line to forward, under a note saying so, with the
/// bridge's invite for a reader with no wallet yet. The app mints its own
/// with a signed request on the line, which carries its key and bridge; this
/// one, for an app no push has reached, names them as fields instead.
fn card(name: &str, addr: &str, key: &str, bridge: &str) -> String {
    format!(
        "{}\n{CARD_PREFIX} {name} <{addr}> key={key} bridge={bridge}",
        card_note(bridge)
    )
}

fn card_note(bridge: &str) -> String {
    format!(
        "Forward this message to your Shielded Wallet to add me as a contact. No wallet yet? \
         Tap {bridge} and the Shielded Relay Bot sets one up; then forward this there."
    )
}

#[derive(Debug, PartialEq, Eq)]
struct Card {
    name: String,
    addr: String,
    key: Option<String>,
    bridge: Option<String>,
    /// A standing request of theirs, so the reader can pay them while their
    /// wallet is closed.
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
    // A request on the line carries the key and the bridge (`reply`); the
    // bridge's own cards name them as fields.
    let request = find_request(first_line);
    let key = request
        .as_ref()
        .and_then(|r| r.key)
        .map(|k| k.iter().map(|b| format!("{b:02x}")).collect::<String>())
        .or_else(|| field("key=").filter(|k| k.len() == 64));
    let bridge = request
        .as_ref()
        .and_then(|r| r.reply.clone())
        .or_else(|| field("bridge="))
        .filter(|b| b.starts_with("https://i.delta.chat/#"));
    Some(Card {
        name: name.to_owned(),
        addr: addr.to_owned(),
        key,
        bridge,
        request: request.and_then(|r| r.encode().ok()),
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

/// A person on a bridge, by address: one who has reached it, so shares a
/// chat with it, and is not a bot. The chat is their wallet group when they
/// came through a card or page link (they never write to the bridge, so
/// there is no 1:1 chat), or the 1:1 chat from before groups; a past member
/// of a group does not count.
/// A person is their key: the key-contact at that address (a chat is with a
/// key), else the address alone.
async fn person_by_addr(ctx: &Context, addr: &str) -> Option<Contact> {
    let mut ids = Contact::get_all(ctx, 0, Some(addr))
        .await
        .unwrap_or_default();
    ids.extend(
        Contact::lookup_id_by_addr(ctx, addr, Origin::Unknown)
            .await
            .ok()
            .flatten(),
    );
    for id in ids {
        if let Ok(contact) = Contact::get_by_id(ctx, id).await
            && contact.get_addr().eq_ignore_ascii_case(addr)
            && !contact.is_bot()
            && Chatlist::try_load(ctx, 0, None, Some(id))
                .await
                .is_ok_and(|chats| !chats.is_empty())
        {
            return Some(contact);
        }
    }
    None
}

/// The messaging keys an app's call shows in clear: the `from_key` of a
/// relay, the `key` a card is minted for, the key in the card a link is
/// minted for. All are the calling wallet's own.
fn keys_in(call: &Value) -> Vec<String> {
    let a = &call["args"][0];
    let mut keys: Vec<String> = [a["payload"]["from_key"].as_str(), a["key"].as_str()]
        .into_iter()
        .flatten()
        .map(str::to_owned)
        .collect();
    if call["call"].as_str() == Some("link")
        && let Some(card) = a["card"].as_str().and_then(parse_card)
    {
        keys.extend(card.key);
    }
    keys
}

/// The card of the wallet behind an app's update stream (`items`, oldest
/// first), in place of `saved`: its latest link's card for the same owner
/// (with the spare request it carries), else a card for the latest key its
/// calls showed. `saved` stays when the stream shows no key or the same
/// one; the flag says whether it was swapped.
fn newest_card(items: &[Value], saved: Card, invite: &str) -> (Card, bool) {
    let calls: Vec<&Value> = items
        .iter()
        .rev()
        .map(|item| &item["payload"])
        .filter(|p| p.get("req").is_some())
        .collect();
    let linked = calls.iter().find_map(|p| {
        (p["call"].as_str() == Some("link"))
            .then(|| p["args"][0]["card"].as_str().and_then(parse_card))
            .flatten()
            .filter(|c| c.key.is_some() && c.addr.eq_ignore_ascii_case(&saved.addr))
    });
    let current = linked.or_else(|| {
        let key = calls.iter().find_map(|p| keys_in(p).pop())?;
        Some(Card {
            name: saved.name.clone(),
            addr: saved.addr.clone(),
            key: Some(key),
            bridge: Some(invite.to_owned()),
            request: None,
        })
    });
    match current {
        Some(card) if card.key != saved.key => (card, true),
        _ => (saved, false),
    }
}

/// The address an invite link is for: its `a=` parameter.
fn invite_addr(invite: &str) -> Option<String> {
    invite
        .split('&')
        .find_map(|kv| kv.strip_prefix("a="))
        .map(|a| a.replace("%40", "@"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INVITE: &str =
        "https://i.delta.chat/#ABCD&v=3&i=x&s=y&a=bridge%40nine.testrun.org&n=Shielded+Wallet";

    #[test]
    fn cards_round_trip() {
        let key = "ab".repeat(32);
        let text = card("Alice", "alice@nine.testrun.org", &key, INVITE);
        assert!(text.starts_with("Forward this message to your Shielded Wallet"));
        assert!(text.contains(&format!("Tap {INVITE} and")));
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
        // The app's card: the request on the line carries key and bridge.
        use glass_core::resource::id::Address;
        use glass_wallet::request::Chain;
        let mut r = PaymentRequest::new(Chain::Test, Address([1; 32]));
        r.reply = Some(INVITE.into());
        r.chat = Some("alice@nine.testrun.org".into());
        r.key = Some([0xab; 32]);
        let s = r.encode().unwrap();
        let text = format!(
            "{}\n{CARD_PREFIX} Alice <alice@nine.testrun.org> {s}",
            card_note(INVITE)
        );
        assert_eq!(
            parse_card(&text),
            Some(Card {
                name: "Alice".into(),
                addr: "alice@nine.testrun.org".into(),
                key: Some("ab".repeat(32)),
                bridge: Some(INVITE.into()),
                request: Some(s),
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

    // The card as the app sends it: a QR picture, and the same recoded to
    // JPEG at quality 75, as a phone's Delta Chat may send a picture.
    #[test]
    fn card_pictures_are_read() {
        let line = include_str!("../tests/fixtures/card.txt").trim();
        for name in ["card.png", "card.jpg"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name);
            let read = read_qr(&path);
            eprintln!("{name}: {read:?}");
            assert_eq!(read.as_deref(), Some(line), "{name}");
        }
        let card = parse_card(line).expect("a card");
        assert_eq!(card.addr, "alice@example.org");
        assert!(card.request.is_some() && card.key.is_some());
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
        let line = Bridge::info_line("Alice", &json!({ "kind": "pending", "box": "…" }));
        assert_eq!(line.as_deref(), Some("Alice is paying you"));
        assert_eq!(
            Bridge::info_line("Alice", &json!({ "kind": "other" })),
            None
        );
    }

    #[test]
    fn calls_show_their_wallets_key() {
        let key = "ab".repeat(32);
        let relay = json!({ "req": "1", "call": "relay", "args": [{ "to": "x", "payload": { "kind": "proof", "from_key": key } }] });
        assert_eq!(keys_in(&relay), vec![key.clone()]);
        let minted = json!({ "req": "2", "call": "card", "args": [{ "key": key }] });
        assert_eq!(keys_in(&minted), vec![key.clone()]);
        let line = card("Alice", "alice@nine.testrun.org", &key, INVITE);
        let line = line
            .lines()
            .find(|l| l.contains("Shielded Wallet contact:"))
            .expect("card line");
        let link = json!({ "req": "3", "call": "link", "args": [{ "card": line }] });
        assert_eq!(keys_in(&link), vec![key]);
        assert!(
            keys_in(&json!({ "req": "4", "call": "http", "args": [{ "url": "x" }] })).is_empty()
        );
    }

    #[test]
    fn invite_links_name_their_address() {
        assert_eq!(
            invite_addr(INVITE).as_deref(),
            Some("bridge@nine.testrun.org")
        );
        assert_eq!(invite_addr("https://i.delta.chat/#ABCD&v=3"), None);
    }

    /// A link minted by an earlier wallet hands out the newest wallet's
    /// card: its latest link's (with the spare request), else one for the
    /// latest key it showed. The same key, or no key known, keeps the saved
    /// card.
    #[test]
    fn a_link_hands_out_the_newest_wallets_card() {
        let mossy = "mossy@nine.testrun.org";
        let (old, new, newer) = ("aa".repeat(32), "bb".repeat(32), "cc".repeat(32));
        let line = |key: &str| {
            card("mossy", mossy, key, INVITE)
                .lines()
                .find(|l| l.starts_with(CARD_PREFIX))
                .expect("card line")
                .to_owned()
        };
        let saved = || parse_card(&line(&old)).expect("old card");
        let item = |payload: Value| json!({ "serial": 1, "payload": payload });
        let link = |key: &str| {
            item(json!({ "req": "x", "call": "link", "args": [{ "card": line(key) }] }))
        };
        let relay = |key: &str| {
            item(
                json!({ "req": "y", "call": "relay", "args": [{ "to": "z", "payload": { "kind": "card", "from_key": key } }] }),
            )
        };
        let http = item(json!({ "req": "w", "call": "http", "args": [{ "url": "u" }] }));
        let pushed = item(json!({ "push": { "me": mossy } }));

        // The newest wallet minted a link: its card, whatever came after.
        let (card, swapped) =
            newest_card(&[link(&new), http.clone(), pushed.clone()], saved(), INVITE);
        assert!(swapped);
        assert_eq!(card.key.as_deref(), Some(new.as_str()));
        assert_eq!(card.addr, mossy);
        // No link: a card for the latest key its calls showed.
        let (card, swapped) = newest_card(&[relay(&new), relay(&newer)], saved(), INVITE);
        assert!(swapped);
        assert_eq!(card.key.as_deref(), Some(newer.as_str()));
        assert_eq!(card.bridge.as_deref(), Some(INVITE));
        // The same key: the saved card, with its request.
        let (card, swapped) = newest_card(&[link(&old)], saved(), INVITE);
        assert!(!swapped);
        assert_eq!(card, saved());
        // Nothing known: the saved card.
        let (card, swapped) = newest_card(&[http, pushed], saved(), INVITE);
        assert!(!swapped);
        assert_eq!(card, saved());
    }

    /// A person reached through a card or page link shares only their
    /// wallet group with the bridge, and is found by it; nobody else is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_person_is_anyone_sharing_a_chat() {
        let dir = std::env::temp_dir().join(format!(
            "glass-bridge-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let ctx = ContextBuilder::new(dir.join("dc.sqlite"))
            .open()
            .await
            .expect("an offline account");
        let eve = "eve@nine.testrun.org";
        assert!(person_by_addr(&ctx, eve).await.is_none(), "unknown");
        let id = Contact::create(&ctx, "Eve", eve).await.expect("contact");
        assert!(person_by_addr(&ctx, eve).await.is_none(), "known, no chat");
        // An address-contact can only join an unencrypted group; membership
        // is what is under test.
        let group = chat::create_group_unencrypted(&ctx, WALLET_GROUP)
            .await
            .expect("group");
        chat::add_contact_to_chat(&ctx, group, id)
            .await
            .expect("member");
        let found = person_by_addr(&ctx, eve).await.expect("in a group");
        assert_eq!(found.id, id);
        assert_eq!(
            person_by_addr(&ctx, "EVE@nine.testrun.org")
                .await
                .map(|c| c.id),
            Some(id)
        );
        assert!(person_by_addr(&ctx, "bob@nine.testrun.org").await.is_none());
        chat::remove_contact_from_chat(&ctx, group, id)
            .await
            .expect("removed");
        assert!(person_by_addr(&ctx, eve).await.is_none(), "a past member");
        drop(ctx);
        let _ = std::fs::remove_dir_all(dir);
    }
}
