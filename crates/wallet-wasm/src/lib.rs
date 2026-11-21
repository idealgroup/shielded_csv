//! The browser wallet: [`GlassWallet`] wraps a
//! [`WalletService`](glass_wallet::WalletService) for JavaScript. Methods
//! return plain objects (hex strings, numbers); the keyfile lives in the
//! page's `localStorage`.
//!
//! ```js
//! const wallet = await GlassWallet.open(network);   // or .create
//! const request = await wallet.new_request();      // `tscsv1…`, naming this wallet's courier
//! await wallet.pay([{ to: request, amount: 5 }], 0); // published; the timer finishes it
//! async function tick() {
//!   try {
//!     if (wallet.ratchet_pending()) await wallet.ratchet();
//!     if (!wallet.ratchet_pending()) {
//!       await wallet.update_ledger_state();
//!       for (const t of wallet.history().filter((t) => t.direction === "sent" && t.status === "confirmed")) {
//!         const r = await wallet.deliver(BigInt(t.id), t.courier ? { courier: t.courier } : "download");
//!         if (r.proof) download(r.proof);
//!       }
//!       await wallet.receive();                     // pull this wallet's courier
//!     }
//!     await wallet.back_up();                       // the encrypted backup, if it changed
//!   } finally {
//!     setTimeout(tick, 4_000);
//!   }
//! }
//! await tick();
//! ```
//!
//! The functions follow the spec's payment flow: `create_outgoing_coin`
//! makes a coin offline, `publish` signs and submits the one sigil over
//! every coin since the last ratchet, `ratchet` takes up its publication
//! once the sigil's block is scanned, `deliver` hands a confirmed payment's
//! coin proof to its courier or back for download, and `receive` credits
//! proofs from this wallet's courier or one handed over. `back_up` keeps
//! the account's encrypted backup at the network's `backup` courier current,
//! and `restore` brings a wallet back from its 12 words. `pay` runs the
//! sender side for any number of recipients; with a zero timeout it returns
//! once published and the timer finishes the rest. Nothing else can move
//! the account while a finalisation awaits its ratchet; `publish` retries a
//! finalisation the publisher did not take.
//!
//! Async calls take turns: one made while another is in flight waits for
//! it. A plain call (`balance`, `history`, …) made while an async call is in
//! flight throws "the wallet is busy" rather than waiting, so schedule the
//! next timer tick after the previous one resolves. Event listeners run as
//! microtasks, which can run while the call that raised the event is still in
//! progress and holds the wallet, so a listener should defer, or use the async
//! calls, rather than call a plain method straight away.
//!
//! `network` is
//! `{ publisher, vrpc, archive?, courier?, backup?, chain, validator, validator_url,
//! uniqueness_window, max_anchor_age, sequencing?, names? }`,
//! `chain` one of `"main"`, `"test"`, `"local"`: the network payment requests
//! are written for (`scsv1…`, `tscsv1…`, `rscsv1…`) and checked against.

// Only meaningful in the browser; natively the crate is empty so workspace
// builds stay green.
#![cfg(target_arch = "wasm32")]

mod errors;

use std::cell::{Ref, RefCell, RefMut};
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;

use futures_util::lock::Mutex;
use js_sys::{Function, Promise, Uint8Array};
use serde::Serialize;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use glass_core::claim::withdrawal::{
    L1Network, ScriptType, parse_lightning_invoice, script_of_address,
};
use glass_core::resource::value::Value;
use glass_wallet::faucet_tokens;
use glass_wallet::request::{Chain, PaymentRequest};
use glass_wallet::service::{
    Binding, Checks, ConfirmedRoute, Delivered, Destination, Event, Gift, GiftStatus, Handoff,
    LedgerStateAdvance, Origin, PayoutState, Publication, RatchetOutcome, Ratcheted, Recipient,
    Resolved, TakenBack, TipChange, TipRecipient, TipRoute, TipStatus,
};
use glass_wallet::storage::{MemoryStorage, Storage, StorageError};
use glass_wallet::transport::{
    BoxFuture, ReqwestTransport, Response, SharedTransport, Transport, TransportError,
};
use glass_wallet::withdrawal_tokens;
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

    /// Save `bytes` over the stored wallet, which must be one this version
    /// cannot read unless `replace` says it may go (the unused wallet the web
    /// app made ahead): any other may hold coins and pending state.
    fn replace_sync(bytes: &[u8], replace: bool) -> Result<(), StorageError> {
        if !replace
            && matches!(Self::load_sync(), Ok(Some(stored)) if glass_wallet::Wallet::from_keyfile(&stored).is_ok())
        {
            return Err("this browser holds a wallet already".into());
        }
        Self::save_sync(bytes)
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

/// A gift account's keyfile in the page's `localStorage`, hex under
/// `glass_gift_<address>`, kept until the destination wallet credits the
/// sweep coin so an interrupted sweep resumes from the same signed state.
struct GiftStorage(String);

impl GiftStorage {
    fn new(gift: &Gift) -> Self {
        Self(format!(
            "glass_gift_{}",
            hex::encode(gift.address.to_bytes())
        ))
    }

    fn clear(&self) {
        if let Ok(storage) = local_storage() {
            let _ = storage.remove_item(&self.0);
        }
    }
}

impl Storage for GiftStorage {
    fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
        Box::pin(async {
            local_storage()?
                .get_item(&self.0)
                .map_err(js_error)?
                .map(|hex| hex::decode(hex).map_err(|_| "the stored keyfile is not hex".into()))
                .transpose()
        })
    }

    fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
        Box::pin(async move {
            local_storage()?
                .set_item(&self.0, &hex::encode(bytes))
                .map_err(js_error)
        })
    }

    fn describe(&self) -> String {
        format!("localStorage[{}]", self.0)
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

/// The L1 network whose addresses a withdrawal on `chain` pays.
fn l1_network(chain: Chain) -> Option<L1Network> {
    match chain {
        Chain::Main => Some(L1Network::Bitcoin),
        Chain::Test => Some(L1Network::Signet),
        Chain::Local => None,
    }
}

fn error<E: std::fmt::Display>(e: E) -> JsValue {
    js_sys::Error::new(&e.to_string()).into()
}

// Payment refusal codes come from the service error's origin and status,
// never text supplied by a courier or another network peer. The browser uses
// this code to pause automatic submission while retaining signed pending state.
fn service_error(e: glass_wallet::service::Error) -> JsValue {
    let value = js_sys::Error::new(&e.to_string());
    if let Some(code) = errors::publisher_code(&e) {
        let _ = js_sys::Reflect::set(&value, &"publisherCode".into(), &code.into());
    }
    // A withdrawal token the bridge will not take, found before any coin
    // was made: the browser passes over that token for the next.
    // A withdrawal that failed after its coin was made names the payment:
    // how the browser tells it from one that made nothing, whatever other
    // tabs of the wallet did meanwhile.
    if let glass_wallet::service::Error::WithdrawalAfterSpend { id, .. } = &e {
        let _ = js_sys::Reflect::set(&value, &"withdrawalId".into(), &(*id as f64).into());
    }
    // A payment that failed with its coins in the wallet names them
    // (`paymentIds`): it must not be made again, and the wallet's own
    // publishing finishes it. One that made nothing carries no ids.
    if let glass_wallet::service::Error::PaymentAfterSpend { ids, .. } = &e {
        let ids: js_sys::Array = ids.iter().map(|id| JsValue::from(*id as f64)).collect();
        let _ = js_sys::Reflect::set(&value, &"paymentIds".into(), &ids.into());
    }
    if matches!(e, glass_wallet::service::Error::TokenRefused(_)) {
        let _ = js_sys::Reflect::set(&value, &"tokenRefused".into(), &true.into());
    }
    // A names-service failure carries a fixed code, so the browser never
    // reads the service's words to tell them apart.
    if let Some(code) = errors::names_code(&e) {
        let _ = js_sys::Reflect::set(&value, &"namesCode".into(), &code.into());
    }
    if let glass_wallet::service::Error::TipRouteChanged { handle }
    | glass_wallet::service::Error::NameKeyChanged { handle } = &e
    {
        let _ = js_sys::Reflect::set(&value, &"tipHandle".into(), &handle.as_str().into());
    }
    value.into()
}

// Terminal gift verdicts come only from service variants, never from text
// that a courier or another network peer can put in an error message.
fn gift_error(e: glass_wallet::service::Error) -> JsValue {
    let code = match &e {
        glass_wallet::service::Error::AlreadySwept => Some("AlreadySwept"),
        glass_wallet::service::Error::NothingToSweep => Some("NothingToSweep"),
        _ => None,
    };
    let value = service_error(e);
    if let Some(code) = code {
        let _ = js_sys::Reflect::set(&value, &"giftCode".into(), &code.into());
    }
    value
}

fn confirmed_tip_route(route: &str, address: Option<String>) -> Result<ConfirmedRoute, JsValue> {
    Ok(match (route, address) {
        ("escrow", None) => ConfirmedRoute::Escrow,
        ("registered", Some(address)) => ConfirmedRoute::Registered {
            address: glass_core::resource::id::Address(parse_hash32(&address)?),
        },
        _ => {
            return Err(error(
                "route is \"escrow\", or \"registered\" with the address shown",
            ));
        }
    })
}

fn parse_tip_batch(id: &str) -> Result<[u8; 16], JsValue> {
    let mut batch = [0; 16];
    hex::decode_to_slice(id, &mut batch).map_err(error)?;
    Ok(batch)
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

    fn put<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(within_deadline(self.0.put(
            url,
            content_type,
            body,
            max_body,
        )))
    }
}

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
    /// The courier the account's encrypted backup is kept at.
    backup: Option<String>,
    chain: String,
    validator: Option<String>,
    validator_url: Option<String>,
    /// The publisher's x-only key, whose receipts `publish` checks.
    publisher_key: Option<String>,
    uniqueness_window: u32,
    max_anchor_age: u32,
    /// The sequencing mode, `"l1"` (the default) or `"validator"`.
    sequencing: Option<String>,
    /// The DA chain's block explorer, e.g. `https://mutinynet.com`.
    explorer: Option<String>,
    /// The bridge withdrawal claims go to, and its x-only key.
    bridge: Option<String>,
    bridge_key: Option<String>,
    /// The names service X handles are tipped through (`<faucet>/names`).
    #[serde(default)]
    names: Option<String>,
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
    let publisher_key = config
        .publisher_key
        .as_deref()
        .map(|hex| {
            secp256k1::XOnlyPublicKey::from_slice(&parse_hash32(hex)?)
                .map_err(|_| error("publisher_key is not a valid x-only public key"))
        })
        .transpose()?;
    let bridge_key = config
        .bridge_key
        .as_deref()
        .map(|hex| {
            secp256k1::XOnlyPublicKey::from_slice(&parse_hash32(hex)?)
                .map_err(|_| error("bridge_key is not a valid x-only public key"))
        })
        .transpose()?;
    let sequencing = match config.sequencing.as_deref() {
        Some(name) => name.parse().map_err(|e: String| error(e))?,
        None => glass_core::parameters::Sequencing::L1,
    };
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
        backup: config.backup,
        chain,
        validator,
        publisher_key,
        validator_url: config.validator_url,
        consensus: glass_core::parameters::Consensus::new(
            config.max_anchor_age,
            config.uniqueness_window,
        )
        .with_sequencing(sequencing),
        explorer: config.explorer,
        bridge: config.bridge,
        bridge_key,
        names: config.names,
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
    confirmation: &'static str,
    proof_delivered: bool,
    handoff_delivered: bool,
    timestamp: Option<u64>,
    /// The DA transaction carrying the sigil (hex), once located; see
    /// `explorer_url`.
    txid: Option<String>,
    /// For a sent payment, the courier its request named; `null` when the
    /// proof is the sender's to hand over.
    courier: Option<String>,
    /// For a sent payment, the courier its request named, even when the
    /// payer chose to hand the proof over itself.
    request_courier: Option<String>,
    /// For a withdrawal: the script paid and where its claim stands, as
    /// the wallet last recorded it.
    withdrawal: Option<WithdrawalView>,
    /// For a sent payment that tipped an X handle (`tip`), the handle,
    /// recorded as it was paid.
    tip: Option<String>,
}

