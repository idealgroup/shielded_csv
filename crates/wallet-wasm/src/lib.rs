//! The browser wallet: [`GlassWallet`] wraps a
//! [`WalletService`](glass_wallet::WalletService) for JavaScript. Methods
//! return plain objects (hex strings, numbers); the keyfile lives in the
//! page's `localStorage`.
//!
//! ```js
//! const wallet = await GlassWallet.open(network);   // or .create
//! const request = await wallet.new_request();      // `tscsv1…`, naming this wallet's courier
//! const payment = await wallet.send(request, 5);   // published; pending until synced
//! async function tick() {
//!   try {
//!     await wallet.sync();
//!     await wallet.exchange();
//!   } finally {
//!     setTimeout(tick, 4_000);
//!   }
//! }
//! await tick();
//! ```
//!
//! A payment is a coin sent offline plus one sigil finalising it, which the
//! publisher takes; `send` does both and returns at once. The coin becomes
//! provable — and only a coin *proof* credits — once the account has
//! ratcheted on that sigil's publication, which a node can show only after
//! the sigil's block is scanned: `sync` does that ratchet and hands back
//! the proof of every payment it confirmed, also as a `payment_confirmed`
//! event. `exchange` delivers confirmed proofs to the courier each payment's
//! request named and pulls incoming ones from this wallet's. `send_and_prove` does the whole
//! sender side in one blocking call instead. Nothing else can move the
//! account while a finalisation awaits its ratchet; `publish` retries a
//! finalisation the publisher did not take.
//!
//! Calls must not overlap, including other wallet actions: schedule the next
//! timer tick only after the previous call resolves.
//!
//! `network` is
//! `{ publisher, vrpc, archive?, courier?, chain, validator, validator_url, window_blocks }`,
//! `chain` one of `"main"`, `"test"`, `"local"`: the network payment requests
//! are written for (`scsv1…`, `tscsv1…`, `rscsv1…`) and checked against.

// Only meaningful in the browser; natively the crate is empty so workspace
// builds stay green.
#![cfg(target_arch = "wasm32")]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;

use js_sys::{Function, Promise, Uint8Array};
use serde::Serialize;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use glass_core::resource::value::Value;
use glass_wallet::request::Chain;
use glass_wallet::service::{
    Binding, Checks, Confirmation, Event, Handoff, LedgerStateAdvance, Proven, Publication,
    RatchetOutcome, Ratcheted,
};
use glass_wallet::storage::{Storage, StorageError};
use glass_wallet::transport::{
    BoxFuture, ReqwestTransport, Response, SharedTransport, Transport, TransportError,
};
use glass_wallet::{Direction, Network, Status, Transfer, WalletService};

/// The keyfile in the page's `localStorage`, hex under [`KEYFILE_KEY`].
struct BrowserStorage;

const KEYFILE_KEY: &str = "glass_wallet_keyfile";

fn local_storage() -> Result<web_sys::Storage, StorageError> {
    web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .ok_or_else(|| "localStorage is not available".into())
}

impl BrowserStorage {
    fn load_sync() -> Result<Option<Vec<u8>>, StorageError> {
        local_storage()?
            .get_item(KEYFILE_KEY)
            .map_err(js_error)?
            .map(|hex| hex::decode(hex).map_err(|_| "the stored keyfile is not hex".into()))
            .transpose()
    }

    fn save_sync(bytes: &[u8]) -> Result<(), StorageError> {
        local_storage()?
            .set_item(KEYFILE_KEY, &hex::encode(bytes))
            .map_err(js_error)
    }

    fn clear() -> Result<(), StorageError> {
        local_storage()?.remove_item(KEYFILE_KEY).map_err(js_error)
    }
}

impl Storage for BrowserStorage {
    fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
        Box::pin(async { Self::load_sync() })
    }

    fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
        Box::pin(async move { Self::save_sync(bytes) })
    }

    fn describe(&self) -> String {
        format!("localStorage[{KEYFILE_KEY}]")
    }
}

