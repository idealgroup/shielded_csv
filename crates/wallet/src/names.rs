//! HTTP client for a names service (`shielded_csv faucet` with `[names]`), and the
//! request and answer shapes it and the service share.
//!
//! A names service binds an X account to a wallet's *name key* for that
//! account ([`crate::Wallet::name_key`], a derivation of its own from the
//! seed and the account's numeric id, so a wallet linking several accounts
//! shows the service a key for each) and hands out, for
//! a handle, one of the payment requests the wallet uploaded, each on a fresh
//! diversified address and signed by that key. For a handle with no wallet it
//! holds tips in escrow, one account per tip, until the account signs in and
//! claims them, and then keeps each claim's payout for the claimant to fetch
//! until it says the coin is credited. The service is trusted with what it
//! holds: it is full custody of escrowed tips until they are claimed (see the
//! wallet docs' "Names and tips").
//!
//! Calls a wallet makes as a name carry a fresh signature by the name key
//! over [`statement`], for the wallet's network ([`NetworkId`]), checked
//! against the key the service has bound to the handle, against the
//! service's own network and against the service's clock within
//! [`FRESHNESS_SECS`].
//!
//! A names service serves one network: the addresses it hands out and the
//! escrow accounts it holds are that network's, and of no use to a wallet
//! of another. So every call names the caller's network, and the service
//! refuses one of another network (`409 network`, [`ClientError::OtherNetwork`])
//! before it reads anything else of it: a signed call, whose signature
//! holds for the network it names alone ([`shielded_csv_core::names::names_message`]),
//! and the unsigned ones that hand out a bundle or take an escrow
//! (`lookup`, `key`, `escrow`). [`Status::network`] names the service's
//! network, which the client checks before it uses any of the status.
//!
//! Binding is two steps, so that nothing in a link can choose the key: the X
//! sign-in (`GET /login/x`, no key) ends at the service's app with a
//! one-time code for the verified account, and the wallet then sends that
//! code in a call signed by its name key ([`NamesClient::register`]), which
//! binds the account to the key that signed.

use serde::{Deserialize, Serialize};

use crate::rpc::HttpClient;
use crate::transport::{Response, SharedTransport, TransportError};
use shielded_csv_core::claim::sigil::Signature;
use shielded_csv_core::names::{sign_names, verify_names};
use shielded_csv_core::parameters::NetworkId;
use shielded_csv_core::resource::id::{PrivateKey, PublicKey};

/// Most of a names service's answer the wallet reads. A listing is served
/// in pages ([`TIPS_PAGE`], [`TIPS_PAGE_BYTES`]) well within it.
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// The most tips one page of a listing (`POST /tips`) names.
pub const TIPS_PAGE: usize = 100;

/// About the most bytes of tips one page of a listing carries: the service
/// ends a page before a tip that would take it past this, a page naming at
/// least one tip. A tip that alone would is listed without its payout's
/// handoff, so no payout can make a listing unreadable.
pub const TIPS_PAGE_BYTES: usize = 1024 * 1024;

/// The most escrows one `received` call names: the service refuses more
/// (`400 too_many`), and the wallet acknowledges in batches of at most this.
pub const MAX_RECEIVED: usize = 1_000;

// A page's acknowledgements always fit one `received` call, and a page fits
// the answer the wallet reads with room for its framing.
const _: () = assert!(TIPS_PAGE <= MAX_RECEIVED && 2 * TIPS_PAGE_BYTES <= MAX_RESPONSE_BYTES);

/// The most addresses a wallet issues for one bundle upload
/// ([`crate::WalletService::top_up_bundles`]), whatever the service's
/// `max_bundles`: a service's answer never makes a wallet allocate and sign
/// more than this in one call. The rest follow on later top-ups.
pub const MAX_TOP_UP: usize = 50;

/// How far a signed call's time may be from the service's clock, in seconds.
pub const FRESHNESS_SECS: u64 = 300;

/// The longest X handle.
pub const MAX_HANDLE: usize = 15;

