//! The chat side: the bot's Delta Chat account, the owner's mini-app
//! instance, the other bots it is paired with, and the messages exchanged
//! with them. Holds no wallet logic; everything goes through [`Call`]s to
//! the wallet task.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, bail};
use deltachat::chat::{self, Chat, ChatId};
use deltachat::config::Config;
use deltachat::constants::Chattype;
use deltachat::contact::{Contact, ContactId};
use deltachat::context::{Context, ContextBuilder};
use deltachat::message::{Message, MsgId, Viewtype};
use deltachat::webxdc::StatusUpdateSerial;
use deltachat::{EventEmitter, EventType, securejoin};
use glass_wallet::request::PaymentRequest;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::state::{InboxEntry, Peer, Store, addr_of, name_of};
use crate::status::{Phase, StatusTx};
use crate::wallet::{Call, Outbound};

/// The mini-app built by `npm run build:xdc`, when the crate is built with
/// the `embed-xdc` feature: the desktop app needs no file beside it.
#[cfg(feature = "embed-xdc")]
const EMBEDDED_XDC: &[u8] = include_bytes!("../../../web/dist-xdc/glass-wallet.xdc");

/// How long to wait for the relay to create the account, or for an invite
/// to be accepted, during setup.
const SETUP_TIMEOUT: Duration = Duration::from_secs(180);

pub struct ChatArgs {
    pub dc_dir: PathBuf,
    pub name: String,
    /// A `dcaccount:` URL of a chatmail relay, for a first run.
    pub chatmail: String,
    pub owner_invite: Option<String>,
    /// The mini-app file; `None` for the embedded one.
    pub xdc: Option<PathBuf>,
    /// Send the mini-app again even though one was sent before.
    pub resend_app: bool,
    /// Other bots to pair with: `(name, invite link)`.
    pub peers: Vec<(String, String)>,
    pub status: StatusTx,
}

/// A proof waiting for its payee's chat to be ready.
struct Delivery {
    payment: u64,
    amount: u64,
    proof: String,
}

pub struct ChatSide {
    ctx: Context,
    emitter: EventEmitter,
    store: Arc<Mutex<Store>>,
    /// Invite links joined this run whose handshake has not finished, with
    /// the proofs waiting on them.
    joining: HashMap<ChatId, (String, Vec<Delivery>)>,
    /// Payments whose proof is queued or sent and not yet marked.
    inflight: HashSet<u64>,
    /// The mini-app to send: a file given, or the embedded one written out.
    app_file: Option<PathBuf>,
    status: StatusTx,
}

impl ChatSide {
    /// Open the account, configure it on first run, join the owner once,
    /// pair with the peers given, and send the mini-app once. Returns the
    /// side and this bot's invite link.
    pub async fn setup(args: ChatArgs, store: Arc<Mutex<Store>>) -> anyhow::Result<(Self, String)> {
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
            eprintln!("chat: creating the bot's account on {}", args.chatmail);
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
        // One invite link for the bot's whole life: every request it issues
        // carries it, and a payer may follow it long after.
        let pinned = store.lock().unwrap().state.invite.clone();
        let invite = match pinned {
            Some(invite) => invite,
            None => securejoin::get_securejoin_qr(&ctx, None).await?,
        };
        {
            let store = &mut *store.lock().unwrap();
            if store.state.invite.is_none() {
                store.state.invite = Some(invite.clone());
                store.save()?;
            }
        }
        eprintln!("chat: this bot is {addr}");
        eprintln!("chat: invite link (what its payment requests carry): {invite}");
        args.status.set(|s| {
            s.address = Some(addr.clone());
            s.invite = Some(invite.clone());
        });

        let app_file = match args.xdc {
            Some(path) => Some(path),
            None => embedded_xdc(&args.dc_dir)?,
        };
        let mut side = Self {
            ctx,
            emitter,
            store,
            joining: HashMap::new(),
            inflight: HashSet::new(),
            app_file,
            status: args.status,
        };
        let paired = side.pair_owner(args.owner_invite.as_deref()).await?;
        for (name, link) in &args.peers {
            side.pair_peer(name, link).await?;
        }
        if paired {
            side.send_app(args.resend_app).await?;
            side.mark_connected().await;
        } else {
            eprintln!("chat: no owner yet; whoever joins the invite first becomes the owner");
            side.status.set(|s| s.phase = Phase::WaitingForOwner);
        }
        Ok((side, invite))
    }