fn js_error(value: JsValue) -> StorageError {
    match value.as_string() {
        Some(s) => s.into(),
        None => js_sys::Error::from(value)
            .message()
            .as_string()
            .unwrap_or_default()
            .into(),
    }
}

fn error<E: std::fmt::Display>(e: E) -> JsValue {
    js_sys::Error::new(&e.to_string()).into()
}

fn parse_hash32(s: &str) -> Result<[u8; 32], JsValue> {
    let bytes = hex::decode(s.trim()).map_err(|_| error("must be hex"))?;
    bytes
        .try_into()
        .map_err(|_| error("must be 32 bytes (64 hex chars)"))
}

/// Resolve after `ms` milliseconds, on the host's `setTimeout` (a window or
/// a worker).
async fn sleep(ms: u32) {
    let promise = Promise::new(&mut |resolve, _reject| {
        let global = js_sys::global();
        if let Ok(set_timeout) = js_sys::Reflect::get(&global, &"setTimeout".into())
            .and_then(|f| f.dyn_into::<Function>())
        {
            let _ = set_timeout.call2(&global, &resolve, &JsValue::from(ms));
        } else {
            let _ = resolve.call0(&JsValue::NULL);
        }
    });
    let _ = JsFuture::from(promise).await;
}

/// Deadline for one HTTP request, as on native: the browser's `fetch` has
/// none, and a courier that never finishes a response would otherwise hold
/// the caller's wallet queue forever.
const REQUEST_TIMEOUT_MS: u32 = 30_000;

/// [`ReqwestTransport`] with [`REQUEST_TIMEOUT_MS`] on every request;
/// dropping the timed-out request aborts its `fetch`.
struct TimeoutTransport(ReqwestTransport);

impl TimeoutTransport {
    fn shared() -> SharedTransport {
        Arc::new(Self(ReqwestTransport::new()))
    }
}

async fn within_deadline(
    mut request: BoxFuture<'_, Result<Response, TransportError>>,
) -> Result<Response, TransportError> {
    let mut deadline = Box::pin(sleep(REQUEST_TIMEOUT_MS));
    std::future::poll_fn(|cx| {
        if let Poll::Ready(result) = request.as_mut().poll(cx) {
            return Poll::Ready(result);
        }
        if deadline.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err("request timed out".into()));
        }
        Poll::Pending
    })
    .await
}

impl Transport for TimeoutTransport {
    fn get<'a>(
        &'a self,
        url: &'a str,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(within_deadline(self.0.get(url, max_body)))
    }

    fn post<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(within_deadline(self.0.post(
            url,
            content_type,
            body,
            max_body,
        )))
    }
}

/// How `send_and_prove` polls for the sigil's landing: every `POLL_MS`,
/// for up to the caller's budget (`DEFAULT_WAIT_MS` unless given).
const POLL_MS: u32 = 3_000;
const DEFAULT_WAIT_MS: u32 = 180_000;

fn to_js<T: Serialize>(value: &T) -> Result<JsValue, JsValue> {
    // Plain objects and numbers, as JSON would give: maps become objects and
    // integers become JS numbers rather than BigInts.
    value
        .serialize(&serde_wasm_bindgen::Serializer::json_compatible())
        .map_err(error)
}

#[derive(serde::Deserialize)]
struct NetworkConfig {
    publisher: String,
    vrpc: Option<String>,
    archive: Option<String>,
    courier: Option<String>,
    chain: String,
    validator: Option<String>,
    validator_url: Option<String>,
    window_blocks: u32,
    /// The DA chain's block explorer, e.g. `https://mutinynet.com`.
    explorer: Option<String>,
}