/// `handle` as the service and the wallet key it: without a leading `@`,
/// lowercase, and an X handle — 1 to 15 ASCII letters, digits or `_`.
/// `None` for anything else.
pub fn normalise_handle(handle: &str) -> Option<String> {
    let handle = handle.trim();
    let handle = handle.strip_prefix('@').unwrap_or(handle);
    (!handle.is_empty()
        && handle.len() <= MAX_HANDLE
        && handle
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then(|| handle.to_ascii_lowercase())
}

/// The origin (scheme, host and port) of the names service at `url`, as
/// the WHATWG URL standard serialises it: what a browser's `URL.origin`
/// gives for the same URL, host lowercased and punycoded, a scheme's
/// default port left out. `None` for anything that is not an http(s) URL.
/// Whatever the wallet keeps to send the names service later (an escrow's
/// spending key, a pending upload's bundles) is kept with this origin, and
/// sent only while the configured service has the very same one: two
/// origins are compared as these strings, nothing looser.
pub fn service_origin(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    matches!(url.scheme(), "http" | "https")
        .then(|| url.origin().ascii_serialization())
        .filter(|origin| origin != "null")
}

/// The longest display name kept or shown; X's own limit is 50 characters.
pub const DISPLAY_NAME_CHARS: usize = 64;

/// An X account's display name as a remote party gave it (X's API at
/// sign-in, a names service's answer, a profile page's link preview), for
/// keeping and showing: control characters, the zero-width space, the
/// direction marks, the bidi embeddings, overrides and isolates, and the
/// byte-order mark dropped, so that a name cannot reorder or hide the text
/// shown beside it; the zero-width joiner and non-joiner dropped from its
/// start and end; and at most [`DISPLAY_NAME_CHARS`] characters. Inside the
/// name the joiners stay: emoji such as a family or a technologist and
/// scripts like Persian need them, and they only join characters within the
/// name, so they cannot reorder or hide what is beside it (the identity
/// shown beside it is the @handle).
pub fn display_name(name: &str) -> String {
    const JOINERS: [char; 2] = ['\u{200c}', '\u{200d}'];
    let kept: String = name
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
                )
        })
        .collect();
    let capped: String = kept
        .trim_start_matches(JOINERS)
        .chars()
        .take(DISPLAY_NAME_CHARS)
        .collect();
    capped.trim_end_matches(JOINERS).to_owned()
}

/// What a wallet signs with its name key for a call `purpose` as `handle`
/// at `time` (Unix seconds), with the call's `arguments`: one line, its
/// fields separated by spaces. Handles and the arguments the service takes
/// (hex, bech32m requests, bundles) hold no space.
pub fn statement(purpose: &str, handle: &str, time: u64, arguments: &[&str]) -> String {
    let mut text = format!("shielded-csv-names/1 {purpose} {handle} {time}");
    for argument in arguments {
        text.push(' ');
        text.push_str(argument);
    }
    text
}

/// What a name key signs to say the payment request `request` (encoded) is
/// one of its name's: one line that no call's [`statement`] is, since a call
/// has a handle and a time after its purpose.
pub fn bundle_statement(request: &str) -> String {
    format!("shielded-csv-names/1 bundle {request}")
}

/// The **bundle** of `request` (a payment request, encoded): the request,
/// a `.`, and the name key `key`'s signature over [`bundle_statement`] for
/// `network`, hex. The request is signed by the key of the address it pays,
/// as every request is, which names no handle; this signature is what says
/// whose name the address is for. Bech32m holds no `.`, so a bundle reads
/// one way.
pub fn sign_bundle(key: &PrivateKey, network: &NetworkId, request: &str) -> String {
    let signature = sign_names(key, network, bundle_statement(request).as_bytes());
    format!("{request}.{}", hex::encode(signature.0.as_ref()))
}

/// The longest bundle: the longest payment request (bech32m's 1023
/// characters, `crate::request`), the `.` and the signature's 128 hex
/// digits. A names service takes no longer one, and a wallet keeps none.
pub const MAX_BUNDLE_BYTES: usize = 1023 + 1 + 128;

/// The payment request of `bundle`, encoded, without checking who signed
/// it: for reading what a bundle names once [`open_bundle`] has passed, or
/// where its signer does not matter.
pub fn bundle_request(bundle: &str) -> &str {
    bundle
        .split_once('.')
        .map_or(bundle, |(request, _)| request)
}

/// The payment request of `bundle`, encoded, if the bundle carries `key`'s
/// signature over it for `network` ([`sign_bundle`]). The request itself is
/// checked when it is parsed.
pub fn open_bundle<'a>(key: &PublicKey, network: &NetworkId, bundle: &'a str) -> Option<&'a str> {
    if bundle.len() > MAX_BUNDLE_BYTES {
        return None;
    }
    let (request, signature) = bundle.split_once('.')?;
    let signature = hex::decode(signature)
        .ok()
        .and_then(|b| secp256k1::schnorr::Signature::from_slice(&b).ok())
        .map(Signature)?;
    verify_names(
        key,
        network,
        bundle_statement(request).as_bytes(),
        &signature,
    )
    .then_some(request)
}

/// A signed call's credentials, as its JSON body carries them beside the
/// call's own fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signed {
    pub handle: String,
    /// The name key, x-only hex.
    pub key: String,
    pub time: u64,
    /// The network the call is signed for, the signing wallet's
    /// ([`NetworkId`]), hex: what the service compares with its own before
    /// anything else, to refuse a call of another network as such (`409
    /// network`). The signature is over the network the service verifies
    /// for, so naming another here gains nothing.
    #[serde(default)]
    pub network: String,
    /// BIP340, hex, over [`statement`] for `network`
    /// ([`shielded_csv_core::names::names_message`]).
    pub signature: String,
}