    /// The owner's name into the status, once paired.
    async fn mark_connected(&self) {
        let principal = self.store.lock().unwrap().state.principal;
        let owner = match principal {
            Some(id) => Contact::get_by_id(&self.ctx, ContactId::new(id))
                .await
                .map(|c| c.get_display_name().to_owned())
                .ok(),
            None => None,
        };
        self.status.set(|s| {
            s.phase = Phase::Connected;
            s.owner = owner;
        });
    }

    /// Pair with the owner: already paired, or join the invite given. Without
    /// an invite the bot waits for whoever joins its own invite first
    /// ([`Self::on_event`], the inviter arm). Whether paired now.
    async fn pair_owner(&mut self, invite: Option<&str>) -> anyhow::Result<bool> {
        if self.store.lock().unwrap().state.owner_chat.is_some() {
            return Ok(true);
        }
        let Some(invite) = invite else {
            return Ok(false);
        };
        eprintln!("chat: joining the owner's invite");
        let chat_id = self
            .join(invite)
            .await
            .context("joining the owner's invite")?;
        let contacts = chat::get_chat_contacts(&self.ctx, chat_id).await?;
        let principal = contacts
            .into_iter()
            .find(|c| *c != ContactId::SELF)
            .context("the owner chat has no contact")?;
        self.pin_owner(principal, chat_id)?;
        Ok(true)
    }

    fn pin_owner(&self, principal: ContactId, chat_id: ChatId) -> anyhow::Result<()> {
        let store = &mut *self.store.lock().unwrap();
        store.state.owner_chat = Some(chat_id.to_u32());
        store.state.principal = Some(principal.to_u32());
        store.save()?;
        eprintln!(
            "chat: paired with the owner (contact {})",
            principal.to_u32()
        );
        Ok(())
    }

    /// Join another bot's invite once, under `name`.
    async fn pair_peer(&mut self, name: &str, link: &str) -> anyhow::Result<()> {
        let addr = addr_of(link).with_context(|| format!("{link} is not an invite link"))?;
        if let Some(peer) = self.store.lock().unwrap().state.peers.get_mut(&addr) {
            peer.name = name.to_owned();
            return Ok(());
        }
        eprintln!("chat: pairing with {name} ({addr})");
        let chat_id = self
            .join(link)
            .await
            .with_context(|| format!("joining {name}'s invite"))?;
        let store = &mut *self.store.lock().unwrap();
        store.state.peers.insert(
            addr,
            Peer {
                name: name.to_owned(),
                chat: chat_id.to_u32(),
                link: link.to_owned(),
            },
        );
        store.save()?;
        Ok(())
    }

    /// Join an invite and wait for the handshake (setup only: this consumes
    /// events).
    async fn join(&mut self, invite: &str) -> anyhow::Result<ChatId> {
        let chat_id = securejoin::join_securejoin(&self.ctx, invite).await?;
        wait_for(&self.emitter, SETUP_TIMEOUT, |e| match e {
            EventType::SecurejoinJoinerProgress { progress: 1000, .. } => Some(()),
            _ => None,
        })
        .await
        .context("the invite was not accepted in time")?;
        Ok(chat_id)
    }

    /// Send the mini-app into the owner chat once.
    async fn send_app(&mut self, again: bool) -> anyhow::Result<()> {
        let (owner_chat, app_msg) = {
            let store = self.store.lock().unwrap();
            (store.state.owner_chat, store.state.app_msg)
        };
        if app_msg.is_some() && !again {
            return Ok(());
        }
        let xdc = self
            .app_file
            .clone()
            .context("no mini-app to send: pass --xdc, or build with the `embed-xdc` feature")?;
        let chat_id = ChatId::new(owner_chat.context("no owner chat")?);
        let mut msg = Message::new(Viewtype::Webxdc);
        msg.set_file_and_deduplicate(&self.ctx, &xdc, Some("glass-wallet.xdc"), None)
            .with_context(|| format!("reading the mini-app {}", xdc.display()))?;
        msg.set_text("Your wallet. Open it to see your balance, request and send.".into());
        let msg_id = chat::send_msg(&self.ctx, chat_id, &mut msg)
            .await
            .context("sending the mini-app")?;
        let store = &mut *self.store.lock().unwrap();
        store.state.app_msg = Some(msg_id.to_u32());
        // Serials count per instance: the new app starts from the beginning.
        store.state.last_serial = 0;
        store.save()?;
        eprintln!("chat: mini-app sent to the owner");
        Ok(())
    }

