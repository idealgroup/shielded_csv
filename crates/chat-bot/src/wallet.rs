//! The wallet task: the one owner of the `WalletService`. It answers the
//! mini-app's calls, runs the background cycle the browser wallet runs
//! (ratchet, publish what is unpublished, deliver what is confirmed, update
//! the ledger state), keeps requests issued ahead, and hands proofs to the
//! chat side for delivery.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use glass_core::resource::value::Value as Amount;
use glass_wallet::request::PaymentRequest;
use glass_wallet::service::{
    Destination, Event, Handoff, Origin, RatchetOutcome, Recipient, WalletService,
};
use glass_wallet::storage::FileStorage;
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{Direction, Network, Status};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::state::{Payment, Store};
use crate::status::StatusTx;
use crate::view;

/// How many any-amount requests the Request screen can take at once.
const POOL: usize = 3;
/// The background cycle's period, as in the browser wallet.
const CYCLE: Duration = Duration::from_secs(4);

/// What the chat side asks the wallet.
pub enum Call {
    /// A mini-app call: the `client-wallet.js` function name and arguments.
    Rpc {
        call: String,
        args: Vec<Value>,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// A coin proof a counterparty sent, as text.
    Receive {
        text: String,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// The proof message for this payment went out.
    MarkDelivered(u64),
    /// Delivering this payment by chat failed for now; try again next cycle.
    DeliveryFailed(u64),
    /// Something in the bot state the app shows changed (peers, inbox).
    Push,
    /// The wallet's backup words, for the owner's eyes.
    Mnemonic(oneshot::Sender<Option<String>>),
}

/// What the wallet tells the chat side.
pub enum Outbound {
    /// The whole snapshot the app renders from.
    Push(Value),
    /// A wallet event, for the app to refresh on.
    Event(Value),
    /// A text message to a chat (a request to a peer, an answer to one).
    Send { chat: u32, text: String },
    /// A line for the owner to see without opening the app, raised as a
    /// notification too.
    Notice(String),
    /// A confirmed payment's proof, to send to the payee.
    Deliver {
        payment: u64,
        amount: u64,
        proof: String,
        reply: Option<String>,
    },
}

/// Open the keyfile, or create the wallet and credit it `mint` (demo
/// issuance, as the browser wallet does on creation).
pub async fn open_or_create(
    network: Network,
    keyfile: &Path,
    mint: u64,
) -> anyhow::Result<WalletService> {
    let transport = ReqwestTransport::shared();
    let storage = Box::new(FileStorage::open(keyfile)?);
    if storage.exists() {
        return Ok(WalletService::open(network, transport, storage).await?);
    }
    let (mut wallet, created) = WalletService::create(network, transport, storage).await?;
    eprintln!(
        "wallet created at {} (address {}); mnemonic is in the keyfile",
        keyfile.display(),
        hex::encode(created.address.to_bytes())
    );
    if mint > 0 {
        wallet.mint(Amount(mint)).await?;
    }
    Ok(wallet)
}

pub struct WalletTask {
    wallet: WalletService,
    store: Arc<Mutex<Store>>,
    /// This bot's invite link, the `reply` record of every request it issues.
    invite: String,
    calls: mpsc::Receiver<Call>,
    out: mpsc::Sender<Outbound>,
    events: mpsc::UnboundedReceiver<Event>,
    /// Payments handed to the chat side and not yet marked or failed.
    inflight: HashSet<u64>,
    status: StatusTx,
}

impl WalletTask {
    pub fn new(
        mut wallet: WalletService,
        store: Arc<Mutex<Store>>,
        invite: String,
        calls: mpsc::Receiver<Call>,
        out: mpsc::Sender<Outbound>,
        status: StatusTx,
    ) -> Self {
        let (tx, events) = mpsc::unbounded_channel();
        wallet.subscribe(Box::new(move |e| {
            let _ = tx.send(e.clone());
        }));
        let balance = wallet.balance().0;
        status.set(|s| s.balance = Some(balance));
        Self {
            wallet,
            store,
            invite,
            calls,
            out,
            events,
            inflight: HashSet::new(),
            status,
        }
    }

    /// Note whether the proof services answered, for the frontend's status.
    fn node(&self, ok: bool, error: Option<String>) {
        self.status.set(|s| {
            s.node_ok = ok;
            if let Some(e) = error {
                s.last_error = Some(e);
            } else if ok {
                s.last_error = None;
            }
        });
    }

    pub async fn run(mut self) {
        let mut tick = tokio::time::interval(CYCLE);
        if let Err(e) = self.top_up().await {
            eprintln!("wallet: issuing requests ahead: {e}");
        }
        self.push().await;
        loop {
            tokio::select! {
                call = self.calls.recv() => match call {
                    None => break,
                    Some(call) => self.handle(call).await,
                },
                event = self.events.recv() => if let Some(event) = event {
                    self.on_event(event).await;
                },
                _ = tick.tick() => self.cycle().await,
            }
        }
    }

    async fn handle(&mut self, call: Call) {
        match call {
            Call::Rpc { call, args, reply } => {
                let result = self.dispatch(&call, &args).await;
                let _ = reply.send(result);
            }
            Call::Receive { text, reply } => {
                let _ = reply.send(self.receive(&text).await);
            }
            Call::MarkDelivered(payment) => {
                self.inflight.remove(&payment);
                match self
                    .wallet
                    .deliver(payment, Destination::FileDownload)
                    .await
                {
                    Ok(_) => {
                        let store = &mut *self.store.lock().unwrap();
                        store.state.payments.entry(payment).or_default().sent = true;
                        if let Err(e) = store.save() {
                            eprintln!("wallet: saving state: {e}");
                        }
                    }
                    Err(e) => eprintln!("wallet: marking payment {payment} delivered: {e}"),
                }
                self.push().await;
            }
            Call::DeliveryFailed(payment) => {
                self.inflight.remove(&payment);
            }
            Call::Push => self.push().await,
            Call::Mnemonic(reply) => {
                let _ = reply.send(self.wallet.wallet().mnemonic().map(|m| m.to_string()));
            }
        }
    }

    async fn on_event(&mut self, event: Event) {
        let view = match &event {
            Event::BalanceUpdate(v) => json!({
                "type": "balance_update", "available": v.0, "owned": v.0, "incoming": 0
            }),
            Event::PaymentConfirmed(t) => {
                json!({ "type": "payment_confirmed", "transfer_id": t.id.to_string() })
            }
            Event::CoinReceived(t) => json!({
                "type": "transfer_claimed", "transfer_id": t.id.to_string(), "balance_sats": t.amount.0
            }),
            Event::PaymentDelivered(t) => {
                json!({ "type": "payment_delivered", "transfer_id": t.id.to_string() })
            }
            Event::LedgerStateUpdated(_) => return,
        };
        // Received coins are logged by the chat side, which knows the sender.
        if let Event::PaymentDelivered(t) = &event {
            let to = self.payee_name(t.id);
            let _ = self
                .out
                .send(Outbound::Notice(format!("Paid {} to {to}", t.amount.0)))
                .await;
        }
        let _ = self.out.send(Outbound::Event(view)).await;
        self.push().await;
    }

    /// The browser wallet's background cycle, minus the courier.
    async fn cycle(&mut self) {
        let mut changed = false;
        if self.wallet.ratchet_pending() {
            match self.wallet.ratchet().await {
                Ok(RatchetOutcome::Landed(_)) => {
                    changed = true;
                    self.node(true, None);
                }
                Ok(RatchetOutcome::NotLanded { .. }) => self.node(true, None),
                Err(e) => {
                    eprintln!("wallet: ratchet: {e}");
                    self.node(false, Some(e.to_string()));
                }
            }
        } else {
            let unpublished = self
                .wallet
                .history()
                .iter()
                .any(|t| t.direction == Direction::Sent && t.status == Status::Pending);
            if unpublished {
                match self.wallet.publish().await {
                    Ok(_) => {
                        changed = true;
                        self.node(true, None);
                    }
                    Err(e) => {
                        eprintln!("wallet: publish: {e}");
                        self.node(false, Some(e.to_string()));
                    }
                }
            } else {
                match self.wallet.update_ledger_state().await {
                    Ok(_) => self.node(true, None),
                    Err(e) => {
                        eprintln!("wallet: update ledger state: {e}");
                        self.node(false, Some(e.to_string()));
                    }
                }
            }
        }
        // Confirmed payments whose proof has not gone out.
        let due: Vec<(u64, u64)> = self
            .wallet
            .history()
            .iter()
            .filter(|t| t.direction == Direction::Sent && t.status == Status::Confirmed)
            .filter(|t| !self.inflight.contains(&t.id))
            .map(|t| (t.id, t.amount.0))
            .collect();
        for (payment, amount) in due {
            let reply = self
                .store
                .lock()
                .unwrap()
                .state
                .payments
                .get(&payment)
                .and_then(|p| p.reply.clone());
            match self.wallet.coin_proof_for(payment).await {
                Ok(proven) => {
                    self.inflight.insert(payment);
                    let _ = self
                        .out
                        .send(Outbound::Deliver {
                            payment,
                            amount,
                            proof: proven.proof.to_string(),
                            reply,
                        })
                        .await;
                }
                Err(e) => eprintln!("wallet: proof for payment {payment}: {e}"),
            }
        }
        match self.top_up().await {
            Ok(issued) => changed |= issued,
            Err(e) => eprintln!("wallet: issuing requests ahead: {e}"),
        }
        if changed {
            self.push().await;
        }
    }

    /// Issue any-amount requests until the pool holds `POOL`; whether any
    /// were issued (the app then wants a new snapshot).
    async fn top_up(&mut self) -> anyhow::Result<bool> {
        let mut issued = false;
        loop {
            let short = self.store.lock().unwrap().state.pool.len() < POOL;
            if !short {
                return Ok(issued);
            }
            let request = self.request(None, None).await?;
            let store = &mut *self.store.lock().unwrap();
            store.state.pool.push(request);
            store.save()?;
            issued = true;
        }
    }

    /// A fresh request naming this bot's invite link as where to reply.
    async fn request(
        &mut self,
        amount: Option<u64>,
        memo: Option<String>,
    ) -> anyhow::Result<String> {
        let mut request = self.wallet.new_request(amount.map(Amount), memo).await?;
        request.courier = None;
        request.reply = Some(self.invite.clone());
        Ok(request.encode()?)
    }

    fn history(&self) -> Vec<Value> {
        let holds_receipt = self.wallet.holds_receipt();
        let store = self.store.lock().unwrap();
        self.wallet
            .history()
            .iter()
            .map(|t| {
                let courier = match t.direction {
                    Direction::Sent => Some(
                        store
                            .state
                            .payments
                            .get(&t.id)
                            .and_then(|p| p.reply.as_deref())
                            .unwrap_or("chat"),
                    ),
                    Direction::Received => None,
                };
                view::transfer(t, holds_receipt, courier)
            })
            .collect()
    }

    fn snapshot(&self) -> Value {
        let (pool, contacts, inbox) = {
            let store = self.store.lock().unwrap();
            let contacts: Vec<Value> = store
                .state
                .peers
                .iter()
                .map(|(addr, peer)| json!({ "id": addr, "name": peer.name }))
                .collect();
            let inbox: Vec<Value> = store
                .state
                .inbox
                .iter()
                .map(|e| {
                    json!({
                        "id": e.id.to_string(),
                        "from": e.from,
                        "amount": e.amount,
                        "memo": e.memo,
                        "request": e.request,
                    })
                })
                .collect();
            (store.state.pool.clone(), contacts, inbox)
        };
        // The snapshot's balance is a plain number (the mini-app reads it so);
        // `getBalance` answers the web shape from `view::balance`.
        json!({
            "balance": self.wallet.balance().0,
            "history": self.history(),
            "pool": pool,
            "contacts": contacts,
            "invite": self.invite,
            "inbox": inbox,
        })
    }

    async fn push(&mut self) {
        let balance = self.wallet.balance().0;
        self.status.set(|s| s.balance = Some(balance));
        let _ = self.out.send(Outbound::Push(self.snapshot())).await;
    }

    async fn receive(&mut self, text: &str) -> Result<Value, String> {
        let handoff: Handoff = text.parse().map_err(|e| format!("{e}"))?;
        let receipts = self
            .wallet
            .receive(Origin::Handoff(handoff))
            .await
            .map_err(|e| e.to_string())?;
        let view = view::receipts(&receipts, self.wallet.holds_receipt());
        self.push().await;
        Ok(view)
    }

    /// Pay `to` (a request string) `amount` (required when the request names
    /// none): publish and return; the cycle ratchets and delivers.
    async fn pay(&mut self, items: &[(String, Option<u64>)]) -> Result<Vec<u64>, String> {
        let chain = self.wallet.network().chain;
        let mut recipients = Vec::new();
        let mut replies = Vec::new();
        for (to, amount) in items {
            let request = PaymentRequest::parse(to, chain).map_err(|e| e.to_string())?;
            replies.push(request.reply.clone());
            recipients.push(Recipient {
                to: request,
                amount: amount.map(Amount),
                destination: Some(Destination::FileDownload),
            });
        }
        let paid = self
            .wallet
            .pay(recipients, Duration::ZERO, tokio::time::sleep)
            .await
            .map_err(|e| e.to_string())?;
        {
            let store = &mut *self.store.lock().unwrap();
            for (id, reply) in paid.ids.iter().zip(replies) {
                store
                    .state
                    .payments
                    .insert(*id, Payment { reply, sent: false });
            }
            // A request paid is answered: out of the inbox.
            let paid_requests: Vec<String> =
                items.iter().map(|(to, _)| to.trim().to_owned()).collect();
            store.state.inbox.retain(|e| {
                !paid_requests
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&e.request))
            });
            store.save().map_err(|e| e.to_string())?;
        }
        self.push().await;
        Ok(paid.ids)
    }