#[derive(Serialize)]
struct WithdrawalView {
    /// The L1 `scriptPubKey` withdrawn to, hex.
    script: String,
    kind: &'static str,
    invoice: Option<String>,
    reason: Option<String>,
    /// `unclaimed`, `acknowledged`, `lightning_pending`, `paid`, `expired` or `rejected`.
    state: &'static str,
}

impl From<&glass_wallet::Withdrawal> for WithdrawalView {
    fn from(w: &glass_wallet::Withdrawal) -> Self {
        Self {
            script: w
                .opening
                .onchain_script()
                .map(hex::encode)
                .unwrap_or_default(),
            kind: if w.opening.lightning_invoice().is_some() {
                "lightning"
            } else {
                "onchain"
            },
            invoice: w.opening.lightning_invoice().map(str::to_owned),
            reason: match &w.outcome {
                Some(glass_wallet::WithdrawalOutcome::LightningPending { reason }) => {
                    reason.clone()
                }
                Some(glass_wallet::WithdrawalOutcome::Rejected(reason)) => Some(reason.clone()),
                _ => None,
            },
            state: match &w.outcome {
                Some(glass_wallet::WithdrawalOutcome::Paid { .. }) => "paid",
                Some(glass_wallet::WithdrawalOutcome::LightningPending { .. }) => {
                    "lightning_pending"
                }
                Some(glass_wallet::WithdrawalOutcome::Expired) => "expired",
                Some(glass_wallet::WithdrawalOutcome::Rejected(_)) => "rejected",
                None if w.claimed() => "acknowledged",
                None => "unclaimed",
            },
        }
    }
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
                Status::L2Confirmed => "l2_confirmed",
                Status::Confirmed => "confirmed",
                Status::Delivered => "delivered",
                Status::DeliveryFailed => "delivery_failed",
            },
            confirmation: match t.confirmation {
                glass_wallet::Confirmation::Pending => "pending",
                glass_wallet::Confirmation::Published => "published",
                glass_wallet::Confirmation::L2Confirmed => "l2_confirmed",
                glass_wallet::Confirmation::Confirmed => "confirmed",
            },
            proof_delivered: t.proof_delivered,
            handoff_delivered: t.handoff_delivered,
            timestamp: t.timestamp,
            txid: t.txid.clone(),
            courier: t.courier.clone(),
            request_courier: t.request_courier.clone(),
            withdrawal: None,
            tip: t.tip.clone(),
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

#[derive(Serialize)]
struct RatchetedView {
    nullifier: String,
    publication: PublicationView,
    anchored_at: String,
    confirmed: Vec<TransferView>,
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

/// One delivery: `delivered` is `"courier"` or `"download"` (with the
/// handoff in `proof`), or `error` says why it failed.
#[derive(Serialize)]
struct DeliveredView {
    id: u64,
    delivered: Option<&'static str>,
    proof: Option<String>,
    error: Option<String>,
}

impl DeliveredView {
    fn new(id: u64, delivered: Result<Delivered, glass_wallet::service::Error>) -> Self {
        let (delivered, proof, error) = match delivered {
            Ok(Delivered::Courier { .. }) => (Some("courier"), None, None),
            Ok(Delivered::Download(proof)) => (Some("download"), Some(proof.to_string()), None),
            Err(e) => (None, None, Some(e.to_string())),
        };
        Self {
            id,
            delivered,
            proof,
            error,
        }
    }
}

fn tip_status(status: TipStatus) -> &'static str {
    match status {
        TipStatus::Landing => "landing",
        TipStatus::Waiting => "waiting",
        TipStatus::Spent => "spent",
        TipStatus::TakenBack => "taken_back",
        TipStatus::Refunded => "refunded",
    }
}

#[derive(Serialize)]
struct TakenBackView {
    handle: String,
    escrow: String,
    amount: u64,
    credited: bool,
    expired: bool,
}

impl From<TakenBack> for TakenBackView {
    fn from(t: TakenBack) -> Self {
        Self {
            handle: t.handle,
            escrow: hex::encode(t.escrow.to_bytes()),
            amount: t.amount.0,
            credited: t.credited,
            expired: t.expired,
        }
    }
}

#[derive(Serialize)]
struct EventView {
    r#type: &'static str,
    balance: Option<u64>,
    transfer: Option<TransferView>,
    ledger_state: Option<LedgerStateView>,
}

impl From<&Event> for EventView {
    fn from(e: &Event) -> Self {
        match e {
            Event::BalanceUpdate(v) => Self {
                r#type: "balance_update",
                balance: Some(v.0),
                transfer: None,
                ledger_state: None,
            },
            Event::PaymentConfirmed(t) => Self {
                r#type: "payment_confirmed",
                balance: None,
                transfer: Some(t.into()),
                ledger_state: None,
            },
            Event::PaymentDelivered(t) => Self {
                r#type: "payment_delivered",
                balance: None,
                transfer: Some(t.into()),
                ledger_state: None,
            },
            Event::CoinReceived(t) => Self {
                r#type: "coin_received",
                balance: None,
                transfer: Some(t.into()),
                ledger_state: None,
            },
            Event::LedgerStateUpdated(a) => Self {
                r#type: "ledger_state_updated",
                balance: None,
                transfer: None,
                ledger_state: Some((*a).into()),
            },
        }
    }
}

/// A wallet in the browser.
///
/// Calls take turns: an async call holds the wallet across its awaits, so
/// another async call waits for its `turn`, and a plain call made meanwhile
/// (from a timer, or from an event listener) is refused with an error rather
/// than aborting the module.
#[wasm_bindgen]
pub struct GlassWallet {
    service: Rc<RefCell<WalletService>>,
    turn: Rc<Mutex<()>>,
}

impl GlassWallet {
    fn new(service: WalletService) -> Self {
        GlassWallet {
            service: Rc::new(RefCell::new(service)),
            turn: Rc::default(),
        }
    }

    fn service(&self) -> Result<Ref<'_, WalletService>, JsValue> {
        self.service.try_borrow().map_err(|_| busy())
    }

    fn service_mut(&self) -> Result<RefMut<'_, WalletService>, JsValue> {
        self.service.try_borrow_mut().map_err(|_| busy())
    }
}

fn busy() -> JsValue {
    error("the wallet is busy with another call")
}

