//! The browser wallet: [`GlassWallet`] wraps a
//! [`WalletService`](glass_wallet::WalletService) for JavaScript. Methods
//! return plain objects (hex strings, numbers); the keyfile lives in the
//! page's `localStorage`, or in the storage a host without one gives
//! (`GlassWallet.use_storage`, for Node.js or a worker). A host that keeps
//! several wallets in one storage names each (the `name` of `create`, `open`
//! and the other calls on a stored keyfile); the app's own is the unnamed one.
//!
//! ```js
//! const wallet = await GlassWallet.open(network);   // or .create
//! const request = await wallet.new_request();      // `tscsv1…`, naming this wallet's courier
//! // Every recipient names what its payer reviewed: whom it tells (`tell`, a
//! // contact id, or null) and whether it carries a card, and an intent id the
//! // same for every attempt of that review (a retry pays it at most once).
//! try {
//!   await wallet.pay([{ to: request, amount: 5, disclosure: { tell: null, attach: false }, intent: "review-1" }], 0);
//! } catch (e) {
//!   e.paymentOutcome; // "made", "not-made" or "unknown": never offer an unknown one again
//! }
//! async function tick() {
//!   try {
//!     if (wallet.ratchet_pending()) await wallet.ratchet();
//!     if (!wallet.ratchet_pending()) {
//!       await wallet.refresh_publications();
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
//! A failure whose cause is a `503` one of the wallet's services answered
//! (the publisher, a proof service, a courier, the bridge, the Lightning
//! payout service, the names service) carries `serviceUnavailable: true`;
//! any other has no such property. The public site answers `503` in a
//! stopped service's place, so a host that sees that answer can tell the
//! failure it caused from one that only ran at the same time. A `503` the
//! client read as the service's own word (the names service's `exhausted`)
//! is not one.
//!
//! `network` is
//! `{ publisher, vrpc, archive?, courier?, backup?, chain, validator, validator_url,
//! uniqueness_window, max_anchor_age, sequencing?, marker?, names? }`,
//! `chain` one of `"main"`, `"test"`, `"local"`: the network payment requests
//! are written for (`scsv1…`, `tscsv1…`, `rscsv1…`) and checked against.

// Only meaningful in the browser; natively the crate is empty so workspace
// builds stay green.
#![cfg(target_arch = "wasm32")]

mod errors;

use std::cell::{Ref, RefCell, RefMut};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::task::Poll;

use futures_util::lock::Mutex;
use js_sys::{Function, Promise, Uint8Array};
use serde::Serialize;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use glass_core::claim::withdrawal::{L1Network, ScriptType, address_of_script, script_of_address};
use glass_core::lightning::parse_lightning_invoice;
use glass_core::parameters::NetworkId;
use glass_core::resource::value::Value;
use glass_morps::network::NetworkProver;
use glass_wallet::faucet_tokens;
use glass_wallet::request::{Chain, PaymentRequest};
use glass_wallet::service::{
    Binding, Checks, ConfirmedRoute, Delivered, Destination, Disclosure, Event, Gift, GiftStatus,
    LedgerStateAdvance, Listed, Origin, PaymentOutcome, PayoutState, PreparedGiftSweep,
    Publication, RatchetOutcome, Ratcheted, Recipient, RequestPaid, Resolved, TakenBack, TipChange,
    TipRoute, TipStatus,
};
use glass_wallet::storage::{MemoryStorage, Storage, StorageError};
use glass_wallet::transport::{
    BoxFuture, ReqwestTransport, Response, SharedTransport, Transport, TransportError,
};
use glass_wallet::withdrawal_tokens;
use glass_wallet::{Direction, Network, Status, Transfer, WalletService};

#[wasm_bindgen]
extern "C" {
    /// A storage as the wallet calls it: the page's `localStorage`, or what
    /// its host gave in its place ([`GlassWallet::use_storage`]). What each
    /// call returns is read here, since a host's may be anything.
    #[derive(Clone)]
    type KeyValueStorage;
    #[wasm_bindgen(method, catch, js_name = getItem)]
    fn get_item(this: &KeyValueStorage, key: &str) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(method, catch, js_name = setItem)]
    fn set_item(this: &KeyValueStorage, key: &str, value: &str) -> Result<JsValue, JsValue>;
    #[wasm_bindgen(method, catch, js_name = removeItem)]
    fn remove_item(this: &KeyValueStorage, key: &str) -> Result<JsValue, JsValue>;
}

thread_local! {
    /// The storage the host gave in place of the page's `localStorage`.
    static HOST_STORAGE: RefCell<Option<KeyValueStorage>> = const { RefCell::new(None) };
}

/// Where keyfiles are kept. A wallet holds the one it was opened in for
/// its life, so a host that names another storage later never has an open
/// wallet saved into it, over the wallet kept there.
#[derive(Clone)]
struct Store {
    storage: KeyValueStorage,
    /// Whether the host gave it, for error messages.
    host: bool,
}

impl Store {
    /// The storage in use now: the host's if it gave one, else the page's
    /// `localStorage`.
    fn current() -> Result<Self, StorageError> {
        if let Some(storage) = HOST_STORAGE.with(|storage| storage.borrow().clone()) {
            return Ok(Self {
                storage,
                host: true,
            });
        }
        web_sys::window()
            .and_then(|window| window.local_storage().ok().flatten())
            .map(|storage| Self {
                storage: storage.unchecked_into(),
                host: false,
            })
            .ok_or_else(|| "localStorage is not available".into())
    }

    fn get(&self, key: &str) -> Result<Option<String>, StorageError> {
        let value = self.storage.get_item(key).map_err(js_error)?;
        if value.is_null() {
            return Ok(None);
        }
        // A promise, say: a storage that answers later cannot be read here
        // (and its rejection is handled, [`ignore_rejection`]). Nor is
        // `undefined` taken for nothing stored: a host's `getItem` that
        // returns nothing by mistake would have a stored wallet look absent,
        // and a new one made over it.
        ignore_rejection(&value);
        value
            .as_string()
            .map(Some)
            .ok_or_else(|| "the storage's getItem must return a string or null".into())
    }

    fn set(&self, key: &str, value: &str) -> Result<(), StorageError> {
        done(
            self.storage.set_item(key, value).map_err(js_error)?,
            "setItem",
        )
    }

    fn remove(&self, key: &str) -> Result<(), StorageError> {
        done(
            self.storage.remove_item(key).map_err(js_error)?,
            "removeItem",
        )
    }

    /// The keyfile under `key`, hex in the storage.
    fn keyfile(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.get(key)?
            .map(|hex| hex::decode(hex).map_err(|_| "the stored keyfile is not hex".into()))
            .transpose()
    }

    /// The identity, hex, of the wallet whose keyfile is under `key`; none
    /// when nothing is there or this version does not read it.
    fn identity_at(&self, key: &str) -> Result<Option<String>, StorageError> {
        Ok(self
            .get(key)?
            .and_then(|stored| hex::decode(stored).ok())
            .and_then(|bytes| glass_wallet::Wallet::from_keyfile_with(&bytes, keyfile_prover).ok())
            .map(|wallet| hex::encode(wallet.identity())))
    }

    /// What error messages call the entry under `key`.
    fn describe(&self, key: &str) -> String {
        if self.host {
            format!("storage[{key}]")
        } else {
            format!("localStorage[{key}]")
        }
    }
}

/// Whether `value`, what a storage call returned, is a promise (a thenable),
/// which is then given a rejection handler that does nothing. The call is
/// refused as one that did not finish, so the promise's failure is already
/// reported as the call's, and one left unhandled would end a Node.js
/// process (`unhandledRejection`).
fn ignore_rejection(value: &JsValue) -> bool {
    let then = value
        .is_object()
        .then(|| js_sys::Reflect::get(value, &"then".into()).ok())
        .flatten()
        .and_then(|then| then.dyn_into::<Function>().ok());
    let Some(then) = then else {
        return false;
    };
    let ignore = Closure::<dyn FnMut(JsValue)>::new(|_: JsValue| {}).into_js_value();
    let _ = then.call2(value, &JsValue::UNDEFINED, &ignore);
    true
}

/// A storage call has to be finished when it returns. One that returns a
/// promise would save, or fail to, later and unseen, after the wallet had
/// gone on as if its state were kept.
fn done(returned: JsValue, call: &str) -> Result<(), StorageError> {
    if ignore_rejection(&returned) {
        return Err(format!(
            "the storage's {call} returned a promise: it must be done by the time it returns"
        )
        .into());
    }
    Ok(())
}

/// A wallet's keyfile, hex under `key` of the storage it was opened in:
/// [`KEYFILE_KEY`] for the storage's unnamed wallet, which is the app's, and
/// `glass_wallet_keyfile_<name>` for one its host named.
#[derive(Clone)]
struct BrowserStorage {
    store: Store,
    key: String,
}

const KEYFILE_KEY: &str = "glass_wallet_keyfile";

impl BrowserStorage {
    /// The wallet `name` names, or the unnamed one, in the storage in use
    /// now ([`Store::current`]).
    fn named(name: Option<String>) -> Result<Self, StorageError> {
        let key = match name {
            None => KEYFILE_KEY.to_string(),
            Some(name) => {
                let plain = (1..=64).contains(&name.len())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                if !plain {
                    return Err(
                        "a wallet's name is 1 to 64 of the characters A-Z, a-z, 0-9, _ and -"
                            .into(),
                    );
                }
                format!("{KEYFILE_KEY}_{name}")
            }
        };
        Ok(Self {
            store: Store::current()?,
            key,
        })
    }

    fn load_sync(&self) -> Result<Option<Vec<u8>>, StorageError> {
        self.store.keyfile(&self.key)
    }

    fn save_sync(&self, bytes: &[u8]) -> Result<(), StorageError> {
        self.store.set(&self.key, &hex::encode(bytes))
    }

    /// Remove the keyfile, and with a named wallet's the record of where
    /// the storage keeps it ([`Self::claim`]).
    fn clear(&self) -> Result<(), StorageError> {
        if self.key == KEYFILE_KEY {
            return self.store.remove(KEYFILE_KEY);
        }
        let identity = self.store.identity_at(&self.key)?;
        self.store.remove(&self.key)?;
        if let Some(identity) = identity {
            let record = format!("glass_wallet_name_{identity}");
            if self.store.get(&record)?.as_deref() == Some(self.key.as_str()) {
                self.store.remove(&record)?;
            }
        }
        Ok(())
    }

    /// Take the wallet `identity` (hex) for this key, or refuse when the
    /// storage keeps that wallet under another: a storage keeps a wallet
    /// under one key. Open handles are not tracked: one key can be opened
    /// twice, and a keyfile cleared or replaced under an open handle can be
    /// stored under another key while that handle lives. The host keeps one
    /// handle per wallet (the app's Web Lock) and closes it before it clears
    /// or replaces that wallet's keyfile.
    ///
    /// The check and the writes after it are not one step across tabs or
    /// processes: within a thread nothing is awaited between them, but two
    /// tabs or processes sharing the storage can interleave theirs, and
    /// both store one wallet under two keys; and `open` loads a keyfile
    /// before it claims it, so a clear can land between. This module cannot
    /// lock across them: the host holds one lock over the whole storage,
    /// not one per name, around `create`, `open`, `restore`,
    /// `import_keyfile` and `clear_keyfile`.
    ///
    /// A named wallet leaves `glass_wallet_name_<identity>`, holding its
    /// key, written before its keyfile is stored (by `restore`,
    /// `import_keyfile`, and `create` as it first saves). The unnamed one
    /// leaves nothing, so the app's storage is as it was, and is looked at
    /// itself, whatever the record says: a record can outlive the keyfile
    /// it was written for (a save that failed after it, a removal of it
    /// that failed). A record whose key no longer holds that wallet (its
    /// keyfile was replaced, or never stored) is taken over. Keys are
    /// compared as written.
    fn claim(&self, identity: &str) -> Result<(), StorageError> {
        let record = format!("glass_wallet_name_{identity}");
        let recorded = self.store.get(&record)?;
        let ours = recorded.as_deref() == Some(self.key.as_str());
        for other in [recorded.as_deref(), Some(KEYFILE_KEY)]
            .into_iter()
            .flatten()
        {
            if other != self.key && self.store.identity_at(other)?.as_deref() == Some(identity) {
                return Err(format!(
                    "this wallet is already kept here, in {}: a second copy of it would sign from the same account",
                    self.store.describe(other)
                )
                .into());
            }
        }
        if self.key != KEYFILE_KEY && !ours {
            self.store.set(&record, &self.key)?;
        }
        Ok(())
    }

    /// Remove `identity`'s record when it names this key: a best effort
    /// after a keyfile that was claimed for could not be stored. One left
    /// behind is only stale ([`Self::claim`]).
    fn unclaim(&self, identity: &str) {
        let record = format!("glass_wallet_name_{identity}");
        if self
            .store
            .get(&record)
            .is_ok_and(|key| key.as_deref() == Some(self.key.as_str()))
        {
            let _ = self.store.remove(&record);
        }
    }

    /// Save `bytes` over the stored wallet, which must be one this version
    /// cannot read unless `replace` says it may go (the unused wallet the web
    /// app made ahead): any other may hold coins and pending state. Refused
    /// for a wallet the storage keeps under another name ([`Self::claim`]).
    fn replace_sync(&self, bytes: &[u8], replace: bool) -> Result<(), StorageError> {
        self.may_replace(replace)?;
        let wallet = glass_wallet::Wallet::from_keyfile_with(bytes, keyfile_prover)
            .map_err(|e| StorageError::from(e.to_string()))?;
        let identity = hex::encode(wallet.identity());
        self.claim(&identity)?;
        // The unnamed wallet's key is never recorded, so the app's storage
        // is read here only as before.
        let replaced = if self.key == KEYFILE_KEY {
            None
        } else {
            self.store
                .identity_at(&self.key)?
                .filter(|replaced| *replaced != identity)
        };
        self.save_sync(bytes)?;
        // The replaced wallet's record would name this key for good once it
        // is cleared. The keyfile is saved, so a record that cannot be
        // removed does not fail the replace: it is only stale, and taken
        // over by the next claim of that wallet.
        if let Some(replaced) = replaced {
            let record = format!("glass_wallet_name_{replaced}");
            if self
                .store
                .get(&record)
                .is_ok_and(|key| key.as_deref() == Some(self.key.as_str()))
            {
                let _ = self.store.remove(&record);
            }
        }
        Ok(())
    }

    /// Whether a wallet may be stored over the one here: only over one this
    /// version cannot read, unless `replace` says the stored one may go.
    ///
    /// A stored entry that cannot be read is not taken for none: the read's
    /// error is returned, and nothing is replaced. Only an entry that was
    /// read and found absent, or not a keyfile this version reads, may go.
    fn may_replace(&self, replace: bool) -> Result<(), StorageError> {
        if replace {
            return Ok(());
        }
        let Some(stored) = self.store.get(&self.key)? else {
            return Ok(());
        };
        let readable = hex::decode(stored).is_ok_and(|bytes| {
            glass_wallet::Wallet::from_keyfile_with(&bytes, keyfile_prover).is_ok()
        });
        if readable {
            let holder = if self.store.host {
                "storage"
            } else {
                "browser"
            };
            return Err(format!("this {holder} holds a wallet already").into());
        }
        Ok(())
    }
}

impl Storage for BrowserStorage {
    fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
        Box::pin(async { self.load_sync() })
    }

    fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
        Box::pin(async move { self.save_sync(bytes) })
    }

    fn describe(&self) -> String {
        self.store.describe(&self.key)
    }
}

/// A new wallet's [`BrowserStorage`] as `create` gives it to the service:
/// the first save finds the key still empty and claims the wallet the
/// keyfile holds ([`BrowserStorage::claim`]) before storing it, so a name's
/// record is written ahead of its keyfile, a create whose record cannot be
/// written stores nothing, and of two creates under one key in a thread
/// only the first to save stores its wallet. Later saves go straight
/// through.
struct CreatedStorage {
    storage: BrowserStorage,
    claimed: std::cell::Cell<bool>,
}

impl Storage for CreatedStorage {
    fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
        self.storage.load()
    }

    fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
        Box::pin(async move {
            if self.claimed.get() {
                return self.storage.save_sync(bytes);
            }
            let wallet = glass_wallet::Wallet::from_keyfile_with(bytes, keyfile_prover)
                .map_err(|e| StorageError::from(e.to_string()))?;
            let identity = hex::encode(wallet.identity());
            // The service found the key empty before it awaited the network,
            // and another `create` under it may have stored its wallet since.
            // Looked at again here, with nothing awaited before the keyfile
            // is stored, it is refused as the service refuses it: anything
            // stored there.
            if self.storage.load_sync()?.is_some() {
                return Err(
                    format!("a wallet already exists at {}", self.storage.describe()).into(),
                );
            }
            self.storage.claim(&identity)?;
            self.storage.save_sync(bytes).inspect_err(|_| {
                // Read back, the keyfile may have been stored all the same
                // (a write that failed after it was made): the record goes
                // only when the read shows another or none. One that cannot
                // be read keeps it, stale at worst.
                if matches!(self.storage.load_sync(), Ok(stored) if stored.as_deref() != Some(bytes)) {
                    self.storage.unclaim(&identity);
                }
            })?;
            self.claimed.set(true);
            Ok(())
        })
    }

    fn describe(&self) -> String {
        self.storage.describe()
    }
}

/// A gift account's keyfile, hex under `glass_gift_<address>` of the storage
/// in use when the call that opens it is made, kept until the destination wallet
/// credits the sweep coin so an interrupted sweep resumes from the same
/// signed state. It is the gift account's own, whichever wallet claims the
/// gift: the wallets of one storage share it, so that the account signs one
/// sweep, and a host with several wallets lets one of them at a time claim
/// a gift.
#[derive(Clone)]
struct GiftStorage {
    store: Store,
    key: String,
}

impl GiftStorage {
    fn new(gift: &Gift) -> Result<Self, StorageError> {
        Ok(Self {
            store: Store::current()?,
            key: format!("glass_gift_{}", hex::encode(gift.address.to_bytes())),
        })
    }

    fn clear(&self) -> Result<(), StorageError> {
        self.store.remove(&self.key)
    }
}

impl Storage for GiftStorage {
    fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
        Box::pin(async { self.store.keyfile(&self.key) })
    }

    fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
        Box::pin(async move { self.store.set(&self.key, &hex::encode(bytes)) })
    }

    fn describe(&self) -> String {
        self.store.describe(&self.key)
    }
}