    /// The event loop, until `stop` fires or a channel closes; then the
    /// account's connections are closed.
    pub async fn run(
        mut self,
        calls: mpsc::Sender<Call>,
        mut out: mpsc::Receiver<Outbound>,
        mut stop: oneshot::Receiver<()>,
    ) {
        // Catch up on app calls made while the bot was down.
        self.handle_updates(&calls).await;
        loop {
            tokio::select! {
                event = self.emitter.recv() => match event {
                    None => break,
                    Some(event) => self.on_event(event.typ, &calls).await,
                },
                item = out.recv() => match item {
                    None => break,
                    Some(item) => self.on_outbound(item, &calls).await,
                },
                _ = &mut stop => break,
            }
        }
        self.ctx.stop_io().await;
        eprintln!("chat: stopped");
    }

    async fn on_event(&mut self, event: EventType, calls: &mpsc::Sender<Call>) {
        match event {
            EventType::IncomingMsg { chat_id, msg_id } => {
                if let Err(e) = self.on_incoming(chat_id, msg_id, calls).await {
                    eprintln!("chat: incoming message: {e}");
                }
            }
            EventType::WebxdcStatusUpdate { msg_id, .. } => {
                let app = self.store.lock().unwrap().state.app_msg;
                if app == Some(msg_id.to_u32()) {
                    self.handle_updates(calls).await;
                }
            }
            EventType::SecurejoinJoinerProgress {
                contact_id,
                progress: 1000,
            } => {
                if let Ok(Some(chat_id)) = ChatId::lookup_by_contact(&self.ctx, contact_id).await
                    && let Some((link, waiting)) = self.joining.remove(&chat_id)
                {
                    let name = match Contact::get_by_id(&self.ctx, contact_id).await {
                        Ok(c) => c.get_display_name().to_owned(),
                        Err(_) => "a wallet".to_owned(),
                    };
                    {
                        let store = &mut *self.store.lock().unwrap();
                        if let Some(addr) = addr_of(&link) {
                            store.state.peers.insert(
                                addr,
                                Peer {
                                    name,
                                    chat: chat_id.to_u32(),
                                    link,
                                },
                            );
                        }
                        if let Err(e) = store.save() {
                            eprintln!("chat: saving state: {e}");
                        }
                    }
                    let _ = calls.send(Call::Push).await;
                    for delivery in waiting {
                        self.send_proof(chat_id, delivery, calls).await;
                    }
                }
            }
            // Someone joined through our invite: another bot (through the
            // link in one of our requests, or an owner's forwarded
            // introduction) is now a peer too, so requests can go both ways.
            EventType::SecurejoinInviterProgress {
                contact_id,
                chat_id,
                ..
            } => {
                if contact_id == ContactId::SELF {
                    return;
                }
                let (owner, unpaired) = {
                    let store = self.store.lock().unwrap();
                    (store.state.owner_chat, store.state.principal.is_none())
                };
                // The first to join an unpaired bot's invite is its owner:
                // the invite was opened on the owner's machine during setup.
                if unpaired {
                    if let Err(e) = self.pin_owner(contact_id, chat_id) {
                        eprintln!("chat: pairing with the owner: {e}");
                        return;
                    }
                    if let Err(e) = self.send_app(false).await {
                        eprintln!("chat: sending the mini-app: {e}");
                    }
                    self.mark_connected().await;
                    let _ = calls.send(Call::Push).await;
                    return;
                }
                if owner == Some(chat_id.to_u32()) {
                    return;
                }
                let Ok(contact) = Contact::get_by_id(&self.ctx, contact_id).await else {
                    return;
                };
                let addr = contact.get_addr().to_owned();
                let mut changed = false;
                {
                    let store = &mut *self.store.lock().unwrap();
                    if !store.state.peers.contains_key(&addr) {
                        store.state.peers.insert(
                            addr.clone(),
                            Peer {
                                name: contact.get_display_name().to_owned(),
                                chat: chat_id.to_u32(),
                                link: String::new(),
                            },
                        );
                        changed = store.save().is_ok();
                    }
                }
                if changed {
                    eprintln!("chat: {} joined; now a peer", contact.get_display_name());
                    let _ = calls.send(Call::Push).await;
                }
            }
            EventType::Error(e) => eprintln!("chat: core error: {e}"),
            _ => {}
        }
    }