    /// Ask the peer `contact` (an address) to pay: a fresh request, sent to
    /// their bot. Returns the request string.
    async fn request_from(
        &mut self,
        contact: &str,
        amount: Option<u64>,
        memo: Option<String>,
    ) -> Result<String, String> {
        let (chat, name) = {
            let store = self.store.lock().unwrap();
            let peer = store
                .state
                .peers
                .get(contact)
                .ok_or_else(|| format!("no contact {contact}"))?;
            (peer.chat, peer.name.clone())
        };
        let request = self
            .request(amount, memo.clone())
            .await
            .map_err(|e| e.to_string())?;
        let what = match (amount, &memo) {
            (Some(a), Some(m)) => format!("{a} ({m})"),
            (Some(a), None) => a.to_string(),
            (None, Some(m)) => format!("any amount ({m})"),
            (None, None) => "any amount".to_owned(),
        };
        let _ = self
            .out
            .send(Outbound::Send {
                chat,
                text: format!("Payment request for {what}: {request}"),
            })
            .await;
        eprintln!("wallet: asked {name} for {what}");
        let _ = self
            .out
            .send(Outbound::Notice(format!("Asked {name} for {what}")))
            .await;
        Ok(request)
    }

    /// Who a sent payment went to, by the peer behind its request's reply
    /// link.
    fn payee_name(&self, payment: u64) -> String {
        let store = self.store.lock().unwrap();
        store
            .state
            .payments
            .get(&payment)
            .and_then(|p| p.reply.as_deref())
            .and_then(crate::state::addr_of)
            .and_then(|addr| store.state.peers.get(&addr))
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "a wallet".to_owned())
    }

    /// Drop an inbox entry and tell the asker.
    async fn decline(&mut self, id: u64) -> Result<(), String> {
        let entry = {
            let store = &mut *self.store.lock().unwrap();
            let Some(i) = store.state.inbox.iter().position(|e| e.id == id) else {
                return Ok(());
            };
            let entry = store.state.inbox.remove(i);
            store.save().map_err(|e| e.to_string())?;
            entry
        };
        let chat = self
            .store
            .lock()
            .unwrap()
            .state
            .peers
            .get(&entry.from_addr)
            .map(|p| p.chat);
        if let Some(chat) = chat {
            let _ = self
                .out
                .send(Outbound::Send {
                    chat,
                    text: format!(
                        "Declined the request for {}.",
                        entry
                            .amount
                            .map_or("any amount".to_owned(), |a| a.to_string())
                    ),
                })
                .await;
        }
        let _ = self
            .out
            .send(Outbound::Notice(format!(
                "Declined {}'s request for {}",
                entry.from,
                entry
                    .amount
                    .map_or("any amount".to_owned(), |a| a.to_string())
            )))
            .await;
        self.push().await;
        Ok(())
    }

    async fn dispatch(&mut self, call: &str, args: &[Value]) -> Result<Value, String> {
        let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::Null);
        match call {
            "unlockStored" | "createWallet" | "initialize" | "ensureReady" => {
                self.push().await;
                Ok(json!({ "unlocked": true }))
            }
            "getBalance" => Ok(view::balance(&self.wallet)),
            "getHistory" => Ok(json!({ "transfers": self.history() })),
            "transferCount" => Ok(json!(
                self.wallet
                    .history()
                    .iter()
                    .filter(|t| t.direction == Direction::Sent)
                    .count()
            )),
            "createRequest" => {
                let amount = amount_of(&arg(0))?;
                let memo = arg(1).as_str().map(str::to_owned).filter(|m| !m.is_empty());
                self.request(amount, memo)
                    .await
                    .map(Value::from)
                    .map_err(|e| e.to_string())
            }
            "createLightningInvoice" => {
                // The mini-app sends the amount bare; the web API shape is
                // `{ amount_sats }`. Take either.
                let a = arg(0);
                let amount = amount_of(a.get("amount_sats").unwrap_or(&a))?.filter(|&a| a > 0);
                // The request string alone; the mini-app wraps it for the UI.
                self.request(amount, None)
                    .await
                    .map(Value::from)
                    .map_err(|e| e.to_string())
            }
            "address" => Ok(Value::from(hex::encode(self.wallet.address().to_bytes()))),
            "requestFrom" => {
                let contact = arg(0)
                    .as_str()
                    .ok_or("requestFrom needs a contact id")?
                    .to_owned();
                let amount = amount_of(&arg(1))?.filter(|&a| a > 0);
                let memo = arg(2).as_str().map(str::to_owned).filter(|m| !m.is_empty());
                let request = self.request_from(&contact, amount, memo).await?;
                self.push().await;
                Ok(Value::from(request))
            }
            "declineRequest" => {
                let id = id_of(&arg(0))?;
                self.decline(id).await?;
                Ok(Value::Null)
            }
            "inbox" => Ok(self.snapshot()["inbox"].clone()),
            "topUp" => {
                if self.top_up().await.map_err(|e| e.to_string())? {
                    self.push().await;
                }
                let pool = self.store.lock().unwrap().state.pool.clone();
                Ok(json!({ "pool": pool }))
            }
            "parseRequest" => {
                let s = arg(0)
                    .as_str()
                    .ok_or("parseRequest needs a string")?
                    .to_owned();
                let request = PaymentRequest::parse(&s, self.wallet.network().chain)
                    .map_err(|e| e.to_string())?;
                Ok(json!({
                    "address": hex::encode(request.address.to_bytes()),
                    "courier": request.courier,
                    "amount": request.amount.map(|a| a.0),
                    "memo": request.memo,
                    "reply": request.reply,
                }))
            }
            "payLightningInvoice" => {
                let a = arg(0);
                let invoice = a
                    .get("invoice")
                    .and_then(Value::as_str)
                    .ok_or("invoice is required")?
                    .to_owned();
                let amount = amount_of(a.get("amount_sats").unwrap_or(&Value::Null))?;
                let ids = self.pay(&[(invoice, amount)]).await?;
                // The payment id alone; the mini-app wraps it for the UI.
                let id = ids.first().ok_or("no payment made")?.to_string();
                Ok(Value::from(id))
            }
            "payMany" => {
                let items = arg(0)
                    .as_array()
                    .ok_or("payMany needs a list")?
                    .iter()
                    .map(|item| {
                        let to = item
                            .get("to")
                            .and_then(Value::as_str)
                            .ok_or("each payment needs `to`")?
                            .to_owned();
                        Ok((to, amount_of(item.get("amount").unwrap_or(&Value::Null))?))
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                let ids = self.pay(&items).await?;
                Ok(json!(ids.iter().map(u64::to_string).collect::<Vec<_>>()))
            }
            "coinProof" => {
                let id = id_of(&arg(0))?;
                let proven = self
                    .wallet
                    .coin_proof_for(id)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(Value::from(proven.proof.to_string()))
            }
            "receive" | "importProof" => {
                let text = arg(0).as_str().ok_or("a proof is required")?.to_owned();
                self.receive(&text).await
            }
            "mint" => {
                let amount = amount_of(&arg(0))?.ok_or("mint needs an amount")?;
                let balance = self
                    .wallet
                    .mint(Amount(amount))
                    .await
                    .map_err(|e| e.to_string())?;
                self.push().await;
                Ok(json!(balance.0))
            }
            "announce" | "setTransferMeta" => Ok(Value::Null),
            other => Err(format!("unknown call {other}")),
        }
    }
}