impl Signed {
    /// Sign `purpose` with `arguments` as `handle` at `time`, for `network`.
    pub fn new(
        key: &PrivateKey,
        network: &NetworkId,
        purpose: &str,
        handle: &str,
        time: u64,
        arguments: &[&str],
    ) -> Self {
        let text = statement(purpose, handle, time, arguments);
        Self {
            handle: handle.to_owned(),
            key: hex::encode(key.derive_pubkey().to_bytes()),
            time,
            network: network.to_string(),
            signature: hex::encode(sign_names(key, network, text.as_bytes()).0.as_ref()),
        }
    }

    /// Whether the call names `network` as the one it is signed for. Only
    /// [`Self::verify`] says it is.
    pub fn names_network(&self, network: &NetworkId) -> bool {
        self.network == network.to_string()
    }

    /// The key that signed `purpose` with `arguments` for `network`, if the
    /// signature verifies and `time` is within [`FRESHNESS_SECS`] of `now`.
    /// A call signed for any other network does not verify, whatever it
    /// names ([`Self::network`]).
    pub fn verify(
        &self,
        network: &NetworkId,
        purpose: &str,
        arguments: &[&str],
        now: u64,
    ) -> Option<PublicKey> {
        if self.time.abs_diff(now) > FRESHNESS_SECS {
            return None;
        }
        let key = parse_key(&self.key)?;
        let signature = hex::decode(&self.signature)
            .ok()
            .and_then(|b| secp256k1::schnorr::Signature::from_slice(&b).ok())
            .map(Signature)?;
        let text = statement(purpose, &self.handle, self.time, arguments);
        verify_names(&key, network, text.as_bytes(), &signature).then_some(key)
    }
}

/// An x-only public key from 64 hex digits.
pub fn parse_key(hex: &str) -> Option<PublicKey> {
    hex::decode(hex)
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .and_then(|b| PublicKey::from_bytes(b).ok())
}

/// `GET /status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// The network the service serves ([`NetworkId`]), hex: its addresses
    /// and escrow accounts are that network's, and it refuses calls of any
    /// other (`409 network`). [`NamesClient::status`] refuses a status of
    /// another network than the client's ([`ClientError::OtherNetwork`]).
    #[serde(default)]
    pub network: String,
    /// The service's courier: an escrow payment's request names it, and a
    /// claim's request must, since a claim's sweep is delivered there too.
    pub courier: String,
    /// How many days after the service took it an escrowed tip can be
    /// claimed.
    pub escrow_days: u32,
    /// The most unused bundles the service keeps for a name.
    pub max_bundles: u32,
    /// The path, relative to the service's base URL, a name's X sign-in
    /// starts at (`login/x`).
    pub login: String,
}

/// `POST /lookup` `{ handle }`, when the handle has a wallet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registered {
    pub handle: String,
    /// The account's numeric X id, which the name is pinned to.
    pub user_id: String,
    /// The name key, x-only hex.
    pub key: String,
    /// A bundle of the wallet's ([`sign_bundle`]): a payment request with
    /// the name key's signature over it.
    pub request: String,
    /// True only in legacy lookup responses for a shared address, which
    /// the client refuses to use.
    pub last_resort: bool,
    /// The account's X display name as X's own API gave it when the account
    /// last signed in to register: bound to `user_id`, not to the handle,
    /// so it is who the bundle pays. May be empty.
    #[serde(default)]
    pub name: String,
}

/// `POST /key` `{ handle }`: who a registered handle names, without a
/// bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameKey {
    pub handle: String,
    pub user_id: String,
    /// The name key, x-only hex.
    pub key: String,
    /// The account's display name, as [`Registered::name`].
    #[serde(default)]
    pub name: String,
}

/// `POST /account`, signed (`account`): the name as the service holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub handle: String,
    pub user_id: String,
    /// Pairwise bundles available for lookup.
    pub unused: u32,
    /// Whether a legacy shared address is still reserved.
    pub last_resort: bool,
    pub max_bundles: u32,
    /// The highest address the bound key's wallet uploaded a bundle on,
    /// with its hint ([`Bundles::issued`]): how a wallet restored from a
    /// keyfile saved before that upload counts those addresses issued
    /// again, so it watches them for tips and never uploads one twice. It
    /// only ever moves to a higher address: an upload names the hint it
    /// read ([`Bundles::previous`]).
    #[serde(default)]
    pub issued: Option<Issued>,
}