    /// Read the app's status updates past the last one handled, answer each
    /// call, and remember how far we got.
    async fn handle_updates(&mut self, calls: &mpsc::Sender<Call>) {
        let (app, last) = {
            let store = self.store.lock().unwrap();
            (store.state.app_msg, store.state.last_serial)
        };
        let Some(app) = app else { return };
        let app = MsgId::new(app);
        let updates = match self
            .ctx
            .get_webxdc_status_updates(app, StatusUpdateSerial::new(last))
            .await
        {
            Ok(s) => s,
            Err(e) => {
                eprintln!("chat: reading app updates: {e}");
                return;
            }
        };
        #[derive(Deserialize)]
        struct Item {
            serial: u32,
            payload: Value,
        }
        let items: Vec<Item> = match serde_json::from_str(&updates) {
            Ok(items) => items,
            Err(e) => {
                eprintln!("chat: app updates are not what core documents: {e}");
                return;
            }
        };
        for item in items {
            {
                let store = &mut *self.store.lock().unwrap();
                store.state.last_serial = store.state.last_serial.max(item.serial);
            }
            let Some(req) = item.payload.get("req").cloned() else {
                continue; // one of ours, or noise
            };
            let call = item
                .payload
                .get("call")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let args = item
                .payload
                .get("args")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let (tx, rx) = oneshot::channel();
            if calls
                .send(Call::Rpc {
                    call: call.clone(),
                    args,
                    reply: tx,
                })
                .await
                .is_err()
            {
                return;
            }
            let reply = match rx.await {
                Ok(Ok(ok)) => json!({ "res": req, "ok": ok }),
                Ok(Err(err)) => json!({ "res": req, "err": err }),
                Err(_) => json!({ "res": req, "err": "the wallet did not answer" }),
            };
            if !call.is_empty() {
                eprintln!(
                    "app: {call} → {}",
                    match reply.get("err") {
                        Some(e) => format!("error: {e}"),
                        None => "ok".to_owned(),
                    }
                );
            }
            self.send_update(reply).await;
        }
        if let Err(e) = self.store.lock().unwrap().save() {
            eprintln!("chat: saving state: {e}");
        }
    }

    /// An update the owner sees without opening the app: `info` shows as a
    /// line under the app in the chat, `notify` raises a notification. The
    /// payload is an event, so an open app refreshes too.
    async fn send_notice(&self, text: &str) {
        // A real message in the owner chat: it stays as the wallet's log and
        // raises Delta Chat's own notification.
        let owner = self.store.lock().unwrap().state.owner_chat;
        if let Some(owner) = owner
            && let Err(e) =
                chat::send_text_msg(&self.ctx, ChatId::new(owner), text.to_owned()).await
        {
            eprintln!("chat: sending a notice: {e}");
        }
        // And the same line as a webxdc `info` update: shown under the app
        // and clickable to open it. Its payload is an event, so an open app
        // refreshes at once. No `notify`: the message above notifies.
        let app = self.store.lock().unwrap().state.app_msg;
        let Some(app) = app else { return };
        let update = json!({
            "payload": { "event": { "type": "inbox_changed" } },
            "info": text,
        })
        .to_string();
        if let Err(e) = self
            .ctx
            .send_webxdc_status_update(MsgId::new(app), &update)
            .await
        {
            eprintln!("chat: sending an app notice: {e}");
        }
    }