/// What a storage call threw, as text. A host's storage may throw anything:
/// `null`, or an object without a message.
fn js_error(value: JsValue) -> StorageError {
    let message = value.as_string().or_else(|| {
        value
            .is_object()
            .then(|| js_sys::Reflect::get(&value, &"message".into()).ok())
            .flatten()
            .and_then(|message| message.as_string())
            .filter(|message| !message.is_empty())
    });
    message
        .unwrap_or_else(|| format!("the storage threw {value:?}"))
        .into()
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

/// The failure of a call that classifies nothing else: the plain error,
/// with `serviceUnavailable` when a service's `503` caused it
/// ([`errors::service_unavailable`]) and none of the payment codes
/// [`service_error`] gives.
fn network_error(e: glass_wallet::service::Error) -> JsValue {
    let value = error(&e);
    if errors::service_unavailable(&e) {
        let _ = js_sys::Reflect::set(&value, &"serviceUnavailable".into(), &true.into());
    }
    value
}

/// The keyfile `bytes` as an import stores them: checked to be a wallet
/// made on `network`, and re-encoded with a fresh instance.
fn imported_keyfile(network: &Network, bytes: &[u8]) -> Result<Vec<u8>, JsValue> {
    let mut wallet =
        glass_wallet::Wallet::from_keyfile_with(bytes, keyfile_prover).map_err(error)?;
    network.check(&wallet).map_err(error)?;
    wallet.renew_instance();
    Ok(wallet.to_keyfile())
}

/// `value` (an error) with the outcome of the payment it is the failure
/// of, as `paymentOutcome`: `"made"` (coins are in the wallet: never pay it
/// again), `"not-made"` (nothing was made by this call), or `"unknown"`.
/// Every `pay`, `give` and `withdraw` failure carries it, so the browser
/// reads the outcome from the wallet rather than from its history.
fn with_outcome(value: JsValue, outcome: PaymentOutcome) -> JsValue {
    let outcome = match outcome {
        PaymentOutcome::Made => "made",
        PaymentOutcome::NotMade => "not-made",
        PaymentOutcome::Unknown => "unknown",
    };
    let _ = js_sys::Reflect::set(&value, &"paymentOutcome".into(), &outcome.into());
    value
}

/// A payment's failure in the service, with its outcome.
fn payment_error(e: glass_wallet::service::Error) -> JsValue {
    let outcome = e.payment_outcome();
    with_outcome(service_error(e), outcome)
}

/// A payment refused before the service was asked: nothing was made.
fn refused<E: std::fmt::Display>(e: E) -> JsValue {
    with_outcome(error(e), PaymentOutcome::NotMade)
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
    // Paid earlier under intents this call names: nothing was made now, so
    // no `paymentIds`; the intents settled, and what paid them.
    if let glass_wallet::service::Error::IntentPaid { intents, ids } = &e {
        let intents: js_sys::Array = intents
            .iter()
            .map(|id| JsValue::from(id.as_str()))
            .collect();
        let ids: js_sys::Array = ids.iter().map(|id| JsValue::from(*id as f64)).collect();
        let _ = js_sys::Reflect::set(&value, &"paidIntents".into(), &intents.into());
        let _ = js_sys::Reflect::set(&value, &"paymentIdsPaid".into(), &ids.into());
    }
    if matches!(
        e,
        glass_wallet::service::Error::PaymentInterrupted { .. }
            | glass_wallet::service::Error::PaymentOutcomeUncertain
    ) {
        let _ = js_sys::Reflect::set(&value, &"reviewPayment".into(), &true.into());
    }
    // A `pay` or `withdraw` refused, once, because an earlier one was cut
    // short after it signed: this attempt made nothing, the earlier
    // payments (`interruptedIds`) stand, and the refusal is not repeated.
    // The browser must not offer the attempt again as a retry.
    if let glass_wallet::service::Error::PaymentInterrupted { ids } = &e {
        let ids: js_sys::Array = ids.iter().map(|id| JsValue::from(*id as f64)).collect();
        let _ = js_sys::Reflect::set(&value, &"paymentInterrupted".into(), &true.into());
        let _ = js_sys::Reflect::set(&value, &"interruptedIds".into(), &ids.into());
    }
    // Refused before any coin was made: whom it tells, or whether a card
    // goes, is not what the payer reviewed. The browser asks for another
    // look and slide.
    if let glass_wallet::service::Error::DisclosureChanged { index } = &e {
        let _ = js_sys::Reflect::set(&value, &"disclosureChanged".into(), &true.into());
        let _ = js_sys::Reflect::set(&value, &"disclosureIndex".into(), &(*index as f64).into());
    }
    // Refused before any coin was made: a request this payment had to find
    // open was paid, dismissed, or repeated in it.
    if matches!(e, glass_wallet::service::Error::RequestAlreadySettled) {
        let _ = js_sys::Reflect::set(&value, &"requestAlreadySettled".into(), &true.into());
    }
    if matches!(e, glass_wallet::service::Error::TokenRefused(_)) {
        let _ = js_sys::Reflect::set(&value, &"tokenRefused".into(), &true.into());
    }
    // The gate refused the account or its sign-in pass: the bridge's fixed
    // word (`accountRefusal`), so the browser reads no prose to tell a
    // review from a pass that ran out.
    if let glass_wallet::service::Error::Bridge(glass_wallet::bridge::ClientError::Account {
        refusal,
        ..
    }) = &e
    {
        let _ = js_sys::Reflect::set(&value, &"accountRefusal".into(), &refusal.word().into());
    }
    // A script already withdrawn to, refused before any coin was made: the
    // browser warns the user, who may ask for it all the same.
    if matches!(
        e,
        glass_wallet::service::Error::WithdrawalScriptReused { .. }
    ) {
        let _ = js_sys::Reflect::set(&value, &"scriptReused".into(), &true.into());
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
    // Caused by a service's `503` (`serviceUnavailable`), which the public
    // site answers for a stopped service: the browser tells a failure that
    // met the site's restart answer from one that merely ran meanwhile.
    if errors::service_unavailable(&e) {
        let _ = js_sys::Reflect::set(&value, &"serviceUnavailable".into(), &true.into());
    }
    value.into()
}

// Terminal gift verdicts come only from service variants, never from text
// that a courier or another network peer can put in an error message.
fn gift_error(e: glass_wallet::service::Error) -> JsValue {
    let code = match &e {
        glass_wallet::service::Error::AlreadySwept => Some("AlreadySwept"),
        glass_wallet::service::Error::NothingToSweep => Some("NothingToSweep"),
        glass_wallet::service::Error::GiftSweepUnsigned => Some("SweepUnsigned"),
        _ => None,
    };
    let value = service_error(e);
    if let Some(code) = code {
        let _ = js_sys::Reflect::set(&value, &"giftCode".into(), &code.into());
    }
    value
}

/// A gift sweep ready to sign without further network requests.
#[wasm_bindgen]
pub struct GlassGiftSweep {
    prepared: Option<PreparedGiftSweep<NetworkProver>>,
    chain: Chain,
    network: NetworkId,
}

#[wasm_bindgen]
impl GlassGiftSweep {
    /// The address of a saved but unsigned payment, when one exists.
    pub fn recipient(&self) -> Option<String> {
        self.prepared
            .as_ref()
            .and_then(PreparedGiftSweep::recipient)
            .map(|address| hex::encode(address.to_bytes()))
    }

    /// Sign and save before releasing the receiving wallet's lock.
    pub async fn sign(&mut self, request: String) -> Result<(), JsValue> {
        let to = PaymentRequest::parse(&request, self.chain, self.network).map_err(error)?;
        let prepared = self
            .prepared
            .take()
            .ok_or_else(|| error("this gift sweep has already been used"))?;
        prepared.sign(&to).await.map_err(gift_error)
    }
}

/// The route a tip was confirmed for, as `resolve_handle` showed it:
/// `"escrow"`; `"registered"` with the `address` shown (hex); or
/// `"account"` with the account's `user_id` and name `key` (x-only hex),
/// for a registered handle shown with no address yet.
fn confirmed_tip_route(
    route: &str,
    address: Option<String>,
    user_id: Option<String>,
    key: Option<String>,
) -> Result<ConfirmedRoute, JsValue> {
    Ok(match (route, address, user_id, key) {
        ("escrow", None, None, None) => ConfirmedRoute::Escrow,
        ("registered", Some(address), None, None) => ConfirmedRoute::Registered {
            address: glass_core::resource::id::Address(parse_hash32(&address)?),
        },
        ("account", None, Some(user_id), Some(key)) => ConfirmedRoute::Account {
            user_id,
            key: glass_wallet::names::parse_key(&key)
                .ok_or_else(|| error("key must be an x-only key (64 hex chars)"))?,
        },
        _ => {
            return Err(error(
                "route is \"escrow\", \"registered\" with the address shown, or \"account\" \
                 with the user_id and key shown",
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

/// A host timer and the `resolve` of the promise it settles, cleared when
/// dropped: a wait given up (a request that answered before its deadline)
/// leaves no timer behind, which would keep a Node.js process from exiting
/// until it fired. The promise is resolved then all the same: a `JsFuture`
/// frees its callbacks and waker only when its promise settles, so one
/// left pending would hold them for good, once per wait given up.
struct Timer {
    id: JsValue,
    resolve: Function,
}

impl Drop for Timer {
    fn drop(&mut self) {
        let global = js_sys::global();
        if let Ok(clear_timeout) = js_sys::Reflect::get(&global, &"clearTimeout".into())
            .and_then(|f| f.dyn_into::<Function>())
        {
            let _ = clear_timeout.call1(&global, &self.id);
        }
        let _ = self.resolve.call0(&JsValue::NULL);
    }
}

/// Resolve after `ms` milliseconds, on the host's `setTimeout` (a window, a
/// worker or Node.js).
async fn sleep(ms: u32) {
    let mut timer = None;
    let promise = Promise::new(&mut |resolve, _reject| {
        let global = js_sys::global();
        if let Ok(set_timeout) = js_sys::Reflect::get(&global, &"setTimeout".into())
            .and_then(|f| f.dyn_into::<Function>())
        {
            timer = set_timeout
                .call2(&global, &resolve, &JsValue::from(ms))
                .ok()
                .map(|id| Timer {
                    id,
                    resolve: resolve.clone(),
                });
        } else {
            let _ = resolve.call0(&JsValue::NULL);
        }
    });
    let _timer = timer;
    let _ = JsFuture::from(promise).await;
}

/// Deadline for one HTTP request, as on native: the browser's `fetch` has
/// none, and a courier that never finishes a response would otherwise hold
/// the caller's wallet queue forever.
const REQUEST_TIMEOUT_MS: u32 = 30_000;

/// [`ReqwestTransport`] with [`REQUEST_TIMEOUT_MS`] on every request;
/// dropping the timed-out request aborts its `fetch` and cancels the read
/// of its body.
struct TimeoutTransport(ReqwestTransport);

impl TimeoutTransport {
    fn shared() -> SharedTransport {
        watch_page();
        Arc::new(Self(ReqwestTransport::new()))
    }
}

async fn within_deadline(
    mut request: BoxFuture<'_, Result<Response, TransportError>>,
) -> Result<Response, TransportError> {
    let mut deadline = Box::pin(sleep(REQUEST_TIMEOUT_MS));
    let result = std::future::poll_fn(|cx| {
        if let Poll::Ready(result) = request.as_mut().poll(cx) {
            return Poll::Ready(result);
        }
        if deadline.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err("request timed out".into()));
        }
        Poll::Pending
    })
    .await;
    // Dropped now, so a timed-out `fetch` is aborted at once.
    drop(request);
    // A page being left (closed, reloaded, navigated away) has its requests
    // aborted, and the code waiting on them goes on running for a moment.
    // That failure is not a service's answer, and nobody is there to be told
    // of it: handled as one, a `pay` would save that it had returned, and
    // the wallet opened next would publish coins nobody was shown. So the
    // call stops here, as the process of a native wallet stops when it is
    // killed, and what it had saved is what the next open finds.
    if page_is_leaving() {
        PAGE_PARKED.with(|flag| flag.set(true));
        std::future::pending::<()>().await;
    }
    result
}

thread_local! {
    /// Whether the page is being left: set on `pagehide`, cleared on
    /// `pageshow` (a page brought back from the back/forward cache).
    static PAGE_LEAVING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PAGE_PARKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PAGE_WATCHED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The network's MORPS key directory file, as the page fetched it
    /// ([`GlassWallet::set_morps_keys`]).
    static MORPS_KEYS: RefCell<Option<Rc<[u8]>>> = const { RefCell::new(None) };
    /// The last prover built, with the consensus it was built for: a MORPS
    /// setup is built once a page, not once a call.
    static PROVER: RefCell<Option<(glass_core::parameters::Consensus, NetworkProver)>> =
        const { RefCell::new(None) };
    /// The MORPS prover last built to read a keyfile at a window the page's
    /// prover was not built for ([`keyfile_prover`]).
    static KEYFILE_PROVER: RefCell<Option<NetworkProver>> = const { RefCell::new(None) };
}

/// The prover of `network`'s proof system ([`NetworkProver::new`]), over the
/// key directory the page handed in. A MORPS prover a keyfile read already
/// built ([`keyfile_prover`]) under the network's family key and window is
/// taken over, not built again.
fn prover(network: &Network) -> Result<NetworkProver, JsValue> {
    use glass_core::relations::AccountProver;
    let consensus = network.consensus;
    if let Some((built, prover)) = PROVER.with_borrow(Clone::clone)
        && built == consensus
    {
        return Ok(prover);
    }
    let prover = match KEYFILE_PROVER.take() {
        Some(NetworkProver::Morps(built))
            if consensus.proof_system
                == glass_core::parameters::ProofSystem::Morps(built.key())
                && built.uniqueness_window() == consensus.uniqueness_window =>
        {
            NetworkProver::Morps(built)
        }
        other => {
            KEYFILE_PROVER.set(other);
            let keys = MORPS_KEYS.with_borrow(Clone::clone);
            NetworkProver::new(&consensus, keys.as_deref()).map_err(error)?
        }
    };
    PROVER.set(Some((consensus, prover.clone())));
    Ok(prover)
}

/// The prover a keyfile is read with where no network is known: the page's
/// prover when its window is the keyfile's; else, on a page that holds MORPS
/// keys, MORPS at that window (never Mock: its keyfiles hold MORPS proofs);
/// else Mock at that window. A window MORPS has no network for refuses the
/// keyfile.
fn keyfile_prover(window: u32) -> Result<NetworkProver, glass_wallet::WalletError> {
    use glass_core::relations::AccountProver;
    let held = [
        PROVER.with_borrow(|p| p.as_ref().map(|(_, p)| p.clone())),
        KEYFILE_PROVER.with_borrow(Clone::clone),
    ];
    if let Some(prover) = held
        .into_iter()
        .flatten()
        .find(|p| p.uniqueness_window() == window)
    {
        return Ok(prover);
    }
    let Some(keys) = MORPS_KEYS.with_borrow(Clone::clone) else {
        return Ok(NetworkProver::Mock(glass_core::relations::Mock {
            uniqueness_window: window,
        }));
    };
    let prover = glass_morps::KeyDir::decode(&keys)
        .and_then(|keys| glass_morps::MorpsProver::new(keys, window))
        .map(NetworkProver::Morps)
        .map_err(|_| glass_wallet::WalletError::BadKeyfile)?;
    KEYFILE_PROVER.set(Some(prover.clone()));
    Ok(prover)
}

fn page_is_leaving() -> bool {
    PAGE_LEAVING.with(std::cell::Cell::get)
}

/// Listen, once, for the page being left. A host with no page events (a
/// worker, Node) is never left in this sense.
fn watch_page() {
    if PAGE_WATCHED.with(|watched| watched.replace(true)) {
        return;
    }
    let global = js_sys::global();
    let Ok(listen) = js_sys::Reflect::get(&global, &"addEventListener".into())
        .and_then(|f| f.dyn_into::<Function>())
    else {
        return;
    };
    for (event, leaving) in [("pagehide", true), ("pageshow", false)] {
        let listener = wasm_bindgen::closure::Closure::<dyn FnMut()>::new(move || {
            PAGE_LEAVING.with(|flag| flag.set(leaving));
            if !leaving
                && PAGE_PARKED.with(|flag| flag.replace(false))
                && let Some(window) = web_sys::window()
            {
                let _ = window.location().reload();
            }
        });
        let _ = listen.call2(&global, &event.into(), listener.as_ref());
        // Kept for the life of the page.
        listener.forget();
    }
}

impl Transport for TimeoutTransport {
    fn request<'a>(
        &'a self,
        method: &'static str,
        url: &'a str,
        authorization: Option<String>,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(within_deadline(self.0.request(
            method,
            url,
            authorization,
            body,
            max_body,
        )))
    }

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

    fn post_unforwarded<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(within_deadline(self.0.post_unforwarded(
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

/// A Lightning address's terms as JS takes them. Its limits are any `u64`
/// of millisatoshis, and an address may name a maximum above what a JS
/// number holds exactly (2^53 - 1), which [`to_js`] refuses to write: they
/// go as decimal strings, exact, for the page to read as integers and set
/// against the payout service's own bounds before showing them.
#[derive(Serialize)]
struct AddressTermsView {
    address: String,
    min_msat: String,
    max_msat: String,
    metadata: String,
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
    /// The validator's service key (hex, 49 bytes): the only key a signed
    /// root is accepted under, and under validator sequencing what blocks
    /// and receipts verify under.
    validator: Option<String>,
    validator_url: Option<String>,
    /// The publisher's x-only key, whose receipts `publish` checks. Required
    /// under L1 sequencing; under validator sequencing the validator is the
    /// publisher, so it is left out.
    publisher_key: Option<String>,
    uniqueness_window: u32,
    max_anchor_age: u32,
    /// The sequencing mode, `"l1"` (the default) or `"validator"`.
    sequencing: Option<String>,
    /// The DA txid marker configured on the network's nodes, empty when unset.
    marker: Option<String>,
    /// The network nonce (hex, 32 bytes), part of the network identity; the
    /// zero nonce when unset.
    nonce: Option<String>,
    /// MORPS's family key (hex, 32 bytes) when the network's account proofs
    /// are MORPS's; Mock when unset.
    morps_key: Option<String>,
    /// The DA chain's block explorer, e.g. `https://mutinynet.com`.
    explorer: Option<String>,
    /// Where the wallet withdraws: the bridge, which takes withdrawal
    /// claims and whose status names its key and the Lightning payout
    /// service.
    withdraw: Option<String>,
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
            hex::decode(hex.trim())
                .ok()
                .and_then(|bytes| glass_core::xmss::PublicKey::from_bytes(&bytes).ok())
                .ok_or_else(|| {
                    error("validator must be the validator's 49-byte service key in hex")
                })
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
    let network = Network {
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
        .with_sequencing(sequencing)
        .with_nonce(
            config
                .nonce
                .as_deref()
                .map(parse_hash32)
                .transpose()?
                .unwrap_or_default(),
        )
        .with_proof_system(match config.morps_key.as_deref() {
            Some(key) => glass_core::parameters::ProofSystem::Morps(parse_hash32(key)?),
            None => glass_core::parameters::ProofSystem::Mock,
        }),
        marker: config.marker.unwrap_or_default(),
        unbound_for_testing: false,
        explorer: config.explorer,
        withdraw: config.withdraw,
        names: config.names,
    };
    network.refuse_test_key().map_err(error)?;
    Ok(network)
}

/// Least lifetime a pasted invoice must have left to be paid through the
/// Lightning payout service: its payout follows the payment in seconds, so
/// two minutes leaves time to slide.
const MIN_INVOICE_LIFETIME_SECS: u64 = 120;

// ---- JS-shaped views of the service's reports.

/// One payout's status as `lightning_statuses` found it.
#[derive(Serialize, serde::Deserialize)]
struct LightningStatusView {
    #[serde(default)]
    was_refunding: bool,
    /// The service asked: the payment's own.
    service: String,
    id: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    status: Option<glass_wallet::lightning::PayoutStatus>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    error: Option<String>,
}

#[derive(Serialize)]
struct LightningView {
    payout: String,
    intent: Option<String>,
    to: String,
    kind: &'static str,
    amount: u64,
    payment: Option<u64>,
    state: &'static str,
    reason: Option<String>,
    invoice: Option<String>,
    preimage: Option<String>,
    fee_msat: Option<u64>,
}

impl LightningView {
    fn new(payment: &glass_wallet::LightningPayment) -> Self {
        let (invoice, preimage, fee_msat) = match &payment.state {
            glass_wallet::LightningState::Paid {
                invoice,
                preimage,
                fee_msat,
            } => (
                Some(invoice.clone()),
                Some(hex::encode(preimage)),
                Some(*fee_msat),
            ),
            _ => (None, None, None),
        };
        Self {
            payout: payment.payout.clone(),
            intent: payment.intent.clone(),
            to: payment.to.text().to_owned(),
            kind: match payment.to {
                glass_wallet::LightningDestination::Address { .. } => "address",
                glass_wallet::LightningDestination::Invoice { .. } => "invoice",
            },
            amount: payment.amount.0,
            payment: payment.payment,
            state: payment.state.name(),
            reason: payment.reason.clone(),
            invoice,
            preimage,
            fee_msat,
        }
    }
}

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
    /// The ledger root (hex) whose block carries the sigil, for a received
    /// coin.
    anchor: Option<String>,
    /// For a sent payment, the courier its request named; `null` when the
    /// proof is the sender's to hand over.
    courier: Option<String>,
    /// For a sent payment, the courier its request named, even when the
    /// payer chose to hand the proof over itself.
    request_courier: Option<String>,
    /// For a sent payment made to a request, the courier mailbox
    /// `H_addr(Q, b)` its handoff went to (hex): who was paid, since
    /// `counterparty`, the address `b`, can be paired with anyone's mailbox.
    /// `null` for a received coin or a payment to no request.
    recipient_mailbox: Option<String>,
    /// For a received coin, the card its payer attached (authenticated under
    /// its own key): the contact card to `add_contact` the payer with, or
    /// `null`. In `history`, also `null` once a contact holds that card,
    /// current or earlier: the payer is a contact already.
    payer_card: Option<String>,
    /// For a sent payment, the id of the contact it went to, as the wallet
    /// recorded it when it paid (`Transfer::payee`), or `null`. In
    /// `history`, the contact the wallet names it for (`payee`): that one
    /// while it is a contact, else the contact holding the mailbox it paid
    /// as a card; never one only a later request to that mailbox names.
    payee: Option<u32>,
    /// In `history`, for a sent payment to a contact's card, current or
    /// earlier (its `recipient_mailbox` is one), that contact's id: Pay
    /// again pays its current card (`pay_again_to`). `null` for a payment of
    /// a request, a contact's or one a contact passed on, whomever `payee`
    /// names, and outside `history`.
    pay_again_to: Option<u32>,
    /// In `history`, for a received coin a contact told this wallet it paid
    /// (its handoff authenticated under that contact's card key, credited at
    /// once or kept pending and credited later), that contact's id while it
    /// is a contact (`payer`); `null` for an anonymous or untold coin, a
    /// sent payment, and outside `history`.
    payer: Option<u32>,
    /// For a withdrawal: the script paid and where its claim stands, as
    /// the wallet last recorded it.
    withdrawal: Option<WithdrawalView>,
    /// For a payment to the Lightning payout service: the Lightning payment
    /// it is, as `lightning_payments` lists it.
    lightning: Option<LightningView>,
    /// For a sent payment that tipped an X handle (`tip`), the handle,
    /// recorded as it was paid.
    tip: Option<String>,
    /// For a received payment at an address this wallet handed a names
    /// service, `{ account, claimed }`: the X account (its id) it was
    /// handed out for, and whether it was a claim's (the payout of a
    /// claimed tip) rather than a bundle's (a tip paid directly). Kept in
    /// the keyfile and the backup, so it labels the payment after a reload
    /// or a restore from a backup.
    tip_via: Option<TipViaView>,
    /// For a sent payment, whether its last courier delivery this session
    /// was refused because the recipient's mailbox was full, and whether the
    /// automatic deliveries are backing off from it (`WalletService::
    /// mailbox_full`, `delivery_due`). Only in `history()`.
    #[serde(skip_serializing_if = "Option::is_none")]
    mailbox_full: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delivery_deferred: Option<bool>,
}

#[derive(Serialize)]
struct TipViaView {
    account: String,
    claimed: bool,
}

#[derive(Serialize)]
struct WithdrawalView {
    /// The L1 `scriptPubKey` withdrawn to, hex.
    script: String,
    /// For an on-chain withdrawal, the address its script pays (on a local
    /// chain, which has no L1, as a signet address), for showing it.
    address: Option<String>,
    reason: Option<String>,
    /// `unclaimed`, `acknowledged`, `payout_recorded`, `expired` or
    /// `rejected`.
    state: &'static str,
}

impl From<&glass_wallet::Withdrawal> for WithdrawalView {
    fn from(w: &glass_wallet::Withdrawal) -> Self {
        Self {
            script: hex::encode(w.opening.onchain_script()),
            address: None,
            reason: match &w.outcome {
                Some(glass_wallet::WithdrawalOutcome::Rejected(reason)) => Some(reason.clone()),
                _ => None,
            },
            state: w.state_name(),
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
            anchor: t.anchor.map(|a| hex::encode(a.digest())),
            courier: t.courier.clone(),
            request_courier: t.request_courier.clone(),
            recipient_mailbox: t.recipient_opening.map(|o| hex::encode(o.mailbox().0)),
            payer_card: t.payer_card.as_ref().and_then(|c| c.0.encode().ok()),
            payee: t.payee,
            pay_again_to: None,
            payer: None,
            withdrawal: None,
            lightning: None,
            tip: t.tip.clone(),
            tip_via: None,
            mailbox_full: None,
            delivery_deferred: None,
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
/// sealed handoff text in `proof`), or `error` says why it failed.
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
            Ok(Delivered::Courier) => (Some("courier"), None, None),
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
    /// The JS handle alone owns this token. A detached refresh loses its
    /// permission to write as soon as the handle is freed.
    handle: Rc<()>,
    service: Rc<RefCell<WalletService<NetworkProver>>>,
    turn: Rc<Mutex<()>>,
    /// The storage the wallet was opened in, which its service saves to.
    storage: BrowserStorage,
}

impl GlassWallet {
    fn new(service: WalletService<NetworkProver>, storage: BrowserStorage) -> Self {
        GlassWallet {
            handle: Rc::new(()),
            service: Rc::new(RefCell::new(service)),
            turn: Rc::default(),
            storage,
        }
    }

    fn service(&self) -> Result<Ref<'_, WalletService<NetworkProver>>, JsValue> {
        self.service.try_borrow().map_err(|_| busy())
    }

    fn service_mut(&self) -> Result<RefMut<'_, WalletService<NetworkProver>>, JsValue> {
        self.service.try_borrow_mut().map_err(|_| busy())
    }

    /// What a call that waits on the network with nothing of the wallet
    /// held needs of it, owned by that call's promise.
    fn shared(&self) -> Shared {
        Shared {
            service: self.service.clone(),
            turn: self.turn.clone(),
            storage: self.storage.clone(),
        }
    }
}

/// The wallet's state as a call that outlives its turns owns it: the
/// service and its turn, shared with the `GlassWallet` that made it. An
/// exported `async fn (&self)` keeps its `GlassWallet` borrowed until its
/// promise settles, and a borrowed one cannot be freed; a call that waits
/// on the network outside the wallet's turn by design (a lookup, the
/// payouts' statuses) instead returns a promise that owns this, so the
/// browser can free a wallet it replaces while one is out. Its answer then
/// touches only the state it owns, which the last owner drops.
#[derive(Clone)]
struct Shared {
    service: Rc<RefCell<WalletService<NetworkProver>>>,
    turn: Rc<Mutex<()>>,
    storage: BrowserStorage,
}

// As on `GlassWallet`: a call borrows the wallet across its awaits only
// in its turn, which keeps other async calls out meanwhile.
#[allow(clippy::await_holding_refcell_ref)]
impl Shared {
    /// The client of the bridge at `withdraw`, which names the Lightning
    /// payout service: read in the wallet's turn, as `lightning_statuses`
    /// reads its requests, and released before the caller asks the bridge
    /// or the service anything.
    async fn withdraw_client(&self) -> Result<glass_wallet::bridge::BridgeClient, JsValue> {
        let _turn = self.turn.lock().await;
        self.service
            .borrow()
            .withdraw_client()
            .map_err(service_error)
    }

    async fn lightning_terms(self) -> Result<JsValue, JsValue> {
        let bridge = self.withdraw_client().await?;
        drop(self);
        let client = bridge
            .payout_client()
            .await
            .map_err(|e| service_error(e.into()))?;
        let terms = client.status().await.map_err(|e| service_error(e.into()))?;
        to_js(&terms)
    }

    async fn lightning_address(self, address: String) -> Result<JsValue, JsValue> {
        let bridge = self.withdraw_client().await?;
        drop(self);
        let client = bridge
            .payout_client()
            .await
            .map_err(|e| service_error(e.into()))?;
        let terms = client
            .address(&address)
            .await
            .map_err(|e| service_error(e.into()))?;
        to_js(&AddressTermsView {
            address: terms.address,
            min_msat: terms.min_msat.to_string(),
            max_msat: terms.max_msat.to_string(),
            metadata: terms.metadata,
        })
    }

    async fn fetch_lightning_statuses(&self) -> Vec<glass_wallet::service::LightningStatusAnswer> {
        let requests = {
            let _turn = self.turn.lock().await;
            self.service.borrow().lightning_status_requests()
        };
        glass_wallet::service::fetch_lightning_statuses(requests).await
    }

    async fn lightning_statuses(&self) -> Result<JsValue, JsValue> {
        let statuses = self.fetch_lightning_statuses().await;
        let views: Vec<LightningStatusView> = statuses
            .into_iter()
            .map(|answer| {
                let (status, error) = match answer.status {
                    Ok(status) => (status, None),
                    Err(e) => (None, Some(e.to_string())),
                };
                LightningStatusView {
                    was_refunding: answer.was_refunding,
                    service: answer.service,
                    id: answer.id,
                    status,
                    error,
                }
            })
            .collect();
        to_js(&views)
    }

    async fn apply_lightning_statuses(
        &self,
        statuses: JsValue,
        handle: Weak<()>,
    ) -> Result<JsValue, JsValue> {
        let views: Vec<LightningStatusView> =
            serde_wasm_bindgen::from_value(statuses).map_err(error)?;
        let statuses = views
            .into_iter()
            .map(|view| glass_wallet::service::LightningStatusAnswer {
                was_refunding: view.was_refunding,
                service: view.service,
                id: view.id,
                status: match view.error {
                    Some(message) => {
                        Err(glass_wallet::lightning::ClientError::Rejected { status: 0, message })
                    }
                    None => Ok(view.status),
                },
            })
            .collect();
        let _turn = self.turn.lock().await;
        let service = self.service.clone();
        let mut service = service.borrow_mut();
        let payments = if may_apply_lightning(&service, &self.storage, &handle) {
            service
                .apply_lightning_statuses(statuses)
                .await
                .map_err(service_error)?
        } else {
            service.lightning_payments().to_vec()
        };
        let views: Vec<LightningView> = payments.iter().map(LightningView::new).collect();
        to_js(&views)
    }

    async fn lightning_payments(self, refresh: bool, handle: Weak<()>) -> Result<JsValue, JsValue> {
        let statuses = if refresh && handle.upgrade().is_some() {
            Some(self.fetch_lightning_statuses().await)
        } else {
            None
        };
        let _turn = self.turn.lock().await;
        let mut service = self.service.borrow_mut();
        if let Some(statuses) = statuses
            && may_apply_lightning(&service, &self.storage, &handle)
        {
            let _ = service.apply_lightning_statuses(statuses).await;
        }
        let views: Vec<LightningView> = service
            .lightning_payments()
            .iter()
            .map(LightningView::new)
            .collect();
        to_js(&views)
    }
}

/// Whether Lightning statuses fetched for `service` may be applied to it:
/// its JS handle is not freed, and storage holds the exact keyfile this
/// session last opened or saved. A restore, a removal, or another tab's or
/// handle's save may supersede the session while the statuses are fetched,
/// and applying them could then write its older state over the stored
/// wallet: even an empty batch can save the keyfile to confirm its
/// durability after opening it.
fn may_apply_lightning(
    service: &WalletService<NetworkProver>,
    storage: &BrowserStorage,
    handle: &Weak<()>,
) -> bool {
    handle.upgrade().is_some()
        && matches!(
            storage.load_sync(),
            Ok(Some(stored)) if service.matches_committed_keyfile(&stored)
        )
}

/// Whether `keyfile` parses as a wallet that `network` refuses as made on
/// another network.
fn made_on_other_network(network: &glass_wallet::service::Network, keyfile: &[u8]) -> bool {
    glass_wallet::Wallet::from_keyfile_with(keyfile, keyfile_prover).is_ok_and(|wallet| {
        matches!(
            network.check(&wallet),
            Err(glass_wallet::service::Error::OtherNetwork { .. })
        )
    })
}

fn busy() -> JsValue {
    error("the wallet is busy with another call")
}

/// The gift `secret` names on `network`, with its account's keyfile entry in
/// the storage in use now.
fn stored_gift(network: JsValue, secret: &str) -> Result<(Network, Gift, GiftStorage), JsValue> {
    let network = parse_network(network)?;
    let gift = Gift::from_secret(&network, secret).map_err(error)?;
    let storage = GiftStorage::new(&gift).map_err(error)?;
    Ok((network, gift, storage))
}

// An async call borrows the wallet across its awaits; its turn keeps other
// async calls out meanwhile, and plain calls only try to borrow.
#[allow(clippy::await_holding_refcell_ref)]
#[wasm_bindgen]
impl GlassWallet {
    /// Create a new wallet in the storage in use (the page's `localStorage`,
    /// or the one `use_storage` named), which must hold none
    /// (`clear_keyfile` first to replace one). Returns
    /// `{ wallet, address, identity, mnemonic, binding }`.
    ///
    /// `name` is for a host that keeps several wallets in one storage: 1 to
    /// 64 of the characters `A-Z`, `a-z`, `0-9`, `_` and `-`, which names
    /// this one in `open` and the other calls on a stored keyfile. Its
    /// keyfile goes under `glass_wallet_keyfile_<name>`; without a name the
    /// wallet is the storage's unnamed one, the app's. A storage keeps a
    /// wallet under one key: `open`, `restore` and `import_keyfile` refuse
    /// one it already keeps under another name. That is all that is
    /// checked. Open handles are not tracked: one name can be opened twice,
    /// and a keyfile cleared or replaced under an open handle can be stored
    /// under another name while that handle lives. The host keeps one handle
    /// per wallet, as the app does with its Web Lock, and closes it before
    /// it clears or replaces that wallet's keyfile. Keys are compared as
    /// written, so the storage must keep them case-sensitive: in one that
    /// folds case, `open` under `Alice` finds the wallet created under
    /// `alice` and refuses it as one kept under another name.
    ///
    /// The check is made within this module, which cannot lock across tabs
    /// or processes: two that share a storage and store one wallet at once
    /// can both pass it. A host whose storage is shared so holds one lock
    /// over the whole storage, not one per name, around each `create`,
    /// `open`, `restore`, `import_keyfile` and `clear_keyfile`.
    ///
    /// A named wallet's record of its key is written before its keyfile is
    /// stored, so a `create` that fails leaves no keyfile under its key,
    /// unless the storage's `setItem` stored it and then threw.
    pub fn create(network: JsValue, name: Option<String>) -> js_sys::Promise {
        console_error_panic_hook::set_once();
        // The storage is taken as the call is made. The rest runs in the
        // promise's task, after the caller has gone on, and by then the host
        // may have named another storage (`use_storage`).
        let storage = BrowserStorage::named(name);
        wasm_bindgen_futures::future_to_promise(async move {
            let storage = storage.map_err(error)?;
            // The name's record is written before the keyfile is stored
            // ([`CreatedStorage`]): a create that cannot record it stores
            // nothing, and leaves nothing in the way of the next.
            let network = parse_network(network)?;
            let prover = prover(&network)?;
            let (service, created) = WalletService::create_with_prover(
                network,
                TimeoutTransport::shared(),
                Box::new(CreatedStorage {
                    storage: storage.clone(),
                    claimed: std::cell::Cell::new(false),
                }),
                prover,
            )
            .await
            .map_err(network_error)?;
            let wallet = GlassWallet::new(service, storage);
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
        })
    }

    /// Open the wallet in the storage in use: the one `name` names, or the
    /// unnamed one. Refused for a wallet the storage also keeps under
    /// another name; a name already open is opened again all the same, so
    /// the host keeps one handle per wallet (see `create`).
    pub fn open(network: JsValue, name: Option<String>) -> js_sys::Promise {
        console_error_panic_hook::set_once();
        // Taken as the call is made, as in `create`.
        let storage = BrowserStorage::named(name);
        wasm_bindgen_futures::future_to_promise(async move {
            let storage = storage.map_err(error)?;
            let network = parse_network(network)?;
            let prover = prover(&network)?;
            let service = WalletService::open_with_prover(
                network,
                TimeoutTransport::shared(),
                Box::new(storage.clone()),
                prover,
            )
            .await
            .map_err(network_error)?;
            storage
                .claim(&hex::encode(service.wallet().identity()))
                .map_err(error)?;
            Ok(GlassWallet::new(service, storage).into())
        })
    }

    /// Reopen the shared keyfile during an automatic cross-tab reload,
    /// retaining this session's backup state when only lookup metadata changed.
    pub async fn reopen(&self) -> Result<GlassWallet, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let reopened = service
            .borrow()
            .reopen(Box::new(self.storage.clone()))
            .await
            .map_err(network_error)?;
        Ok(GlassWallet::new(reopened, self.storage.clone()))
    }

    /// Restore the wallet the 12 backup `words` derive from its encrypted
    /// backup at the network's `backup` courier into the storage in use,
    /// once the backup is found and checked; `open` it then. A wallet stored
    /// there is replaced only when `replace` is set or it cannot be read.
    /// With `name` it becomes that wallet of the storage (see `create`).
    pub fn restore(
        network: JsValue,
        words: String,
        replace: bool,
        name: Option<String>,
    ) -> js_sys::Promise {
        console_error_panic_hook::set_once();
        // Taken as the call is made, as in `create`.
        let storage = BrowserStorage::named(name);
        wasm_bindgen_futures::future_to_promise(async move {
            let storage = storage.map_err(error)?;
            let network = parse_network(network)?;
            let prover = prover(&network)?;
            let restored = WalletService::restore_with_prover(
                network,
                TimeoutTransport::shared(),
                Box::new(MemoryStorage::new()),
                &words,
                prover,
            )
            .await
            .map_err(network_error)?;
            storage
                .replace_sync(&restored.wallet().to_keyfile(), replace)
                .map_err(error)?;
            Ok(JsValue::UNDEFINED)
        })
    }

    /// The wallet `words` backed up, as the text of a keyfile entry, without
    /// storing it: what `restore` would save, checked as `restore` checks
    /// it (`replace` included). The caller commits it where its tabs share
    /// the keyfile before it replaces the stored one, so a restore that
    /// cannot be committed leaves the stored wallet untouched.
    ///
    /// For the app's restore across tabs: the stored wallet looked at is the
    /// storage's unnamed one, whatever wallets a host has named, and no
    /// record of a name (`glass_wallet_name_<identity>`) is checked.
    /// A host that names its wallets uses `restore`.
    pub fn restored_keyfile(network: JsValue, words: String, replace: bool) -> js_sys::Promise {
        console_error_panic_hook::set_once();
        // Taken as the call is made, as in `create`. With `replace` nothing
        // stored is looked at, and no storage is needed.
        let storage = (!replace).then(|| BrowserStorage::named(None));
        wasm_bindgen_futures::future_to_promise(async move {
            let storage = storage.transpose().map_err(error)?;
            let network = parse_network(network)?;
            let prover = prover(&network)?;
            let restored = WalletService::restore_with_prover(
                network,
                TimeoutTransport::shared(),
                Box::new(MemoryStorage::new()),
                &words,
                prover,
            )
            .await
            .map_err(network_error)?;
            if let Some(storage) = storage {
                storage.may_replace(false).map_err(error)?;
            }
            Ok(hex::encode(restored.wallet().to_keyfile()).into())
        })
    }

    /// Hand in the network's MORPS key directory file, fetched by the page,
    /// before the first wallet of a MORPS network is made or opened.
    pub fn set_morps_keys(keys: Vec<u8>) {
        MORPS_KEYS.set(Some(keys.into()));
        PROVER.set(None);
        KEYFILE_PROVER.set(None);
    }

    /// Build `network`'s prover now, as opening a wallet does: for an
    /// instance that opens none but reads keyfiles (`keyfile_identity`,
    /// `keyfile_owner`, `keyfile_addresses`, `checked_keyfile`), which decide
    /// a keyfile's proofs with it. An unparseable `network`, or MORPS keys
    /// the setup refuses, is an error.
    pub fn load_prover(network: JsValue) -> Result<(), JsValue> {
        prover(&parse_network(network)?).map(drop)
    }

    /// Keep keyfiles in `storage` instead of the page's `localStorage`, for
    /// a host that has none (Node.js, a worker) or keeps the wallet
    /// elsewhere: an object with the `getItem(key)`, `setItem(key, value)`
    /// and `removeItem(key)` of the Web Storage API, values being strings.
    /// Each call is finished when it returns: a `setItem` that returns has
    /// stored the value for good, and one that cannot throws, since the
    /// wallet saves a signed state there before it submits it. A call that
    /// returns a promise is refused as a failed one. The wallet's keyfile
    /// goes under `glass_wallet_keyfile`, a named wallet's under
    /// `glass_wallet_keyfile_<name>` with `glass_wallet_name_<identity>`
    /// beside it, and a gift account's under `glass_gift_<address>`. Keys
    /// are compared as written: the storage keeps them case-sensitive, as
    /// `localStorage` does, or wallets named `Alice` and `alice` share one
    /// entry (see `create`). A storage shared by several tabs or processes
    /// is locked by its host, as a whole, around each `create`, `open`,
    /// `restore`, `import_keyfile` and `clear_keyfile` (see `create`): this module
    /// cannot lock across them.
    ///
    /// Static: it names the storage for the calls made from then on, each
    /// taking the one named as it is called, whenever its promise settles. A
    /// wallet already open keeps the storage it was opened in, so naming
    /// another never has it saved there. A gift account's keyfile is looked
    /// for by each of `prepare_gift_sweep`, `sweep_gift` and `clear_gift` in
    /// the storage named when that call is made: the host keeps one storage
    /// named through a gift's claim. `undefined` returns to `localStorage`.
    pub fn use_storage(storage: JsValue) -> Result<(), JsValue> {
        if storage.is_undefined() || storage.is_null() {
            HOST_STORAGE.with(|host| *host.borrow_mut() = None);
            return Ok(());
        }
        for call in ["getItem", "setItem", "removeItem"] {
            let callable =
                js_sys::Reflect::get(&storage, &call.into()).is_ok_and(|f| f.is_function());
            if !callable {
                return Err(error(format!("a storage has a {call} function")));
            }
        }
        HOST_STORAGE.with(|host| *host.borrow_mut() = Some(storage.unchecked_into()));
        Ok(())
    }

    /// Whether the storage in use holds a wallet: the one `name` names, or
    /// the unnamed one.
    pub fn exists(name: Option<String>) -> Result<bool, JsValue> {
        let storage = BrowserStorage::named(name).map_err(error)?;
        Ok(storage.load_sync().map_err(error)?.is_some())
    }

    /// The 12 backup words of the stored wallet (the one `name` names, or
    /// the unnamed one), without opening it (no network needed); `null`
    /// when there is none.
    pub fn stored_mnemonic(name: Option<String>) -> Result<Option<String>, JsValue> {
        let storage = BrowserStorage::named(name).map_err(error)?;
        let Some(bytes) = storage.load_sync().map_err(error)? else {
            return Ok(None);
        };
        let wallet =
            glass_wallet::Wallet::from_keyfile_with(&bytes, keyfile_prover).map_err(error)?;
        Ok(wallet.mnemonic().map(|m| m.to_string()))
    }

    /// The identity of `network` ([`Network::id`]) as hex: what its nodes
    /// and wallets derive from the consensus, the DA marker and the pinned
    /// keys. Two settings that spell one network give the same value (a
    /// rotated validator key under L1 sequencing, which the identity does
    /// not cover), and two
    /// networks never do. The app keeps its per-network browser data under it. An
    /// unparseable or incomplete `network` is an error.
    pub fn network_id(network: JsValue) -> Result<String, JsValue> {
        let network = parse_network(network)?;
        network.require_identity().map_err(error)?;
        Ok(network.id().to_string())
    }

    /// Whether the stored wallet was made on another network than `network`,
    /// such as the one this deployment ran before a reset: it parses, but
    /// `open` refuses it ([`Network::check`]), and its coins cannot be spent
    /// here. `false` when no wallet is stored, when it was made on `network`,
    /// when it cannot be read at all (a format this version does not know),
    /// or when `network` itself is incomplete or has windows out of bounds
    /// (settings to correct, under which the wallet may open again); an
    /// unparseable `network` is an error. The app offers to save such a wallet's file
    /// (`previous_network_keyfile`) and to start over only on `true`. The
    /// stored wallet is the storage's unnamed one, the app's, whatever
    /// wallets a host has named; a host that names its wallets is told by
    /// `open`, which refuses one made on another network.
    pub fn stored_on_other_network(network: JsValue) -> Result<bool, JsValue> {
        let network = parse_network(network)?;
        let storage = BrowserStorage::named(None).map_err(error)?;
        let Some(bytes) = storage.load_sync().map_err(error)? else {
            return Ok(false);
        };
        Ok(made_on_other_network(&network, &bytes))
    }

    /// The keyfile bytes held in `stored`, the text of the page's keyfile
    /// entry as the caller read it, when they are a wallet made on another
    /// network than `network` (as `stored_on_other_network` tells); `null`
    /// for anything else. The file `export_keyfile` would give for that
    /// wallet, without opening it. Storage is not read here: another tab can
    /// write the entry between two reads, so the caller reads it once, and
    /// what is checked, what is saved as a file and what it records as saved
    /// are that one text. Anyone with these bytes can spend the wallet.
    pub fn previous_network_keyfile(
        network: JsValue,
        stored: String,
    ) -> Result<Option<Uint8Array>, JsValue> {
        let network = parse_network(network)?;
        Ok(hex::decode(stored)
            .ok()
            .filter(|bytes| made_on_other_network(&network, bytes))
            .map(|bytes| Uint8Array::from(bytes.as_slice())))
    }

    /// The identity (`identity`) of the wallet whose keyfile is `stored`, the
    /// text of a keyfile entry as the caller read it, whatever network it
    /// was made on; `null` when this version does not read it. It names a
    /// wallet in a record of its removal, which a tab on any network has to
    /// recognise. It says nothing of whether the wallet opens here:
    /// `keyfile_owner` does.
    pub fn keyfile_identity(stored: String) -> Option<String> {
        let bytes = hex::decode(stored).ok()?;
        let wallet = glass_wallet::Wallet::from_keyfile_with(&bytes, keyfile_prover).ok()?;
        Some(hex::encode(wallet.identity()))
    }

    /// The identity (`identity`) of the wallet whose keyfile is `stored`, the
    /// text of a keyfile entry as the caller read it, when that wallet was
    /// made on `network`: one `open` would take. `null` for anything else: a
    /// wallet of another network, a keyfile this version does not read, or
    /// a `network` that is incomplete or has windows out of bounds. An unparseable `network` is an error.
    /// Storage is not read and no wallet is opened. Another tab can replace
    /// the stored wallet under one this tab has open, and a deployment can
    /// restart as another network under a stored one: this tells whose
    /// keyfile `stored` is, and that its addresses are this network's.
    pub fn keyfile_owner(network: JsValue, stored: String) -> Result<Option<String>, JsValue> {
        let network = parse_network(network)?;
        Ok(hex::decode(stored)
            .ok()
            .and_then(|bytes| glass_wallet::Wallet::from_keyfile_with(&bytes, keyfile_prover).ok())
            .filter(|wallet| network.check(wallet).is_ok())
            .map(|wallet| hex::encode(wallet.identity())))
    }

    /// The addresses the wallet whose keyfile is `stored` has issued (hex,
    /// as `addresses` gives them), when that wallet was made on `network`;
    /// `null` for anything `keyfile_owner` gives `null` for. Storage is not
    /// read and no wallet is opened. An earlier keyfile of the same wallet,
    /// restored from an older file, has the same identity but not every
    /// address issued since: a request for one it lacks is not received
    /// until the wallet issues that address again.
    pub fn keyfile_addresses(
        network: JsValue,
        stored: String,
    ) -> Result<Option<Vec<String>>, JsValue> {
        let network = parse_network(network)?;
        Ok(hex::decode(stored)
            .ok()
            .and_then(|bytes| glass_wallet::Wallet::from_keyfile_with(&bytes, keyfile_prover).ok())
            .filter(|wallet| network.check(wallet).is_ok())
            .map(|wallet| {
                (0..wallet.addresses_issued())
                    .map(|i| hex::encode(wallet.address_at(i).to_bytes()))
                    .collect()
            }))
    }

    /// Drop the stored wallet (the one `name` names, or the unnamed one), so
    /// `create` can make a new one. The seed is gone with it unless the
    /// keyfile or mnemonic was backed up.
    pub fn clear_keyfile(name: Option<String>) -> Result<(), JsValue> {
        let storage = BrowserStorage::named(name).map_err(error)?;
        storage.clear().map_err(error)
    }

    /// Restore a wallet's keyfile bytes into the storage in use (a backup
    /// import), replacing a wallet there only as `restore` does. The bytes
    /// are checked first, before anything is written or replaced: they have
    /// to parse as a wallet, and as one made on `network`. A keyfile of
    /// another network, stored, could not be opened and would stand in the
    /// way of making a new wallet. What is stored is the keyfile with a
    /// fresh `instance`: an import is a new copy of the wallet, even of the
    /// file stored here. With `name` it becomes that wallet of the storage
    /// (see `create`).
    pub fn import_keyfile(
        network: JsValue,
        bytes: Uint8Array,
        replace: bool,
        name: Option<String>,
    ) -> Result<(), JsValue> {
        let bytes = imported_keyfile(&parse_network(network)?, &bytes.to_vec())?;
        let storage = BrowserStorage::named(name).map_err(error)?;
        storage.replace_sync(&bytes, replace).map_err(error)
    }

    /// A wallet's keyfile `bytes` as the text of a keyfile entry, without
    /// storing it: what `import_keyfile` would save, checked as it checks
    /// (a wallet, made on `network`, and `replace`). For the caller that
    /// commits a restore between tabs before it replaces the stored
    /// keyfile, as with `restored_keyfile`: the stored wallet looked at is
    /// the storage's unnamed one, and no record of a name is checked. A
    /// host that names its wallets uses `import_keyfile`.
    pub fn checked_keyfile(
        network: JsValue,
        bytes: Uint8Array,
        replace: bool,
    ) -> Result<String, JsValue> {
        let bytes = imported_keyfile(&parse_network(network)?, &bytes.to_vec())?;
        // With `replace` nothing stored is looked at, and no storage is needed.
        if !replace {
            BrowserStorage::named(None)
                .and_then(|storage| storage.may_replace(false))
                .map_err(error)?;
        }
        Ok(hex::encode(bytes))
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

    /// Which copy of the wallet is open, as hex (`WalletService::instance`):
    /// the same for every tab on one keyfile, and another once a restore or
    /// an import put a copy in its place, even one of the same seed.
    pub fn instance(&self) -> Result<String, JsValue> {
        Ok(hex::encode(self.service()?.instance()))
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
        let l1 = l1_network(service.network().chain).unwrap_or(L1Network::Signet);
        let history = service.history();
        // One derivation per address handed a names service, at most
        // `NAMED_KEPT`, and only once a payment was received.
        let received: Vec<_> = history
            .iter()
            .filter(|t| t.direction == Direction::Received)
            .map(|t| t.counterparty)
            .collect();
        let named = service.wallet().named_use(&received);
        let mut named = received.iter().zip(named).collect::<Vec<_>>().into_iter();
        let mut via = Vec::with_capacity(history.len());
        for t in history {
            via.push(if t.direction == Direction::Received {
                named
                    .next()
                    .and_then(|(_, used)| used)
                    .map(|(account, used)| TipViaView {
                        account: account.to_owned(),
                        claimed: used == glass_wallet::NamedUse::Claim,
                    })
            } else {
                None
            });
        }
        let views: Vec<TransferView> = history
            .iter()
            .zip(via)
            .rev()
            .map(|(t, tip_via)| TransferView {
                payer_card: t
                    .payer_card
                    .as_ref()
                    .filter(|card| {
                        service
                            .wallet()
                            .contacts()
                            .holding(card.0.mailbox())
                            .is_none()
                    })
                    .and_then(|card| card.0.encode().ok()),
                payee: service.payee(t).map(|contact| contact.id),
                pay_again_to: service.pay_again_to(t).map(|contact| contact.id),
                payer: service.payer(t).map(|contact| contact.id),
                withdrawal: service.wallet().withdrawal(t.id).map(|w| WithdrawalView {
                    address: address_of_script(w.opening.onchain_script(), l1),
                    ..WithdrawalView::from(w)
                }),
                lightning: service
                    .lightning_payments()
                    .iter()
                    .find(|p| p.payment == Some(t.id))
                    .map(LightningView::new),
                tip_via,
                mailbox_full: Some(service.mailbox_full(t.id)),
                delivery_deferred: Some(!service.delivery_due(t.id)),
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
    /// `receive` or the app's background `refresh_publications` credits each
    /// once its sigil lands.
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

    /// Payments handed to this wallet that failed because their sigil is not
    /// the first valid entry under its nullifier, oldest first, the last
    /// [`glass_wallet::INCOMING_KEPT`]: `[{ coin, address, amount }]`, as
    /// [`Self::incoming`]. The sender can send each again; one credited later
    /// leaves the list.
    pub fn failed_incoming(&self) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            coin: String,
            address: String,
            amount: u64,
        }
        let service = self.service()?;
        let views: Vec<View> = service
            .wallet()
            .failed_incoming()
            .iter()
            .map(|code| View {
                coin: hex::encode(code.identifier),
                address: hex::encode(code.recipient),
                amount: code.amount,
            })
            .collect();
        to_js(&views)
    }

    /// Payment requests contacts sent this wallet that are open, oldest
    /// first, from the records the wallet keeps, once for each contact that
    /// sent it: `[{ id, request, hash, from, from_name, address,
    /// amount, memo, timestamp, paid }]`. `id` names who asked for what, the
    /// request hash and the contact (`"<hash>-<contact>"`): the same request
    /// sent by two contacts is two entries, one `id` each, one `hash`, so a
    /// view keys them by `id`. `request` is the request to pay
    /// (`pay` with it, and `tell_sender` to tell the contact who paid; it is
    /// then settled), `hash` its request hash in hex (`dismiss_request`),
    /// `from` and `from_name` the contact whose card key authenticated it,
    /// and `address` the address `b` it pays; its signature by its mailbox
    /// key was checked when it was read. `paid` whether this wallet has paid
    /// it, through its own mailbox. `contested` whether another contact sent
    /// a request to the same mailbox while a record to it was kept: whose
    /// mailbox it is cannot be told, so a payment to it names nobody.
    pub fn requests(&self) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            id: String,
            request: String,
            hash: String,
            from: u32,
            from_name: Option<String>,
            address: String,
            amount: Option<u64>,
            memo: Option<String>,
            timestamp: u64,
            paid: bool,
            contested: bool,
        }
        let service = self.service()?;
        let contacts = service.wallet().contacts();
        let views = service
            .requests()
            .iter()
            .map(|r| {
                Ok(View {
                    id: r.id().to_string(),
                    request: r.request.encode().map_err(error)?,
                    hash: hex::encode(r.hash()),
                    from: r.from,
                    from_name: service.contact(r.from).ok().map(|c| c.name.clone()),
                    address: hex::encode(r.request.opening.address().to_bytes()),
                    amount: r.request.amount.map(|a| a.0),
                    memo: r.request.memo.clone(),
                    timestamp: r.posted_at,
                    paid: service.has_paid(&r.request.opening),
                    contested: contacts
                        .received_request(r.id())
                        .is_some_and(|record| record.contested),
                })
            })
            .collect::<Result<Vec<_>, JsValue>>()?;
        to_js(&views)
    }

    /// The requests this wallet sent contacts, oldest first, each with how
    /// it stands: `[{ contact, contact_name, request, hash, address, amount,
    /// memo, created, state, changed_at }]`. `state` is `"open"`, `"paid"`
    /// (a coin to its address was credited: a pending handoff does not count),
    /// `"declined"` (by the contact) or `"cancelled"` (by this wallet);
    /// `created` and `changed_at` are unix seconds (`0` without a clock).
    /// A removed contact's are no longer listed.
    pub fn sent_requests(&self) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            contact: u32,
            contact_name: Option<String>,
            request: String,
            hash: String,
            address: String,
            amount: Option<u64>,
            memo: Option<String>,
            created: u64,
            state: &'static str,
            changed_at: u64,
        }
        let service = self.service()?;
        let views = service
            .sent_requests()
            .into_iter()
            .map(|(id, sent)| {
                Ok(View {
                    contact: id,
                    contact_name: service.contact(id).ok().map(|c| c.name.clone()),
                    request: sent.request.0.encode().map_err(error)?,
                    hash: hex::encode(sent.request.0.request_hash().map_err(error)?),
                    address: hex::encode(sent.request.0.opening.address().to_bytes()),
                    amount: sent.request.0.amount.map(|a| a.0),
                    memo: sent.request.0.memo.clone(),
                    created: sent.created_at,
                    state: sent.state.as_str(),
                    changed_at: sent.changed_at,
                })
            })
            .collect::<Result<Vec<_>, JsValue>>()?;
        to_js(&views)
    }

    /// The requests contacts sent this wallet, one for each request and
    /// contact, oldest first (every open one, and the newest 100 settled),
    /// kept after the courier no longer holds them: `[{ id,
    /// contact, contact_name, hash, mailbox, amount, memo, received, state,
    /// changed_at, contested }]`, `id` and `contested` as in `requests`,
    /// `mailbox` where a payment of it goes, which names that payment.
    /// `state` is `"open"`, `"paid"` (by this wallet),
    /// `"dismissed"` (by this wallet) or `"cancelled"` (by the contact).
    /// `received` and `changed_at` are unix seconds. `contested` stays set
    /// after the other contact's record is dropped, so a view names the
    /// contact a payment of the request answered only when it is not.
    /// `contact_name` is `null` once the contact was removed (`contact`
    /// keeps its id): its requests stay, none of them open.
    pub fn received_requests(&self) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            id: String,
            contact: u32,
            contact_name: Option<String>,
            hash: String,
            mailbox: String,
            amount: Option<u64>,
            memo: Option<String>,
            received: u64,
            state: &'static str,
            changed_at: u64,
            contested: bool,
        }
        let service = self.service()?;
        let views: Vec<View> = service
            .received_requests()
            .iter()
            .map(|r| View {
                id: r.id().to_string(),
                contact: r.from,
                contact_name: service.contact(r.from).ok().map(|c| c.name.clone()),
                hash: hex::encode(r.hash),
                mailbox: hex::encode(r.mailbox().0),
                amount: r.amount().map(|a| a.0),
                memo: r.memo().map(str::to_owned),
                received: r.received_at,
                state: r.state.as_str(),
                changed_at: r.changed_at,
                contested: r.contested,
            })
            .collect();
        to_js(&views)
    }

    /// The contact a payment to `request` (text) goes to, as the wallet
    /// decides (`payee_at`): `{ contact, name }`, or `null` for nobody. The
    /// contact whose card it is, current or earlier, else the one contact
    /// that sent a request to its mailbox, pending or not; nobody when
    /// several did, as the records kept say. What a payment to it records as
    /// its payee; name it on the payment before paying, falling back to a
    /// name the user gave the mailbox. `attribution` names this contact or
    /// nobody.
    pub fn payee(&self, request: String) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            contact: u32,
            name: String,
        }
        let service = self.service()?;
        let request = service.parse_request(&request).map_err(error)?;
        to_js(&service.payee_at(&request.opening).map(|c| View {
            contact: c.id,
            name: c.name.clone(),
        }))
    }

    /// The contact a payment to `request` (text) tells who paid, when the
    /// payer asks (`pay`'s `tell_sender`): `{ contact, name }`, or `null` when
    /// it goes anonymously. The wallet decides: the contact whose card it is,
    /// or the one contact that sent a request paying it; none when that
    /// contact has not accepted or has not confirmed this wallet's acceptance
    /// yet, or when several sent requests paying it, as the records kept say
    /// also after one was dropped from the history, since only the address's
    /// owner could recognise the payer. Name this contact when offering to
    /// tell, and offer nothing for `null`.
    pub fn attribution(&self, request: String) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            contact: u32,
            name: String,
        }
        let service = self.service()?;
        let request = service.parse_request(&request).map_err(error)?;
        to_js(&service.attribution(&request.opening).map(|c| View {
            contact: c.id,
            name: c.name.clone(),
        }))
    }

    /// Whether a payment to `request` (text) can carry this wallet's card
    /// (`pay`'s `attach_card`): not to an accepted contact, one whose
    /// acceptance is not yet confirmed included (which `attribution` does
    /// not name), not with no courier for the card to name, and not to a
    /// request that names no courier, whose coin is handed over by file,
    /// which carries no card (`pay` refuses one with `attach_card`). Offer
    /// the choice only where this is true.
    pub fn can_attach_card(&self, request: String) -> Result<bool, JsValue> {
        let service = self.service()?;
        let request = service.parse_request(&request).map_err(error)?;
        Ok(request.courier.is_some() && service.can_attach_card(&request.opening))
    }

    /// How this wallet's own `request` (text) stands, from its history
    /// (`WalletService::request_status`): `{ received, payments: [{ id,
    /// amount }], pending, status }`, `received` what confirmed payments at
    /// its address brought, `pending` what coins handed over to it pending
    /// their sigil would bring, and `status` `open`, `partly_paid` or
    /// `paid`, by confirmed payments alone. The amounts are decimal
    /// strings: what an address reused for many payments received can pass
    /// what a JavaScript number holds exactly. Front ends show this rather
    /// than sums of their own, which a restored wallet's history may not
    /// bear out.
    pub fn request_status(&self, request: String) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct Payment {
            id: u64,
            amount: String,
        }
        #[derive(Serialize)]
        struct View {
            received: String,
            payments: Vec<Payment>,
            pending: String,
            status: &'static str,
        }
        let service = self.service()?;
        let request = service.parse_request(&request).map_err(error)?;
        let status = service.request_status(&request);
        to_js(&View {
            received: status.received.0.to_string(),
            payments: status
                .payments
                .into_iter()
                .map(|(id, amount)| Payment {
                    id,
                    amount: amount.0.to_string(),
                })
                .collect(),
            pending: status.pending.0.to_string(),
            status: match status.state {
                RequestPaid::Open => "open",
                RequestPaid::PartlyPaid => "partly_paid",
                RequestPaid::Paid => "paid",
            },
        })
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
        let address = service
            .borrow_mut()
            .new_address()
            .await
            .map_err(network_error)?;
        Ok(hex::encode(address.to_bytes()))
    }

    /// Name another courier as this wallet's (`undefined` for none): the
    /// courier new requests name and `receive` pulls from.
    pub fn set_courier(&self, courier: Option<String>) -> Result<(), JsValue> {
        self.service_mut()?
            .set_courier(courier)
            .map_err(service_error)
    }

    /// Collect the mail of every issued address at these couriers too
    /// (`receive` pulls there), without changing the courier new requests
    /// and cards name. Not a courier URL: skipped. Kept for the session.
    pub fn set_collect_couriers(&self, couriers: Vec<String>) -> Result<(), JsValue> {
        self.service_mut()?.set_collect_couriers(couriers);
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
            .map_err(network_error)?;
        request.encode().map_err(error)
    }

    /// Read a payment request for `network`, checking its signature:
    /// `{ address, mailbox, courier, amount, memo, card, identity }`,
    /// `address` the blinded ID `b` a coin pays, `mailbox` where its handoff
    /// goes, `card` whether it is marked as a contact card and `identity`
    /// the signed account identity a coin paid with a note is derived under
    /// in place of `address` (`null` when the request carries none). Static,
    /// so reading one never waits for the wallet's own calls.
    pub fn parse_request(network: JsValue, request: String) -> Result<JsValue, JsValue> {
        let network = parse_network(network)?;
        network.require_identity().map_err(error)?;
        let request =
            PaymentRequest::parse(&request, network.chain, network.id()).map_err(error)?;
        #[derive(Serialize)]
        struct View {
            address: String,
            mailbox: String,
            courier: Option<String>,
            amount: Option<u64>,
            memo: Option<String>,
            card: bool,
            identity: Option<String>,
        }
        to_js(&View {
            address: hex::encode(request.opening.address().to_bytes()),
            mailbox: hex::encode(request.mailbox().0),
            courier: request.courier,
            amount: request.amount.map(|a| a.0),
            memo: request.memo,
            card: request.card,
            identity: request.identity.map(hex::encode),
        })
    }

    /// `request`, one of this wallet's own, asking `amount` (`undefined`:
    /// any amount) with `memo` instead, the rest kept: the same address and
    /// courier, signed again under a fresh nonce.
    pub fn with_terms(
        &self,
        request: String,
        amount: Option<u64>,
        memo: Option<String>,
    ) -> Result<String, JsValue> {
        let service = self.service()?;
        let mut request = service.parse_request(&request).map_err(error)?;
        request.amount = amount.map(Value);
        request.memo = memo;
        service
            .resign(&request)
            .map_err(error)?
            .encode()
            .map_err(error)
    }

    /// `request`, one of this wallet's own, naming `courier` instead
    /// (`undefined` for none), the rest kept: the same address, so a payment
    /// to either is this wallet's, and every other term, a card's mark
    /// included, so a card stays a card. Signed again under a fresh nonce.
    pub fn with_courier(
        &self,
        request: String,
        courier: Option<String>,
    ) -> Result<String, JsValue> {
        let service = self.service()?;
        let mut request = service.parse_request(&request).map_err(error)?;
        request.courier = courier;
        service
            .resign(&request)
            .map_err(error)?
            .encode()
            .map_err(error)
    }

    /// The app data (UTF-8 JSON) the web app keeps with the wallet in its
    /// keyfile and backup; empty if none.
    pub fn app_data(&self) -> Result<String, JsValue> {
        String::from_utf8(self.service()?.app_data().to_vec()).map_err(error)
    }

    /// Replace the app data with `data` (at most 64 KiB) and save it, which
    /// makes a backup due.
    pub async fn set_app_data(&self, data: String) -> Result<(), JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        service
            .borrow_mut()
            .set_app_data(data.into_bytes())
            .await
            .map_err(service_error)
    }

    /// A signed request for any amount on the already-issued address at
    /// `index`, naming this wallet's courier. It is not marked as a contact
    /// card.
    pub fn contact_card(&self, index: u32) -> Result<String, JsValue> {
        let card = self
            .service()?
            .request_at(index, None, None)
            .map_err(error)?;
        card.encode().map_err(error)
    }

    /// The public card (`tscsv1…`): a request for any amount that people who
    /// have not met this wallet can introduce themselves to. Issued on the
    /// first call.
    pub async fn public_card(&self) -> Result<String, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let card = service
            .borrow_mut()
            .public_card()
            .await
            .map_err(network_error)?;
        card.encode().map_err(error)
    }

    /// Move the public card to a fresh address, for instance after spam, and
    /// return it. Cards shared before go stale and take no introductions.
    pub async fn rotate_public_card(&self) -> Result<String, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let card = service
            .borrow_mut()
            .rotate_public_card()
            .await
            .map_err(network_error)?;
        card.encode().map_err(error)
    }

    /// Add the owner of the public card `card` as contact `name`: issues a
    /// card for them and sends nothing; they can be paid at once. Returns the
    /// contact's id. The contact is `pending` until they accept, which they
    /// do after being asked for a payment (`send_contact_request`).
    pub async fn add_contact(&self, name: String, card: String) -> Result<u32, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let card = service.borrow().parse_request(&card).map_err(error)?;
        let id = service
            .borrow_mut()
            .add_contact(name, &card)
            .await
            .map_err(service_error)?;
        Ok(id)
    }

    /// The contacts, oldest first: `[{ id, name, card, pending, courier,
    /// applied_at, sent_at, requests: [{ request, hash, amount, memo }] }]`.
    /// `card` is the contact's current card, the `to` to `pay` it with;
    /// `pending` while it has not accepted (a request to it goes in an
    /// introduction, and cannot be cancelled); `courier` the one this wallet's cards
    /// for it name if not the wallet's own; `card_courier` the one its card
    /// names (`null`: it takes payments directly only and no messages);
    /// `applied_at` and `sent_at` the times (unix seconds) of the last update from it and to it;
    /// `requests` those sent to it.
    pub fn contacts(&self) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct RequestView {
            request: String,
            hash: String,
            amount: Option<u64>,
            memo: Option<String>,
        }
        #[derive(Serialize)]
        struct View {
            id: u32,
            name: String,
            card: String,
            pending: bool,
            courier: Option<String>,
            card_courier: Option<String>,
            applied_at: u64,
            sent_at: u64,
            requests: Vec<RequestView>,
        }
        let service = self.service()?;
        let views = service
            .contacts()
            .iter()
            .map(|c| {
                Ok(View {
                    id: c.id,
                    name: c.name.clone(),
                    card: c.card.0.encode().map_err(error)?,
                    pending: c.pending,
                    courier: c.courier.clone(),
                    card_courier: c.card.0.courier.clone(),
                    applied_at: c.applied_at,
                    sent_at: c.sent_at,
                    requests: c
                        .requests
                        .iter()
                        .map(|sent| {
                            Ok(RequestView {
                                request: sent.request.0.encode().map_err(error)?,
                                hash: hex::encode(sent.request.0.request_hash().map_err(error)?),
                                amount: sent.request.0.amount.map(|a| a.0),
                                memo: sent.request.0.memo.clone(),
                            })
                        })
                        .collect::<Result<_, JsValue>>()?,
                })
            })
            .collect::<Result<Vec<_>, JsValue>>()?;
        to_js(&views)
    }

    /// Change what the wallet calls contact `id`.
    pub async fn rename_contact(&self, id: u32, name: String) -> Result<(), JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        service
            .borrow_mut()
            .rename_contact(id, name)
            .await
            .map_err(network_error)
    }

    /// Remove contact `id`. The open requests sent to them are cancelled
    /// first, which tells them; if one cannot be cancelled this fails and the
    /// contact stays, to try again. A contact that is pending or names no
    /// courier cannot be told: those requests are forgotten, and may still
    /// be paid. They are not told of the removal, and a payment to an
    /// address they were given still arrives, without their name. Their
    /// requests leave `requests` and stay in `received_requests`, without a
    /// contact name (the open ones dismissed); those sent to them leave
    /// `sent_requests`.
    pub async fn remove_contact(&self, id: u32) -> Result<(), JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        service
            .borrow_mut()
            .remove_contact(id)
            .await
            .map(|_| ())
            .map_err(network_error)
    }

    /// Whether payments to payees that are no contact carry a card of this
    /// wallet's for the payee (off by default), which the payee can add this
    /// wallet as a contact from: see `payer_card` of a received transfer.
    pub fn share_card(&self) -> Result<bool, JsValue> {
        Ok(self.service()?.share_card())
    }

    /// Turn sharing a card with payments to non-contacts on or off.
    pub async fn set_share_card(&self, on: bool) -> Result<(), JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        service
            .borrow_mut()
            .set_share_card(on)
            .await
            .map_err(service_error)
    }

    /// The introductions waiting for a decision, oldest first, as the last
    /// `receive` found them: `[{ card, mailbox, timestamp, requests: [{
    /// request, hash, mailbox, amount, memo, timestamp, paid, settled,
    /// payments }] }]`,
    /// `mailbox` the card's mailbox `H_addr(Q, b)` in hex, which names the
    /// introduction to `accept_introduction` and `dismiss_introduction` (a
    /// request's `mailbox`: the one it pays, and `paid` whether this wallet
    /// paid that very request there, not only its mailbox, and `settled`
    /// whether it is paid with every payment made to that request confirmed,
    /// the check `dismiss_settled_introduction` makes of each, and `payments`
    /// the ids of the history's payments made to that very request
    /// (`payments_to_request`), not every payment to its mailbox); `requests` those the
    /// card's holder asked to be paid, which become requests from the contact
    /// on acceptance.
    pub fn introductions(&self) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct RequestView {
            request: String,
            hash: String,
            mailbox: String,
            amount: Option<u64>,
            memo: Option<String>,
            timestamp: u64,
            paid: bool,
            settled: bool,
            payments: Vec<u64>,
        }
        #[derive(Serialize)]
        struct View {
            card: String,
            mailbox: String,
            timestamp: u64,
            requests: Vec<RequestView>,
        }
        let service = self.service()?;
        let views = service
            .introductions()
            .iter()
            .map(|i| {
                Ok(View {
                    card: i.card.encode().map_err(error)?,
                    mailbox: hex::encode(i.card.mailbox().0),
                    timestamp: i.posted_at,
                    requests: i
                        .requests
                        .iter()
                        .map(|r| {
                            Ok(RequestView {
                                request: r.request.encode().map_err(error)?,
                                hash: hex::encode(r.request.request_hash().map_err(error)?),
                                mailbox: hex::encode(r.request.opening.mailbox().0),
                                amount: r.request.amount.map(|a| a.0),
                                memo: r.request.memo.clone(),
                                timestamp: r.posted_at,
                                paid: service.paid_introduced(r),
                                settled: service.settled_introduced(r),
                                payments: service.payments_to_request(&r.request),
                            })
                        })
                        .collect::<Result<_, JsValue>>()?,
                })
            })
            .collect::<Result<Vec<_>, JsValue>>()?;
        to_js(&views)
    }

    /// The requests introductions carried that this wallet paid, kept once
    /// each introduction was dismissed as settled
    /// (`dismiss_settled_introduction`), oldest first (the newest 100):
    /// `[{ card, hash, mailbox, amount, memo, timestamp, paid_at, payments }]`,
    /// `card` the introducer's card mailbox (hex, as `introductions` names
    /// the introduction), `hash` the request hash, `mailbox` the one it paid,
    /// `timestamp` when the courier first took it and `paid_at` when it was
    /// paid (unix seconds, `0` without a clock), `payments` the ids of the
    /// history's payments made to that very request (`payments_to_request`),
    /// which paid it.
    pub fn paid_introduced_requests(&self) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            card: String,
            hash: String,
            mailbox: String,
            amount: Option<u64>,
            memo: Option<String>,
            timestamp: u64,
            paid_at: u64,
            payments: Vec<u64>,
        }
        let service = self.service()?;
        let views = service
            .wallet()
            .contacts()
            .paid_introduced()
            .iter()
            .map(|r| {
                let request = &r.request.0;
                Ok(View {
                    card: hex::encode(r.card.0),
                    hash: hex::encode(request.request_hash().map_err(error)?),
                    mailbox: hex::encode(request.opening.mailbox().0),
                    amount: request.amount.map(|a| a.0),
                    memo: request.memo.clone(),
                    timestamp: r.posted_at,
                    paid_at: r.paid_at,
                    payments: service.payments_to_request(request),
                })
            })
            .collect::<Result<Vec<_>, JsValue>>()?;
        to_js(&views)
    }

    /// Accept the introduction from the card with mailbox `mailbox` as
    /// contact `name`; they are sent a card of their own, and the requests it
    /// carried are listed by `requests` as the contact's. All of it is saved
    /// before the card is sent; one the courier refuses is sent by a later
    /// `receive`. Returns the contact's id.
    pub async fn accept_introduction(&self, mailbox: String, name: String) -> Result<u32, JsValue> {
        let mailbox = glass_core::resource::id::MailboxId(parse_hash32(&mailbox)?);
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let id = service
            .borrow_mut()
            .accept_introduction(mailbox, name)
            .await
            .map_err(service_error)?;
        Ok(id)
    }

    /// Dismiss the introduction from the card with mailbox `mailbox`, with
    /// every request it carried, if it carries exactly the requests `hashes`
    /// (hex, as `introductions` lists them: those shown to the user; none for
    /// an introduction with no request), checked in the same turn that
    /// deletes its entries. Whether it was dismissed: false deletes nothing,
    /// since a request arrived that the user was not shown.
    pub async fn dismiss_introduction(
        &self,
        mailbox: String,
        hashes: Vec<String>,
    ) -> Result<bool, JsValue> {
        let mailbox = glass_core::resource::id::MailboxId(parse_hash32(&mailbox)?);
        let hashes = hashes
            .iter()
            .map(|hash| parse_hash32(hash))
            .collect::<Result<Vec<_>, _>>()?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        service
            .borrow_mut()
            .dismiss_introduction(mailbox, &hashes)
            .await
            .map_err(network_error)
    }

    /// Dismiss the introduction from the card with mailbox `mailbox` if it
    /// has nothing left to decide: it carries exactly the requests `hashes`
    /// (hex, as `introductions` lists them), each paid by this wallet and its
    /// payments confirmed, checked in the same turn that deletes its entries.
    /// Whether it was dismissed.
    pub async fn dismiss_settled_introduction(
        &self,
        mailbox: String,
        hashes: Vec<String>,
    ) -> Result<bool, JsValue> {
        let mailbox = glass_core::resource::id::MailboxId(parse_hash32(&mailbox)?);
        let hashes = hashes
            .iter()
            .map(|hash| parse_hash32(hash))
            .collect::<Result<Vec<_>, _>>()?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        service
            .borrow_mut()
            .dismiss_settled_introduction(mailbox, &hashes)
            .await
            .map_err(network_error)
    }

    /// Ask contact `id` to pay `amount` (`undefined`: any amount) with an
    /// optional memo: a signed request on a fresh address, sent
    /// authenticated (to a `pending` contact, in an introduction to its public
    /// card). Returns `{ request, hash }`; `hash` names it to
    /// `cancel_contact_request`.
    pub async fn send_contact_request(
        &self,
        id: u32,
        amount: Option<u64>,
        memo: Option<String>,
    ) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let request = service
            .borrow_mut()
            .send_contact_request(id, amount.map(Value), memo)
            .await
            .map_err(service_error)?;
        #[derive(Serialize)]
        struct View {
            request: String,
            hash: String,
        }
        to_js(&View {
            request: request.encode().map_err(error)?,
            hash: hex::encode(request.request_hash().map_err(error)?),
        })
    }

    /// Take back the request with `hash` (hex) sent to contact `id`; refused
    /// while the contact is `pending`.
    pub async fn cancel_contact_request(&self, id: u32, hash: String) -> Result<(), JsValue> {
        let hash = parse_hash32(&hash)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        service
            .borrow_mut()
            .cancel_contact_request(id, hash)
            .await
            .map_err(service_error)
    }

    /// Dismiss the request with `hash` (hex): it is deleted from the courier
    /// and ignored if posted again, and the contact that sent it is sent a
    /// decline, which a later `receive` retries if it cannot be sent now.
    /// Paying a request does the rest, without the decline.
    pub async fn dismiss_request(&self, hash: String) -> Result<(), JsValue> {
        let hash = parse_hash32(&hash)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        service
            .borrow_mut()
            .dismiss_request(hash)
            .await
            .map_err(network_error)
    }

    /// Name `courier` (`undefined` for none) in this wallet's cards for
    /// contact `id`, or for every contact when `id` is `undefined`, which also
    /// sets the wallet's own courier. Each contact is told in a contact
    /// update; one still pending is told when it accepts. An update that
    /// cannot be sent yet is no error: a later pull sends it.
    pub async fn set_contacts_courier(
        &self,
        id: Option<u32>,
        courier: Option<String>,
    ) -> Result<(), JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        service
            .borrow_mut()
            .set_contacts_courier(id, courier)
            .await
            .map_err(service_error)
    }

    /// The courier this wallet's cards name for every contact, where the
    /// mailboxes kept for contacts are collected; `undefined` if none was
    /// set. A restored wallet collects there as well as at the courier it
    /// is given.
    pub fn contacts_courier(&self) -> Result<Option<String>, JsValue> {
        Ok(self.service()?.contacts_courier().map(str::to_string))
    }

    /// Give contact `id` a fresh card, for instance after a key leak.
    pub async fn new_contact_card(&self, id: u32) -> Result<(), JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        service
            .borrow_mut()
            .new_contact_card(id)
            .await
            .map_err(service_error)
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
            .map_err(network_error)?;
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
    /// `{ to, amount?, courier?, download?, manual?, disclosure, intent,
    /// require_unpaid? }`. The signed request supplies the default courier
    /// and may supply the amount. `download: true` hands back sealed bytes.
    /// `manual: true` leaves the handoff for a later share. `disclosure` is
    /// what the payer reviewed (`Recipient::expect`), required: `{ tell,
    /// attach }`, `tell` the contact told who paid (the one `attribution`
    /// named, with Tell on; the handoff is then authenticated under this
    /// wallet's card for them) or `null` for an anonymous payment, `attach`
    /// whether it carries a card of this wallet's; one the wallet can no
    /// longer carry out refuses the whole payment, unmade, with
    /// `disclosureChanged` (and `disclosureIndex`). `intent`, required, is
    /// the caller's name for what was reviewed, the same for every attempt
    /// of it (a retry, a queued send): kept with its payment, so a call
    /// naming one already paid fails with `paidIntents` and `paymentIdsPaid`
    /// and pays none of its recipients. `require_unpaid: true` refuses, with
    /// `requestAlreadySettled`, a request the wallet recorded as paid or
    /// dismissed, or named twice. `listed`, for a request paid from where it
    /// was listed, names that listing: `{ received: { contact, hash } }`
    /// (a contact's request record) or `{ introduced: { card, hash } }`
    /// (an introduction's, `card` its mailbox); the payment is refused the
    /// same way unless that listing still holds the request open (a
    /// contact's cancellation, or an introduction dismissed, since).
    /// A card goes only with a courier handoff: `attach` with `manual` or
    /// `download`, or to a request naming no courier, refuses the payment
    /// (`CardNeedsCourier`). Asks the ledger for up to `timeout_ms` (0:
    /// publish and return; the timer's `ratchet` and `deliver` finish the
    /// payments). Returns `{ ids, nullifier, balance, landed, deliveries: [{
    /// id, delivered?, proof?, error? }] }`. A failure carries the wallet's
    /// `paymentOutcome` (`made`, `not-made` or `unknown`), as do `give`'s
    /// and `withdraw`'s.
    pub async fn pay(&self, recipients: JsValue, timeout_ms: u32) -> Result<JsValue, JsValue> {
        #[derive(serde::Deserialize)]
        struct RecipientInput {
            to: String,
            amount: Option<u64>,
            courier: Option<String>,
            #[serde(default)]
            download: bool,
            #[serde(default)]
            manual: bool,
            /// What the payer reviewed it to disclose, which decides.
            disclosure: DisclosureInput,
            /// The caller's name for what was reviewed.
            intent: String,
            #[serde(default)]
            require_unpaid: bool,
            /// Where it was listed as open, which must still hold it.
            #[serde(default)]
            listed: Option<ListedInput>,
        }
        #[derive(serde::Deserialize)]
        struct DisclosureInput {
            tell: Option<u32>,
            attach: bool,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum ListedInput {
            /// A contact's request: `{ contact, hash }` of its record.
            Received { contact: u32, hash: String },
            /// One an introduction carried: `{ card, hash }`, `card` the
            /// introduction's mailbox.
            Introduced { card: String, hash: String },
        }
        let listed_of = |listed: Option<ListedInput>| -> Result<Option<Listed>, JsValue> {
            Ok(match listed {
                None => None,
                Some(ListedInput::Received { contact, hash }) => {
                    Some(Listed::Received(glass_wallet::contacts::RequestId {
                        hash: parse_hash32(&hash)?,
                        from: contact,
                    }))
                }
                Some(ListedInput::Introduced { card, hash }) => Some(Listed::Introduced {
                    card: glass_core::resource::id::MailboxId(parse_hash32(&card)?),
                    hash: parse_hash32(&hash)?,
                }),
            })
        };
        let inputs: Vec<RecipientInput> =
            serde_wasm_bindgen::from_value(recipients).map_err(refused)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let inputs = inputs
            .into_iter()
            .map(|mut input| Ok((listed_of(input.listed.take())?, input)))
            .collect::<Result<Vec<_>, JsValue>>()
            // A listing that does not read is refused before the wallet is
            // asked: nothing was made.
            .map_err(|e| with_outcome(e, PaymentOutcome::NotMade))?;
        let recipients = inputs
            .into_iter()
            .map(|(listed, input)| {
                Ok(Recipient {
                    to: service.borrow().parse_request(&input.to)?,
                    amount: input.amount.map(Value),
                    destination: match (input.manual, input.download, input.courier) {
                        (true, _, _) => Some(Destination::Manual),
                        (false, true, _) => Some(Destination::FileDownload),
                        (false, false, Some(courier)) => Some(Destination::Courier(courier)),
                        (false, false, None) => None,
                    },
                    tell_sender: input.disclosure.tell.is_some(),
                    intent: Some(input.intent),
                    attach_card: Some(input.disclosure.attach),
                    expect: Some(Disclosure {
                        tell: input.disclosure.tell,
                        attach_card: input.disclosure.attach,
                    }),
                    require_unpaid: input.require_unpaid,
                    listed,
                    note: None,
                })
            })
            .collect::<Result<Vec<_>, glass_wallet::service::Error>>()
            .map_err(refused)?;
        let paid = service
            .borrow_mut()
            .pay(
                recipients,
                std::time::Duration::from_millis(timeout_ms.into()),
                |d| sleep(d.as_millis().try_into().unwrap_or(u32::MAX)),
            )
            .await
            .map_err(payment_error)?;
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
        .map_err(|e| with_outcome(e, PaymentOutcome::Made))
    }

    /// A new gift secret: 32 hex digits naming a throwaway account, which
    /// whoever holds them can sweep. Static. Pay it with `give`; keep it
    /// first, since a payment made but not confirmed belongs to its account.
    pub fn gift_secret() -> String {
        Gift::new_secret()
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
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        // Under the turn: another call may hold the service mutably across
        // an await, and borrowing before the lock would panic instead of
        // queueing behind it.
        let gift = Gift::from_secret(service.borrow().network(), &secret).map_err(refused)?;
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
            .map_err(payment_error)?;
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
        .map_err(|e| with_outcome(e, PaymentOutcome::Made))
    }

    /// The address of the gift account `secret` names on `network` (hex):
    /// the account binds the network's genesis root, so one secret has a
    /// different address on each network. Static.
    pub fn gift_address(network: JsValue, secret: String) -> Result<String, JsValue> {
        let gift = Gift::from_secret(&parse_network(network)?, &secret).map_err(error)?;
        Ok(hex::encode(gift.address.to_bytes()))
    }

    /// Where the gift `secret` names stands, as `{ status, amount }` with
    /// `status` `"claimed"`, `"ready"` (with the `amount` its coin proof
    /// states) or `"not_ready"`. Static: no account is made, nothing is stored.
    pub async fn gift_status(network: JsValue, secret: String) -> Result<JsValue, JsValue> {
        let network = parse_network(network)?;
        let gift = Gift::from_secret(&network, &secret).map_err(error)?;
        let prover = prover(&network)?;
        let status = WalletService::gift_status_with_prover(
            &network,
            TimeoutTransport::shared(),
            &gift,
            prover,
        )
        .await
        .map_err(network_error)?;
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

    /// Finish the sweep of the gift account `secret` names, once it is signed
    /// (`prepare_gift_sweep`, then `GlassGiftSweep.sign`, which fixes the
    /// wallet it pays): publish it and deliver its proof, as `pay` waits for
    /// `timeout_ms`; the receiving wallet then pulls with `receive`. It
    /// never signs. A sweep that holds no signature, or whose signature the
    /// publisher refuses as stale (it is proven dead and dropped), fails
    /// with `giftCode` `"SweepUnsigned"`: prepare and sign it again, so its
    /// destination is checked before every signature. Static: the gift
    /// account has a keyfile of its own, kept in
    /// the storage in use through delivery and destination credit, so a sweep cut
    /// short is finished by calling this again. Returns `{ delivered, coin }`, where
    /// `coin` is the sweep payment's identifier (hex). Even after delivery the
    /// keyfile stays until the caller verifies credit in the destination
    /// wallet and calls `clear_gift`. Refused when
    /// the gift holds no coin (`NothingToSweep`) or was received already
    /// (`AlreadySwept`, "this gift was already received"), which also clears
    /// its keyfile. Those two errors carry `giftCode` (`"NothingToSweep"` or
    /// `"AlreadySwept"`); callers must not classify errors by message text.
    pub fn sweep_gift(network: JsValue, secret: String, timeout_ms: u32) -> js_sys::Promise {
        // The storage is taken as the call is made, as in `create`.
        let stored = stored_gift(network, &secret);
        wasm_bindgen_futures::future_to_promise(async move {
            let (network, gift, storage) = stored?;
            let prover = prover(&network)?;
            let mut account = WalletService::open_gift_with_prover(
                network,
                TimeoutTransport::shared(),
                Box::new(storage.clone()),
                &gift,
                prover,
            )
            .await
            .map_err(network_error)?;
            let swept = account
                .resume_sweep(std::time::Duration::from_millis(timeout_ms.into()), |d| {
                    sleep(d.as_millis().try_into().unwrap_or(u32::MAX))
                })
                .await;
            if let Err(
                glass_wallet::service::Error::NothingToSweep
                | glass_wallet::service::Error::AlreadySwept,
            ) = &swept
            {
                let _ = storage.clear();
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
        })
    }

    /// Fetch the gift and signing evidence before locking the receiving
    /// wallet. A signed or settled sweep returns no preparation and can
    /// resume delivery with `sweep_gift`.
    pub fn prepare_gift_sweep(network: JsValue, secret: String) -> js_sys::Promise {
        // The storage is taken as the call is made, as in `create`.
        let stored = stored_gift(network, &secret);
        wasm_bindgen_futures::future_to_promise(async move {
            let (network, gift, storage) = stored?;
            let prover = prover(&network)?;
            let chain = network.chain;
            let network_id = network.id();
            let account = WalletService::open_gift_with_prover(
                network,
                TimeoutTransport::shared(),
                Box::new(storage.clone()),
                &gift,
                prover,
            )
            .await
            .map_err(network_error)?;
            let prepared = account.prepare_gift_sweep().await;
            if matches!(
                &prepared,
                Err(glass_wallet::service::Error::NothingToSweep
                    | glass_wallet::service::Error::AlreadySwept)
            ) {
                let _ = storage.clear();
            }
            let sweep = prepared
                .map_err(gift_error)?
                .map(|prepared| GlassGiftSweep {
                    prepared: Some(prepared),
                    chain,
                    network: network_id,
                });
            Ok(sweep.into())
        })
    }

    /// Remove the gift account's saved keyfile after verifying the sweep coin
    /// was credited in the destination wallet. Until then, retain it so a
    /// reload can resume delivery and receipt of that exact coin. Throws
    /// when the storage cannot remove it; with no storage in use at all
    /// there is nothing to remove.
    pub fn clear_gift(network: JsValue, secret: String) -> Result<(), JsValue> {
        let gift = Gift::from_secret(&parse_network(network)?, &secret).map_err(error)?;
        // Without a storage there is no keyfile to remove. One whose
        // removeItem fails has kept it: that is the caller's to know.
        match GiftStorage::new(&gift) {
            Ok(storage) => storage.clear().map_err(error),
            Err(_) => Ok(()),
        }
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
            .map_err(network_error)?;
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
    /// sigil has not landed; with `replaced: true` when a sigil that could
    /// no longer land was proven dead here and the state signed again and
    /// submitted, the new sigil then being the one pending.
    pub async fn ratchet(&self, observe_only: Option<bool>) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let mut wallet = service.borrow_mut();
        let outcome = if observe_only.unwrap_or(false) {
            wallet.ratchet_once().await
        } else {
            wallet.ratchet().await
        }
        .map_err(service_error)?;
        #[derive(Serialize)]
        struct View {
            landed: bool,
            ratcheted: Option<RatchetedView>,
            blocks_until_stale: Option<u64>,
            replaced: bool,
        }
        to_js(&match outcome {
            RatchetOutcome::Landed(ratcheted) => View {
                landed: true,
                ratcheted: Some((&ratcheted).into()),
                blocks_until_stale: None,
                replaced: false,
            },
            RatchetOutcome::NotLanded { blocks_until_stale } => View {
                landed: false,
                ratcheted: None,
                blocks_until_stale: Some(blocks_until_stale),
                replaced: false,
            },
            RatchetOutcome::Replaced { .. } => View {
                landed: false,
                ratcheted: None,
                blocks_until_stale: None,
                replaced: true,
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
            .map_err(network_error)?;
        to_js(&LedgerStateView::from(advance))
    }

    /// Refresh settled DA links and complete pending incoming coins.
    pub async fn refresh_publications(&self) -> Result<(), JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        service
            .borrow_mut()
            .refresh_publications()
            .await
            .map_err(network_error)
    }

    /// Prepare a sent payment's recipient-sealed handoff, without marking it
    /// delivered. The app does this ahead of the user's share gesture, once
    /// the payment is ratcheted: a pending coin has no file to prepare.
    pub async fn prepare_handoff(&self, payment: u64) -> Result<String, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let handoff = service.borrow().detached_handoff_for(payment);
        Ok(handoff.map_err(error)?.to_string())
    }

    /// Acknowledge that the app shared the settled payment's prepared file.
    pub async fn mark_handoff_shared(&self, payment: u64) -> Result<(), JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let result = service.borrow_mut().record_detached_share(payment).await;
        result.map_err(network_error)
    }

    /// Maximum file size of a supported detached handoff in bytes.
    pub fn max_handoff_file_bytes() -> usize {
        glass_wallet::message::DetachedHandoff::MAX_TEXT_BYTES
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
        to_js(&DeliveredView::new(
            payment,
            Ok(delivered.map_err(network_error)?),
        ))
    }

    /// What the network's bridge pays: `{ min_value, max_value?, scripts,
    /// fees, depth, opens?, closes?, gate?, post_code? }`. `opens` and
    /// `closes` are the first and last days (`YYYY-MM-DD`, UTC) it takes new
    /// withdrawals on, when it names them; `withdraw` refuses outside them. `fees` maps a script type name in
    /// `scripts` to the sats a payout to that type pays when one input
    /// covers it and it has no change (a payout needing more inputs pays
    /// more): an empty object when the bridge does not say.
    /// [`Self::l1_address_type`] names an address's type. `gate` is its post
    /// gate, `{ issuer, epoch, key, tokens, require, signin? }`, when a new
    /// withdrawal needs a token, `signin` (`{ issuer, post }`) when the
    /// tokens need a sign-in (`withdrawal_sign_in_url`); `post_code` is then the word this wallet's
    /// post on X must carry.
    ///
    /// With `payment`, a withdrawal's history id, it is `{ gate?, post_code?
    /// }` of the bridge that withdrawal was made for instead (its `bridge`
    /// in `withdrawals`), whose gate is the one a replacement token for its
    /// claim comes from. That status is read as finishing a spent coin needs
    /// it (`WalletService::withdrawal_bridge_gate`): a bridge that names no
    /// usable Lightning payout service, or a policy that does not parse,
    /// still gives its gate, but one that no longer names the key kept with
    /// the withdrawal is refused.
    pub async fn bridge_status(&self, payment: Option<u64>) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct Policy {
            min_value: u64,
            max_value: Option<u64>,
            scripts: Vec<&'static str>,
            fees: std::collections::BTreeMap<&'static str, u64>,
            depth: u32,
            /// The withdrawal window's first and last days (`YYYY-MM-DD`,
            /// UTC), when the bridge names them.
            opens: Option<String>,
            closes: Option<String>,
        }
        #[derive(Serialize)]
        struct View {
            #[serde(flatten)]
            policy: Option<Policy>,
            gate: Option<withdrawal_tokens::Gate>,
            post_code: Option<String>,
        }
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let service = service.borrow();
        let (policy, gate) = match payment {
            Some(payment) => (
                None,
                service
                    .withdrawal_bridge_gate(payment)
                    .await
                    .map_err(service_error)?,
            ),
            None => {
                let status = service.bridge_status().await.map_err(service_error)?;
                let policy = Policy {
                    min_value: status.policy.min_value.0,
                    max_value: status.policy.max_value.map(|max| max.0),
                    scripts: status
                        .policy
                        .scripts
                        .iter()
                        .map(|s| ScriptType::name(*s))
                        .collect(),
                    fees: status
                        .fees
                        .iter()
                        .map(|(kind, fee)| (kind.name(), *fee))
                        .collect(),
                    depth: status.depth,
                    opens: status.window.opens(),
                    closes: status.window.closes(),
                };
                (Some(policy), status.gate)
            }
        };
        to_js(&View {
            policy,
            post_code: gate.as_ref().map(|gate| service.withdrawal_post_code(gate)),
            gate,
        })
    }

    /// Whether `body`, a bridge's `/status` answer, is one every new
    /// withdrawal accepts: the same reading `bridge_status` without a
    /// `payment` makes of it, which refuses a status without the bridge's
    /// key, or without a Lightning payout service URL that is a service base
    /// URL, or whose policy does not parse, or one longer than the wallet
    /// reads (64 KiB, `glass_wallet::bridge::MAX_RESPONSE_BYTES`). Withdraw
    /// offers both routes or neither, so the browser offers Withdraw only
    /// for a status this accepts. Static.
    pub fn usable_bridge_status(body: String) -> bool {
        glass_wallet::bridge::parse_status(body.as_bytes()).is_ok()
    }

    /// Whether a Lightning service's standing request is signed for this
    /// network, names its courier and binds a payment of any amount to its
    /// payout instructions. Static, so this needs no wallet or storage.
    pub fn usable_lightning_request(network: JsValue, request: String) -> bool {
        parse_network(network).is_ok_and(|network| {
            network
                .courier
                .as_deref()
                .is_some_and(|courier| network.parse_lightning_request(&request, courier).is_ok())
        })
    }

    /// Where the wallet's owner signs in with `provider` (`x` or `github`)
    /// for the pass the tokens of `gate` (as `bridge_status` gave it) need.
    /// The service returns to the wallet app with
    /// `#withdraw=<outcome>&provider=…`, `pass` with the pass as `pass=`,
    /// good for ten minutes, for `withdrawal_tokens`. Undefined at a gate
    /// without sign-in.
    pub fn withdrawal_sign_in_url(
        &self,
        gate: JsValue,
        provider: String,
    ) -> Result<Option<String>, JsValue> {
        let gate: withdrawal_tokens::Gate = serde_wasm_bindgen::from_value(gate).map_err(error)?;
        let provider = provider.parse().map_err(error)?;
        Ok(self.service()?.withdrawal_sign_in_url(&gate, provider))
    }

    /// Claim the post on X at `post` for the withdrawal tokens of `gate`
    /// (as `bridge_status` gave it): an array of tokens in hex, each good
    /// for one `withdraw`. The same post always gives the same tokens, spent
    /// ones included. With `payment`, the post is claimed at the bridge that
    /// withdrawal was made for, under that bridge's gate (`bridge_status`
    /// with the same `payment`), for a claim of it refused for its token.
    /// `pass` is the sign-in pass where the gate has a `signin`; `post` may
    /// then be undefined for a GitHub account, or where `signin.post` is
    /// false. A refusal of the account or the pass carries the bridge's word
    /// as `accountRefusal`: `pass_required`, `pass_malformed`,
    /// `pass_expired`, `pass_invalid`, `author_mismatch`, `account_held` or
    /// `account_rejected`.
    pub async fn withdrawal_tokens(
        &self,
        gate: JsValue,
        post: Option<String>,
        payment: Option<u64>,
        pass: Option<String>,
    ) -> Result<JsValue, JsValue> {
        let gate: withdrawal_tokens::Gate = serde_wasm_bindgen::from_value(gate).map_err(error)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let service = service.borrow();
        let claim = withdrawal_tokens::TokenClaim {
            post: post.as_deref(),
            pass: pass.as_deref(),
        };
        let tokens = match payment {
            Some(payment) => service.withdrawal_tokens_for(payment, &gate, claim).await,
            None => service.withdrawal_tokens(&gate, claim).await,
        }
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

    /// The script type name of the Bitcoin address `to` (`p2wpkh`, `p2tr`,
    /// ...), as `bridge_status` spells it in `scripts` and `fees`; undefined
    /// for anything [`Self::is_l1_address`] refuses or that is not a
    /// standard type.
    pub fn l1_address_type(&self, to: String) -> Result<Option<String>, JsValue> {
        let network = l1_network(self.service()?.network().chain);
        Ok(script_of_address(to.trim(), network)
            .ok()
            .and_then(|script| ScriptType::of(&script))
            .map(|kind| kind.name().to_owned()))
    }

    /// Whether this wallet has already withdrawn to the Bitcoin address
    /// `to`, from its own record: `withdraw` refuses such an address unless
    /// told to reuse it, so the app warns before an amount is entered. False for
    /// anything that is not an address of this network's L1 chain.
    pub fn withdrawal_address_used(&self, to: String) -> Result<bool, JsValue> {
        let service = self.service()?;
        let network = l1_network(service.network().chain);
        Ok(script_of_address(to.trim(), network)
            .is_ok_and(|script| service.wallet().withdrawn_to(&script).is_some()))
    }

    /// Inspect a signed BOLT11 invoice with two minutes of lifetime left
    /// before showing the confirmation: `{ invoice, payment_hash,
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
        // Longer, and its instructions would not fit in the note
        // `pay_lightning` sends: refused before the pad opens, as there.
        if invoice.trim().len() > glass_wallet::lightning::MAX_INVOICE_CHARS {
            return Err(error(format!(
                "a Lightning invoice paid through the payout service is at most {} characters",
                glass_wallet::lightning::MAX_INVOICE_CHARS
            )));
        }
        let now = (js_sys::Date::now() / 1000.0) as u64;
        let info = parse_lightning_invoice(&invoice, network, now).map_err(error)?;
        // The Lightning payout service pays within seconds of the payment,
        // so two minutes left is enough.
        if info.expires_at.saturating_sub(now) < MIN_INVOICE_LIFETIME_SECS {
            return Err(error(
                "the Lightning invoice expires too soon; use one valid for a few more minutes",
            ));
        }
        to_js(&View {
            invoice: info.invoice,
            payment_hash: hex::encode(info.payment_hash),
            expires_at: info.expires_at,
            amount_msat: info.amount_msat,
            description_hash: info.description_hash.map(hex::encode),
        })
    }

    /// Withdraw `amount` to `to`, a Bitcoin address of this network's L1
    /// chain, with `token` (hex) at a bridge with a post gate. Lightning is
    /// paid through the Lightning payout service instead (`pay_lightning`). Asks the ledger for up to `timeout_ms`.
    /// Returns `{ id, key, balance, claimed, claim_error?, landed }`: with
    /// `claimed` false the coin is spent and the claim still to be made,
    /// which `withdrawals` does. A Bitcoin address this wallet has already
    /// withdrawn to is refused before anything is spent, with `scriptReused`
    /// set on the error: payouts are public on L1 and two to one script are
    /// linked there. `withdrawal_address_used` says so beforehand, and
    /// `reuse_script: true` withdraws to it all the same: the user's
    /// explicit choice, after the app's warning.
    pub async fn withdraw(
        &self,
        to: String,
        amount: u64,
        token: Option<String>,
        timeout_ms: u32,
        reuse_script: Option<bool>,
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
        let token = token.map(hex::decode).transpose().map_err(refused)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let timeout = std::time::Duration::from_millis(timeout_ms.into());
        let script = script_of_address(to.trim(), l1_network(service.borrow().network().chain))
            .map_err(refused)?;
        let withdrawn = {
            let mut service = service.borrow_mut();
            let sleep =
                |d: std::time::Duration| sleep(d.as_millis().try_into().unwrap_or(u32::MAX));
            if reuse_script == Some(true) {
                service
                    .withdraw_reusing_script(script, Value(amount), token, timeout, sleep)
                    .await
            } else {
                service
                    .withdraw_with(script, Value(amount), token, timeout, sleep)
                    .await
            }
        }
        .map_err(payment_error)?;
        to_js(&View {
            id: withdrawn.id,
            key: hex::encode(withdrawn.key),
            balance: service.borrow().balance().0,
            claimed: withdrawn.acknowledged.is_some(),
            claim_error: withdrawn.claim_error,
            landed: withdrawn.ratcheted.is_some(),
        })
        .map_err(|e| with_outcome(e, PaymentOutcome::Made))
    }

    /// What the network's Lightning payout service pays: `{ network,
    /// min_sats, max_sats, fee_limit_sats, retry_secs, courier, opens,
    /// closes, token_required? }`, `opens` and `closes` the first and last
    /// days (`YYYY-MM-DD`, UTC) it pays coins out on, or null, and
    /// `token_required` true when a payment needs a withdrawal token
    /// (`withdrawal_tokens`), else absent. The
    /// wallet is held only to read the service's URL: the request is made
    /// with nothing of the wallet held, so a slow service keeps no other
    /// wallet call waiting, and the promise owns what it needs, so the
    /// wallet can be freed while it is out (`Shared`).
    pub fn lightning_terms(&self) -> Promise {
        wasm_bindgen_futures::future_to_promise(self.shared().lightning_terms())
    }

    /// A Lightning address's terms, through the Lightning payout service: `{ address,
    /// min_msat, max_msat, metadata }`, the limits as decimal strings, exact
    /// whatever their size. Asked as `lightning_terms` is, with nothing of
    /// the wallet held while the service answers.
    pub fn lightning_address(&self, address: String) -> Promise {
        wasm_bindgen_futures::future_to_promise(self.shared().lightning_address(address))
    }

    /// Release an unpaid named Lightning attempt after checking the wallet history.
    pub async fn cancel_unpaid_lightning(&self, intent: String) -> Result<(), JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        self.service
            .borrow_mut()
            .cancel_unpaid_lightning(&intent)
            .await
            .map_err(service_error)
    }

    /// Pay `amount` sats to `to`, a Lightning address or BOLT11 invoice,
    /// through the Lightning payout service, asking the ledger for up to `timeout_ms`
    /// as `pay` does. `metadata` is a Lightning address's payment details as
    /// the user approved them (`lightning_address`): the service pays only
    /// invoices made under them. `intent` is the caller's name for the
    /// payment, which a retry gives again: one already made under it is
    /// returned, not made again. `token` (hex) is the withdrawal token a
    /// service that says `token_required` spends; without one it is refused
    /// before anything is made, and one the bridge will not take is refused
    /// with `tokenRefused`; that of a payment that came back is taken again
    /// (`withdrawal_token_for_lightning`). A retry under the intent sends the token first
    /// recorded with it, so `withdrawal_token_used` says whether this one
    /// went. Returns the payment as `lightning_payments` lists it.
    pub async fn pay_lightning(
        &self,
        to: String,
        amount: u64,
        metadata: Option<String>,
        intent: Option<String>,
        timeout_ms: u32,
        fee_cap_sats: Option<u64>,
        token: Option<String>,
    ) -> Result<JsValue, JsValue> {
        let token = token.map(hex::decode).transpose().map_err(refused)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let payment = service
            .borrow_mut()
            .pay_lightning_with_token(
                &to,
                Value(amount),
                fee_cap_sats.unwrap_or(0),
                token,
                metadata.as_deref(),
                intent.as_deref(),
                std::time::Duration::from_millis(timeout_ms.into()),
                |d| sleep(d.as_millis().try_into().unwrap_or(u32::MAX)),
            )
            .await
            .map_err(service_error)?;
        to_js(&LightningView::new(&payment))
    }

    /// The Lightning payments made through the Lightning payout service, oldest first,
    /// after asking the service about the open ones when `refresh` (a
    /// failed ask leaves what is known): `[{ payout, to, kind, amount,
    /// payment?, state, reason?, invoice?, preimage?, fee_msat? }]`, `kind`
    /// `address` or `invoice`, `state` one of `recorded`, `sending`, `paid`,
    /// `refunding`, `refunded`.
    pub fn lightning_payments(&self, refresh: bool) -> Promise {
        wasm_bindgen_futures::future_to_promise(
            self.shared()
                .lightning_payments(refresh, Rc::downgrade(&self.handle)),
        )
    }

    /// Ask, at the Lightning payout service each open Lightning payment was
    /// made through, where it stands, holding the wallet only to read which
    /// ones those are: the requests are made with nothing of the wallet
    /// held, so a slow service keeps no other wallet call waiting, and the
    /// promise owns what it needs (`Shared`). `[{ service, id, status?,
    /// error? }]`, for `apply_lightning_statuses`; `status` absent for a
    /// payout the service holds none of.
    pub fn lightning_statuses(&self) -> Promise {
        let shared = self.shared();
        wasm_bindgen_futures::future_to_promise(async move { shared.lightning_statuses().await })
    }

    /// Keep what `lightning_statuses` found, in one short wallet call: a
    /// payment is called paid only on evidence that verifies against what it
    /// paid for, from the service it was made through. Returns the payments
    /// as `lightning_payments` lists them. As `lightning_payments(true)`
    /// does, it applies nothing, and returns the payments as they are, when
    /// storage no longer holds the keyfile this session last opened or
    /// saved (a restore, a removal, or another tab's save since).
    pub async fn apply_lightning_statuses(&self, statuses: JsValue) -> Result<JsValue, JsValue> {
        self.shared()
            .apply_lightning_statuses(statuses, Rc::downgrade(&self.handle))
            .await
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

    /// Whether `token` (hex), which `withdrawal_token_used` counts as used,
    /// can still pay a Lightning payment: every one it went with came back
    /// unpaid. It is of no use for an on-chain withdrawal.
    pub fn withdrawal_token_for_lightning(&self, token: String) -> Result<bool, JsValue> {
        let token = hex::decode(token).map_err(error)?;
        Ok(self.service()?.wallet().returned_lightning_token(&token))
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
                state: w.state_name(),
            })
            .collect();
        to_js(&views)
    }

    /// Every withdrawal, oldest first, after asking the bridge where each
    /// claim stands and making any claim not yet with it: `[{ id, bridge,
    /// script, amount, claimed, state, reason?, needs_token, token_tried,
    /// held }]`, `bridge` the address of the bridge it was made for, where
    /// its claim goes, and `state` one of `unclaimed`, `acknowledged`,
    /// `payout_recorded`, `expired`, `rejected`. `held`: its bridge said in
    /// this call that it holds a record of the claim, by its last answer:
    /// acknowledging a claim made here, or, for one not claimed here, finding
    /// it held when asked. A record is not a promise to pay: an expired or
    /// rejected claim's is held too.
    ///
    /// `token`, hex, is offered to the withdrawal `payment` names alone, and
    /// only if that bridge refuses its claim for its own token: a token is
    /// of one bridge's gate (`bridge_status` with that `payment`), and
    /// another bridge would only refuse it and keep it spent. `token_tried`
    /// marks the withdrawal it was given to: the wallet keeps it with that
    /// withdrawal from then on, whatever the bridge answered, so the caller
    /// must not offer it to another.
    pub async fn withdrawals(
        &self,
        token: Option<String>,
        payment: Option<u64>,
    ) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            id: u64,
            bridge: String,
            script: String,
            amount: u64,
            claimed: bool,
            state: &'static str,
            reason: Option<String>,
            /// The last claim attempt was refused for its token.
            needs_token: bool,
            /// This call's spare token was given to this withdrawal.
            token_tried: bool,
            /// Its bridge said in this call that it holds the claim.
            held: bool,
        }
        let mut token = token.map(hex::decode).transpose().map_err(error)?;
        if token.is_some() && payment.is_none() {
            return Err(error(
                "a spare withdrawal token is offered to one named payment",
            ));
        }
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        // Outcomes first, so a claim settled since is not made again, and
        // a claim its bridge no longer holds is handed over again: its
        // acknowledgement is kept, but only a new claim gets it paid. A
        // failed poll leaves what is known in place: a withdrawal whose
        // bridge failed to answer is not named unheld, and is not claimed
        // again here. One that fails before asking any bridge (the wallet
        // or its storage) names none, and the claims are made as before.
        // The claims their bridge answered that it holds are `held`, each
        // by its own answer: a bridge that failed to answer leaves only its
        // own claims out.
        let mut held = std::collections::HashSet::new();
        let unheld = match service.borrow_mut().poll_withdrawals_held().await {
            Ok((unheld, found, _)) => {
                held.extend(found);
                unheld
            }
            Err(_) => Vec::new(),
        };
        let open = service.borrow().withdrawals_to_claim(&unheld);
        // The named withdrawal's claim, if its bridge refuses it for its
        // token, is made once more with the spare one.
        let token_refused = |result: &Result<_, glass_wallet::service::Error>| {
            matches!(
                result,
                Err(glass_wallet::service::Error::Bridge(
                    glass_wallet::bridge::ClientError::Token(_),
                ))
            )
        };
        let payment_named = payment;
        let mut refused = std::collections::HashSet::new();
        let mut tried = None;
        for payment in open {
            let mut result = service.borrow_mut().claim_withdrawal(payment).await;
            if token_refused(&result)
                && Some(payment) == payment_named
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
            // A claim made here is the bridge's latest word on it,
            // replacing what the poll found: a record of an expired or
            // rejected claim is held, and its claim made again may be refused.
            if result.is_ok() {
                held.insert(payment);
            } else {
                held.remove(&payment);
            }
        }
        let service = service.borrow();
        let views: Vec<View> = service
            .withdrawals()
            .iter()
            .map(|w| {
                let reason = match &w.outcome {
                    Some(glass_wallet::WithdrawalOutcome::Rejected(reason)) => Some(reason.clone()),
                    _ => None,
                };
                View {
                    id: w.payment,
                    bridge: w.bridge.clone(),
                    script: hex::encode(w.opening.onchain_script()),
                    amount: service
                        .history()
                        .iter()
                        .find(|t| t.id == w.payment)
                        .map(|t| t.amount.0)
                        .unwrap_or_default(),
                    claimed: w.claimed(),
                    state: w.state_name(),
                    reason,
                    needs_token: refused.contains(&w.payment),
                    token_tried: tried == Some(w.payment),
                    held: held.contains(&w.payment),
                }
            })
            .collect();
        to_js(&views)
    }

    /// Claim withdrawal `payment` once more, asking its bridge alone and
    /// polling none: for a caller that just found it refused for its token
    /// (`withdrawals`) and has a spare `token` (hex) of its bridge's gate.
    /// As in `withdrawals`, the claim is made first as it stands, and the
    /// token given only if the bridge refuses it for its own token; a
    /// recorded payout is not claimed. `{ id, state, needs_token,
    /// token_tried, held }`, as `withdrawals` names them for this
    /// withdrawal, `held` set where its bridge acknowledged the claim: the
    /// wallet keeps a token tried with it, whatever the bridge answered.
    pub async fn retry_withdrawal_claim(
        &self,
        payment: u64,
        token: String,
    ) -> Result<JsValue, JsValue> {
        #[derive(Serialize)]
        struct View {
            id: u64,
            state: &'static str,
            needs_token: bool,
            token_tried: bool,
            held: bool,
        }
        let token = hex::decode(token).map_err(error)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let recorded = service
            .borrow()
            .withdrawals()
            .iter()
            .find(|w| w.payment == payment)
            .map(|w| {
                matches!(
                    w.outcome,
                    Some(glass_wallet::WithdrawalOutcome::Recorded { .. })
                )
            })
            .ok_or_else(|| error("not a withdrawal of this wallet"))?;
        let token_refused = |result: &Result<_, glass_wallet::service::Error>| {
            matches!(
                result,
                Err(glass_wallet::service::Error::Bridge(
                    glass_wallet::bridge::ClientError::Token(_),
                ))
            )
        };
        let mut needs_token = false;
        let mut token_tried = false;
        let mut held = false;
        if !recorded {
            let mut result = service.borrow_mut().claim_withdrawal(payment).await;
            if token_refused(&result) {
                token_tried = true;
                result = service
                    .borrow_mut()
                    .claim_withdrawal_with(payment, token)
                    .await;
            }
            needs_token = token_refused(&result);
            held = result.is_ok();
        }
        let service = service.borrow();
        let state = service
            .withdrawals()
            .iter()
            .find(|w| w.payment == payment)
            .map_or("unclaimed", |w| w.state_name());
        to_js(&View {
            id: payment,
            state,
            needs_token,
            token_tried,
            held,
        })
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
        service.borrow_mut().back_up().await.map_err(network_error)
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

    /// Receive coins from the sender's sealed `handoff`, or — without
    /// one — every new proof in this wallet's courier mailboxes. A bare coin
    /// code is refused. Returns `{ received: [{ amount, balance,
    /// ledger_state, transfer, from? }], rejected, deferred, unreachable,
    /// partial: [{ courier, listed, fetched }], pulled }`, `from` the contact whose
    /// card key authenticated a coin credited at once; `partial` the
    /// couriers whose pull stopped before their last mailbox (a rate limit,
    /// say), continued by the next pull, with how many mailboxes this one
    /// listed and worked through and how many entries it fetched; `pulled`
    /// the couriers this pull pulled (only the unfinished ones, for a pull
    /// going on with them). Pulling
    /// also sends the contact updates that are due, and refreshes
    /// `requests` and `introductions`.
    pub async fn receive(&self, handoff: Option<String>) -> Result<JsValue, JsValue> {
        let origin = match handoff {
            Some(handoff) => Origin::Direct(handoff.parse().map_err(error)?),
            None => Origin::Courier,
        };
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let receipts = service
            .borrow_mut()
            .receive(origin)
            .await
            .map_err(network_error)?;
        #[derive(Serialize)]
        struct ReceivedView {
            from: Option<u32>,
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
            unreachable: Vec<String>,
            partial: Vec<PartialView>,
            pulled: Vec<String>,
        }
        #[derive(Serialize)]
        struct PartialView {
            courier: String,
            listed: usize,
            fetched: usize,
        }
        to_js(&View {
            received: receipts
                .received
                .iter()
                .map(|r| ReceivedView {
                    from: r.from,
                    amount: r.amount.0,
                    balance: r.balance.0,
                    ledger_state: r.ledger_state.into(),
                    transfer: (&r.transfer).into(),
                })
                .collect(),
            rejected: receipts.rejected,
            deferred: receipts.deferred,
            unreachable: receipts.unreachable,
            partial: receipts
                .partial
                .into_iter()
                .map(|p| PartialView {
                    courier: p.courier,
                    listed: p.listed,
                    fetched: p.fetched,
                })
                .collect(),
            pulled: receipts.pulled,
        })
    }

    /// The names service's `{ network, courier, escrow_days, max_bundles,
    /// login }` (`network.names`; refused without one, and refused with
    /// `namesCode` `network` when the service serves another network than
    /// this wallet's). Names-service failures here and below carry
    /// `namesCode` (`unreachable`, `exhausted`, `bound`, `not_registered`,
    /// `code`, `expired`, `taken_back`, `claimed`, `key_changed`,
    /// `route_changed`, `landing`, `escrows_full`, `handle`, `network`, …),
    /// never the service's words. `network` is the service's refusal of a
    /// wallet of another network than its own, for every call: nothing was
    /// bound, uploaded, claimed or paid.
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

    /// Who `handle` names, to show before paying, taking no bundle: `{
    /// registered: true, handle, user_id, name, key, address, last_resort,
    /// kept, exhausted: false }` or `{ registered: false, handle, exhausted
    /// }`. A registered handle whose bundle this wallet keeps (`kept` true)
    /// names its `address`: a tip confirmed for it is `tip` route
    /// `"registered"` with that address. One it keeps none for has `address`
    /// null and `kept` false: a tip confirmed for it is route `"account"`
    /// with its `user_id` and `key`, and only that tip takes one of the
    /// account's bundles, which this wallet then keeps for the handle.
    /// `registered` false means a tip goes into escrow (route `"escrow"`):
    /// `exhausted` false when no wallet has registered the handle, true when
    /// one has but a tip of this wallet's found none of its addresses left
    /// in the last 60 seconds, the service naming the same account and key
    /// since (the handle's wallet claims the escrowed tip; past that the
    /// account is shown again, and a later tip finds a bundle again once it
    /// refilled). `name` is the display name the
    /// service keeps with the binding (X's word at the account's sign-in),
    /// bound to `user_id` rather than the handle: whom the address pays. A
    /// kept bundle whose account or key the service no longer names is
    /// refused with `namesCode` `key_changed` until `forget_handle`. A
    /// legacy shared bundle is never paid: it is shown as `kept` false,
    /// with no address, and replaced by the tip.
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
            exhausted: bool,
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
                address: Some(hex::encode(request.opening.address().to_bytes())),
                last_resort: payee.last_resort,
                kept,
                exhausted: false,
            },
            Resolved::Named {
                handle,
                user_id,
                key,
                name,
            } => View {
                registered: true,
                handle,
                user_id: Some(user_id),
                name: Some(name),
                key: Some(hex::encode(key.to_bytes())),
                address: None,
                last_resort: false,
                kept: false,
                exhausted: false,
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
                exhausted: false,
            },
            Resolved::Exhausted { handle } => View {
                registered: false,
                handle,
                user_id: None,
                name: None,
                key: None,
                address: None,
                last_resort: false,
                kept: false,
                exhausted: true,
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
    /// the handle is registered with an address for this wallet, else an
    /// escrow account of this wallet's opened for this tip. `route` is where the
    /// user confirmed the tip goes, as `resolve_handle` showed it:
    /// `"escrow"`; `"registered"` with that `address` (hex); or, for a
    /// registered handle shown with no address, `"account"` with its
    /// `user_id` and `key`: the tip then takes one of that account's
    /// bundles, kept for the handle whatever becomes of the tip, but only
    /// once the balance covers `amount` (and, for `"escrow"`, an escrow can
    /// be opened): one refused for those takes none. If the
    /// handle resolves anywhere else now (another account or key, no
    /// wallet, or no bundle left for this wallet), nothing is paid and the
    /// call fails with `namesCode` `route_changed`: resolve and confirm again. Paid as `pay`
    /// for `timeout_ms`, and failing as `pay` does (`paymentOutcome`, and
    /// `paymentIds` when coins were made). Returns `{ handle, route, address, ids, balance, landed,
    /// deliveries }`, `route` `"registered"` or `"escrow"`. The call
    /// returns as soon as the payment does and hands the names service
    /// nothing: an escrowed tip goes to the service, with its coin proof,
    /// when `refresh_tips` hands it over once the tip is final, and is
    /// listed `"landing"` until then.
    pub async fn tip(
        &self,
        handle: String,
        amount: u64,
        timeout_ms: u32,
        route: String,
        address: Option<String>,
        user_id: Option<String>,
        key: Option<String>,
    ) -> Result<JsValue, JsValue> {
        // Refused before the service is asked: nothing was made.
        let confirmed = confirmed_tip_route(&route, address, user_id, key)
            .map_err(|e| with_outcome(e, PaymentOutcome::NotMade))?;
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
            .map_err(payment_error)?;
        #[derive(Serialize)]
        struct View {
            handle: String,
            route: &'static str,
            address: String,
            ids: Vec<u64>,
            balance: u64,
            landed: bool,
            deliveries: Vec<DeliveredView>,
        }
        let (route, address) = match tipped.route {
            TipRoute::Registered { address, .. } => ("registered", address),
            TipRoute::Escrow { address, .. } => ("escrow", address),
        };
        to_js(&View {
            handle: tipped.handle,
            route,
            address: hex::encode(address.to_bytes()),
            ids: tipped.paid.ids,
            balance: service.borrow().balance().0,
            landed: tipped.paid.ratcheted.is_some(),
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

    /// Pay confirmed `{ handle, route, address?, user_id?, key?, amount }`
    /// entries (routes as `tip` takes them) on a
    /// single sigil, each handle tipped its own `amount`. Repeating a saved
    /// batch returns the original payment IDs; one whose rows or amounts
    /// differ from what the batch paid is refused. Fails as `pay` does
    /// (`paymentOutcome`, and `paymentIds` when coins were made).
    pub async fn tip_many(&self, id: String, recipients: JsValue) -> Result<JsValue, JsValue> {
        #[derive(serde::Deserialize)]
        struct TipInput {
            handle: String,
            route: String,
            address: Option<String>,
            #[serde(default)]
            user_id: Option<String>,
            #[serde(default)]
            key: Option<String>,
            amount: u64,
        }
        let not_made = |e| with_outcome(e, PaymentOutcome::NotMade);
        let batch = parse_tip_batch(&id).map_err(not_made)?;
        let inputs: Vec<TipInput> = serde_wasm_bindgen::from_value(recipients).map_err(refused)?;
        let recipients = inputs
            .into_iter()
            .map(|input| {
                Ok((
                    input.handle,
                    confirmed_tip_route(&input.route, input.address, input.user_id, input.key)?,
                    Value(input.amount),
                ))
            })
            .collect::<Result<Vec<_>, JsValue>>()
            .map_err(not_made)?;
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let ids = service
            .borrow_mut()
            .tip_many(batch, recipients)
            .await
            .map_err(payment_error)?;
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
    /// expiry), `expires_at` set while landing or waiting, and
    /// `other_service`, while landing or waiting, the origin of the names
    /// service the tip was escrowed with when another is configured now
    /// (a landing one is not handed over until that one is again, and can
    /// be taken back); as last seen (`refresh_tips` looks again).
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
            /// The origin of the names service a landing or waiting tip
            /// was escrowed with, when not the one configured now.
            other_service: Option<String>,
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
                other_service: t.other_service,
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
    /// (nothing taken back: try again once it is). Where the network has a
    /// backup courier, the wallet's backup holding the signed sweep and its
    /// refund address is uploaded before the sweep is sent: an upload that
    /// fails sends nothing and is the error, and the next call sends that
    /// same sweep (a backup refused as too large does not stop it).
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
    /// `credited`, `expired`), `"other_service"` (with `escrowed`, the
    /// origin of the names service the final tip was escrowed with, when
    /// another is configured: nothing was sent) or `"failed"` (with
    /// `error`, tried again next time).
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
            /// For `other_service`: the origin of the names service the tip
            /// was escrowed with, to which alone its secret goes.
            escrowed: Option<String>,
        }
        let view = |r#type, handle, escrow: glass_core::resource::id::Address| View {
            r#type,
            handle,
            escrow: hex::encode(escrow.to_bytes()),
            amount: None,
            credited: None,
            expired: None,
            error: None,
            escrowed: None,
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
                TipChange::OtherService {
                    handle,
                    escrow,
                    escrowed,
                } => View {
                    escrowed: Some(escrowed),
                    ..view("other_service", handle, escrow)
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
    /// returns to the service's app with
    /// `#names=signed_in&code=…&handle=…&id=…` (or
    /// `#names=denied|expired|failed`), and `register_name(code, id)` binds
    /// the account to this wallet's key for it.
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

    /// The X account (its numeric id) `handle` names at the names service
    /// when this wallet holds it: the service's word on the handle's
    /// account and key, taking no bundle, and the key this wallet derives
    /// for that account being that very key. `null` for a handle no wallet
    /// has registered or one another wallet holds. What a restore's typed
    /// handles are resolved with.
    pub async fn own_account(&self, handle: String) -> Result<Option<String>, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let account = service
            .borrow()
            .own_account(&handle)
            .await
            .map_err(service_error)?;
        Ok(account)
    }

    /// The X accounts (numeric ids) this wallet's keyfile records handing
    /// the names service addresses for, each once: what a restored wallet
    /// recovers prior payments by (`recover_issued`, `collect_owed`),
    /// whichever handle each account holds now and whichever wallet it is
    /// bound to.
    pub fn named_accounts(&self) -> Result<Vec<String>, JsValue> {
        Ok(self.service()?.wallet().named_accounts())
    }

    /// Bind the X account a sign-in's one-time `code` names, whose numeric
    /// id the sign-in's return gave as `account`, to this wallet's name key
    /// for that account, in a call signed by it (the clock `set_clock`
    /// gives dates it). An id that is not the code's account is refused
    /// with `namesCode` `account`, one that is no X id with `account` too;
    /// an account bound to another wallet with `bound` unless `replace`.
    /// Returns `{ outcome, account: { handle, user_id, unused, last_resort,
    /// max_bundles } }`, `outcome` `"registered"` or `"rekeyed"`; follow it
    /// with `top_up_bundles`.
    pub async fn register_name(
        &self,
        code: String,
        account: String,
        replace: bool,
    ) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let registration = service
            .borrow()
            .register_name(&code, &account, replace)
            .await
            .map_err(service_error)?;
        to_js(&registration)
    }

    /// The name `handle` as the service holds it for this wallet's key for
    /// the X account `account` (its id): `{ handle, user_id, unused,
    /// last_resort, max_bundles, issued }`; `namesCode` `key` when another
    /// wallet holds it now, `not_registered` for none.
    pub async fn name_account(&self, handle: String, account: String) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let account = service
            .borrow()
            .name_account(&handle, &account)
            .await
            .map_err(service_error)?;
        to_js(&account)
    }

    /// Keep the service holding bundles for `handle`, the X account
    /// `account`'s: below `low` unused upload requests signed by that
    /// account's key on fresh addresses up to its maximum, first
    /// taking up the addresses earlier
    /// uploads named. Returns the account as `name_account`. Refused with
    /// `namesCode` `key` when another wallet holds the handle now, or
    /// `not_registered` when none does, only once this wallet has taken up
    /// the addresses its own uploads named (`recover_issued`): until then
    /// it fails with whatever stopped that, never with those codes.
    pub async fn top_up_bundles(
        &self,
        handle: String,
        account: String,
        low: u32,
    ) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let account = service
            .borrow_mut()
            .top_up_bundles(&handle, &account, low)
            .await
            .map_err(service_error)?;
        to_js(&account)
    }

    /// Take up the highest address this wallet's uploads for the X account
    /// `account` named, under any handle, from the hint the names service
    /// keeps for its name key for that account: what a wallet restored
    /// from a keyfile or backup saved before an upload runs (the web app
    /// for each X handle its user enters as one it linked), so that it
    /// receives tips paid to those addresses: `{ moved, couriers }`,
    /// whether it moved the addresses issued (and saved that), and the
    /// couriers those uploads named, each read from a bundle that key
    /// signed, newest first: tips to those addresses were delivered there,
    /// so the caller pulls from each. Any failure is thrown, for the caller
    /// to try again.
    pub async fn recover_issued(&self, account: String) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let recovered = service
            .borrow_mut()
            .recover_issued(&account)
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
    /// name by the key of the X account `account`, every page of the
    /// listing read in turn: `[{ escrow, amount,
    /// tipped_at, expires_at, state, payout }]`,
    /// `state` `"waiting"`, `"expired"`, `"taken_back"` or `"claimed"`, and
    /// for one this wallet claimed whose payout it has not acknowledged yet,
    /// `payout` `{ to, amount, coin }` (`to` the address, hex, the sweep
    /// pays, `coin` its coin, hex, as the service names it), else null.
    pub async fn waiting_tips(&self, handle: String, account: String) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let tips = service
            .borrow()
            .waiting_tips(&handle, &account)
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
    /// listed and acknowledged again next time; it is told only once the
    /// backup at the backup courier holds the credit, so a backup upload
    /// that fails here leaves it unacknowledged too), `"arriving"` (fetched
    /// again next time) or `"failed"` (with `error`, tried again next
    /// time). The handle need not
    /// be linked to this wallet any more: the service lists this wallet's
    /// key what it claimed under the handle, and refuses with `namesCode`
    /// `key` (or `not_registered`) once nothing is owed to it there. What
    /// the background cycle runs for the linked handle and for every handle
    /// it linked before, each by the key of its X account `account`.
    pub async fn collect_payouts(
        &self,
        handle: String,
        account: String,
    ) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let payouts = service
            .borrow_mut()
            .collect_payouts(&handle, &account)
            .await
            .map_err(service_error)?;
        payouts_js(payouts)
    }

    /// The payouts the names service keeps for this wallet's name key for
    /// the X account `account` under every handle, asked by the key alone,
    /// credited and acknowledged as
    /// `collect_payouts` does: `[{ escrow, handle, address, coin, amount,
    /// state, acknowledged, error, namesCode }]`, `handle` the one each tip was
    /// claimed under.
    /// What a wallet restored where it does not know the handles it claimed
    /// under runs; a payout to an address its backup predates is found
    /// from the claim's hint.
    pub async fn collect_owed(&self, account: String) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let payouts = service
            .borrow_mut()
            .collect_owed(&account)
            .await
            .map_err(service_error)?;
        payouts_js(payouts)
    }

    /// Claim every tip waiting for `handle`, the X account `account`'s,
    /// signed by that account's key, after collecting the payouts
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
    pub async fn claim_tips(&self, handle: String, account: String) -> Result<JsValue, JsValue> {
        let turn = self.turn.clone();
        let _turn = turn.lock().await;
        let service = self.service.clone();
        let claims = service
            .borrow_mut()
            .claim_tips(&handle, &account)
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
        let status = service.borrow().status().await.map_err(network_error)?;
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
                PayoutState::Credited { acknowledged, .. } => {
                    ("credited", acknowledged, None, None)
                }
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