/// `POST /issued`, signed (`issued`, no arguments): the upload hint the
/// service keeps for the key that signed, under the handle's account, as
/// [`Account::issued`]. A key the account was bound to before may ask too:
/// the service keeps the hints of the last few keys bound, each readable by
/// its own key only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuedHint {
    #[serde(default)]
    pub issued: Option<Issued>,
}

/// The most couriers an upload hint names ([`Issued::couriers`]).
pub const ISSUED_COURIERS: usize = 4;

/// An address of a wallet's and its index among the wallet's addresses,
/// masked ([`crate::Wallet::payout_hint`]): only that wallet can read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issued {
    /// The address, hex.
    pub address: String,
    /// 8 hex digits.
    pub hint: String,
    /// Where tips to the addresses the key's uploads named are delivered:
    /// for each courier those uploads named, newest first, at most
    /// [`ISSUED_COURIERS`], the last bundle uploaded naming it, as uploaded
    /// (a request signed by the name key). A wallet restored elsewhere,
    /// whose own configuration may name another courier, pulls from each
    /// one its own key signed ([`crate::WalletService::recover_issued`]).
    #[serde(default)]
    pub couriers: Vec<String>,
}

/// The handle a `register` call is signed for: the wallet does not know the
/// account's handle until it is bound.
pub const REGISTER_HANDLE: &str = "-";

/// `POST /register`, signed (`register` as [`REGISTER_HANDLE`], arguments
/// the sign-in's code, `replace` as `true`/`false` and the account's X id,
/// which the body names too as `user_id`): the account bound to the key
/// that signed, refused (`409 account`) when the id is not the code's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    /// `registered` (bound, or already bound to this key) or `rekeyed`
    /// (bound to another key before: replaced, its bundles dropped).
    pub outcome: String,
    pub account: Account,
}

/// `POST /bundles` `{ bundles, last_resort, ..signed }` (signed `bundles`
/// with [`bundles_arguments`]): bundles ([`sign_bundle`]), each in its role;
/// the answer is an [`Account`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bundles {
    /// Pairwise bundles: each handed to one lookup only.
    pub bundles: Vec<String>,
    /// Legacy shared bundle reservation. New wallets leave it unset.
    #[serde(default)]
    pub last_resort: Option<String>,
    /// The hint ([`crate::Wallet::payout_hint`]) of the upload's last
    /// bundle's address — the last-resort one if any, else the last
    /// pairwise one — the highest the wallet issued for it. The service
    /// keeps it with that address and names both in [`Account::issued`].
    /// Required of an upload that adds an address.
    #[serde(default)]
    pub issued: Option<String>,
    /// The address of the hint the wallet read before it issued these
    /// ([`Account::issued`]), hex, or `None` if it read none: the service
    /// takes the upload only while that is still the key's hint (`409
    /// issued` otherwise), so the hint never moves back to a lower address
    /// whatever order two copies' uploads arrive in.
    #[serde(default)]
    pub previous: Option<String>,
}

/// The arguments a `bundles` call is signed with: `pairwise`, the pairwise
/// bundles, `last_resort` and the last-resort bundle or `-`, `issued` and
/// the upload's hint or `-`, and `previous` and the address of the hint it
/// read or `-`. A bundle's own signature says who signed it, not what it
/// is for; the call's signature says which role each one is uploaded in,
/// so a bundle handed out as one cannot be uploaded again as the other by
/// anyone without the name key. Bundles are bech32m, a `.` and hex, and
/// hints and addresses hex, never one of those words.
pub fn bundles_arguments(bundles: &Bundles) -> Vec<&str> {
    let mut arguments = vec!["pairwise"];
    arguments.extend(bundles.bundles.iter().map(String::as_str));
    arguments.push("last_resort");
    arguments.push(bundles.last_resort.as_deref().unwrap_or("-"));
    arguments.push("issued");
    arguments.push(bundles.issued.as_deref().unwrap_or("-"));
    arguments.push("previous");
    arguments.push(bundles.previous.as_deref().unwrap_or("-"));
    arguments
}

/// `POST /escrow` `{ handle, secret, proof }`: the escrow account a tip to
/// an unregistered handle was paid to, held by the service credited with the
/// tip's coin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Escrowed {
    /// The escrow account's address, hex.
    pub address: String,
    /// When the service stops letting it be claimed (Unix seconds).
    pub expires_at: u64,
    /// False when the service already held it with this coin: an upload
    /// made again, its earlier answer lost.
    pub new: bool,
}