fn parse_network(config: JsValue) -> Result<Network, JsValue> {
    let config: NetworkConfig = serde_wasm_bindgen::from_value(config).map_err(error)?;
    let validator = config
        .validator
        .as_deref()
        .map(|hex| {
            secp256k1::XOnlyPublicKey::from_slice(&parse_hash32(hex)?)
                .map_err(|_| error("validator is not a valid x-only public key"))
        })
        .transpose()?;
    let chain = match config.chain.as_str() {
        "main" => Chain::Main,
        "test" => Chain::Test,
        "local" => Chain::Local,
        _ => return Err(error("chain must be \"main\", \"test\" or \"local\"")),
    };
    Ok(Network {
        publisher: config.publisher,
        vrpc: config.vrpc,
        archive: config.archive,
        courier: config.courier,
        chain,
        validator,
        validator_url: config.validator_url,
        window_blocks: config.window_blocks,
        explorer: config.explorer,
    })
}

// ---- JS-shaped views of the service's reports.

#[derive(Serialize)]
struct TransferView {
    id: u64,
    direction: &'static str,
    amount: u64,
    counterparty: String,
    coin: String,
    nullifier: Option<String>,
    status: &'static str,
    timestamp: Option<u64>,
    /// The DA transaction carrying the sigil (hex), once located; see
    /// `explorer_url`.
    txid: Option<String>,
    /// For a sent payment, the courier its request named; `null` when the
    /// proof is the sender's to hand over.
    courier: Option<String>,
}

impl From<&Transfer> for TransferView {
    fn from(t: &Transfer) -> Self {
        Self {
            id: t.id,
            direction: match t.direction {
                Direction::Sent => "sent",
                Direction::Received => "received",
            },
            amount: t.amount.0,
            counterparty: hex::encode(t.counterparty.to_bytes()),
            coin: hex::encode(t.coin),
            nullifier: t.nullifier.map(|n| n.to_string()),
            status: match t.status {
                Status::Pending => "pending",
                Status::Published => "published",
                Status::Confirmed => "confirmed",
                Status::Delivered => "delivered",
            },
            timestamp: t.timestamp,
            txid: t.txid.clone(),
            courier: t.courier.clone(),
        }
    }
}

/// `{ advanced, root, via }`: whether the trusted ledger state moved, the
/// root it now holds (hex) when it did, and who served the consistency proof.
#[derive(Serialize)]
struct LedgerStateView {
    advanced: bool,
    root: Option<String>,
    via: Option<String>,
}

impl From<LedgerStateAdvance> for LedgerStateView {
    fn from(a: LedgerStateAdvance) -> Self {
        match a {
            LedgerStateAdvance::Unchanged => Self {
                advanced: false,
                root: None,
                via: None,
            },
            LedgerStateAdvance::Advanced { to, via } => Self {
                advanced: true,
                root: Some(hex::encode(to.digest())),
                via: Some(via.to_string()),
            },
        }
    }
}

#[derive(Serialize)]
struct ChecksView {
    ledger_state: LedgerStateView,
    tip_height: Option<u32>,
    lifetime: String,
}

impl From<&Checks> for ChecksView {
    fn from(c: &Checks) -> Self {
        Self {
            ledger_state: c.ledger_state.into(),
            tip_height: c.tip_height,
            lifetime: format!(
                "unspent from the account's anchor to the tip ({} tiles, via {})",
                c.tiles, c.via
            ),
        }
    }
}

#[derive(Serialize)]
struct PublicationView {
    via: String,
    height: u32,
    tip_height: Option<u32>,
    description: String,
}

impl From<Publication> for PublicationView {
    fn from(p: Publication) -> Self {
        Self {
            via: p.via.to_string(),
            height: p.height,
            tip_height: p.tip_height,
            description: p.to_string(),
        }
    }
}

/// A confirmed payment: the transfer's fields plus `proof`, the handoff.
#[derive(Serialize)]
struct ConfirmationView {
    #[serde(flatten)]
    transfer: TransferView,
    proof: String,
}

impl From<&Confirmation> for ConfirmationView {
    fn from(c: &Confirmation) -> Self {
        Self {
            transfer: (&c.transfer).into(),
            proof: c.proof.to_string(),
        }
    }
}