    /// The peer's name for a message's sender: the name in the bot state, else
    /// the contact's display name.
    async fn sender_name(&self, chat_id: ChatId, from: ContactId) -> String {
        let Ok(contact) = Contact::get_by_id(&self.ctx, from).await else {
            return "a wallet".to_owned();
        };
        let store = self.store.lock().unwrap();
        store
            .state
            .peers
            .get(contact.get_addr())
            .or_else(|| {
                store
                    .state
                    .peers
                    .values()
                    .find(|p| p.chat == chat_id.to_u32())
            })
            .map(|p| p.name.clone())
            .unwrap_or_else(|| contact.get_display_name().to_owned())
    }

    async fn send_update(&self, payload: Value) {
        let app = self.store.lock().unwrap().state.app_msg;
        let Some(app) = app else { return };
        let update = json!({ "payload": payload }).to_string();
        if let Err(e) = self
            .ctx
            .send_webxdc_status_update(MsgId::new(app), &update)
            .await
        {
            eprintln!("chat: sending an app update: {e}");
        }
    }

    async fn on_outbound(&mut self, item: Outbound, calls: &mpsc::Sender<Call>) {
        match item {
            Outbound::Push(snapshot) => self.send_update(json!({ "push": snapshot })).await,
            Outbound::Event(event) => self.send_update(json!({ "event": event })).await,
            Outbound::Notice(text) => self.send_notice(&text).await,
            Outbound::Send { chat, text } => {
                if let Err(e) = chat::send_text_msg(&self.ctx, ChatId::new(chat), text).await {
                    eprintln!("chat: sending to chat {chat}: {e}");
                }
            }
            Outbound::Deliver {
                payment,
                amount,
                proof,
                reply,
            } => {
                if self.inflight.contains(&payment) {
                    return;
                }
                let Some(reply) = reply else {
                    eprintln!(
                        "chat: payment {payment} names no reply link: hand its proof over yourself"
                    );
                    let _ = calls.send(Call::DeliveryFailed(payment)).await;
                    return;
                };
                self.inflight.insert(payment);
                let delivery = Delivery {
                    payment,
                    amount,
                    proof,
                };
                self.deliver(reply, delivery, calls).await;
            }
        }
    }

    /// Send a proof to the payee behind `reply`: to the chat with that bot
    /// if it is a peer already, or after joining its invite now.
    async fn deliver(&mut self, reply: String, delivery: Delivery, calls: &mpsc::Sender<Call>) {
        let known = addr_of(&reply).and_then(|addr| {
            self.store
                .lock()
                .unwrap()
                .state
                .peers
                .get(&addr)
                .map(|p| p.chat)
        });
        if let Some(chat_id) = known {
            self.send_proof(ChatId::new(chat_id), delivery, calls).await;
            return;
        }
        if let Some((_, waiting)) = self.joining.values_mut().find(|(link, _)| *link == reply) {
            waiting.push(delivery);
            return;
        }
        eprintln!(
            "chat: joining the payee's invite for payment {}",
            delivery.payment
        );
        match securejoin::join_securejoin(&self.ctx, &reply).await {
            Ok(chat_id) => {
                self.joining.insert(chat_id, (reply, vec![delivery]));
            }
            Err(e) => {
                eprintln!("chat: joining the payee's invite: {e}");
                self.inflight.remove(&delivery.payment);
                let _ = calls.send(Call::DeliveryFailed(delivery.payment)).await;
            }
        }
    }