/// Where an escrowed tip stands at the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TipState {
    /// The escrow account holds the tip, as far as the service has seen,
    /// which the handle's wallet can claim (a claim finds a take-back the
    /// service has not seen yet).
    Waiting,
    /// Past its expiry: the service will not sweep it; its sender takes it
    /// back.
    Expired,
    /// The escrow account's key is spent by another copy of it: its sender
    /// took the tip back. The service learns so from a claim of it (`410
    /// taken_back`): a listing looks nothing up, and lists a take-back no
    /// claim has found yet as [`Self::Waiting`].
    TakenBack,
    /// Swept to the handle's wallet, its payout not yet acknowledged by the
    /// claimant ([`NamesClient::received`]).
    Claimed,
}

/// One escrowed tip held for a handle (`POST /tips`, signed `tips`): one
/// escrow account, holding one tip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingTip {
    /// The escrow account's address, hex: what a claim names.
    pub escrow: String,
    /// The tip, as the service credited it.
    pub amount: u64,
    /// When the service took it (Unix seconds), from which its expiry runs.
    pub tipped_at: u64,
    pub expires_at: u64,
    pub state: TipState,
    /// For a claimed tip, listed to the name key whose claim swept it: the
    /// payout, until that key acknowledges it ([`NamesClient::received`]).
    #[serde(default)]
    pub payout: Option<Payout>,
    /// The handle it was tipped to, named only in a listing by key
    /// ([`REGISTER_HANDLE`]), which spans every handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
}

/// A claim's payout, which the service keeps for the claimant to fetch
/// until it says it has credited it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Payout {
    /// The address (hex) the claim's request named, which the sweep paid.
    pub to: String,
    pub amount: u64,
    /// The sweep's coin identifier, hex: credited once the claimant's
    /// wallet has received it.
    pub coin: String,
    /// The sweep's handoff, as a courier carries it: the coin pending its
    /// sigil once the publisher's receipt is held, its whole proof once the
    /// service's copy has ratcheted on it; `None` before either.
    #[serde(default)]
    pub handoff: Option<String>,
    /// The hint the claim carried ([`crate::Wallet::payout_hint`]): the
    /// index of `to` among the claimant's addresses, masked, so that a
    /// wallet restored from an earlier keyfile finds the address.
    #[serde(default)]
    pub hint: Option<String>,
}

/// `POST /tips` `{ after, ..signed }` (signed `tips` with
/// [`tips_arguments`]) answer: one page of the tips held for the handle, in
/// the order of their escrow addresses, those after `after`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tips {
    pub tips: Vec<WaitingTip>,
    /// The escrow the next page starts after, when there is one: the last
    /// on this page.
    #[serde(default)]
    pub next: Option<String>,
}

/// The arguments a `tips` call is signed with: the escrow the page starts
/// after, or `-` for the first page. Escrows are hex, never `-`.
pub fn tips_arguments(after: Option<&str>) -> [&str; 1] {
    [after.unwrap_or("-")]
}

/// `POST /claim` `{ escrow, request, hint, ..signed }` (signed `claim` with
/// arguments escrow, request and hint): the escrow account swept, or being
/// swept, to the request. `hint` ([`crate::Wallet::payout_hint`], 8 hex
/// digits) is kept with the claim and listed with its payout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claimed {
    /// What the sweep pays.
    pub amount: u64,
    /// The sweep's handoff as [`Payout::handoff`] carries it, when there is
    /// one yet; the listing carries it until the claimant acknowledges it.
    #[serde(default)]
    pub handoff: Option<String>,
}

/// `POST /received` `{ escrows, ..signed }` (signed `received` with the
/// escrows as arguments, at most [`MAX_RECEIVED`]): the payouts the
/// claimant has credited, which the service then drops with their escrow
/// accounts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Received {
    /// How many it dropped.
    pub dropped: u32,
}

/// A names service's error answer: `{ error }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub error: String,
}