#[derive(Serialize)]
struct RatchetedView {
    nullifier: String,
    publication: PublicationView,
    anchored_at: String,
    confirmed: Vec<ConfirmationView>,
}

impl From<&Ratcheted> for RatchetedView {
    fn from(r: &Ratcheted) -> Self {
        Self {
            nullifier: r.nullifier.to_string(),
            publication: r.publication.into(),
            anchored_at: hex::encode(r.anchored_at.digest()),
            confirmed: r.confirmed.iter().map(Into::into).collect(),
        }
    }
}

#[derive(Serialize)]
struct EventView {
    r#type: &'static str,
    balance: Option<u64>,
    transfer: Option<TransferView>,
    /// The coin proof to hand `transfer.counterparty`, on `payment_confirmed`.
    proof: Option<String>,
    ledger_state: Option<LedgerStateView>,
}

impl From<&Event> for EventView {
    fn from(e: &Event) -> Self {
        match e {
            Event::BalanceUpdate(v) => Self {
                r#type: "balance_update",
                balance: Some(v.0),
                transfer: None,
                proof: None,
                ledger_state: None,
            },
            Event::PaymentConfirmed(c) => Self {
                r#type: "payment_confirmed",
                balance: None,
                transfer: Some((&c.transfer).into()),
                proof: Some(c.proof.to_string()),
                ledger_state: None,
            },
            Event::PaymentDelivered(t) => Self {
                r#type: "payment_delivered",
                balance: None,
                transfer: Some(t.into()),
                proof: None,
                ledger_state: None,
            },
            Event::CoinReceived(t) => Self {
                r#type: "coin_received",
                balance: None,
                transfer: Some(t.into()),
                proof: None,
                ledger_state: None,
            },
            Event::LedgerStateUpdated(a) => Self {
                r#type: "ledger_state_updated",
                balance: None,
                transfer: None,
                proof: None,
                ledger_state: Some((*a).into()),
            },
        }
    }
}

/// A wallet in the browser.
#[wasm_bindgen]
pub struct GlassWallet {
    service: Rc<RefCell<WalletService>>,
}

#[wasm_bindgen]
impl GlassWallet {
    /// Create a new wallet in the page's storage, which must hold none
    /// (`clear_keyfile` first to replace one). Returns
    /// `{ wallet, address, identity, mnemonic, binding }`.
    pub async fn create(network: JsValue) -> Result<JsValue, JsValue> {
        console_error_panic_hook::set_once();
        let (service, created) = WalletService::create(
            parse_network(network)?,
            TimeoutTransport::shared(),
            Box::new(BrowserStorage),
        )
        .await
        .map_err(error)?;
        let wallet = GlassWallet {
            service: Rc::new(RefCell::new(service)),
        };
        let result = js_sys::Object::new();
        js_sys::Reflect::set(&result, &"wallet".into(), &wallet.into())?;
        js_sys::Reflect::set(
            &result,
            &"address".into(),
            &hex::encode(created.address.to_bytes()).into(),
        )?;
        js_sys::Reflect::set(
            &result,
            &"identity".into(),
            &hex::encode(created.identity).into(),
        )?;
        js_sys::Reflect::set(
            &result,
            &"mnemonic".into(),
            &created
                .mnemonic
                .map(|m| m.to_string())
                .unwrap_or_default()
                .into(),
        )?;
        let binding = match created.binding {
            Binding::Root { root } => format!("bound at root {}", hex::encode(root.digest())),
            Binding::Offline { reason } => match reason {
                Some(reason) => format!("created offline: {reason}"),
                None => "created offline".into(),
            },
        };
        js_sys::Reflect::set(&result, &"binding".into(), &binding.into())?;
        Ok(result.into())
    }

    /// Open the wallet in the page's storage.
    pub async fn open(network: JsValue) -> Result<GlassWallet, JsValue> {
        console_error_panic_hook::set_once();
        let service = WalletService::open(
            parse_network(network)?,
            TimeoutTransport::shared(),
            Box::new(BrowserStorage),
        )
        .await
        .map_err(error)?;
        Ok(GlassWallet {
            service: Rc::new(RefCell::new(service)),
        })
    }