/// A JSON amount: a number, a numeric string, or null/absent for none.
fn amount_of(v: &Value) -> Result<Option<u64>, String> {
    match v {
        Value::Null => Ok(None),
        Value::Number(n) => n
            .as_u64()
            .or_else(|| {
                n.as_f64()
                    .filter(|f| *f >= 0.0 && f.fract() == 0.0)
                    .map(|f| f as u64)
            })
            .map(Some)
            .ok_or_else(|| format!("not an amount: {n}")),
        Value::String(s) if s.is_empty() => Ok(None),
        Value::String(s) => s
            .parse()
            .map(Some)
            .map_err(|_| format!("not an amount: {s}")),
        other => Err(format!("not an amount: {other}")),
    }
}

/// A history id, as the app passes it: a string or a number.
fn id_of(v: &Value) -> Result<u64, String> {
    match v {
        Value::Number(n) => n.as_u64().ok_or_else(|| format!("not a payment id: {n}")),
        Value::String(s) => s.parse().map_err(|_| format!("not a payment id: {s}")),
        other => Err(format!("not a payment id: {other}")),
    }
}

/// `FileStorage` has no "exists" of its own; a keyfile is a wallet.
trait Exists {
    fn exists(&self) -> bool;
}

impl Exists for FileStorage {
    fn exists(&self) -> bool {
        self.path().is_file()
    }
}