/// A names service request that failed.
#[derive(Debug)]
pub enum ClientError {
    Http(TransportError),
    /// The registered recipient has no unique address available for a new sender.
    Exhausted,
    /// The service is on another network than the wallet: it refused the
    /// call as of another network (`409 network`), or its status names
    /// another, `service` (hex; empty when it names none). Nothing it holds
    /// or hands out is of use to this wallet, nor anything of this wallet's
    /// to it.
    OtherNetwork {
        service: Option<String>,
    },
    /// The service answered `status` with this `error` code.
    Refused {
        status: u16,
        error: String,
    },
    Malformed,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(e) => write!(f, "names service request failed: {e}"),
            Self::Exhausted => write!(
                f,
                "the recipient has no unique tip address available. Try again after their wallet refills its address pool"
            ),
            Self::OtherNetwork { service } => {
                write!(f, "the names service is on another network")?;
                if let Some(service) = service.as_deref().filter(|s| !s.is_empty()) {
                    write!(f, " ({service})")?;
                }
                write!(
                    f,
                    ": this wallet is on another network than the tip service. If the network \
                     was started over, use a wallet made on the new one; otherwise check the \
                     names URL, the DA marker, consensus settings and pinned keys"
                )
            }
            Self::Refused { status, error } => {
                write!(f, "the names service refused ({status}): {error}")
            }
            Self::Malformed => write!(f, "the names service answered something malformed"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<TransportError> for ClientError {
    fn from(e: TransportError) -> Self {
        Self::Http(e)
    }
}

/// The error codes are the service's own words; anything longer is cut.
const ERROR_CHARS: usize = 64;

fn answer<T: serde::de::DeserializeOwned>(response: Response) -> Result<T, ClientError> {
    if response.is_success() {
        return serde_json::from_slice(&response.body).map_err(|_| ClientError::Malformed);
    }
    let error = serde_json::from_slice::<Refusal>(&response.body)
        .map(|r| r.error)
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_graphic())
        .take(ERROR_CHARS)
        .collect::<String>();
    if response.status == 409 && error == "network" {
        return Err(ClientError::OtherNetwork { service: None });
    }
    Err(ClientError::Refused {
        status: response.status,
        error,
    })
}

/// The names service at one base URL (`.../names`), called by a wallet of
/// one network.
#[derive(Debug, Clone)]
pub struct NamesClient {
    http: HttpClient,
    /// The calling wallet's network: named in every call, and checked
    /// against the service's status.
    network: NetworkId,
}

/// What [`NamesClient::lookup`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    Registered(Registered),
    /// No wallet has signed in with this handle.
    NotRegistered,
}

impl NamesClient {
    /// The service at `base_url`, called by a wallet of `network`.
    pub fn with_transport(
        base_url: impl Into<String>,
        network: NetworkId,
        transport: SharedTransport,
    ) -> Self {
        Self {
            http: HttpClient::with_transport(base_url, transport),
            network,
        }
    }

    /// The address a name's sign-in starts at. It names no key.
    pub fn login_url(&self, status: &Status) -> String {
        self.http.url(status.login.trim_start_matches('/'))
    }

    /// [`Self::login_url`] marked as the CLI's (`cli=1`): the sign-in ends
    /// at a result page of the service's own, which shows the command that
    /// registers its code and the service that issued it, not at the app.
    pub fn cli_login_url(&self, status: &Status) -> String {
        let url = self.login_url(status);
        let joint = if url.contains('?') { '&' } else { '?' };
        format!("{url}{joint}cli=1")
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        let response = self
            .http
            .transport()
            .get(&self.http.url(path), MAX_RESPONSE_BYTES)
            .await?;
        answer(response)
    }