    /// Whether the page's storage holds a wallet.
    pub fn exists() -> Result<bool, JsValue> {
        Ok(BrowserStorage::load_sync().map_err(error)?.is_some())
    }

    /// The 12 backup words of the stored wallet, without opening it (no
    /// network needed); `null` when there is none.
    pub fn stored_mnemonic() -> Result<Option<String>, JsValue> {
        let Some(bytes) = BrowserStorage::load_sync().map_err(error)? else {
            return Ok(None);
        };
        let wallet = glass_wallet::Wallet::from_keyfile(&bytes).map_err(error)?;
        Ok(wallet.mnemonic().map(|m| m.to_string()))
    }

    /// Drop the stored wallet, so `create` can make a new one. The seed is
    /// gone with it unless the keyfile or mnemonic was backed up.
    pub fn clear_keyfile() -> Result<(), JsValue> {
        BrowserStorage::clear().map_err(error)
    }

    /// Restore a wallet's keyfile bytes into the page's storage (a backup
    /// import), replacing any wallet there. The bytes are checked to parse
    /// as a wallet first.
    pub fn import_keyfile(bytes: Uint8Array) -> Result<(), JsValue> {
        let bytes = bytes.to_vec();
        glass_wallet::Wallet::from_keyfile(&bytes).map_err(error)?;
        BrowserStorage::save_sync(&bytes).map_err(error)
    }

    /// Timestamps for the history come from this clock (unix seconds).
    pub fn set_clock(&self, clock: Function) {
        self.service.borrow_mut().set_clock(Box::new(move || {
            clock
                .call0(&JsValue::NULL)
                .ok()
                .and_then(|v| v.as_f64())
                .map_or(0, |v| v as u64)
        }));
    }

    /// Call `listener(event)` on every change; `event.type` is one of
    /// `balance_update`, `payment_confirmed` (with `transfer` and `proof`,
    /// the handoff for `transfer.counterparty`), `payment_delivered` (with
    /// `transfer`, once its proof reached the request's courier),
    /// `coin_received`, `ledger_state_updated`.
    pub fn subscribe(&self, listener: Function) {
        self.service.borrow_mut().subscribe(Box::new(move |event| {
            if let Ok(value) = to_js(&EventView::from(event)) {
                let _ = listener.call1(&JsValue::NULL, &value);
            }
        }));
    }

    pub fn address(&self) -> String {
        hex::encode(self.service.borrow().address().to_bytes())
    }

    /// Every address this wallet has issued (hex), first one first: what
    /// to watch for incoming coins.
    pub fn addresses(&self) -> Vec<String> {
        let service = self.service.borrow();
        let wallet = service.wallet();
        (0..wallet.addresses_issued())
            .map(|i| hex::encode(wallet.address_at(i).to_bytes()))
            .collect()
    }

    pub fn identity(&self) -> String {
        hex::encode(self.service.borrow().wallet().identity())
    }

    pub fn mnemonic(&self) -> Option<String> {
        self.service
            .borrow()
            .wallet()
            .mnemonic()
            .map(|m| m.to_string())
    }

    pub fn balance(&self) -> u64 {
        self.service.borrow().balance().0
    }

    /// The transfer history, newest first.
    pub fn history(&self) -> Result<JsValue, JsValue> {
        let service = self.service.borrow();
        let views: Vec<TransferView> = service.history().iter().rev().map(Into::into).collect();
        to_js(&views)
    }

    /// The block-explorer page of the DA transaction carrying transfer
    /// `id`'s sigil, or `undefined` until a node has located it or without
    /// an `explorer` in the network config.
    pub fn explorer_url(&self, id: u64) -> Option<String> {
        let service = self.service.borrow();
        let transfer = service.history().iter().find(|t| t.id == id)?;
        service.explorer_url(transfer)
    }