    async fn send_proof(
        &mut self,
        chat_id: ChatId,
        delivery: Delivery,
        calls: &mpsc::Sender<Call>,
    ) {
        let Delivery {
            payment,
            amount,
            proof,
        } = delivery;
        let mut msg = Message::new(Viewtype::File);
        let sent = msg
            .set_file_from_bytes(
                &self.ctx,
                &format!("coin-{payment}.glassproof"),
                proof.as_bytes(),
                Some("text/plain"),
            )
            .map(|()| {
                msg.set_text(format!(
                    "Coin proof for a payment of {amount}. A Glass Coins wallet credits it: \
                     `glass wallet receive <this file>`."
                ))
            });
        let result = match sent {
            Ok(()) => chat::send_msg(&self.ctx, chat_id, &mut msg)
                .await
                .map(|_| ()),
            Err(e) => Err(e),
        };
        self.inflight.remove(&payment);
        match result {
            Ok(()) => {
                eprintln!("chat: proof for payment {payment} sent");
                let _ = calls.send(Call::MarkDelivered(payment)).await;
            }
            Err(e) => {
                eprintln!("chat: sending the proof for payment {payment}: {e}");
                let _ = calls.send(Call::DeliveryFailed(payment)).await;
            }
        }
    }

    /// A message in a 1:1 chat: a coin proof is credited and receipted; a
    /// payment request goes to the owner's inbox. Anything else is left for
    /// the owner to read.
    async fn on_incoming(
        &mut self,
        chat_id: ChatId,
        msg_id: MsgId,
        calls: &mpsc::Sender<Call>,
    ) -> anyhow::Result<()> {
        let msg = Message::load_from_db(&self.ctx, msg_id).await?;
        if msg.get_from_id() == ContactId::SELF {
            return Ok(());
        }
        let chat = Chat::load_from_db(&self.ctx, chat_id).await?;
        if chat.typ != Chattype::Single {
            return Ok(()); // 1:1 only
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
        if let Some(request) = find_request(&text) {
            return self
                .on_request(chat_id, msg.get_from_id(), request, calls)
                .await;
        }
        // The owner forwarding another wallet's invite link into this chat:
        // an introduction. Join it; the handshake's end records the peer.
        let owner = self.store.lock().unwrap().state.owner_chat;
        if owner == Some(chat_id.to_u32())
            && let Some(link) = text
                .split_whitespace()
                .find(|w| w.starts_with("https://i.delta.chat/#"))
        {
            let link = link.trim_end_matches(['.', ',', ')']);
            let known = addr_of(link)
                .is_some_and(|a| self.store.lock().unwrap().state.peers.contains_key(&a));
            let answer = if known {
                "Already a contact.".to_owned()
            } else {
                match securejoin::join_securejoin(&self.ctx, link).await {
                    Ok(peer_chat) => {
                        self.joining
                            .insert(peer_chat, (link.to_owned(), Vec::new()));
                        "Pairing with that wallet…".to_owned()
                    }
                    Err(e) => format!("Could not pair: {e}"),
                }
            };
            chat::send_text_msg(&self.ctx, chat_id, answer).await?;
            return Ok(());
        }
        let t = text.trim();
        if t.len() < 64 || !t.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(());
        }
        let (tx, rx) = oneshot::channel();
        calls
            .send(Call::Receive {
                text: t.to_owned(),
                reply: tx,
            })
            .await
            .ok()
            .context("wallet task gone")?;
        let answer = match rx.await {
            Ok(Ok(view)) => {
                let total: u64 = view["received"]
                    .as_array()
                    .map(|rs| rs.iter().filter_map(|r| r["amount"].as_u64()).sum())
                    .unwrap_or(0);
                let deferred = view["deferred"].as_u64().unwrap_or(0);
                if total > 0 {
                    let from = self.sender_name(chat_id, msg.get_from_id()).await;
                    self.send_notice(&format!("Received {total} from {from}"))
                        .await;
                    format!("Received {total}. Thank you!")
                } else if deferred > 0 {
                    "Got the proof; crediting it once the ledger catches up.".to_owned()
                } else {
                    "That proof was already credited.".to_owned()
                }
            }
            Ok(Err(e)) => format!("Could not credit that proof: {e}"),
            Err(_) => "The wallet did not answer.".to_owned(),
        };
        chat::send_text_msg(&self.ctx, chat_id, answer).await?;
        Ok(())
    }