    /// Every call carries a body the names origin alone may see (an escrow
    /// secret, a sign-in code, a signed call), so none is sent where a
    /// redirect would forward it to another origin.
    async fn post<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: serde_json::Value,
    ) -> Result<T, ClientError> {
        let response = self
            .http
            .transport()
            .post_unforwarded(
                &self.http.url(path),
                "application/json",
                body.to_string().into_bytes(),
                MAX_RESPONSE_BYTES,
            )
            .await?;
        answer(response)
    }

    /// The service's status, if it serves this client's network: one of
    /// another is [`ClientError::OtherNetwork`], so that nothing a wallet
    /// does with a status (an escrow's courier and expiry, a sign-in) is
    /// done with another network's service.
    pub async fn status(&self) -> Result<Status, ClientError> {
        let status: Status = self.get("status").await?;
        if status.network != self.network.to_string() {
            return Err(ClientError::OtherNetwork {
                service: Some(status.network),
            });
        }
        Ok(status)
    }

    /// Look `handle` up, taking one of its bundles. The call names this
    /// client's network, and a service of another refuses it before it
    /// takes any bundle.
    pub async fn lookup(&self, handle: &str) -> Result<Lookup, ClientError> {
        match self
            .post::<Registered>(
                "lookup",
                serde_json::json!({ "handle": handle, "network": self.network.to_string() }),
            )
            .await
        {
            Ok(registered) if registered.last_resort => Err(ClientError::Exhausted),
            Ok(registered) => Ok(Lookup::Registered(registered)),
            Err(ClientError::Refused { status: 503, error }) if error == "exhausted" => {
                Err(ClientError::Exhausted)
            }
            Err(ClientError::Refused { status: 404, error }) if error == "not_registered" => {
                Ok(Lookup::NotRegistered)
            }
            Err(e) => Err(e),
        }
    }

    /// Who `handle` names, taking no bundle: `None` for a handle no wallet
    /// has registered.
    pub async fn key(&self, handle: &str) -> Result<Option<NameKey>, ClientError> {
        match self
            .post(
                "key",
                serde_json::json!({ "handle": handle, "network": self.network.to_string() }),
            )
            .await
        {
            Ok(key) => Ok(Some(key)),
            Err(ClientError::Refused { status: 404, error }) if error == "not_registered" => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    pub async fn account(&self, signed: &Signed) -> Result<Account, ClientError> {
        self.post("account", serde_json::to_value(signed).expect("json"))
            .await
    }

    /// Bind the account the sign-in `code` names, whose numeric id is
    /// `user_id`, to the key that signed `signed` (`register`, arguments
    /// the code, `replace` and the id).
    pub async fn register(
        &self,
        signed: &Signed,
        code: &str,
        replace: bool,
        user_id: &str,
    ) -> Result<Registration, ClientError> {
        let mut body = serde_json::to_value(signed).expect("json");
        body["code"] = code.into();
        body["replace"] = replace.into();
        body["user_id"] = user_id.into();
        self.post("register", body).await
    }

    /// Upload `bundles`; `signed` is over `bundles` with
    /// [`bundles_arguments`].
    pub async fn upload_bundles(
        &self,
        signed: &Signed,
        bundles: &Bundles,
    ) -> Result<Account, ClientError> {
        let mut body = serde_json::to_value(signed).expect("json");
        body["bundles"] = serde_json::to_value(&bundles.bundles).expect("json");
        body["last_resort"] = serde_json::to_value(&bundles.last_resort).expect("json");
        body["issued"] = serde_json::to_value(&bundles.issued).expect("json");
        body["previous"] = serde_json::to_value(&bundles.previous).expect("json");
        self.post("bundles", body).await
    }

    /// The upload hint the service keeps for the key that signed `signed`
    /// (`issued`, no arguments) under its handle's account.
    pub async fn issued(&self, signed: &Signed) -> Result<IssuedHint, ClientError> {
        self.post("issued", serde_json::to_value(signed).expect("json"))
            .await
    }

    /// Hand the service the escrow account `secret` derives, for `handle`,
    /// with the coin proof (encoded) of the one tip paid to it, which the
    /// service credits to its copy of the account before it answers: an
    /// answer means the service holds the account funded. The secret is a
    /// spending key: it goes in the body, which neither side logs. The call
    /// names this client's network, and a service of another refuses it
    /// before it reads the secret.
    pub async fn upload_escrow(
        &self,
        handle: &str,
        secret: &str,
        proof: &str,
    ) -> Result<Escrowed, ClientError> {
        self.post(
            "escrow",
            serde_json::json!({
                "handle": handle,
                "secret": secret,
                "proof": proof,
                "network": self.network.to_string(),
            }),
        )
        .await
    }

    /// One page of the tips held for the handle, those after `after`;
    /// `signed` is over `tips` with [`tips_arguments`].
    pub async fn tips(&self, signed: &Signed, after: Option<&str>) -> Result<Tips, ClientError> {
        let mut body = serde_json::to_value(signed).expect("json");
        body["after"] = after.into();
        self.post("tips", body).await
    }

    /// Ask the service to sweep `escrow` to `request`; `signed` is over
    /// `claim` with those two and `hint` as arguments.
    pub async fn claim(
        &self,
        signed: &Signed,
        escrow: &str,
        request: &str,
        hint: &str,
    ) -> Result<Claimed, ClientError> {
        let mut body = serde_json::to_value(signed).expect("json");
        body["escrow"] = escrow.into();
        body["request"] = request.into();
        body["hint"] = hint.into();
        self.post("claim", body).await
    }

    /// Tell the service the payouts of `escrows` are credited, so that it
    /// drops them; `signed` is over `received` with the escrows as
    /// arguments.
    pub async fn received(
        &self,
        signed: &Signed,
        escrows: &[String],
    ) -> Result<Received, ClientError> {
        let mut body = serde_json::to_value(signed).expect("json");
        body["escrows"] = serde_json::to_value(escrows).expect("json");
        self.post("received", body).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shielded_csv_core::resource::id::IDSeed;

    #[test]
    fn handles_are_x_handles_lowercased() {
        assert_eq!(normalise_handle("@Alice_1"), Some("alice_1".into()));
        assert_eq!(normalise_handle(" bob "), Some("bob".into()));
        assert_eq!(normalise_handle("@"), None);
        assert_eq!(normalise_handle("a b"), None);
        assert_eq!(normalise_handle("ünïcode"), None);
        assert_eq!(normalise_handle("abcdefghijklmnop"), None);
        assert_eq!(
            normalise_handle("abcdefghijklmno"),
            Some("abcdefghijklmno".into())
        );
        // The `@` comes off before the length is checked, and nothing is
        // cut short: the web app's `normaliseHandle` reads it the same way.
        assert_eq!(
            normalise_handle("@abcdefghijklmno"),
            Some("abcdefghijklmno".into())
        );
        assert_eq!(normalise_handle("@abcdefghijklmnop"), None);
        assert_eq!(normalise_handle("@@max"), None);
    }

    /// Origins read as a browser's `URL.origin` reads them, so the web app
    /// and the wallet bind what they keep to the same string.
    #[test]
    fn service_origins_are_the_browsers() {
        assert_eq!(
            service_origin("https://Faucet.Example:443/faucet/names/").as_deref(),
            Some("https://faucet.example")
        );
        assert_eq!(
            service_origin("http://127.0.0.1:8080/names").as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_ne!(
            service_origin("https://a.test/names"),
            service_origin("https://a.test:8443/names")
        );
        assert_ne!(
            service_origin("https://a.test/names"),
            service_origin("http://a.test/names")
        );
        for url in ["file:///names", "names", "data:text/plain,x", ""] {
            assert_eq!(service_origin(url), None, "{url}");
        }
    }

    #[test]
    fn display_names_lose_controls_and_direction_changes() {
        assert_eq!(
            display_name("\u{202e}Ca\u{200b}rol\u{2066}\u{200f}\u{feff}\n\u{7}"),
            "Carol"
        );
        assert_eq!(
            display_name("Tom & Jerry \u{1F600}"),
            "Tom & Jerry \u{1F600}"
        );
        assert_eq!(
            display_name(&"é".repeat(DISPLAY_NAME_CHARS + 1)),
            "é".repeat(DISPLAY_NAME_CHARS)
        );
    }

    #[test]
    fn display_names_keep_joiners_inside_and_lose_them_at_the_ends() {
        let family = "\u{1F468}\u{200d}\u{1F469}\u{200d}\u{1F467}";
        let technologist = "\u{1F9D1}\u{200d}\u{1F4BB}";
        let persian = "\u{0645}\u{06cc}\u{200c}\u{062e}\u{0648}\u{0627}\u{0647}\u{0645}";
        for name in [family, technologist, persian] {
            assert_eq!(display_name(name), name);
        }
        assert_eq!(
            display_name("\u{200d}\u{200c}\u{202e}Carol\u{200c}\u{feff}\u{200d}"),
            "Carol"
        );
        assert_eq!(
            display_name(
                "\u{200b}\u{200e}\u{200f}\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}\u{feff}"
            ),
            ""
        );
        // A cap that falls just after a joiner leaves none at the end.
        let long = format!("{}\u{200d}x", "a".repeat(DISPLAY_NAME_CHARS - 1));
        assert_eq!(display_name(&long), "a".repeat(DISPLAY_NAME_CHARS - 1));
    }

    #[test]
    fn a_signed_call_names_its_purpose_arguments_and_time() {
        let key = IDSeed([3; 32]).name_key("3");
        let network = NetworkId::unbound();
        let signed = Signed::new(&key, &network, "claim", "alice", 1_000, &["e", "r"]);
        assert_eq!(
            signed.verify(&network, "claim", &["e", "r"], 1_100),
            Some(key.derive_pubkey())
        );
        assert_eq!(
            signed.verify(&network, "claim", &["e", "other"], 1_100),
            None
        );
        assert_eq!(signed.verify(&network, "tips", &["e", "r"], 1_100), None);
        assert_eq!(
            signed.verify(&network, "claim", &["e", "r"], 1_000 + FRESHNESS_SECS + 1),
            None
        );
        let renamed = Signed {
            handle: "bob".into(),
            ..signed
        };
        assert_eq!(renamed.verify(&network, "claim", &["e", "r"], 1_000), None);
    }

    /// A call signed by a wallet of network A verifies for no names service
    /// of network B, whichever network it names, and the unbound identity
    /// of tests is no wildcard between them.
    #[test]
    fn a_signed_call_verifies_on_its_own_network_alone() {
        let key = IDSeed([3; 32]).name_key("3");
        let a = NetworkId([0xaa; 32]);
        let b = NetworkId([0xbb; 32]);
        let signed = Signed::new(&key, &a, "claim", "alice", 1_000, &["e"]);
        assert!(signed.names_network(&a) && !signed.names_network(&b));
        assert_eq!(
            signed.verify(&a, "claim", &["e"], 1_000),
            Some(key.derive_pubkey())
        );
        assert_eq!(signed.verify(&b, "claim", &["e"], 1_000), None);
        // Naming B does not make A's signature B's.
        let relabelled = Signed {
            network: b.to_string(),
            ..signed.clone()
        };
        assert!(relabelled.names_network(&b));
        assert_eq!(relabelled.verify(&b, "claim", &["e"], 1_000), None);
        assert_eq!(
            signed.verify(&NetworkId::unbound(), "claim", &["e"], 1_000),
            None
        );
        let unbound = Signed::new(&key, &NetworkId::unbound(), "claim", "alice", 1_000, &["e"]);
        assert_eq!(unbound.verify(&a, "claim", &["e"], 1_000), None);
    }
}