    /// The keyfile, for backup.
    pub fn export_keyfile(&self) -> Uint8Array {
        Uint8Array::from(self.service.borrow().wallet().to_keyfile().as_slice())
    }

    /// Issue a fresh diversified address.
    pub async fn new_address(&self) -> Result<String, JsValue> {
        let service = self.service.clone();
        let address = service.borrow_mut().new_address().await.map_err(error)?;
        Ok(hex::encode(address.to_bytes()))
    }

    /// A payment request (`tscsv1…`) on a fresh address, naming this
    /// wallet's courier and, if given, an amount and a memo.
    pub async fn new_request(
        &self,
        amount: Option<u64>,
        memo: Option<String>,
    ) -> Result<String, JsValue> {
        let service = self.service.clone();
        let request = service
            .borrow_mut()
            .new_request(amount.map(Value), memo)
            .await
            .map_err(error)?;
        request.encode().map_err(error)
    }

    /// Read a payment request for this wallet's network, or a bare 64-hex
    /// address: `{ address, courier, amount, memo }`.
    pub fn parse_request(&self, request: String) -> Result<JsValue, JsValue> {
        let request = self
            .service
            .borrow()
            .parse_request(&request)
            .map_err(error)?;
        #[derive(Serialize)]
        struct View {
            address: String,
            courier: Option<String>,
            amount: Option<u64>,
            memo: Option<String>,
        }
        to_js(&View {
            address: hex::encode(request.address.to_bytes()),
            courier: request.courier,
            amount: request.amount.map(|a| a.0),
            memo: request.memo,
        })
    }

    /// Credit the balance out of thin air (demo bootstrap). Returns the new balance.
    pub async fn mint(&self, amount: u64) -> Result<u64, JsValue> {
        let service = self.service.clone();
        let balance = service
            .borrow_mut()
            .mint(Value(amount))
            .await
            .map_err(error)?;
        Ok(balance.0)
    }

    /// Whether a finalisation awaits its ratchet: until `sync` (or
    /// `ratchet`) takes up its publication, nothing else can move the
    /// account.
    pub fn ratchet_pending(&self) -> bool {
        self.service.borrow().ratchet_pending()
    }

    /// Pay `amount` to `to` (a payment request, or a bare hex address):
    /// send and finalise, so the
    /// publisher holds the sigil, and return at once. Returns `{ id, code,
    /// nullifier, balance, already_published, checks }` — `id` is the
    /// history id, `code` the sender's own handle on the coin. The handoff
    /// comes later: `sync` ratchets once the sigil lands and reports the
    /// payment confirmed with its proof (also as a `payment_confirmed`
    /// event). If the finalisation fails the payment stays sent and
    /// pending; `publish` retries it.
    pub async fn send(&self, to: String, amount: u64) -> Result<JsValue, JsValue> {
        let service = self.service.clone();
        let mut service = service.borrow_mut();
        let to = service.parse_request(&to).map_err(error)?;
        let payment = service.pay(&to, Value(amount)).await.map_err(error)?;
        let id = service
            .history()
            .iter()
            .rev()
            .find(|t| t.coin == payment.code.identifier)
            .map(|t| t.id)
            .unwrap_or_default();
        #[derive(Serialize)]
        struct PaymentView {
            id: u64,
            code: String,
            nullifier: String,
            balance: u64,
            already_published: bool,
            checks: Option<ChecksView>,
        }
        to_js(&PaymentView {
            id,
            code: payment.code.to_string(),
            nullifier: payment.nullifier.to_string(),
            balance: payment.balance.0,
            already_published: payment.already_published,
            checks: payment.checks.as_ref().map(Into::into),
        })
    }