// An async call borrows the wallet across its awaits; its turn keeps other
// async calls out meanwhile, and plain calls only try to borrow.
#[allow(clippy::await_holding_refcell_ref)]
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
        let wallet = GlassWallet::new(service);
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
        Ok(GlassWallet::new(service))
    }

    /// Reopen the shared keyfile during an automatic cross-tab reload,
    /// retaining this session's backup state when only lookup metadata changed.
    pub async fn reopen(&self) -> Result<GlassWallet, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let reopened = service
            .borrow()
            .reopen(Box::new(BrowserStorage))
            .await
            .map_err(error)?;
        Ok(GlassWallet::new(reopened))
    }

    /// Restore the wallet the 12 backup `words` derive from its encrypted
    /// backup at the network's `backup` courier into the page's storage,
    /// once the backup is found and checked; `open` it then. A wallet stored
    /// there is replaced only when `replace` is set or it cannot be read.
    pub async fn restore(network: JsValue, words: String, replace: bool) -> Result<(), JsValue> {
        console_error_panic_hook::set_once();
        let restored = WalletService::restore(
            parse_network(network)?,
            TimeoutTransport::shared(),
            Box::new(MemoryStorage::new()),
            &words,
        )
        .await
        .map_err(error)?;
        BrowserStorage::replace_sync(&restored.wallet().to_keyfile(), replace).map_err(error)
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
    /// import), replacing a wallet there only as `restore` does. The bytes
    /// are checked to parse as a wallet first.
    pub fn import_keyfile(bytes: Uint8Array, replace: bool) -> Result<(), JsValue> {
        let bytes = bytes.to_vec();
        glass_wallet::Wallet::from_keyfile(&bytes).map_err(error)?;
        BrowserStorage::replace_sync(&bytes, replace).map_err(error)
    }

    /// Timestamps for the history come from this clock (unix seconds).
    pub fn set_clock(&self, clock: Function) -> Result<(), JsValue> {
        self.service_mut()?.set_clock(Box::new(move || {
            clock
                .call0(&JsValue::NULL)
                .ok()
                .and_then(|v| v.as_f64())
                .map_or(0, |v| v as u64)
        }));
        Ok(())
    }

    /// Call `listener(event)` on every change; `event.type` is one of
    /// `balance_update`, `payment_confirmed` (with `transfer` and `proof`,
    /// the handoff for `transfer.counterparty`), `payment_delivered` (with
    /// `transfer`, on the first successful pending or completed handoff only),
    /// `coin_received`, `ledger_state_updated`. The listener runs as a
    /// microtask, which can be while the call that caused the event is still
    /// in progress and holds the wallet, so it should defer, or use the async
    /// calls, rather than call a plain method straight away.
    pub fn subscribe(&self, listener: Function) -> Result<(), JsValue> {
        self.service_mut()?.subscribe(Box::new(move |event| {
            if let Ok(value) = to_js(&EventView::from(event)) {
                let listener = listener.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let _ = listener.call1(&JsValue::NULL, &value);
                });
            }
        }));
        Ok(())
    }

    pub fn address(&self) -> Result<String, JsValue> {
        Ok(hex::encode(self.service()?.address().to_bytes()))
    }

    /// Every address this wallet has issued (hex), first one first: what
    /// to watch for incoming coins.
    pub fn addresses(&self) -> Result<Vec<String>, JsValue> {
        let service = self.service()?;
        let wallet = service.wallet();
        Ok((0..wallet.addresses_issued())
            .map(|i| hex::encode(wallet.address_at(i).to_bytes()))
            .collect())
    }

    pub fn identity(&self) -> Result<String, JsValue> {
        Ok(hex::encode(self.service()?.wallet().identity()))
    }

    pub fn mnemonic(&self) -> Result<Option<String>, JsValue> {
        Ok(self.service()?.wallet().mnemonic().map(|m| m.to_string()))
    }

    pub fn balance(&self) -> Result<u64, JsValue> {
        Ok(self.service()?.balance().0)
    }

    /// The transfer history, newest first.
    pub fn history(&self) -> Result<JsValue, JsValue> {
        let service = self.service()?;
        let views: Vec<TransferView> = service
            .history()
            .iter()
            .rev()
            .map(|t| TransferView {
                withdrawal: service.wallet().withdrawal(t.id).map(Into::into),
                ..t.into()
            })
            .collect();
        to_js(&views)
    }

    /// Payments handed to this wallet pending their sigil's publication —
    /// verified, with a receipt from the party that signs receipts on this
    /// network — and not yet credited, oldest first:
    /// `[{ coin, address, amount, timestamp }]`, `coin` the coin identifier
    /// and `address` this wallet's address it pays, in hex, `timestamp` when
    /// the courier took it or null. Preconfirmed, not in the balance:
    /// `receive` or the background `update_ledger_state` credits each once
    /// its sigil lands.
    pub fn incoming(&self) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            coin: String,
            address: String,
            amount: u64,
            timestamp: Option<u64>,
        }
        let service = self.service()?;
        let views: Vec<View> = service
            .incoming()
            .map(|i| View {
                coin: hex::encode(i.code.identifier),
                address: hex::encode(i.code.recipient),
                amount: i.code.amount,
                timestamp: i.posted_at,
            })
            .collect();
        to_js(&views)
    }

    /// Payment requests posted to this wallet's courier mailboxes, oldest
    /// first, each once: `[{ request, address, signer, amount, memo,
    /// timestamp, paid }]`, `request` the request to pay, `address` the
    /// address it pays, `signer` the contact key whose signature on it
    /// verifies (hex, `null` for none): its sender's only if it is the key
    /// on that sender's saved contact card. `paid` whether this wallet has
    /// paid that address.
    pub fn requests(&self) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            request: String,
            address: String,
            signer: Option<String>,
            amount: Option<u64>,
            memo: Option<String>,
            timestamp: u64,
            paid: bool,
        }
        let service = self.service()?;
        let views = service
            .requests()
            .iter()
            .map(|r| {
                Ok(View {
                    request: r.request.encode().map_err(error)?,
                    address: hex::encode(r.request.address.to_bytes()),
                    signer: r.signer.map(|k| hex::encode(k.to_bytes())),
                    amount: r.request.amount.map(|a| a.0),
                    memo: r.request.memo.clone(),
                    timestamp: r.posted_at,
                    paid: service.has_paid(&r.request.address),
                })
            })
            .collect::<Result<Vec<_>, JsValue>>()?;
        to_js(&views)
    }

    /// Whether the publisher's receipt for the pending sigil is held, which
    /// makes a `published` transfer preconfirmed.
    pub fn holds_receipt(&self) -> Result<bool, JsValue> {
        Ok(self.service()?.holds_receipt())
    }

    /// The block-explorer page of the DA transaction carrying transfer
    /// `id`'s sigil, or `undefined` until a node has located it or without
    /// an `explorer` in the network config.
    pub fn explorer_url(&self, id: u64) -> Result<Option<String>, JsValue> {
        let service = self.service()?;
        let transfer = service.history().iter().find(|t| t.id == id);
        Ok(transfer.and_then(|t| service.explorer_url(t)))
    }

    /// The keyfile, for backup.
    pub fn export_keyfile(&self) -> Result<Uint8Array, JsValue> {
        Ok(Uint8Array::from(
            self.service()?.wallet().to_keyfile().as_slice(),
        ))
    }

    /// Issue a fresh diversified address.
    pub async fn new_address(&self) -> Result<String, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let address = service.borrow_mut().new_address().await.map_err(error)?;
        Ok(hex::encode(address.to_bytes()))
    }

    /// Name another courier as this wallet's (`undefined` for none): the
    /// courier new requests name and `receive` pulls from.
    pub fn set_courier(&self, courier: Option<String>) -> Result<(), JsValue> {
        self.service_mut()?.set_courier(courier);
        Ok(())
    }

    /// A payment request (`tscsv1…`) on a fresh address, naming this
    /// wallet's courier and, if given, an amount and a memo.
    pub async fn new_request(
        &self,
        amount: Option<u64>,
        memo: Option<String>,
    ) -> Result<String, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let request = service
            .borrow_mut()
            .new_request(amount.map(Value), memo)
            .await
            .map_err(error)?;
        request.encode().map_err(error)
    }

    /// Read a payment request for `network`, or a bare 64-hex address:
    /// `{ address, courier, amount, memo, key }`, `key` the contact key a
    /// contact card carries (hex, `null` for none). Static, so reading one
    /// never waits for the wallet's own calls.
    pub fn parse_request(network: JsValue, request: String) -> Result<JsValue, JsValue> {
        let request =
            PaymentRequest::parse(&request, parse_network(network)?.chain).map_err(error)?;
        #[derive(Serialize)]
        struct View {
            address: String,
            courier: Option<String>,
            amount: Option<u64>,
            memo: Option<String>,
            key: Option<String>,
        }
        to_js(&View {
            address: hex::encode(request.address.to_bytes()),
            courier: request.courier,
            amount: request.amount.map(|a| a.0),
            memo: request.memo,
            key: request.key.map(|k| hex::encode(k.to_bytes())),
        })
    }

    /// `request` asking `amount` (`undefined`: any amount) with `memo`
    /// instead, the rest kept: the same address and courier. Static, so a
    /// request issued ahead takes an amount or a message at once.
    pub fn with_terms(
        network: JsValue,
        request: String,
        amount: Option<u64>,
        memo: Option<String>,
    ) -> Result<String, JsValue> {
        let mut request =
            PaymentRequest::parse(&request, parse_network(network)?.chain).map_err(error)?;
        request.amount = amount.map(Value);
        request.memo = memo;
        request.encode().map_err(error)
    }

    /// `request` naming `courier` instead (`undefined` for none), the rest
    /// kept: the same address, so a payment to either is this wallet's.
    /// Static, so changing the courier never waits for the wallet's calls.
    pub fn with_courier(
        network: JsValue,
        request: String,
        courier: Option<String>,
    ) -> Result<String, JsValue> {
        let mut request =
            PaymentRequest::parse(&request, parse_network(network)?.chain).map_err(error)?;
        request.courier = courier;
        request.encode().map_err(error)
    }

    /// `request` as this wallet's contact card: naming `courier`
    /// (`undefined` for none) and carrying the key the requests
    /// `send_request` sends are signed by.
    pub fn contact_card(
        &self,
        request: String,
        courier: Option<String>,
    ) -> Result<String, JsValue> {
        let service = self.service()?;
        let mut card = service.parse_request(&request).map_err(error)?;
        card.courier = courier;
        service.contact_card(card).encode().map_err(error)
    }

    /// Credit the balance out of thin air (demo bootstrap). Returns the new balance.
    pub async fn mint(&self, amount: u64) -> Result<u64, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let balance = service
            .borrow_mut()
            .mint(Value(amount))
            .await
            .map_err(error)?;
        Ok(balance.0)
    }

    /// Whether a finalisation awaits its ratchet: until `ratchet` takes up
    /// its publication, nothing else can move the account.
    pub fn ratchet_pending(&self) -> Result<bool, JsValue> {
        Ok(self.service()?.ratchet_pending())
    }

    /// The saved pending sigil's public nullifier, or undefined when none
    /// is pending. This does not depend on outgoing transfer history.
    pub fn pending_nullifier(&self) -> Result<Option<String>, JsValue> {
        Ok(self
            .service()?
            .pending_nullifier()
            .map(|key| hex::encode(key.0)))
    }

    /// Pay every recipient on one sigil. `recipients` is an array of
    /// `{ to, amount?, courier?, download? }`: `to` a payment request or bare
    /// address; `amount` required when the request names none; `courier`
    /// where the proof goes, the request's own by default; `download: true`
    /// to have the proof handed back instead. Asks the ledger for up to
    /// `timeout_ms` (0: publish and return; the timer's `ratchet` and
    /// `deliver` finish the payments). Returns `{ ids, nullifier, balance,
    /// landed, deliveries: [{ id, delivered?, proof?, error? }] }`.
    pub async fn pay(&self, recipients: JsValue, timeout_ms: u32) -> Result<JsValue, JsValue> {
        #[derive(serde::Deserialize)]
        struct RecipientInput {
            to: String,
            amount: Option<u64>,
            courier: Option<String>,
            #[serde(default)]
            download: bool,
        }
        let inputs: Vec<RecipientInput> =
            serde_wasm_bindgen::from_value(recipients).map_err(error)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let recipients = inputs
            .into_iter()
            .map(|input| {
                Ok(Recipient {
                    to: service.borrow().parse_request(&input.to)?,
                    amount: input.amount.map(Value),
                    destination: match (input.download, input.courier) {
                        (true, _) => Some(Destination::FileDownload),
                        (false, Some(courier)) => Some(Destination::Courier(courier)),
                        (false, None) => None,
                    },
                })
            })
            .collect::<Result<Vec<_>, glass_wallet::service::Error>>()
            .map_err(error)?;
        let paid = service
            .borrow_mut()
            .pay(
                recipients,
                std::time::Duration::from_millis(timeout_ms.into()),
                |d| sleep(d.as_millis().try_into().unwrap_or(u32::MAX)),
            )
            .await
            .map_err(service_error)?;
        #[derive(Serialize)]
        struct View {
            ids: Vec<u64>,
            nullifier: String,
            balance: u64,
            landed: bool,
            deliveries: Vec<DeliveredView>,
        }
        to_js(&View {
            ids: paid.ids,
            nullifier: paid.published.nullifier.to_string(),
            balance: service.borrow().balance().0,
            landed: paid.ratcheted.is_some(),
            deliveries: paid
                .deliveries
                .into_iter()
                .map(|(id, delivered)| DeliveredView::new(id, delivered))
                .collect(),
        })
    }

    /// A new gift secret: 32 hex digits naming a throwaway account, which
    /// whoever holds them can sweep. Static. Pay it with `give`; keep it
    /// first, since a payment made but not confirmed belongs to its account.
    pub fn gift_secret() -> String {
        Gift::generate().secret
    }

    /// Pay `amount` to the gift account `secret` names, its proof going to
    /// `courier`, where the recipient's app looks for it, as `pay` does for
    /// `timeout_ms`. Returns
    /// `{ ids, balance, landed }`.
    pub async fn give(
        &self,
        secret: String,
        courier: String,
        amount: u64,
        timeout_ms: u32,
    ) -> Result<JsValue, JsValue> {
        let gift = Gift::from_secret(&secret).map_err(error)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let paid = service
            .borrow_mut()
            .give(
                &gift,
                courier,
                Value(amount),
                std::time::Duration::from_millis(timeout_ms.into()),
                |d| sleep(d.as_millis().try_into().unwrap_or(u32::MAX)),
            )
            .await
            .map_err(service_error)?;
        #[derive(Serialize)]
        struct View {
            ids: Vec<u64>,
            balance: u64,
            landed: bool,
        }
        to_js(&View {
            ids: paid.ids,
            balance: service.borrow().balance().0,
            landed: paid.ratcheted.is_some(),
        })
    }

    /// The address of the gift account `secret` names (hex). Static.
    pub fn gift_address(secret: String) -> Result<String, JsValue> {
        let gift = Gift::from_secret(&secret).map_err(error)?;
        Ok(hex::encode(gift.address.to_bytes()))
    }

    /// Where the gift `secret` names stands, as `{ status, amount }` with
    /// `status` `"claimed"`, `"ready"` (with the `amount` its coin proof
    /// states) or `"not_ready"`. Static: no account is made, nothing is stored.
    pub async fn gift_status(network: JsValue, secret: String) -> Result<JsValue, JsValue> {
        let network = parse_network(network)?;
        let gift = Gift::from_secret(&secret).map_err(error)?;
        let status = WalletService::gift_status(&network, TimeoutTransport::shared(), &gift)
            .await
            .map_err(error)?;
        #[derive(Serialize)]
        struct View {
            status: &'static str,
            amount: u64,
        }
        let (status, amount) = match status {
            GiftStatus::Claimed => ("claimed", 0),
            GiftStatus::Ready { amount } => ("ready", amount.0),
            GiftStatus::NotReady => ("not_ready", 0),
        };
        to_js(&View { status, amount })
    }

    /// Sweep the gift account `secret` names into the wallet `request` pays
    /// (a request from `new_request`, which names its courier), as `pay`
    /// waits for `timeout_ms`; the receiving wallet then pulls with
    /// `receive`. Static: the gift account has a keyfile of its own, kept in
    /// this browser through delivery and destination credit, so a sweep cut
    /// short is finished by calling this again. Returns `{ delivered, coin }`, where
    /// `coin` is the sweep payment's identifier (hex). Even after delivery the
    /// keyfile stays until the caller verifies credit in the destination
    /// wallet and calls `clear_gift`. Refused when
    /// the gift holds no coin (`NothingToSweep`) or was received already
    /// (`AlreadySwept`, "this gift was already received"), which also clears
    /// its keyfile. Those two errors carry `giftCode` (`"NothingToSweep"` or
    /// `"AlreadySwept"`); callers must not classify errors by message text.
    pub async fn sweep_gift(
        network: JsValue,
        secret: String,
        request: String,
        timeout_ms: u32,
    ) -> Result<JsValue, JsValue> {
        let network = parse_network(network)?;
        let to = PaymentRequest::parse(&request, network.chain).map_err(error)?;
        let gift = Gift::from_secret(&secret).map_err(error)?;
        let storage = GiftStorage::new(&gift);
        let mut account = WalletService::open_gift(
            network,
            TimeoutTransport::shared(),
            Box::new(GiftStorage::new(&gift)),
            &gift,
        )
        .await
        .map_err(error)?;
        let swept = account
            .sweep(
                &to,
                std::time::Duration::from_millis(timeout_ms.into()),
                |d| sleep(d.as_millis().try_into().unwrap_or(u32::MAX)),
            )
            .await;
        match &swept {
            Err(
                glass_wallet::service::Error::NothingToSweep
                | glass_wallet::service::Error::AlreadySwept,
            ) => storage.clear(),
            _ => {}
        }
        let swept = swept.map_err(gift_error)?;
        #[derive(Serialize)]
        struct View {
            delivered: bool,
            coin: Option<String>,
        }
        to_js(&View {
            delivered: swept.delivered,
            coin: account
                .history()
                .iter()
                .find(|t| t.direction == Direction::Sent)
                .map(|t| hex::encode(t.coin)),
        })
    }

    /// Remove the gift account's saved keyfile after verifying the sweep coin
    /// was credited in the destination wallet. Until then, retain it so a
    /// reload can resume delivery and receipt of that exact coin.
    pub fn clear_gift(secret: String) -> Result<(), JsValue> {
        let gift = Gift::from_secret(&secret).map_err(error)?;
        GiftStorage::new(&gift).clear();
        Ok(())
    }

    /// Create the coin paying `amount` to `to` without publishing, so
    /// several payments can share one sigil (`publish`). A request that
    /// names its amount is refused any other. Returns
    /// `{ code, nullifier, balance }`.
    pub async fn create_outgoing_coin(&self, to: String, amount: u64) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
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
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let finalised = service
            .borrow_mut()
            .publish()
            .await
            .map_err(service_error)?;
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
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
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
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let advance = service
            .borrow_mut()
            .update_ledger_state()
            .await
            .map_err(error)?;
        to_js(&LedgerStateView::from(advance))
    }

    /// Sent payment `payment`'s handoff as text, without marking it
    /// delivered: the coin pending its sigil while the receipt is held, the
    /// whole proof once the finalisation is ratcheted on. The app hands it
    /// on, then `deliver(payment, "download")` marks it.
    pub async fn coin_proof(&self, payment: u64) -> Result<String, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let handoff = service.borrow().handoff_for(payment).await;
        Ok(handoff.map_err(error)?.to_string())
    }

    /// Hand sent payment `payment`'s coin over — pending its sigil while the
    /// receipt is held, as its proof once the finalisation is ratcheted on:
    /// `destination` is `{ courier }` to post it there, or `"download"` to
    /// have it back. Returns `{ id, delivered, proof? }`; rejects if the
    /// courier does not take it, and the payment is marked
    /// `delivery_failed`.
    pub async fn deliver(&self, payment: u64, destination: JsValue) -> Result<JsValue, JsValue> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum DestinationInput {
            Courier { courier: String },
            Download(String),
        }
        let destination = match serde_wasm_bindgen::from_value(destination).map_err(error)? {
            DestinationInput::Courier { courier } => Destination::Courier(courier),
            DestinationInput::Download(kind) if kind == "download" => Destination::FileDownload,
            DestinationInput::Download(_) => {
                return Err(error("destination is { courier } or \"download\""));
            }
        };
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let delivered = service.borrow_mut().deliver(payment, destination).await;
        to_js(&DeliveredView::new(payment, Ok(delivered.map_err(error)?)))
    }

    /// Ask whoever `to` belongs to — a contact's payment request — to pay
    /// `request`, signed by this wallet's contact key: posted to the courier
    /// `to` names, in the mailbox of its address.
    pub async fn send_request(&self, to: String, request: String) -> Result<(), JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let service = service.borrow();
        let to = service.parse_request(&to).map_err(error)?;
        let request = service.parse_request(&request).map_err(error)?;
        service.send_request(&to, &request).await.map_err(error)
    }

    /// What the network's bridge pays: `{ min_value, max_value?, scripts,
    /// depth, gate?, post_code? }`. `gate` is its post gate, `{ issuer,
    /// epoch, key, tokens, require }`, when a new withdrawal needs a token;
    /// `post_code` is then the word this wallet's post on X must carry.
    pub async fn bridge_status(&self) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            min_value: u64,
            max_value: Option<u64>,
            scripts: Vec<&'static str>,
            depth: u32,
            gate: Option<withdrawal_tokens::Gate>,
            post_code: Option<String>,
            lightning: Option<glass_wallet::bridge::LightningCapability>,
        }
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let service = service.borrow();
        let status = service.bridge_status().await.map_err(service_error)?;
        to_js(&View {
            min_value: status.policy.min_value.0,
            max_value: status.policy.max_value.map(|max| max.0),
            scripts: status
                .policy
                .scripts
                .iter()
                .map(|s| ScriptType::name(*s))
                .collect(),
            depth: status.depth,
            post_code: status
                .gate
                .as_ref()
                .map(|gate| service.withdrawal_post_code(gate)),
            gate: status.gate,
            lightning: status.lightning,
        })
    }

    /// Claim the post on X at `post` for the withdrawal tokens of `gate`
    /// (as `bridge_status` gave it): an array of tokens in hex, each good
    /// for one `withdraw`. The same post always gives the same tokens, spent
    /// ones included.
    pub async fn withdrawal_tokens(&self, gate: JsValue, post: String) -> Result<JsValue, JsValue> {
        let gate: withdrawal_tokens::Gate = serde_wasm_bindgen::from_value(gate).map_err(error)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let service = service.borrow();
        let tokens = service
            .withdrawal_tokens(&gate, &post)
            .await
            .map_err(service_error)?;
        to_js(&tokens.iter().map(hex::encode).collect::<Vec<_>>())
    }

    /// Whether `to` is a Bitcoin address of this network's L1 chain: what
    /// `withdraw` takes. A local chain has no L1, so any network's address
    /// passes there.
    pub fn is_l1_address(&self, to: String) -> Result<bool, JsValue> {
        let network = l1_network(self.service()?.network().chain);
        Ok(script_of_address(to.trim(), network).is_ok())
    }

    /// Inspect a signed BOLT11 invoice with enough lifetime left before
    /// showing the withdrawal confirmation: `{ invoice, payment_hash,
    /// expires_at, amount_msat?, description_hash? }`, the last two when the
    /// invoice names an amount or commits to its description by hash (an
    /// LNURL-pay invoice does both). The service rechecks it before spending.
    pub fn parse_lightning_invoice(
        &self,
        invoice: String,
        expected_network: Option<String>,
    ) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            invoice: String,
            payment_hash: String,
            expires_at: u64,
            amount_msat: Option<u64>,
            description_hash: Option<String>,
        }
        let network = match expected_network {
            Some(network) => Some(network.parse::<L1Network>().map_err(error)?),
            None => match self.service()?.network().chain {
                Chain::Main => Some(L1Network::Bitcoin),
                // Until status arrives, Test can mean Signet or Regtest.
                // The UI then supplies the advertised bridge network.
                Chain::Test | Chain::Local => None,
            },
        };
        let now = (js_sys::Date::now() / 1000.0) as u64;
        let info = parse_lightning_invoice(&invoice, network, now).map_err(error)?;
        info.check_lifetime(now).map_err(error)?;
        to_js(&View {
            invoice: info.invoice,
            payment_hash: hex::encode(info.payment_hash),
            expires_at: info.expires_at,
            amount_msat: info.amount_msat,
            description_hash: info.description_hash.map(hex::encode),
        })
    }

    /// Withdraw `amount` to Bitcoin or a Lightning invoice `to` (amountless,
    /// or naming exactly `amount`),
    /// with `token` (hex) at
    /// a bridge with a post gate. Asks the ledger for up to `timeout_ms`.
    /// Returns `{ id, key, balance, claimed, claim_error?, landed }`: with
    /// `claimed` false the coin is spent and the claim still to be made,
    /// which `withdrawals` does.
    pub async fn withdraw(
        &self,
        to: String,
        amount: u64,
        token: Option<String>,
        timeout_ms: u32,
    ) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            id: u64,
            key: String,
            balance: u64,
            claimed: bool,
            claim_error: Option<String>,
            landed: bool,
        }
        let token = token.map(hex::decode).transpose().map_err(error)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let destination = to.trim();
        let invoice = if destination
            .get(..10)
            .is_some_and(|s| s.eq_ignore_ascii_case("lightning:"))
        {
            destination[10..].trim()
        } else {
            destination
        };
        let timeout = std::time::Duration::from_millis(timeout_ms.into());
        let withdrawn = if invoice.to_ascii_lowercase().starts_with("ln") {
            service
                .borrow_mut()
                .withdraw_lightning_with(invoice.to_string(), Value(amount), token, timeout, |d| {
                    sleep(d.as_millis().try_into().unwrap_or(u32::MAX))
                })
                .await
        } else {
            let script =
                script_of_address(destination, l1_network(service.borrow().network().chain))
                    .map_err(error)?;
            service
                .borrow_mut()
                .withdraw_with(script, Value(amount), token, timeout, |d| {
                    sleep(d.as_millis().try_into().unwrap_or(u32::MAX))
                })
                .await
        }
        .map_err(service_error)?;
        to_js(&View {
            id: withdrawn.id,
            key: hex::encode(withdrawn.key),
            balance: service.borrow().balance().0,
            claimed: withdrawn.acknowledged.is_some(),
            claim_error: withdrawn.claim_error,
            landed: withdrawn.ratcheted.is_some(),
        })
    }

    /// Which of `coins` (coin identifiers, hex) this wallet has credited,
    /// from its own record of received coins: the payouts of its claims it
    /// holds, whichever copy or tab collected them. One that does not read
    /// as a coin is left out.
    pub fn received_coins(&self, coins: Vec<String>) -> Result<Vec<String>, JsValue> {
        let service = self.service()?;
        let wallet = service.wallet();
        Ok(coins
            .into_iter()
            .filter(|coin| {
                hex::decode(coin)
                    .ok()
                    .and_then(|b| <[u8; 32]>::try_from(b).ok())
                    .is_some_and(|id| wallet.has_received(&id))
            })
            .collect())
    }

    /// Whether `token` (hex) was ever given to one of this wallet's
    /// withdrawals: a coin made with it, or a claim retried with it. From
    /// the wallet's own record, which a restore brings back.
    pub fn withdrawal_token_used(&self, token: String) -> Result<bool, JsValue> {
        let token = hex::decode(token).map_err(error)?;
        Ok(self.service()?.wallet().used_withdrawal_token(&token))
    }

    /// Where each withdrawal stands as the wallet last recorded it, oldest
    /// first, without asking the bridge: `[{ id, state }]`, `state` as in
    /// `withdrawals`. Every withdrawal is here, however far back in the
    /// history its payment is.
    pub fn withdrawal_states(&self) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            id: u64,
            state: &'static str,
        }
        let service = self.service()?;
        let views: Vec<View> = service
            .withdrawals()
            .iter()
            .map(|w| View {
                id: w.payment,
                state: WithdrawalView::from(w).state,
            })
            .collect();
        to_js(&views)
    }

    /// Every withdrawal, oldest first, after asking the bridge where each
    /// claim stands and making any claim not yet with it (with `token`, hex,
    /// for one whose own token the bridge would not take): `[{ id, script, kind, invoice?,
    /// amount, claimed, state, reason?, needs_token, token_tried }]`,
    /// `state` one of `unclaimed`, `acknowledged`, `lightning_pending`, `paid`, `expired`,
    /// `rejected`. `token_tried` marks the withdrawal `token` was given to:
    /// the wallet keeps it with that withdrawal from then on, whatever the
    /// bridge answered, so the caller must not offer it to another.
    pub async fn withdrawals(&self, token: Option<String>) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            id: u64,
            script: String,
            kind: &'static str,
            invoice: Option<String>,
            amount: u64,
            claimed: bool,
            state: &'static str,
            reason: Option<String>,
            /// The last claim attempt was refused for its token.
            needs_token: bool,
            /// This call's spare token was given to this withdrawal.
            token_tried: bool,
        }
        let mut token = token.map(hex::decode).transpose().map_err(error)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        // Outcomes first, so a claim settled since is not made again. A
        // failed poll leaves what is known in place.
        let _ = service.borrow_mut().refresh_withdrawals().await;
        let open: Vec<u64> = service
            .borrow()
            .withdrawals()
            .iter()
            .filter(|w| {
                !matches!(
                    w.outcome,
                    Some(glass_wallet::WithdrawalOutcome::Paid { .. })
                ) && (!w.claimed()
                    || matches!(
                        w.outcome,
                        Some(
                            glass_wallet::WithdrawalOutcome::Expired
                                | glass_wallet::WithdrawalOutcome::Rejected(_)
                        )
                    ))
            })
            .map(|w| w.payment)
            .collect();
        // A claim the bridge refuses for its token is made once more with
        // the spare one, if the caller sent one and it is still unused.
        let token_refused = |result: &Result<_, glass_wallet::service::Error>| {
            matches!(
                result,
                Err(glass_wallet::service::Error::Bridge(
                    glass_wallet::bridge::ClientError::Token(_),
                ))
            )
        };
        let mut refused = std::collections::HashSet::new();
        let mut tried = None;
        for payment in open {
            let mut result = service.borrow_mut().claim_withdrawal(payment).await;
            if token_refused(&result)
                && let Some(token) = token.take()
            {
                tried = Some(payment);
                result = service
                    .borrow_mut()
                    .claim_withdrawal_with(payment, token)
                    .await;
            }
            if token_refused(&result) {
                refused.insert(payment);
            }
        }
        let service = service.borrow();
        let views: Vec<View> = service
            .withdrawals()
            .iter()
            .map(|w| {
                let (state, reason) = match &w.outcome {
                    Some(glass_wallet::WithdrawalOutcome::Paid { .. }) => ("paid", None),
                    Some(glass_wallet::WithdrawalOutcome::LightningPending { reason }) => {
                        ("lightning_pending", reason.clone())
                    }
                    Some(glass_wallet::WithdrawalOutcome::Expired) => ("expired", None),
                    Some(glass_wallet::WithdrawalOutcome::Rejected(reason)) => {
                        ("rejected", Some(reason.clone()))
                    }
                    None if w.claimed() => ("acknowledged", None),
                    None => ("unclaimed", None),
                };
                View {
                    id: w.payment,
                    script: w
                        .opening
                        .onchain_script()
                        .map(hex::encode)
                        .unwrap_or_default(),
                    kind: if w.opening.lightning_invoice().is_some() {
                        "lightning"
                    } else {
                        "onchain"
                    },
                    invoice: w.opening.lightning_invoice().map(str::to_owned),
                    amount: service
                        .history()
                        .iter()
                        .find(|t| t.id == w.payment)
                        .map(|t| t.amount.0)
                        .unwrap_or_default(),
                    claimed: w.claimed(),
                    state,
                    reason,
                    needs_token: refused.contains(&w.payment),
                    token_tried: tried == Some(w.payment),
                }
            })
            .collect();
        to_js(&views)
    }

    /// The token requests this wallet makes of the faucet `issuer` for a
    /// sign-in with `slot` (the provider), in hex: one for each of `keys`,
    /// the faucet's day keys `[{ day, key }]`. They derive from the seed, so
    /// the same wallet always makes the same ones.
    pub fn faucet_token_requests(
        &self,
        issuer: String,
        slot: String,
        keys: JsValue,
    ) -> Result<String, JsValue> {
        let keys: Vec<faucet_tokens::DayKey> =
            serde_wasm_bindgen::from_value(keys).map_err(error)?;
        let key = self.service()?.wallet().faucet_token_key();
        faucet_tokens::requests(&key, &issuer, &slot, &keys)
            .map(hex::encode)
            .map_err(error)
    }

    /// The tokens the faucet's `responses` (hex) complete, for the same
    /// `issuer`, `slot` and `keys` as `faucet_token_requests`:
    /// `[{ day, token }]`. Fails if a response does not verify under its
    /// day's key.
    pub fn faucet_tokens(
        &self,
        issuer: String,
        slot: String,
        keys: JsValue,
        responses: String,
    ) -> Result<JsValue, JsValue> {
        let keys: Vec<faucet_tokens::DayKey> =
            serde_wasm_bindgen::from_value(keys).map_err(error)?;
        let responses = hex::decode(responses).map_err(error)?;
        let key = self.service()?.wallet().faucet_token_key();
        to_js(&faucet_tokens::tokens(&key, &issuer, &slot, &keys, &responses).map_err(error)?)
    }

    /// Upload the wallet's encrypted backup to the network's `backup`
    /// courier if it changed since the last upload; best effort, tried
    /// again on the next call when it fails.
    pub async fn back_up(&self) -> Result<(), JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        service.borrow_mut().back_up().await.map_err(error)
    }

    /// Hand the pending sigil's payments to their payees' couriers as coins
    /// pending the sigil, once the receipt is held; best effort, a payment
    /// whose courier refused is tried again on the next call. `pay` does
    /// this itself; a background cycle calls it for what a courier refused.
    pub async fn deliver_pending(&self) {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        service.borrow_mut().deliver_pending().await;
    }

    /// Credit coins: from the sender's coin proof `handoff`, or — without
    /// one — every new proof in this wallet's courier mailboxes. A bare coin
    /// code is refused. Returns `{ received: [{ amount, balance,
    /// ledger_state, transfer }], rejected, deferred }`.
    pub async fn receive(&self, handoff: Option<String>) -> Result<JsValue, JsValue> {
        let origin = match handoff {
            Some(handoff) => Origin::Handoff(
                handoff
                    .parse::<Handoff>()
                    .map_err(|_| error("the handoff is neither a coin code nor a coin proof"))?,
            ),
            None => Origin::Courier,
        };
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let receipts = service.borrow_mut().receive(origin).await.map_err(error)?;
        #[derive(Serialize)]
        struct ReceivedView {
            amount: u64,
            balance: u64,
            ledger_state: LedgerStateView,
            transfer: TransferView,
        }
        #[derive(Serialize)]
        struct View {
            received: Vec<ReceivedView>,
            rejected: usize,
            deferred: usize,
        }
        to_js(&View {
            received: receipts
                .received
                .iter()
                .map(|r| ReceivedView {
                    amount: r.amount.0,
                    balance: r.balance.0,
                    ledger_state: r.ledger_state.into(),
                    transfer: (&r.transfer).into(),
                })
                .collect(),
            rejected: receipts.rejected,
            deferred: receipts.deferred,
        })
    }

    /// The names service's `{ courier, escrow_days, max_bundles, login }`
    /// (`network.names`; refused without one). Names-service failures here
    /// and below carry `namesCode` (`unreachable`, `exhausted`, `bound`,
    /// `not_registered`, `code`, `expired`, `taken_back`, `claimed`,
    /// `key_changed`, `route_changed`, `landing`, `escrows_full`, `handle`,
    /// …), never the service's words.
    pub async fn names_status(&self) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let status = service
            .borrow()
            .names_status()
            .await
            .map_err(service_error)?;
        to_js(&status)
    }

    /// Who `handle` names, to show before paying: `{ registered: true,
    /// handle, user_id, name, key, address, last_resort, kept }` or `{
    /// registered: false, handle }`. `name` is the display name the service
    /// keeps with the binding (X's word at the account's sign-in), bound to
    /// `user_id` rather than the handle: whom the address pays. A registered handle's bundle is kept in the wallet
    /// as this sender's standing address for it (looked up only the first
    /// time, `kept` false then), so the `tip` that follows pays the same
    /// one. A kept bundle whose account or key the service no longer names
    /// is refused with `namesCode` `key_changed` until `forget_handle`.
    pub async fn resolve_handle(&self, handle: String) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let resolved = service
            .borrow_mut()
            .resolve_handle(&handle)
            .await
            .map_err(service_error)?;
        #[derive(Serialize)]
        struct View {
            registered: bool,
            handle: String,
            user_id: Option<String>,
            name: Option<String>,
            key: Option<String>,
            address: Option<String>,
            last_resort: bool,
            kept: bool,
        }
        to_js(&match resolved {
            Resolved::Registered {
                payee,
                request,
                kept,
                name,
                ..
            } => View {
                registered: true,
                handle: payee.handle,
                user_id: Some(payee.user_id),
                name: Some(name),
                key: Some(payee.key),
                address: Some(hex::encode(request.address.to_bytes())),
                last_resort: payee.last_resort,
                kept,
            },
            Resolved::NotRegistered { handle } => View {
                registered: false,
                handle,
                user_id: None,
                name: None,
                key: None,
                address: None,
                last_resort: false,
                kept: false,
            },
        })
    }

    /// Drop the bundle kept for `handle`, so the next `resolve_handle` or
    /// `tip` looks it up afresh (after `key_changed`, once the user trusts
    /// the new key). Whether one was kept.
    pub async fn forget_handle(&self, handle: String) -> Result<bool, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let forgot = service
            .borrow_mut()
            .forget_handle(&handle)
            .await
            .map_err(service_error)?;
        Ok(forgot)
    }

    /// Tip `amount` to the X account `handle`: its wallet's kept bundle when
    /// the handle is registered, else an escrow account of this wallet's
    /// opened for this tip, which goes to the names service, with the tip's
    /// coin proof, once the tip is final. `route` is where the
    /// user confirmed the tip goes, as `resolve_handle` showed it:
    /// `"escrow"`, or `"registered"` with that `address` (hex). If the handle
    /// resolves anywhere else now, nothing is paid and the call fails with
    /// `namesCode` `route_changed`: resolve and confirm again. Paid as `pay`
    /// for `timeout_ms`, and failing as `pay` does (`paymentIds` when coins
    /// were made). Returns `{ handle, route, address, ids, balance, landed,
    /// uploaded, upload_error, deliveries }`, `route` `"registered"` or
    /// `"escrow"`; an escrow goes to the service (`uploaded`) only once the
    /// tip is final and the service has credited it, else `refresh_tips`
    /// hands it over, the tip listed `"landing"` until then.
    pub async fn tip(
        &self,
        handle: String,
        amount: u64,
        timeout_ms: u32,
        route: String,
        address: Option<String>,
    ) -> Result<JsValue, JsValue> {
        let confirmed = confirmed_tip_route(&route, address)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let tipped = service
            .borrow_mut()
            .tip(
                &handle,
                Value(amount),
                Some(confirmed),
                std::time::Duration::from_millis(timeout_ms.into()),
                |d| sleep(d.as_millis().try_into().unwrap_or(u32::MAX)),
            )
            .await
            .map_err(service_error)?;
        #[derive(Serialize)]
        struct View {
            handle: String,
            route: &'static str,
            address: String,
            ids: Vec<u64>,
            balance: u64,
            landed: bool,
            uploaded: bool,
            upload_error: Option<String>,
            deliveries: Vec<DeliveredView>,
        }
        let (route, address, uploaded, upload_error) = match tipped.route {
            TipRoute::Registered { address, .. } => ("registered", address, true, None),
            TipRoute::Escrow {
                address,
                uploaded,
                upload_error,
                ..
            } => ("escrow", address, uploaded, upload_error),
        };
        to_js(&View {
            handle: tipped.handle,
            route,
            address: hex::encode(address.to_bytes()),
            ids: tipped.paid.ids,
            balance: service.borrow().balance().0,
            landed: tipped.paid.ratcheted.is_some(),
            uploaded,
            upload_error,
            deliveries: tipped
                .paid
                .deliveries
                .into_iter()
                .map(|(id, delivered)| DeliveredView::new(id, delivered))
                .collect(),
        })
    }

    /// Number of new claimable tips this wallet can hold.
    pub fn escrow_capacity(&self) -> Result<usize, JsValue> {
        Ok(self.service()?.escrow_capacity())
    }

    /// Payment IDs created by this tip batch, in recipient order.
    pub fn tip_batch_ids(&self, id: String) -> Result<JsValue, JsValue> {
        to_js(&self.service()?.tip_batch_ids(parse_tip_batch(&id)?))
    }

    /// Pay confirmed { handle, route, address?, user_id? } entries on one sigil.
    /// Repeating a saved batch returns the original payment IDs.
    pub async fn tip_many(
        &self,
        id: String,
        recipients: JsValue,
        amount: u64,
    ) -> Result<JsValue, JsValue> {
        #[derive(serde::Deserialize)]
        struct TipInput {
            handle: String,
            route: String,
            address: Option<String>,
            user_id: Option<String>,
        }
        let batch = parse_tip_batch(&id)?;
        let inputs: Vec<TipInput> = serde_wasm_bindgen::from_value(recipients).map_err(error)?;
        let recipients = inputs
            .into_iter()
            .map(|input| {
                Ok(TipRecipient {
                    handle: input.handle,
                    route: confirmed_tip_route(&input.route, input.address)?,
                    user_id: input.user_id,
                })
            })
            .collect::<Result<Vec<_>, JsValue>>()?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let ids = service
            .borrow_mut()
            .tip_many_with_accounts(batch, recipients, Value(amount))
            .await
            .map_err(service_error)?;
        to_js(&ids)
    }

    /// Every escrowed tip, oldest first: `[{ payment, handle, escrow,
    /// amount, timestamp, expires_at, status }]`, `status` `"landing"` (paid,
    /// not yet held by the names service: not final, or not handed over),
    /// `"waiting"` (held by the service for the handle to claim),
    /// `"spent"` (its escrow account's key spent by a sweep this wallet did
    /// not sign, or one that beat its own take-back: claimed, or taken back
    /// by another copy of this wallet, which it cannot tell apart),
    /// `"taken_back"` or `"refunded"` (taken back past its
    /// expiry), `expires_at` set while landing or waiting; as last seen
    /// (`refresh_tips` looks again).
    pub fn tips(&self) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            payment: u64,
            handle: String,
            escrow: String,
            amount: u64,
            timestamp: Option<u64>,
            expires_at: Option<u64>,
            status: &'static str,
        }
        let views: Vec<View> = self
            .service()?
            .tips()
            .into_iter()
            .map(|t| View {
                payment: t.payment,
                handle: t.handle,
                escrow: hex::encode(t.escrow.to_bytes()),
                amount: t.amount.0,
                timestamp: t.timestamp,
                expires_at: t.expires_at,
                status: tip_status(t.status),
            })
            .collect();
        to_js(&views)
    }

    /// Take back the tip to `handle` in escrow `escrow` (hex, as `tips`
    /// lists it: one tip), or with `escrow` null every tip to `handle` still
    /// in escrow (landing or waiting), as `pay` for `timeout_ms`, crediting
    /// each refund from the escrow account's own proof of it. Returns
    /// `[{ handle, escrow, amount, credited, expired }]`, `credited` false
    /// while the sweep has not landed (`refresh_tips` credits it then). One
    /// the handle's wallet claimed first fails with `giftCode`
    /// `AlreadySwept`; with none (or `escrow` not an open tip to `handle`),
    /// `namesCode` `no_tip`; with a tip not final yet, `namesCode` `landing`
    /// (nothing taken back: try again once it is).
    pub async fn take_back(
        &self,
        handle: String,
        escrow: Option<String>,
        timeout_ms: u32,
    ) -> Result<JsValue, JsValue> {
        let escrow = escrow
            .map(|hex| parse_hash32(&hex).map(glass_core::resource::id::Address))
            .transpose()?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let taken = service
            .borrow_mut()
            .take_back(
                &handle,
                escrow,
                std::time::Duration::from_millis(timeout_ms.into()),
                |d| sleep(d.as_millis().try_into().unwrap_or(u32::MAX)),
            )
            .await
            .map_err(gift_error)?;
        let views: Vec<TakenBackView> = taken.into_iter().map(Into::into).collect();
        to_js(&views)
    }

    /// Bring the escrowed tips up to date, as the background cycle does
    /// (hand the service each final tip with its coin proof, see escrows
    /// spent,
    /// finish take-backs cut short, take back expired tips), each as `pay`
    /// for `timeout_ms`.
    /// Returns what changed: `[{ type, handle, escrow, ...}]`, `type`
    /// `"uploaded"`, `"spent"`, `"taken_back"` (with `amount`,
    /// `credited`, `expired`) or `"failed"` (with `error`, tried again next
    /// time).
    pub async fn refresh_tips(&self, timeout_ms: u32) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let changes = service
            .borrow_mut()
            .refresh_tips(std::time::Duration::from_millis(timeout_ms.into()), |d| {
                sleep(d.as_millis().try_into().unwrap_or(u32::MAX))
            })
            .await;
        #[derive(Serialize)]
        struct View {
            r#type: &'static str,
            handle: String,
            escrow: String,
            amount: Option<u64>,
            credited: Option<bool>,
            expired: Option<bool>,
            error: Option<String>,
        }
        let view = |r#type, handle, escrow: glass_core::resource::id::Address| View {
            r#type,
            handle,
            escrow: hex::encode(escrow.to_bytes()),
            amount: None,
            credited: None,
            expired: None,
            error: None,
        };
        let views: Vec<View> = changes
            .into_iter()
            .map(|change| match change {
                TipChange::Uploaded { handle, escrow } => view("uploaded", handle, escrow),
                TipChange::Spent { handle, escrow } => view("spent", handle, escrow),
                TipChange::TakenBack(taken) => View {
                    amount: Some(taken.amount.0),
                    credited: Some(taken.credited),
                    expired: Some(taken.expired),
                    ..view("taken_back", taken.handle, taken.escrow)
                },
                TipChange::Failed {
                    handle,
                    escrow,
                    error,
                } => View {
                    error: Some(error.to_string()),
                    ..view("failed", handle, escrow)
                },
            })
            .collect();
        to_js(&views)
    }

    /// Where an X sign-in starts at the names service. It names no key: it
    /// returns to the service's app with `#names=signed_in&code=…&handle=…`
    /// (or `#names=denied|expired|failed`), and `register_name(code)`
    /// binds the account to this wallet.
    pub async fn name_login_url(&self) -> Result<String, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let url = service
            .borrow()
            .name_login_url()
            .await
            .map_err(service_error)?;
        Ok(url)
    }

    /// Bind the X account a sign-in's one-time `code` names to this
    /// wallet's name key, in a call signed by it (the clock `set_clock`
    /// gives dates it). An account bound to another wallet is refused with
    /// `namesCode` `bound` unless `replace`. Returns `{ outcome, account:
    /// { handle, user_id, unused, last_resort, max_bundles } }`, `outcome`
    /// `"registered"` or `"rekeyed"`; follow it with `top_up_bundles`.
    pub async fn register_name(&self, code: String, replace: bool) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let registration = service
            .borrow()
            .register_name(&code, replace)
            .await
            .map_err(service_error)?;
        to_js(&registration)
    }

    /// The name `handle` as the service holds it for this wallet's key:
    /// `{ handle, user_id, unused, last_resort, max_bundles, issued }`;
    /// `namesCode` `key` when another wallet holds it now, `not_registered`
    /// for none.
    pub async fn name_account(&self, handle: String) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let account = service
            .borrow()
            .name_account(&handle)
            .await
            .map_err(service_error)?;
        to_js(&account)
    }

    /// Keep the service holding bundles for `handle`: below `low` unused
    /// (or without a last-resort one), upload signed requests on fresh
    /// addresses up to its maximum, first taking up the addresses earlier
    /// uploads named. Returns the account as `name_account`. Refused with
    /// `namesCode` `key` when another wallet holds the handle now, or
    /// `not_registered` when none does, only once this wallet has taken up
    /// the addresses its own uploads named (`recover_issued`): until then
    /// it fails with whatever stopped that, never with those codes.
    pub async fn top_up_bundles(&self, handle: String, low: u32) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let account = service
            .borrow_mut()
            .top_up_bundles(&handle, low)
            .await
            .map_err(service_error)?;
        to_js(&account)
    }

    /// Take up the highest address this wallet's uploads named, under any
    /// handle, from the hint the names service keeps for its name key:
    /// what a wallet restored from a keyfile or backup saved before an
    /// upload runs (the web app once its user enters the X handle it
    /// linked), so that it receives tips paid to those addresses: `{ moved,
    /// couriers }`, whether it moved the addresses issued (and saved that),
    /// and the couriers its uploads named, each read from a bundle its own
    /// name key signed, newest first: tips to those addresses were
    /// delivered there, so the caller pulls from each. Any failure is
    /// thrown, for the caller to try again.
    pub async fn recover_issued(&self) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let recovered = service
            .borrow_mut()
            .recover_issued()
            .await
            .map_err(service_error)?;
        #[derive(Serialize)]
        struct View {
            moved: bool,
            couriers: Vec<String>,
        }
        to_js(&View {
            moved: recovered.moved,
            couriers: recovered.couriers,
        })
    }

    /// The tips the service holds in escrow for `handle`, asked as its
    /// name, every page of the listing read in turn: `[{ escrow, amount,
    /// tipped_at, expires_at, state, payout }]`,
    /// `state` `"waiting"`, `"expired"`, `"taken_back"` or `"claimed"`, and
    /// for one this wallet claimed whose payout it has not acknowledged yet,
    /// `payout` `{ to, amount, coin }` (`to` the address, hex, the sweep
    /// pays, `coin` its coin, hex, as the service names it), else null.
    pub async fn waiting_tips(&self, handle: String) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let tips = service
            .borrow()
            .waiting_tips(&handle)
            .await
            .map_err(service_error)?;
        #[derive(Serialize)]
        struct PayoutView {
            to: String,
            amount: u64,
            coin: String,
        }
        #[derive(Serialize)]
        struct View {
            escrow: String,
            amount: u64,
            tipped_at: u64,
            expires_at: u64,
            state: glass_wallet::names::TipState,
            payout: Option<PayoutView>,
        }
        let views: Vec<View> = tips
            .into_iter()
            .map(|tip| View {
                escrow: tip.escrow,
                amount: tip.amount,
                tipped_at: tip.tipped_at,
                expires_at: tip.expires_at,
                state: tip.state,
                payout: tip.payout.map(|p| PayoutView {
                    to: p.to,
                    amount: p.amount,
                    coin: p.coin,
                }),
            })
            .collect();
        to_js(&views)
    }

    /// Fetch and credit the payouts of this wallet's claims for `handle`,
    /// which the names service keeps until this wallet says each is
    /// credited (it is told here, once one is), a page of the listing at a
    /// time: `[{ escrow, handle, address, coin, amount, state, acknowledged,
    /// error, namesCode }]`, `state` `"credited"` (with `acknowledged`
    /// whether the service confirmed it was told: not yet, it is still
    /// listed and acknowledged again next time), `"arriving"` (fetched
    /// again next time) or `"failed"` (with `error`, tried again next
    /// time). The handle need not
    /// be linked to this wallet any more: the service lists this wallet's
    /// key what it claimed under the handle, and refuses with `namesCode`
    /// `key` (or `not_registered`) once nothing is owed to it there. What
    /// the background cycle runs for the linked handle and for every handle
    /// it linked before.
    pub async fn collect_payouts(&self, handle: String) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let payouts = service
            .borrow_mut()
            .collect_payouts(&handle)
            .await
            .map_err(service_error)?;
        payouts_js(payouts)
    }

    /// The payouts the names service keeps for this wallet's name key under
    /// every handle, asked by the key alone, credited and acknowledged as
    /// `collect_payouts` does: `[{ escrow, handle, address, coin, amount,
    /// state, acknowledged, error, namesCode }]`, `handle` the one each tip was
    /// claimed under.
    /// What a wallet restored where it does not know the handles it claimed
    /// under runs; a payout to an address its backup predates is found
    /// from the claim's hint.
    pub async fn collect_owed(&self) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let payouts = service
            .borrow_mut()
            .collect_owed()
            .await
            .map_err(service_error)?;
        payouts_js(payouts)
    }

    /// Claim every tip waiting for `handle`, after collecting the payouts
    /// of earlier claims (`collect_payouts`): one request each, on a fresh
    /// address saved before the claim is sent (a save that fails rejects the
    /// call, nothing sent), which the service sweeps to once. Each payout is
    /// fetched from the service, which keeps it until this wallet has
    /// credited it, so a claim whose answer is lost needs nothing kept here:
    /// `collect_payouts` brings it in.
    /// Returns `{ attempts, payouts }`: `attempts` `[{ escrow, amount,
    /// address, coin, claimed, error, namesCode }]`, one per tip claimed now,
    /// `address` the address the sweep pays, `coin` the sweep's coin (hex)
    /// when the answer carried its handoff, `claimed` the amount swept or
    /// null with `error` (and `namesCode` where it is the service's
    /// refusal); `payouts` the payouts of earlier claims it collected
    /// first, as `collect_payouts` gives them. Whether a tip is in is
    /// told by its payout, by escrow (`state` `"credited"`: its coin
    /// credited here), never by a payment to its address, which another
    /// copy of this wallet may have issued too; once the service lists it
    /// no more, `received_coins` on its coin tells.
    pub async fn claim_tips(&self, handle: String) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let claims = service
            .borrow_mut()
            .claim_tips(&handle)
            .await
            .map_err(service_error)?;
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Attempt {
            escrow: String,
            amount: u64,
            address: String,
            coin: Option<String>,
            claimed: Option<u64>,
            error: Option<String>,
            names_code: Option<&'static str>,
        }
        #[derive(Serialize)]
        struct View {
            attempts: Vec<Attempt>,
            payouts: Vec<CollectedPayout>,
        }
        let attempts: Vec<Attempt> = claims
            .attempts
            .into_iter()
            .map(|attempt| {
                let (claimed, error, names_code) = match attempt.result {
                    Ok(claimed) => (Some(claimed.amount), None, None),
                    Err(e) => (None, Some(e.to_string()), errors::names_code(&e)),
                };
                Attempt {
                    escrow: attempt.escrow,
                    amount: attempt.amount.0,
                    address: hex::encode(attempt.address.to_bytes()),
                    coin: attempt.coin.map(hex::encode),
                    claimed,
                    error,
                    names_code,
                }
            })
            .collect();
        to_js(&View {
            attempts,
            payouts: payout_views(claims.payouts),
        })
    }

    /// The publisher's status:
    /// `{ consensus_version, pending, uniqueness_window, max_anchor_age }`.
    pub async fn status(&self) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let status = service.borrow().status().await.map_err(error)?;
        to_js(&status)
    }
}