impl WalletTask {
    /// The config file's network, with the courier dropped: this wallet's
    /// requests say "reply in chat", and nothing is pulled from a courier.
    /// Nor is the account backed up there: the bot's keyfile stays on the
    /// owner's machine, as before couriers kept backups.
    pub fn network_for_chat(mut network: Network) -> Network {
        network.courier = None;
        network.backup = None;
        network
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE, UNIQUENESS_WINDOW};
    use glass_wallet::request::Chain;
    use glass_wallet::storage::MemoryStorage;

    const INVITE: &str = "https://i.delta.chat/#ABCD&v=3&i=x&s=y&a=bot%40example.org&n=Bot";

    /// A wallet task over an offline wallet (no proof services configured),
    /// enough for every call that touches no node.
    async fn offline_task() -> (WalletTask, mpsc::Receiver<Outbound>) {
        let network = Network {
            publisher: "http://127.0.0.1:1".into(),
            vrpc: None,
            archive: None,
            courier: Some("https://courier.example".into()),
            backup: Some("https://courier.example".into()),
            chain: Chain::Local,
            validator: None,
            publisher_key: None,
            validator_url: None,
            consensus: Consensus::new(MAX_ANCHOR_AGE, UNIQUENESS_WINDOW),
            explorer: None,
        };
        let (wallet, _) = WalletService::create(
            WalletTask::network_for_chat(network),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap();
        let dir = std::env::temp_dir().join(format!("glass-bot-test-{}", rand::random::<u64>()));
        let store = Arc::new(Mutex::new(Store::open(dir.join("state.json")).unwrap()));
        let (_calls_tx, calls_rx) = mpsc::channel(4);
        let (out_tx, out_rx) = mpsc::channel(64);
        let (status, _status_rx) = StatusTx::new();
        (
            WalletTask::new(wallet, store, INVITE.into(), calls_rx, out_tx, status),
            out_rx,
        )
    }

    #[tokio::test]
    async fn app_calls_over_an_offline_wallet() {
        let (mut task, mut out) = offline_task().await;
        assert_eq!(
            task.dispatch("getBalance", &[]).await,
            Ok(json!({ "available": 0, "owned": 0, "incoming": 0 }))
        );
        assert_eq!(task.dispatch("mint", &[json!(100)]).await, Ok(json!(100)));
        assert_eq!(task.dispatch("transferCount", &[]).await, Ok(json!(0)));
        assert_eq!(
            task.dispatch("getHistory", &[]).await,
            Ok(json!({ "transfers": [] }))
        );

        // Requests carry the invite link and no courier, whatever the file says.
        let request = task
            .dispatch("createRequest", &[json!(5), json!("lunch")])
            .await
            .unwrap();
        let parsed = task
            .dispatch("parseRequest", std::slice::from_ref(&request))
            .await
            .unwrap();
        assert_eq!(parsed["amount"], json!(5));
        assert_eq!(parsed["memo"], json!("lunch"));
        assert_eq!(parsed["reply"], json!(INVITE));
        assert_eq!(parsed["courier"], Value::Null);

        // The mini-app sends the amount bare (null for any amount); the web
        // shape `{ amount_sats }` is taken too. Both answer a request string.
        for arg in [Value::Null, json!(7), json!({ "amount_sats": 7 })] {
            let invoice = task
                .dispatch("createLightningInvoice", std::slice::from_ref(&arg))
                .await
                .unwrap();
            let parsed = task
                .dispatch("parseRequest", std::slice::from_ref(&invoice))
                .await
                .unwrap();
            assert_eq!(parsed["reply"], json!(INVITE));
            assert_eq!(
                parsed["amount"],
                if arg.is_null() { Value::Null } else { json!(7) }
            );
        }
        assert_eq!(
            task.dispatch("address", &[])
                .await
                .unwrap()
                .as_str()
                .map(str::len),
            Some(64)
        );

        // The pool fills to three and every entry is a request of ours.
        let pool = task.dispatch("topUp", &[]).await.unwrap();
        let pool = pool["pool"].as_array().unwrap().clone();
        assert_eq!(pool.len(), POOL);
        for r in &pool {
            let parsed = task
                .dispatch("parseRequest", std::slice::from_ref(r))
                .await
                .unwrap();
            assert_eq!(parsed["reply"], json!(INVITE));
            assert_eq!(parsed["amount"], Value::Null);
        }

        assert!(
            task.dispatch("nope", &[])
                .await
                .unwrap_err()
                .contains("unknown call")
        );
        assert!(
            task.dispatch("payLightningInvoice", &[json!({ "invoice": "garbage" })])
                .await
                .is_err()
        );

        // Every change pushed a snapshot; the last one is the app's state.
        let mut last = None;
        while let Ok(item) = out.try_recv() {
            if let Outbound::Push(snapshot) = item {
                last = Some(snapshot);
            }
        }
        let last = last.expect("snapshots were pushed");
        assert_eq!(last["balance"], json!(100));
        assert_eq!(last["pool"].as_array().unwrap().len(), POOL);
    }

    #[test]
    fn amounts_and_ids_parse() {
        assert_eq!(amount_of(&json!(5)), Ok(Some(5)));
        assert_eq!(amount_of(&json!(5.0)), Ok(Some(5)));
        assert_eq!(amount_of(&json!("7")), Ok(Some(7)));
        assert_eq!(amount_of(&Value::Null), Ok(None));
        assert_eq!(amount_of(&json!("")), Ok(None));
        assert!(amount_of(&json!(-1)).is_err());
        assert!(amount_of(&json!(1.5)).is_err());
        assert_eq!(id_of(&json!("12")), Ok(12));
        assert_eq!(id_of(&json!(12)), Ok(12));
        assert!(id_of(&json!("x")).is_err());
    }
}