    /// `send`, then wait for the sigil to land (polling the vRPC for up to
    /// `wait_ms`, three minutes by default), ratchet, and build the coin
    /// proof: the whole sender side in one call. Returns `{ id, proof,
    /// code, nullifier, balance, already_published, checks, ratcheted }` —
    /// `proof` is the handoff the recipient passes to `receive`.
    ///
    /// A finalisation still pending from an earlier call is ratcheted on
    /// first, the same way. If the sigil does not land within the budget
    /// the call rejects, the payment stays sent and published, and `sync`
    /// confirms it later.
    pub async fn send_and_prove(
        &self,
        to: String,
        amount: u64,
        wait_ms: Option<u32>,
    ) -> Result<JsValue, JsValue> {
        let attempts = wait_ms.unwrap_or(DEFAULT_WAIT_MS).div_ceil(POLL_MS).max(1);
        let service = self.service.clone();
        let to = service.borrow().parse_request(&to).map_err(error)?;
        let paid = service
            .borrow_mut()
            .pay_and_prove(&to, Value(amount), attempts, || sleep(POLL_MS))
            .await
            .map_err(error)?;
        #[derive(Serialize)]
        struct View {
            id: u64,
            proof: String,
            code: String,
            nullifier: String,
            balance: u64,
            already_published: bool,
            checks: Option<ChecksView>,
            ratcheted: RatchetedView,
        }
        to_js(&View {
            id: paid.id,
            proof: paid.proof.to_string(),
            code: paid.payment.code.to_string(),
            nullifier: paid.payment.nullifier.to_string(),
            balance: paid.payment.balance.0,
            already_published: paid.payment.already_published,
            checks: paid.payment.checks.as_ref().map(Into::into),
            ratcheted: (&paid.ratcheted).into(),
        })
    }

    /// Create the coin paying `amount` to `to` without publishing, so
    /// several payments can share one sigil (`publish`). Returns
    /// `{ code, nullifier, balance }`.
    pub async fn create_outgoing_coin(&self, to: String, amount: u64) -> Result<JsValue, JsValue> {
        let service = self.service.clone();
        let to = service.borrow().parse_request(&to).map_err(error)?;
        let sent = service
            .borrow_mut()
            .create_outgoing_coin(&to, Value(amount))
            .await
            .map_err(error)?;
        #[derive(Serialize)]
        struct View {
            code: String,
            nullifier: String,
            balance: u64,
        }
        to_js(&View {
            code: sent.code.to_string(),
            nullifier: sent.nullifier.to_string(),
            balance: sent.balance.0,
        })
    }

    /// Publish the account: prove the next key unspent, sign one sigil over
    /// every payment sent since the last ratchet and submit it — or resend
    /// the one still pending from an earlier attempt (re-signing it if its
    /// anchor went stale). Returns `{ nullifier, balance, resubmitted,
    /// already_published, resigned, checks }`.
    pub async fn publish(&self) -> Result<JsValue, JsValue> {
        let service = self.service.clone();
        let finalised = service.borrow_mut().publish().await.map_err(error)?;
        #[derive(Serialize)]
        struct View {
            nullifier: String,
            balance: u64,
            resubmitted: bool,
            already_published: bool,
            resigned: bool,
            checks: Option<ChecksView>,
        }
        to_js(&View {
            nullifier: finalised.nullifier.to_string(),
            balance: finalised.balance.0,
            resubmitted: finalised.resubmitted,
            already_published: finalised.already_published,
            resigned: finalised.resigned,
            checks: finalised.checks.as_ref().map(Into::into),
        })
    }

    /// Ratchet on the pending finalisation's publication. Returns
    /// `{ landed: true, ratcheted: { nullifier, publication, anchored_at,
    /// confirmed } }`, or `{ landed: false, blocks_until_stale }` while the
    /// sigil has not landed.
    pub async fn ratchet(&self) -> Result<JsValue, JsValue> {
        let service = self.service.clone();
        let outcome = service.borrow_mut().ratchet().await.map_err(error)?;
        #[derive(Serialize)]
        struct View {
            landed: bool,
            ratcheted: Option<RatchetedView>,
            blocks_until_stale: Option<u64>,
        }
        to_js(&match outcome {
            RatchetOutcome::Landed(ratcheted) => View {
                landed: true,
                ratcheted: Some((&ratcheted).into()),
                blocks_until_stale: None,
            },
            RatchetOutcome::NotLanded { blocks_until_stale } => View {
                landed: false,
                ratcheted: None,
                blocks_until_stale: Some(blocks_until_stale),
            },
        })
    }