    /// A payment request arrived: into the owner's inbox, named after who
    /// sent it, and the app told.
    async fn on_request(
        &mut self,
        chat_id: ChatId,
        from: ContactId,
        request: PaymentRequest,
        calls: &mpsc::Sender<Call>,
    ) -> anyhow::Result<()> {
        let contact = Contact::get_by_id(&self.ctx, from).await?;
        // Forwarded by the owner: the asker is the wallet behind the request's
        // reply link, not the owner.
        let owner = self.store.lock().unwrap().state.owner_chat;
        let addr = if owner == Some(chat_id.to_u32()) {
            request
                .reply
                .as_deref()
                .and_then(addr_of)
                .unwrap_or_default()
        } else {
            contact.get_addr().to_owned()
        };
        let encoded = request.encode()?;
        let name = {
            let store = &mut *self.store.lock().unwrap();
            let forwarded = store.state.owner_chat == Some(chat_id.to_u32());
            let name = match store.state.peers.get(&addr) {
                Some(peer) => peer.name.clone(),
                // The owner forwarded a request from a human chat: the asker
                // is the wallet named in its reply link, met at payment time.
                None if forwarded => request
                    .reply
                    .as_deref()
                    .and_then(name_of)
                    .unwrap_or_else(|| "a wallet".to_owned()),
                // A wallet we did not pair with wrote to us directly:
                // remember the chat so the answer can go back.
                None => {
                    store.state.peers.insert(
                        addr.clone(),
                        Peer {
                            name: contact.get_display_name().to_owned(),
                            chat: chat_id.to_u32(),
                            link: request.reply.clone().unwrap_or_default(),
                        },
                    );
                    contact.get_display_name().to_owned()
                }
            };
            if store.state.inbox.iter().any(|e| e.request == encoded) {
                return Ok(());
            }
            let id = store.state.next_inbox;
            store.state.next_inbox += 1;
            store.state.inbox.push(InboxEntry {
                id,
                from: name.clone(),
                from_addr: addr,
                request: encoded,
                amount: request.amount.map(|a| a.0),
                memo: request.memo.clone(),
            });
            store.save()?;
            name
        };
        let notice = format!(
            "{name} asks for {}",
            request
                .amount
                .map_or("any amount".to_owned(), |a| a.0.to_string())
        );
        eprintln!("chat: {notice}");
        let _ = calls.send(Call::Push).await;
        // Shown as a line in the owner chat and raised as a notification,
        // so the owner hears of it without the app open.
        self.send_notice(&notice).await;
        Ok(())
    }
}

/// The first payment request in a message, if any: a bech32m word with one
/// of the request prefixes, with or without the `scsv:` link scheme.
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

/// The embedded mini-app written beside the account, for `set_file` to read;
/// `None` when the crate was built without it.
fn embedded_xdc(dc_dir: &Path) -> anyhow::Result<Option<PathBuf>> {
    #[cfg(feature = "embed-xdc")]
    {
        let path = dc_dir.join("glass-wallet.xdc");
        if std::fs::read(&path).ok().as_deref() != Some(EMBEDDED_XDC) {
            std::fs::write(&path, EMBEDDED_XDC)
                .with_context(|| format!("writing the mini-app to {}", path.display()))?;
        }
        Ok(Some(path))
    }
    #[cfg(not(feature = "embed-xdc"))]
    {
        let _ = dc_dir;
        Ok(None)
    }
}

/// Consume events until `pick` returns something, or `timeout` passes.
async fn wait_for<T>(
    emitter: &EventEmitter,
    timeout: Duration,
    mut pick: impl FnMut(&EventType) -> Option<T>,
) -> anyhow::Result<T> {
    tokio::time::timeout(timeout, async {
        while let Some(event) = emitter.recv().await {
            if let EventType::Error(e) = &event.typ {
                eprintln!("chat: core error: {e}");
            }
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
    use glass_core::resource::id::Address;
    use glass_wallet::request::Chain;

    #[test]
    fn requests_are_found_in_message_text() {
        let request = PaymentRequest::new(Chain::Local, Address([3; 32]));
        let s = request.encode().unwrap();
        assert_eq!(
            find_request(&format!("Payment request: {s}")),
            Some(request.clone())
        );
        assert_eq!(
            find_request(&format!("pay me scsv:{s}.")),
            Some(request.clone())
        );
        assert_eq!(find_request(&s.to_uppercase()), Some(request));
        assert_eq!(find_request("hello there"), None);
    }
}