/// Collected payouts as the web app reads them.
fn payouts_js(payouts: Vec<glass_wallet::service::Payout>) -> Result<JsValue, JsValue> {
    to_js(&payout_views(payouts))
}

/// A collected payout as the web app reads it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CollectedPayout {
    escrow: String,
    handle: String,
    address: Option<String>,
    /// The sweep's coin, hex, for `received_coins`.
    coin: Option<String>,
    amount: u64,
    state: &'static str,
    /// For a credited payout, whether the service confirmed its
    /// acknowledgement: until it has, the payout is still listed, and
    /// its handle must be collected on again.
    acknowledged: bool,
    error: Option<String>,
    names_code: Option<&'static str>,
}

fn payout_views(payouts: Vec<glass_wallet::service::Payout>) -> Vec<CollectedPayout> {
    payouts
        .into_iter()
        .map(|payout| {
            let (state, acknowledged, error, names_code) = match payout.state {
                PayoutState::Credited { acknowledged } => ("credited", acknowledged, None, None),
                PayoutState::Arriving => ("arriving", false, None, None),
                PayoutState::Failed(e) => {
                    ("failed", false, Some(e.to_string()), errors::names_code(&e))
                }
            };
            CollectedPayout {
                escrow: payout.escrow,
                handle: payout.handle,
                address: payout.address.map(|a| hex::encode(a.to_bytes())),
                coin: payout.coin.map(hex::encode),
                amount: payout.amount.0,
                state,
                acknowledged,
                error,
                names_code,
            }
        })
        .collect()
}