    /// Bring the trusted ledger state up to the vRPC's current root, attested
    /// by the validator. Returns `{ advanced, root, via }`.
    pub async fn update_ledger_state(&self) -> Result<JsValue, JsValue> {
        let service = self.service.clone();
        let advance = service
            .borrow_mut()
            .update_ledger_state()
            .await
            .map_err(error)?;
        to_js(&LedgerStateView::from(advance))
    }

    /// The coin proof for a sent payment (by history id), once its
    /// finalisation is ratcheted on. Returns `{ proof }`, the handoff
    /// string; it is built from the keyfile alone.
    pub async fn coin_proof(&self, payment: u64) -> Result<JsValue, JsValue> {
        let service = self.service.clone();
        let Proven { proof } = service
            .borrow()
            .coin_proof_for(payment)
            .await
            .map_err(error)?;
        #[derive(Serialize)]
        struct View {
            proof: String,
        }
        to_js(&View {
            proof: proof.to_string(),
        })
    }

    /// Credit a coin from the sender's coin proof. A bare coin code is
    /// refused. Returns `{ amount, balance, ledger_state }`.
    pub async fn receive(&self, handoff: String) -> Result<JsValue, JsValue> {
        let handoff: Handoff = handoff
            .parse()
            .map_err(|_| error("the handoff is neither a coin code nor a coin proof"))?;
        let service = self.service.clone();
        let received = service.borrow_mut().receive(handoff).await.map_err(error)?;
        #[derive(Serialize)]
        struct View {
            amount: u64,
            balance: u64,
            ledger_state: LedgerStateView,
        }
        to_js(&View {
            amount: received.amount.0,
            balance: received.balance.0,
            ledger_state: received.ledger_state.into(),
        })
    }

    /// Ratchet on the pending finalisation if it landed and advance the
    /// trusted ledger state. Returns `{ ledger_state, ratcheted, confirmed,
    /// unconfirmed: Transfer[] }`; each `confirmed` entry is a transfer
    /// plus `proof`, the handoff for its `counterparty`.
    pub async fn sync(&self) -> Result<JsValue, JsValue> {
        let service = self.service.clone();
        let report = service.borrow_mut().sync().await.map_err(error)?;
        #[derive(Serialize)]
        struct View {
            ledger_state: LedgerStateView,
            ratcheted: Option<RatchetedView>,
            confirmed: Vec<ConfirmationView>,
            unconfirmed: Vec<TransferView>,
        }
        to_js(&View {
            ledger_state: report.ledger_state.into(),
            ratcheted: report.ratcheted.as_ref().map(Into::into),
            confirmed: report.confirmed.iter().map(Into::into).collect(),
            unconfirmed: report.unconfirmed.iter().map(Into::into).collect(),
        })
    }

    /// Deliver confirmed payments and pull incoming proofs from the courier.
    pub async fn exchange(&self) -> Result<JsValue, JsValue> {
        let service = self.service.clone();
        let report = service.borrow_mut().exchange().await.map_err(error)?;
        #[derive(Serialize)]
        struct View {
            delivered: Vec<u64>,
            failed: Vec<u64>,
            received: Vec<TransferView>,
            rejected: usize,
            deferred: usize,
        }
        to_js(&View {
            delivered: report.delivered,
            failed: report.failed,
            received: report.received.iter().map(Into::into).collect(),
            rejected: report.rejected,
            deferred: report.deferred,
        })
    }

    /// The publisher's status: `{ pending, window_blocks }`.
    pub async fn status(&self) -> Result<JsValue, JsValue> {
        let service = self.service.clone();
        let status = service.borrow().status().await.map_err(error)?;
        to_js(&status)
    }
}
