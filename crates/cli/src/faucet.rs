//! `glass faucet`: a wallet run as a service that pays new users.
//!
//! The faucet's wallet is minted a fixed total once, when it is created
//! (unbacked demo issuance, like `wallet mint`), and pays each social login
//! a fixed amount at most once a day (UTC). The limit is on the login — the
//! provider and the account's id there — not on the wallet paid, and the
//! faucet cannot tell which login a claim is: an account signs in once
//! every thirty days for that period's claim tokens, one a day, issued blind
//! ([`tokens`]), and a claim redeems the day's token with no sign-in.
//!
//! ```text
//! GET /status                         { amount, balance, providers, issuer, today, token_keys }
//! GET /login/{provider}?tokens=T&first=D  to the provider's login, with PKCE and a state
//! GET /callback/{provider}?code&state the provider's answer: put the token requests T,
//!                                     for the thirty days from D, on record for the
//!                                     account, back to the app with ?faucet=<outcome>
//! POST /tokens { tokens, first }      the token responses to requests on record
//! POST /redeem { token, request }     spend today's token: pay the request
//! ```
//!
//! With `[faucet.google_private]`, an account can also join without the
//! faucet seeing it ([`private_google`]): the browser proves it holds a
//! Google ID token for the faucet's client and a nonce the faucet issued.
//!
//! ```text
//! POST /private/google/nonce { tokens: T, first: D }   { nonce, expiry } for the sign-in
//! POST /private/google/join  { tokens: T, first: D, expiry, proof, public_inputs }
//!                                            put T on record for the proved account
//! ```
//!
//! A login is the OAuth 2.0 authorization-code flow with PKCE (the `oauth2`
//! crate). It starts only from a page of the faucet's own site, as far as
//! the browser's `Sec-Fetch-Site` tells, so a link elsewhere cannot start
//! one for token requests of its choice. The `state` names the login in
//! memory, for ten minutes, and is also set as a cookie, so a callback in
//! another browser than the one that started the login is refused (login
//! CSRF). The payment is the wallet's
//! own `pay`, to the courier the request names, which must be the faucet's
//! courier; it returns once the publisher has accepted the sigil, and a
//! background loop ratchets on it and delivers the proof once it lands.
//! Since a wallet signs one sigil at a time, a claim made while the last
//! payout is still landing waits for it.
//!
//! With `[faucet] welcome_addr`, the faucet also welcomes new wallets, on a
//! listener of its own that binds only a loopback address, for the wallet
//! app's server on the same host (web/server.js) and nothing public:
//!
//! ```text
//! POST /welcome { request }           202 once queued, to be paid welcome_amount
//! ```
//!
//! The server asks only for a wallet its captcha let be made; the faucet
//! cannot tell who made it. It pays at most one welcome per recipient
//! address (a previous claim's payout to that address also counts), and bounds
//! the queue's length. Welcomes are paid in batches, many payees on one sigil, each
//! time no payout is landing and no claim is waiting.

pub mod private_google;
pub mod tokens;

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Args;
use oauth2::basic::BasicClient;
use oauth2::url::Url;
use oauth2::{
    AuthType, AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointNotSet,
    EndpointSet, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope, TokenResponse, TokenUrl,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant as RecoveryInstant;

use glass_core::account::BalanceError;
use glass_core::hash::Digest as AddressDigest;
use glass_core::resource::value::Value;
use glass_node::config::{Config, FaucetSection, ProviderSection};
use glass_wallet::faucet_tokens::DayKey;
use glass_wallet::request::{Chain, PaymentRequest};
use glass_wallet::service::{DeliveryBatch, Error, Recipient};
use glass_wallet::storage::FileStorage;
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{Direction, Network, Status, Wallet, WalletError, WalletService};

use crate::wallet::NetworkArgs;
use private_google::{GoogleKeys, HttpVerifier, PrivateGoogle};
use tokens::{Issuer, Redeemer, Refused, Rejected, Secret};

#[derive(Args, Debug)]
pub struct FaucetArgs {
    /// The shared `glass_coins.toml` config file: the faucet reads
    /// `[faucet]`, and its wallet the same as `glass wallet` does.
    #[arg(long)]
    config: Option<PathBuf>,
    #[command(flatten)]
    network: NetworkArgs,
}

/// How long a claim may wait for the faucet's last payout to land.
const WAIT: Duration = Duration::from_secs(120);
/// How often the faucet asks after its payouts.
const POLL: Duration = Duration::from_secs(5);
/// How long a started login stays valid.
const LOGIN_TTL: Duration = Duration::from_secs(600);
/// The most logins under way at once; a new one beyond it drops the oldest.
const MAX_LOGINS: usize = 10_000;
/// The most welcomes queued; beyond them the faucet refuses more.
pub const MAX_WELCOMES: usize = 1_000;
/// The most welcomes paid on one sigil.
pub const WELCOME_BATCH: usize = 100;
const COOKIE: &str = "glass_faucet_state";

/// A provider's own endpoints and what the faucet asks of it: `user_id` is
/// where its user-info answer holds the account's stable id (a JSON
/// pointer).
struct Defaults {
    name: &'static str,
    auth_url: &'static str,
    token_url: &'static str,
    userinfo_url: &'static str,
    scopes: &'static [&'static str],
    user_id: &'static str,
    /// X takes a confidential client's credentials only in a Basic header;
    /// GitHub only in the body.
    auth_type: AuthType,
}

const PROVIDERS: [Defaults; 3] = [
    Defaults {
        name: "github",
        auth_url: "https://github.com/login/oauth/authorize",
        token_url: "https://github.com/login/oauth/access_token",
        userinfo_url: "https://api.github.com/user",
        scopes: &[],
        user_id: "/id",
        auth_type: AuthType::RequestBody,
    },
    Defaults {
        name: "google",
        auth_url: "https://accounts.google.com/o/oauth2/v2/auth",
        token_url: "https://oauth2.googleapis.com/token",
        userinfo_url: "https://openidconnect.googleapis.com/v1/userinfo",
        scopes: &["openid"],
        user_id: "/sub",
        auth_type: AuthType::RequestBody,
    },
    Defaults {
        name: "x",
        auth_url: "https://x.com/i/oauth2/authorize",
        token_url: "https://api.x.com/2/oauth2/token",
        userinfo_url: "https://api.x.com/2/users/me",
        scopes: &["users.read", "tweet.read"],
        user_id: "/data/id",
        auth_type: AuthType::BasicAuth,
    },
];

type Client = BasicClient<EndpointSet, EndpointNotSet, EndpointNotSet, EndpointNotSet, EndpointSet>;

struct Provider {
    name: &'static str,
    client: Client,
    userinfo_url: String,
    scopes: &'static [&'static str],
    user_id: &'static str,
}

/// A login under way, by its `state`.
struct Login {
    provider: &'static str,
    /// The wallet's token requests, one for each day of the period from
    /// `first`.
    requests: Vec<u8>,
    first: u32,
    verifier: PkceCodeVerifier,
    expires: Instant,
}

/// The logins under way, at most [`MAX_LOGINS`], each until it expires.
#[derive(Default)]
struct Logins(HashMap<String, Login>);

impl Logins {
    /// Keep `login` under `state`, dropping the oldest login when too many
    /// are under way: whoever starts many logins only cuts the others
    /// short, and does not lock them out.
    fn insert(&mut self, state: String, login: Login, now: Instant) {
        self.0.retain(|_, login| login.expires > now);
        if self.0.len() >= MAX_LOGINS
            && let Some(oldest) = self
                .0
                .iter()
                .min_by_key(|(_, login)| login.expires)
                .map(|(state, _)| state.clone())
        {
            self.0.remove(&oldest);
        }
        self.0.insert(state, login);
    }

    /// The login under `state`, once, if it has not expired.
    fn take(&mut self, state: &str, now: Instant) -> Option<Login> {
        self.0.remove(state).filter(|login| login.expires > now)
    }
}

/// How a login ended, as the app reads it back: `?faucet=<code>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The account's token requests are on record: `POST /tokens` answers
    /// them. `provider` is the login's, which the app's requests depend on.
    Issued { provider: &'static str },
    /// This account has a period running for another wallet; it
    /// may sign in again at `next` (Unix seconds).
    Claimed { next: u64 },
    /// No such login under way here: expired, used, cut short by newer
    /// ones, or started in another browser.
    Expired,
    /// The provider did not sign the user in.
    Denied,
    /// Not token requests for a period starting now.
    Request,
    /// The provider failed, or the record could not be written.
    Failed,
}

impl Outcome {
    fn code(self) -> &'static str {
        match self {
            Outcome::Issued { .. } => "issued",
            Outcome::Claimed { .. } => "claimed",
            Outcome::Expired => "expired",
            Outcome::Denied => "denied",
            Outcome::Request => "request",
            Outcome::Failed => "failed",
        }
    }
}

/// How a private sign-in ended: a login's outcome, or why its proof was not
/// taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrivateOutcome {
    Join(Outcome),
    Rejected(private_google::Rejected),
}

impl PrivateOutcome {
    fn code(self) -> &'static str {
        use private_google::Rejected::*;
        match self {
            PrivateOutcome::Join(outcome) => outcome.code(),
            PrivateOutcome::Rejected(Shape) => "request",
            PrivateOutcome::Rejected(Client) => "client",
            PrivateOutcome::Rejected(Expired | Nonce) => "expired",
            PrivateOutcome::Rejected(Key) => "key",
            PrivateOutcome::Rejected(Proof) => "proof",
            PrivateOutcome::Rejected(Unavailable) => "failed",
        }
    }

    fn status(self) -> StatusCode {
        use private_google::Rejected::*;
        match self {
            PrivateOutcome::Join(Outcome::Issued { .. }) => StatusCode::OK,
            PrivateOutcome::Join(Outcome::Claimed { .. }) => StatusCode::CONFLICT,
            PrivateOutcome::Join(Outcome::Failed) | PrivateOutcome::Rejected(Unavailable) => {
                StatusCode::BAD_GATEWAY
            }
            PrivateOutcome::Join(_) | PrivateOutcome::Rejected(Shape | Expired | Nonce) => {
                StatusCode::BAD_REQUEST
            }
            PrivateOutcome::Rejected(Client | Key | Proof) => StatusCode::FORBIDDEN,
        }
    }
}

/// How redeeming a token ended: the `outcome` of `POST /redeem`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redeemed {
    /// Paid: the coins arrive once the payout lands.
    Paid,
    /// The token was redeemed already, or is being redeemed.
    Spent,
    /// Not a token of this faucet's for today.
    Token,
    /// Not a payment request for this network, naming the faucet's courier
    /// and no other amount.
    Request,
    /// The faucet holds less than a claim.
    Empty,
    /// The last payout did not land in time.
    Busy,
    /// The network failed.
    Failed,
}

impl Redeemed {
    fn code(self) -> &'static str {
        match self {
            Redeemed::Paid => "paid",
            Redeemed::Spent => "spent",
            Redeemed::Token => "token",
            Redeemed::Request => "request",
            Redeemed::Empty => "empty",
            Redeemed::Busy => "busy",
            Redeemed::Failed => "failed",
        }
    }

    fn status(self) -> StatusCode {
        match self {
            Redeemed::Paid => StatusCode::OK,
            Redeemed::Spent => StatusCode::CONFLICT,
            Redeemed::Token | Redeemed::Request => StatusCode::BAD_REQUEST,
            Redeemed::Empty | Redeemed::Busy => StatusCode::SERVICE_UNAVAILABLE,
            Redeemed::Failed => StatusCode::BAD_GATEWAY,
        }
    }
}

/// Why a welcome was not queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unwelcome {
    /// Not a payment request for this network, naming the faucet's courier
    /// and no other amount than a welcome's.
    Request,
    /// The faucet holds less than a welcome.
    Empty,
    /// [`MAX_WELCOMES`] welcomes or proof-recovery addresses are queued already.
    Full,
}

/// Retry state belonging to one explicit recovery request. Preparation
/// failures have their own bound and never consume the HTTP-upload budget.
struct RecoveryProgress {
    batch: DeliveryBatch,
    upload_rounds: u8,
    preparation_failures: u8,
    preparation_failed_at: Option<RecoveryInstant>,
}

impl RecoveryProgress {
    fn new(batch: DeliveryBatch) -> Self {
        Self {
            batch,
            upload_rounds: 0,
            preparation_failures: 0,
            preparation_failed_at: None,
        }
    }

    fn preparation_expired(&self) -> bool {
        self.preparation_failures >= 12
            || self
                .preparation_failed_at
                .is_some_and(|first| first.elapsed() >= WAIT)
    }
}

/// The faucet's admission state for an accepted welcome. It describes the
/// sender only: none of these establishes that the recipient credited it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WelcomeStatus {
    /// Newly queued.
    New,
    /// Already queued, or paid with a proof not yet delivered.
    Pending,
    /// Paid and delivered; proof re-delivery was scheduled.
    Redelivering,
}

/// The welcome queue and the addresses the faucet's wallet has paid: its
/// sent history, kept as a set so a welcome checks it without the wallet.
/// One lock covers both, so a payout moves a payee from the queue to `paid`
/// at once and a retry crossing it sees one or the other.
#[derive(Default)]
struct Welcomes {
    queue: VecDeque<PaymentRequest>,
    queued: HashSet<AddressDigest>,
    paid: HashSet<AddressDigest>,
    /// Paid addresses with a sent transfer not yet Delivered: their first
    /// delivery is still under way, so a retry reports it as pending.
    undelivered: HashSet<AddressDigest>,
    /// Explicit recovery requests for already-made payments. Bounded and
    /// coalesced by address; each transfer completes independently.
    redeliver: HashMap<AddressDigest, u64>,
    recovery_sequence: u64,
    recovery_started: HashMap<AddressDigest, RecoveryInstant>,
    recovery_due: HashMap<AddressDigest, RecoveryInstant>,
    recovery_progress: HashMap<AddressDigest, RecoveryProgress>,
}

impl Welcomes {
    fn request_recovery(&mut self, address: AddressDigest) -> Result<(), Unwelcome> {
        self.expire_recovery();
        // An active request already covers this address. Do not restart its
        // completed transfers or reset its attempt budget during an upload.
        if self.redeliver.contains_key(&address) {
            return Ok(());
        }
        if self.redeliver.len() >= MAX_WELCOMES {
            return Err(Unwelcome::Full);
        }
        // Queueing spends neither an attempt nor the execution deadline.
        self.recovery_due.insert(address, RecoveryInstant::now());
        self.recovery_sequence = self.recovery_sequence.wrapping_add(1);
        self.redeliver.insert(address, self.recovery_sequence);
        Ok(())
    }

    fn expire_recovery(&mut self) {
        self.redeliver.retain(|address, _| {
            self.recovery_started
                .get(address)
                .is_none_or(|start| start.elapsed() < WAIT)
                && !self
                    .recovery_progress
                    .get(address)
                    .is_some_and(RecoveryProgress::preparation_expired)
        });
        self.recovery_started
            .retain(|address, _| self.redeliver.contains_key(address));
        self.recovery_progress
            .retain(|address, _| self.redeliver.contains_key(address));
        self.recovery_due
            .retain(|address, _| self.redeliver.contains_key(address));
    }

    /// Preparation-only backoff must not slow normal delivery. A due request
    /// without a known preparation failure can need an HTTP-upload turn.
    fn has_ready_recovery(&mut self) -> bool {
        self.expire_recovery();
        self.redeliver.keys().any(|address| {
            self.recovery_due
                .get(address)
                .is_some_and(|due| *due <= RecoveryInstant::now())
                && self
                    .recovery_progress
                    .get(address)
                    .is_none_or(|progress| progress.preparation_failed_at.is_none())
        })
    }

    fn finish_recovery(
        &mut self,
        requested: &HashMap<AddressDigest, u64>,
        completed: &HashSet<AddressDigest>,
    ) {
        // A new request may arrive after this upload completed but before
        // other addresses in the batch finish. Its newer generation survives.
        self.redeliver.retain(|address, generation| {
            !completed.contains(address) || requested.get(address) != Some(generation)
        });
    }

    /// Record the payees of `wallet`'s sent transfers from position `from`.
    /// Only that range is read: a payment made since cannot be Delivered
    /// yet, and older ones change status only through [`undelivered`].
    fn record_paid(&mut self, wallet: &WalletService, from: usize) {
        for t in &wallet.history()[from..] {
            if t.direction == Direction::Sent {
                self.paid.insert(t.counterparty.0);
                if t.status != Status::Delivered {
                    self.undelivered.insert(t.counterparty.0);
                }
            }
        }
    }
}

/// The payees of `wallet` still awaiting a first delivery. Built before the
/// welcome queue's lock is taken, so admission never waits on this scan; the
/// caller holds the wallet, so no payment is recorded in between.
fn undelivered(wallet: &WalletService) -> HashSet<AddressDigest> {
    wallet
        .history()
        .iter()
        .filter(|t| t.direction == Direction::Sent && t.status != Status::Delivered)
        .map(|t| t.counterparty.0)
        .collect()
}

pub struct Faucet {
    wallet: Mutex<WalletService>,
    /// The wallet's balance after its last payout, for `/status` to read
    /// without waiting for a payout under way.
    balance: AtomicU64,
    /// What nullifiers are keyed with and day keys derive from.
    secret: Secret,
    issuer: Issuer,
    redeemer: Redeemer,
    /// The faucet's name as a token issuer: its public URL.
    issuer_name: String,
    /// The day keys published today, derived once a day.
    day_keys: std::sync::Mutex<Option<(u32, Vec<DayKey>)>>,
    logins: std::sync::Mutex<Logins>,
    providers: Vec<Provider>,
    /// The private Google sign-in, if configured.
    private_google: Option<PrivateGoogle>,
    http: reqwest::Client,
    chain: Chain,
    amount: Value,
    /// Welcomes queued, to be paid `welcome_amount` each by
    /// [`Self::pay_welcomes`], which `welcomed` wakes, and the addresses
    /// already paid. Never held across an await, so a welcome is answered
    /// at once even while a payout holds the wallet.
    welcomes: std::sync::Mutex<Welcomes>,
    welcomed: Notify,
    delivery_due: Notify,
    recovery_generation: AtomicU64,
    delivering: Mutex<()>,
    welcome_amount: Value,
    welcome_addr: Option<SocketAddr>,
    /// Claims waiting to pay: welcomes give way to them.
    claiming: AtomicUsize,
    courier: String,
    app: Url,
    /// Whether the faucet is served over https, so its cookie is `Secure`.
    secure: bool,
}

#[derive(Deserialize)]
struct LoginQuery {
    /// The wallet's token requests for the period, in hex.
    tokens: String,
    /// The period's first day.
    first: u32,
}

#[derive(Deserialize)]
struct TokensBody {
    tokens: String,
    /// The day the first request is for.
    first: u32,
}

#[derive(Deserialize)]
struct PrivateJoinBody {
    tokens: String,
    first: u32,
    expiry: u64,
    proof: String,
    public_inputs: Vec<String>,
}

/// What `/status` says of the private Google sign-in.
#[derive(Serialize)]
struct PrivateGoogleStatus {
    /// The OAuth client the browser signs in to.
    client_id: String,
    /// Google's authorization endpoint.
    auth_url: String,
    /// Where Google's signing keys are read.
    keys_url: String,
}

#[derive(Deserialize)]
struct RedeemBody {
    token: String,
    request: String,
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct WelcomeBody {
    request: String,
}

#[derive(Serialize)]
struct StatusBody {
    amount: u64,
    balance: u64,
    providers: Vec<&'static str>,
    /// The name this faucet's tokens are issued under.
    issuer: String,
    /// The day a claim made now spends a token of.
    today: u32,
    /// The days a period may cover as of today, each with the key its
    /// tokens are signed with: twenty-nine days back to twenty-nine on.
    token_keys: Vec<DayKey>,
    /// The private Google sign-in, or `null` when it is not offered.
    private_google: Option<PrivateGoogleStatus>,
    welcome_amount: Option<u64>,
    welcome_available: bool,
}

/// Wait from the end of the last pass, so slow uploads never accumulate
/// missed timer ticks. Explicit recovery requests still wake immediately.
async fn wait_for_delivery(delivery_due: &Notify) {
    tokio::select! {
        () = tokio::time::sleep(POLL) => {},
        () = delivery_due.notified() => {},
    }
}

pub async fn run(args: FaucetArgs) -> anyhow::Result<()> {
    let file = Config::load(args.config.as_deref())?;
    let network = args.network.network(&file)?;
    let faucet = Arc::new(Faucet::open(network, &file.faucet).await?);
    let settling = faucet.clone();
    tokio::spawn(async move {
        let mut poll = tokio::time::interval(POLL);
        loop {
            tokio::select! {
                _ = poll.tick() => {},
                () = settling.welcomed.notified() => {}
            }
            settling.settle_account().await;
            settling.pay_welcomes().await;
        }
    });
    let delivering = faucet.clone();
    tokio::spawn(async move {
        loop {
            delivering.deliver_pending().await;
            wait_for_delivery(&delivering.delivery_due).await;
        }
    });
    if let Some(addr) = faucet.welcome_addr {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("binding the faucet's welcomes to {addr}"))?;
        println!("faucet welcomes on http://{addr}");
        let router = welcome_router(faucet.clone());
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, router).await {
                eprintln!("faucet: the welcome listener stopped: {e}");
            }
        });
    }
    let addr = file.faucet.addr.as_deref().unwrap_or("127.0.0.1:8140");
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding the faucet to {addr}"))?;
    println!("faucet listening on http://{addr}");
    axum::serve(listener, router(faucet)).await?;
    Ok(())
}

pub fn router(faucet: Arc<Faucet>) -> Router {
    Router::new()
        .route("/health", get(|| async { "OK" }))
        .route("/status", get(status))
        .route("/login/{provider}", get(login))
        .route("/callback/{provider}", get(callback))
        .route("/tokens", post(issue))
        .route("/redeem", post(redeem))
        .route("/private/google/nonce", post(private_nonce))
        .route("/private/google/join", post(private_join))
        .layer(glass_node::rpc::cors())
        .with_state(faucet)
}

/// The welcome listener's routes, apart from [`router`]'s, which a proxy
/// serves publicly.
pub fn welcome_router(faucet: Arc<Faucet>) -> Router {
    Router::new()
        .route("/welcome", post(welcome))
        .with_state(faucet)
}

/// Rename the faucet's `wallet/` directory, which it cannot resume, to a
/// timestamped sibling inside `data_dir`: `wallet.bak-<unix seconds>`, like
/// the deploy's `node.bak-<time>`.
fn set_aside(dir: &std::path::Path) -> anyhow::Result<PathBuf> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let aside = dir.with_file_name(format!("wallet.bak-{secs}"));
    std::fs::rename(dir, &aside).with_context(|| format!("setting aside {}", dir.display()))?;
    Ok(aside)
}

/// An exclusive lock on `<data_dir>/faucet.lock`, held while the faucet
/// opens or sets aside its `wallet/` directory. Creates `data_dir` if need
/// be. Fails at once if another faucet holds it.
fn lock_data_dir(data_dir: &std::path::Path) -> anyhow::Result<std::fs::File> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("creating {}", data_dir.display()))?;
    let path = data_dir.join("faucet.lock");
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    lock.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => anyhow::anyhow!(
            "another faucet is starting from {}: it holds {}",
            data_dir.display(),
            path.display()
        ),
        std::fs::TryLockError::Error(e) => e.into(),
    })?;
    Ok(lock)
}

impl Faucet {
    /// Open the faucet's wallet in `[faucet] data_dir`, or create it and mint
    /// it `total`, and the providers whose client id and secret are set.
    pub async fn open(network: Network, section: &FaucetSection) -> anyhow::Result<Self> {
        let url = section
            .url
            .as_deref()
            .context("[faucet] url is required: the providers send users back to it")?
            .trim_end_matches('/');
        let app = Url::parse(
            section
                .app
                .as_deref()
                .context("[faucet] app is required: claims return to it")?,
        )
        .context("parsing [faucet] app")?;
        let courier = section
            .courier
            .clone()
            .or(network.courier.clone())
            .context("the faucet delivers through a courier: set [faucet] courier")?;
        let sections = [&section.github, &section.google, &section.x];
        let mut providers = Vec::new();
        for (defaults, section) in PROVIDERS.iter().zip(sections) {
            if let Some(provider) = provider(defaults, section, url)? {
                providers.push(provider);
            }
        }
        let welcome_addr = match &section.welcome_addr {
            Some(addr) => {
                let addr: SocketAddr = addr.parse().context("parsing [faucet] welcome_addr")?;
                anyhow::ensure!(
                    addr.ip().is_loopback(),
                    "[faucet] welcome_addr must be a loopback address: anyone who reaches it \
                     is paid"
                );
                Some(addr)
            }
            None => None,
        };
        let private = &section.google_private;
        let private_google = match (&private.client_id, &private.verifier) {
            (Some(client_id), Some(verifier)) => Some(PrivateGoogle::new(
                client_id.clone(),
                private.auth_url.as_deref(),
                GoogleKeys::new(private.keys_url.as_deref())?,
                Box::new(HttpVerifier::new(verifier)?),
            )),
            (None, None) => None,
            _ => anyhow::bail!("[faucet.google_private] needs both client_id and verifier"),
        };
        anyhow::ensure!(
            !providers.is_empty() || private_google.is_some() || welcome_addr.is_some(),
            "no login provider is configured: set client_id and client_secret in [faucet.github], \
             [faucet.google] or [faucet.x], [faucet.google_private], or welcome_addr"
        );

        let data_dir = section
            .data_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(".data/faucet"));
        // The wallet and its claims live in a subdirectory, so that setting
        // them aside and the lock below stay inside `data_dir`: the faucet
        // needs write access to that directory only, not to its parent.
        let dir = data_dir.join("wallet");
        let keyfile = dir.join("wallet.bin");
        let chain = network.chain;
        // Held for the rest of this function, so two starts cannot both
        // find an older keyfile and one rename the other's fresh directory
        // away. It sits in `data_dir`, beside `wallet/`, which may be renamed
        // under it; the running wallet is then guarded by its own keyfile
        // lock as usual.
        let _dir_lock = lock_data_dir(&data_dir)?;
        let mut wallet = if keyfile.exists() {
            // A keyfile format bump (a protocol change) leaves the faucet's
            // wallet unreadable, like every other wallet's. It held demo
            // coins only, so rather than stay down until an operator moves
            // it aside, set `wallet/` aside — the claims with it —
            // and start afresh, as the node does with a data directory it
            // cannot resume. Only the leading format tells an older keyfile
            // from a corrupt one: corruption that leaves it intact stops the
            // faucet, corruption of that one integer cannot be told apart,
            // and either way nothing is deleted.
            if Wallet::keyfile_is_older(&std::fs::read(&keyfile)?) {
                let aside = set_aside(&dir)?;
                println!(
                    "the faucet's wallet was saved by an older version; moved {} to {} and \
                     starting afresh",
                    dir.display(),
                    aside.display()
                );
                WalletService::create(
                    network,
                    ReqwestTransport::shared(),
                    Box::new(FileStorage::open(&keyfile)?),
                )
                .await?
                .0
            } else {
                WalletService::open(
                    network,
                    ReqwestTransport::shared(),
                    Box::new(FileStorage::open(&keyfile)?),
                )
                .await?
            }
        } else {
            WalletService::create(
                network,
                ReqwestTransport::shared(),
                Box::new(FileStorage::open(&keyfile)?),
            )
            .await?
            .0
        };
        // Once, into a wallet that never held coins: a crash between its
        // creation and the mint leaves one.
        if wallet.balance() == Value(0) && wallet.history().is_empty() {
            let total = Value(section.total.unwrap_or(2_100_000_000_000_000));
            wallet.mint(total).await?;
            println!(
                "minted {} into the faucet's new wallet (unbacked demo issuance)",
                total.0
            );
        }
        let secret = Secret::open(&FileStorage::open(dir.join("tokens.key"))?).await?;
        let issuer = Issuer::open(FileStorage::open(dir.join("issued.json"))?).await?;
        let redeemer = Redeemer::open(FileStorage::open(dir.join("spent.json"))?, url).await?;
        let amount = Value(section.amount.unwrap_or(100));
        let welcome_amount = Value(section.welcome_amount.unwrap_or(5));
        anyhow::ensure!(
            welcome_amount.0 > 0,
            "[faucet] welcome_amount must be above 0"
        );
        let mut names: Vec<_> = providers.iter().map(|p| p.name).collect();
        if private_google.is_some() {
            names.push(private_google::PROVIDER);
        }
        println!(
            "faucet: balance {}, {} a claim, logins {}, {}",
            wallet.balance().0,
            amount.0,
            if names.is_empty() {
                "none".into()
            } else {
                names.join(", ")
            },
            match welcome_addr {
                Some(_) => format!("{} a welcome", welcome_amount.0),
                None => "no welcomes".into(),
            }
        );
        let mut welcomes = Welcomes::default();
        welcomes.record_paid(&wallet, 0);
        Ok(Self {
            balance: AtomicU64::new(wallet.balance().0),
            wallet: Mutex::new(wallet),
            secret,
            issuer,
            redeemer,
            issuer_name: url.to_owned(),
            day_keys: Default::default(),
            logins: Default::default(),
            providers,
            private_google,
            // The token and user-info calls follow no redirect, as the
            // oauth2 crate asks of its HTTP client.
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .user_agent("glass-faucet")
                .timeout(Duration::from_secs(15))
                .build()?,
            chain,
            amount,
            welcomes: std::sync::Mutex::new(welcomes),
            welcomed: Notify::new(),
            delivery_due: Notify::new(),
            recovery_generation: AtomicU64::new(0),
            delivering: Mutex::new(()),
            welcome_amount,
            welcome_addr,
            claiming: AtomicUsize::new(0),
            courier,
            app,
            secure: url.starts_with("https://"),
        })
    }

    fn provider(&self, name: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.name == name)
    }

    /// The login cookie, `Secure` when the faucet is served over https.
    fn cookie(&self, state: &str, max_age: u64) -> String {
        let secure = if self.secure { " Secure;" } else { "" };
        format!("{COOKIE}={state}; Path=/; Max-Age={max_age}; HttpOnly;{secure} SameSite=Lax")
    }

    /// The app, with the login's outcome.
    fn back(&self, outcome: Outcome) -> Redirect {
        let mut url = self.app.clone();
        url.query_pairs_mut().append_pair("faucet", outcome.code());
        match outcome {
            Outcome::Claimed { next } => {
                url.query_pairs_mut().append_pair("next", &next.to_string());
            }
            Outcome::Issued { provider } => {
                url.query_pairs_mut().append_pair("provider", provider);
            }
            _ => {}
        }
        Redirect::to(url.as_str())
    }

    /// The day keys published on `today`, derived on the day's first use.
    fn day_keys(&self, today: u32) -> Vec<DayKey> {
        let mut kept = self.day_keys.lock().unwrap();
        match &*kept {
            Some((of, keys)) if *of == today => keys.clone(),
            _ => {
                let keys = tokens::day_keys(&self.secret, today);
                *kept = Some((today, keys.clone()));
                keys
            }
        }
    }

    /// The token requests `tokens` (hex) of a sign-in whose period starts
    /// on `first`: one for each of its days, and `first` today, or
    /// yesterday for a sign-in begun just before midnight.
    fn period(tokens: &str, first: u32, today: u32) -> Option<Vec<u8>> {
        if first > today || first + 1 < today {
            return None;
        }
        hex::decode(tokens)
            .ok()
            .filter(|requests| tokens::well_formed(requests))
    }

    /// The payment request a claim or welcome pays, if the faucet can pay
    /// it `amount`.
    fn payable(&self, request: &str, amount: Value) -> Option<PaymentRequest> {
        let request = PaymentRequest::parse(request, self.chain).ok()?;
        (request.courier.as_deref() == Some(&self.courier)
            && request.amount_to_pay(Some(amount)).is_ok())
        .then_some(request)
    }

    /// Finish a login: the provider's answer to `state`, checked against the
    /// browser's `cookie`, then the account's token requests put on record.
    /// The account's id is used for its nullifier and kept nowhere.
    async fn finish(&self, provider: &str, cookie: Option<&str>, query: CallbackQuery) -> Outcome {
        let Some(state) = query.state.filter(|state| Some(state.as_str()) == cookie) else {
            return Outcome::Expired;
        };
        let Some(login) = self.logins.lock().unwrap().take(&state, Instant::now()) else {
            return Outcome::Expired;
        };
        let Some(provider) = self.provider(provider).filter(|p| p.name == login.provider) else {
            return Outcome::Expired;
        };
        let (None, Some(code)) = (query.error, query.code) else {
            return Outcome::Denied;
        };
        let user = match self.user(provider, code, login.verifier).await {
            Ok(user) => user,
            Err(e) => {
                eprintln!("faucet: {} login failed: {e:#}", provider.name);
                return Outcome::Failed;
            }
        };
        // Where the private Google sign-in is offered, the Google login
        // files its account as that sign-in would: one account, one period.
        let user = match (&self.private_google, provider.name) {
            (Some(google), private_google::ACCOUNT) => match google.tag(&user).await {
                Ok(tag) => tag,
                Err(e) => {
                    eprintln!("faucet: could not tag a Google account: {e:#}");
                    return Outcome::Failed;
                }
            },
            _ => user,
        };
        self.admit(provider.name, &user, &login.requests, login.first)
            .await
    }

    /// What every way to join ends in: `requests`, for the period from
    /// `first`, put on record for the account `user` of `provider`.
    async fn admit(
        &self,
        provider: &'static str,
        user: &str,
        requests: &[u8],
        first: u32,
    ) -> Outcome {
        let nullifier = tokens::nullifier(&self.secret, provider, user);
        let today = tokens::day_of(now());
        match self.issuer.admit(&nullifier, requests, first, today).await {
            Ok(Ok(())) => Outcome::Issued { provider },
            Ok(Err(Refused::Issued { next })) => Outcome::Claimed { next },
            Err(e) => {
                eprintln!("faucet: {e:#}");
                Outcome::Failed
            }
        }
    }

    /// The nonce a private Google sign-in for the token requests `tokens`
    /// (hex), for the period from `first`, carries, and when it expires;
    /// `None` for requests that are not a period starting now.
    fn private_nonce(&self, tokens: &str, first: u32) -> Option<(String, u64)> {
        let now = now();
        let requests = Self::period(tokens, first, tokens::day_of(now))?;
        let expiry = now + private_google::NONCE_TTL;
        Some((self.secret.sign_in_nonce(&requests, first, expiry), expiry))
    }

    /// Finish a private Google sign-in: check the proof and what it shows,
    /// then put the token requests on record under the proved account.
    async fn join_private(&self, google: &PrivateGoogle, body: PrivateJoinBody) -> PrivateOutcome {
        let now = now();
        let Some(requests) = Self::period(&body.tokens, body.first, tokens::day_of(now)) else {
            return PrivateOutcome::Join(Outcome::Request);
        };
        let nonce = self
            .secret
            .sign_in_nonce(&requests, body.first, body.expiry);
        let account = match google
            .account(&body.proof, &body.public_inputs, &nonce, body.expiry, now)
            .await
        {
            Ok(account) => account,
            Err(rejected) => return PrivateOutcome::Rejected(rejected),
        };
        PrivateOutcome::Join(
            self.admit(private_google::ACCOUNT, &account, &requests, body.first)
                .await,
        )
    }

    /// The signed-in account's id: the code exchanged for a token, which
    /// reads the provider's user info.
    async fn user(
        &self,
        provider: &Provider,
        code: String,
        verifier: PkceCodeVerifier,
    ) -> anyhow::Result<String> {
        let token = provider
            .client
            .exchange_code(AuthorizationCode::new(code))
            .set_pkce_verifier(verifier)
            .request_async(&self.http)
            .await
            .context("exchanging the code")?;
        let info: serde_json::Value = self
            .http
            .get(&provider.userinfo_url)
            .bearer_auth(token.access_token().secret())
            .header(header::ACCEPT, "application/json")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .context("reading the user info")?;
        match info.pointer(provider.user_id) {
            Some(serde_json::Value::String(id)) => Ok(id.clone()),
            Some(serde_json::Value::Number(id)) => Ok(id.to_string()),
            _ => anyhow::bail!("the user info has no id at {}", provider.user_id),
        }
    }

    /// Spend `token`, today's, on a claim paying `request`. The token is
    /// held in memory first, so two at once pay once, and recorded once a
    /// coin is made, or released if none was.
    pub async fn redeem(&self, token: &str, request: &str) -> Redeemed {
        let Some(request) = self.payable(request, self.amount) else {
            return Redeemed::Request;
        };
        let Ok(token) = hex::decode(token) else {
            return Redeemed::Token;
        };
        let today = tokens::day_of(now());
        let nonce = match self.redeemer.reserve(&self.secret, &token, today).await {
            Ok(nonce) => nonce,
            Err(Rejected::Token) => return Redeemed::Token,
            Err(Rejected::Spent) => return Redeemed::Spent,
        };
        let (outcome, paid) = self.pay(request).await;
        if !paid {
            self.redeemer.release(&nonce);
            return outcome;
        }
        if let Err(e) = self.redeemer.paid(&nonce).await {
            eprintln!("faucet: could not record a spent token: {e:#}");
        }
        outcome
    }

    /// Pay one claim, waiting up to [`WAIT`] for the last payout to land;
    /// with whether a coin was made, which the wallet then publishes, now
    /// or later ([`Self::settle`]).
    async fn pay(&self, request: PaymentRequest) -> (Redeemed, bool) {
        self.claiming.fetch_add(1, Ordering::Relaxed);
        let outcome = self.pay_claim(request).await;
        self.claiming.fetch_sub(1, Ordering::Relaxed);
        outcome
    }

    async fn pay_claim(&self, request: PaymentRequest) -> (Redeemed, bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            let mut wallet = self.wallet.lock().await;
            let made = wallet.history().len();
            let recipient = Recipient {
                to: request.clone(),
                amount: Some(self.amount),
                destination: None,
            };
            let result = wallet.pay_deferred(vec![recipient]).await;
            let paid = wallet.history().len() > made;
            if paid {
                // Before the wallet is released, so a welcome batch after
                // this claim skips its payee.
                self.welcomes.lock().unwrap().record_paid(&wallet, made);
            }
            self.balance.store(wallet.balance().0, Ordering::Relaxed);
            match result {
                Ok(_) => {
                    return (Redeemed::Paid, true);
                }
                Err(Error::Wallet(WalletError::PublicationPending))
                    if Instant::now() < deadline => {}
                Err(Error::Wallet(WalletError::PublicationPending)) => {
                    return (Redeemed::Busy, false);
                }
                Err(Error::Balance(BalanceError::InsufficientBalance)) => {
                    return (Redeemed::Empty, false);
                }
                Err(e) => {
                    eprintln!("faucet: a payout failed: {e}");
                    return (
                        if paid {
                            Redeemed::Paid
                        } else {
                            Redeemed::Failed
                        },
                        paid,
                    );
                }
            }
            drop(wallet);
            tokio::time::sleep(POLL).await;
        }
    }

    /// Queue a welcome paying `request`, if the faucet holds enough for it
    /// and every welcome queued before it; how many are queued with it.
    /// Retries for an address already queued or paid are accepted without
    /// another payment. A paid address schedules re-delivery of its existing
    /// proofs, including delivered ones that may have expired at the courier.
    /// Sent history persists the payment decision across restarts.
    /// Never waits for the wallet: a payout under way does not delay it.
    pub fn queue_welcome(&self, request: &str) -> Result<usize, Unwelcome> {
        self.queue_welcome_status(request).map(|(queued, _)| queued)
    }

    /// Admission status describes sender state, never recipient receipt.
    pub fn queue_welcome_status(&self, request: &str) -> Result<(usize, WelcomeStatus), Unwelcome> {
        let request = self
            .payable(request, self.welcome_amount)
            .ok_or(Unwelcome::Request)?;
        // Under the queue's lock, which a batch paid holds while it takes
        // its welcomes off the queue into `paid`.
        let mut welcomes = self.welcomes.lock().unwrap();
        if welcomes.paid.contains(&request.address.0) {
            welcomes.request_recovery(request.address.0)?;
            // Publish while holding the queue lock so concurrent admissions
            // cannot overwrite a newer generation with an older one.
            self.recovery_generation
                .store(welcomes.recovery_sequence, Ordering::Relaxed);
            // A payment whose first delivery is under way is still pending:
            // recovery only replays proofs already Delivered.
            let status = if welcomes.undelivered.contains(&request.address.0) {
                WelcomeStatus::Pending
            } else {
                WelcomeStatus::Redelivering
            };
            drop(welcomes);
            self.delivery_due.notify_one();
            return Ok((0, status));
        }
        if welcomes.queued.contains(&request.address.0) {
            return Ok((welcomes.queue.len(), WelcomeStatus::Pending));
        }
        if welcomes.queue.len() >= MAX_WELCOMES {
            return Err(Unwelcome::Full);
        }
        let reserved = self
            .welcome_amount
            .0
            .saturating_mul(welcomes.queue.len() as u64 + 1);
        if self.balance.load(Ordering::Relaxed) < reserved {
            return Err(Unwelcome::Empty);
        }
        welcomes.queued.insert(request.address.0);
        welcomes.queue.push_back(request);
        let queued = welcomes.queue.len();
        drop(welcomes);
        self.welcomed.notify_one();
        Ok((queued, WelcomeStatus::New))
    }

    /// Pay the welcomes queued, up to [`WELCOME_BATCH`] on one sigil and no
    /// more than the faucet holds, unless the last payout is still landing
    /// or a claim waits to pay: then they wait for the next call. Those paid
    /// leave the queue, as do those that made no coin (the payment failed
    /// before any coin was made), and all of them once the faucet cannot pay
    /// one (claims took what they had reserved).
    pub async fn pay_welcomes(&self) {
        let mut wallet = self.wallet.lock().await;
        if wallet.ratchet_pending() || self.claiming.load(Ordering::Relaxed) > 0 {
            return;
        }
        let affordable =
            usize::try_from(wallet.balance().0 / self.welcome_amount.0).unwrap_or(usize::MAX);
        let recipients: Vec<_> = {
            let mut guard = self.welcomes.lock().unwrap();
            let Welcomes {
                queue,
                queued,
                paid,
                ..
            } = &mut *guard;
            // A claim may have paid a payee since it was queued.
            queue.retain(|to| !paid.contains(&to.address.0));
            queued.retain(|address| !paid.contains(address));
            if affordable == 0 && !queue.is_empty() {
                eprintln!(
                    "faucet: too few coins left; {} welcomes dropped",
                    queue.len()
                );
                queue.clear();
                queued.clear();
            }
            queue
                .iter()
                .take(WELCOME_BATCH.min(affordable))
                .map(|to| Recipient {
                    to: to.clone(),
                    amount: Some(self.welcome_amount),
                    destination: None,
                })
                .collect()
        };
        if recipients.is_empty() {
            return;
        }
        let count = recipients.len();
        let made = wallet.history().len();
        let result = wallet.pay_deferred(recipients).await;
        {
            let mut welcomes = self.welcomes.lock().unwrap();
            for _ in 0..count {
                let to = welcomes.queue.pop_front().unwrap();
                welcomes.queued.remove(&to.address.0);
            }
            welcomes.record_paid(&wallet, made);
            self.balance.store(wallet.balance().0, Ordering::Relaxed);
        }
        match result {
            Ok(_) => {
                println!("faucet: welcomed {count} on one sigil");
            }
            Err(e) if wallet.history().len() > made => {
                eprintln!("faucet: publishing {count} welcomes: {e}");
            }
            Err(e) => eprintln!("faucet: {count} welcomes not paid: {e}"),
        }
    }

    /// Carry the payouts on: publish what was made and not accepted, ratchet
    /// on the sigil once it lands, and deliver every proof not yet taken.
    pub async fn settle(&self) {
        self.settle_account().await;
        self.deliver_pending().await;
    }

    async fn settle_account(&self) {
        let mut wallet = self.wallet.lock().await;
        let unpublished = wallet
            .history()
            .iter()
            .any(|t| t.direction == Direction::Sent && t.status == Status::Pending);
        if (unpublished || (wallet.ratchet_pending() && !wallet.holds_receipt()))
            && let Err(e) = wallet.publish().await
        {
            eprintln!("faucet: publishing payouts: {e}");
        }
        if wallet.ratchet_pending()
            && let Err(e) = wallet.ratchet().await
        {
            eprintln!("faucet: ratcheting: {e}");
        }
    }

    async fn deliver_pending(&self) {
        // Serialize upload workers, not wallet operations. Neither proof
        // preparation nor recording a result holds the wallet during HTTP.
        let _delivering = self.delivering.lock().await;
        let requested = {
            let mut welcomes = self.welcomes.lock().unwrap();
            welcomes.expire_recovery();
            welcomes.redeliver.clone()
        };
        let mut normal = {
            let wallet = self.wallet.lock().await;
            let mut welcomes = self.welcomes.lock().unwrap();
            welcomes.expire_recovery();
            // Freeze recovery membership once, retaining only transfer IDs.
            // Payments created later for the same address use normal delivery.
            let mut new_batches: HashMap<_, Vec<u64>> = requested
                .iter()
                .filter(|(address, generation)| {
                    welcomes.redeliver.get(*address) == Some(*generation)
                        && !welcomes.recovery_progress.contains_key(*address)
                })
                .map(|(address, _)| (*address, Vec::new()))
                .collect();
            for transfer in wallet
                .history()
                .iter()
                .filter(|t| t.direction == Direction::Sent)
            {
                // First deliveries remain ordinary work even if their
                // recipient has requested recovery. Only acknowledged payouts
                // need this explicit replay path.
                if transfer.status == Status::Delivered
                    && let Some(ids) = new_batches.get_mut(&transfer.counterparty.0)
                {
                    ids.push(transfer.id);
                }
            }
            for (address, ids) in new_batches {
                welcomes
                    .recovery_progress
                    .insert(address, RecoveryProgress::new(DeliveryBatch::new(ids)));
            }
            DeliveryBatch::new(
                wallet
                    .history()
                    .iter()
                    .filter(|t| {
                        t.direction == Direction::Sent
                            && matches!(t.status, Status::Confirmed | Status::DeliveryFailed)
                    })
                    .map(|t| t.id),
            )
        };
        let mut completed = HashSet::new();
        let mut scheduled: Vec<_> = requested.keys().copied().collect();
        {
            let welcomes = self.welcomes.lock().unwrap();
            // Old queued work precedes later requests and newly scheduled retries.
            scheduled.sort_by_key(|address| {
                (
                    welcomes.recovery_due.get(address).copied(),
                    requested[address],
                )
            });
        }
        let recovery_turn = RecoveryInstant::now();
        for address in &scheduled {
            if recovery_turn.elapsed() >= POLL {
                break;
            }
            // Earlier uploads may have used up this request's entire budget.
            // Recheck the live generation too: admission can expire and
            // replace requests while the worker is uploading other proofs.
            let started = {
                let mut welcomes = self.welcomes.lock().unwrap();
                welcomes.expire_recovery();
                if welcomes.redeliver.get(address) != requested.get(address) {
                    continue;
                }
                if welcomes.recovery_due[address] > RecoveryInstant::now() {
                    continue;
                }
                welcomes.recovery_started.get(address).copied()
            };
            let Some(mut progress) = self
                .welcomes
                .lock()
                .unwrap()
                .recovery_progress
                .remove(address)
            else {
                continue;
            };
            let upload_state = std::sync::Mutex::new((started, false));
            let failures = WalletService::deliver_shared_observed(
                || self.wallet.lock(),
                &mut progress.batch,
                || {
                    upload_state
                        .lock()
                        .unwrap()
                        .0
                        .is_none_or(|start| start.elapsed() < WAIT)
                        && recovery_turn.elapsed() < POLL
                },
                || {
                    // Start the budget only when an HTTP upload actually starts,
                    // after proof preparation and all wallet-lock waits.
                    let mut welcomes = self.welcomes.lock().unwrap();
                    let first = *welcomes
                        .recovery_started
                        .entry(*address)
                        .or_insert_with(RecoveryInstant::now);
                    *upload_state.lock().unwrap() = (Some(first), true);
                },
            )
            .await;
            let preparation_failed = !upload_state.lock().unwrap().1 && !failures.is_empty();
            for (id, e) in failures {
                eprintln!("faucet: recovering payout {id}: {e}");
            }
            let (started, uploaded) = *upload_state.lock().unwrap();
            // Twelve attempts or two minutes, whichever comes first. A later
            // explicit request can start a new recovery without another coin.
            let mut welcomes = self.welcomes.lock().unwrap();
            // Coalesced requests share progress; a request admitted after
            // expiry has its own budget and must not inherit this old batch.
            if welcomes.redeliver.get(address) != requested.get(address) {
                continue;
            }
            progress.upload_rounds += u8::from(uploaded);
            if uploaded {
                progress.preparation_failures = 0;
                progress.preparation_failed_at = None;
            } else if preparation_failed {
                progress.preparation_failures += 1;
                progress
                    .preparation_failed_at
                    .get_or_insert_with(RecoveryInstant::now);
            }
            if progress.batch.is_empty()
                || progress.upload_rounds >= 12
                || progress.preparation_expired()
                || started.is_some_and(|start| start.elapsed() >= WAIT)
            {
                completed.insert(*address);
            } else {
                welcomes
                    .recovery_due
                    .insert(*address, RecoveryInstant::now() + POLL);
                welcomes.recovery_progress.insert(*address, progress);
            }
        }
        {
            let mut welcomes = self.welcomes.lock().unwrap();
            welcomes.finish_recovery(&requested, &completed);
            welcomes.expire_recovery();
        }
        // Decide once, when this turn first reaches its time budget. A long
        // uncontended batch must not rescan the recovery maps under the
        // welcome-queue lock before every remaining upload. A cheap generation
        // check lets newly admitted work end the turn without another scan.
        // Existing retry deadlines are due by this first scan: retry backoff
        // and the normal-turn budget both use POLL. In-flight uploads still
        // finish before yielding.
        let normal_turn = RecoveryInstant::now();
        let recovery_generation = self.recovery_generation.load(Ordering::Relaxed);
        let yield_to_recovery = std::sync::OnceLock::new();
        for (id, e) in WalletService::deliver_shared_while(
            || self.wallet.lock(),
            &mut normal,
            || {
                normal_turn.elapsed() < POLL
                    || (!*yield_to_recovery
                        .get_or_init(|| self.welcomes.lock().unwrap().has_ready_recovery())
                        && self.recovery_generation.load(Ordering::Relaxed) == recovery_generation)
            },
        )
        .await
        {
            eprintln!("faucet: delivering payout {id}: {e}");
        }
        let wallet = self.wallet.lock().await;
        let undelivered = undelivered(&wallet);
        self.welcomes.lock().unwrap().undelivered = undelivered;
    }
}

/// The provider `section` configures, if its client id is set.
fn provider(
    defaults: &Defaults,
    section: &ProviderSection,
    url: &str,
) -> anyhow::Result<Option<Provider>> {
    let name = defaults.name;
    let Some(id) = section.client_id.clone() else {
        return Ok(None);
    };
    let env = format!("GLASS_FAUCET_{}_SECRET", name.to_uppercase());
    let secret = section
        .client_secret
        .clone()
        .or_else(|| std::env::var(&env).ok())
        .with_context(|| format!("[faucet.{name}] client_secret, or {env}, is required"))?;
    let endpoint = |set: &Option<String>, default: &str| set.clone().unwrap_or(default.into());
    let client = BasicClient::new(ClientId::new(id))
        .set_client_secret(ClientSecret::new(secret))
        .set_auth_uri(AuthUrl::new(endpoint(
            &section.auth_url,
            defaults.auth_url,
        ))?)
        .set_token_uri(TokenUrl::new(endpoint(
            &section.token_url,
            defaults.token_url,
        ))?)
        .set_redirect_uri(RedirectUrl::new(format!("{url}/callback/{name}"))?)
        .set_auth_type(defaults.auth_type.clone());
    Ok(Some(Provider {
        name,
        client,
        userinfo_url: endpoint(&section.userinfo_url, defaults.userinfo_url),
        scopes: defaults.scopes,
        user_id: defaults.user_id,
    }))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
}

async fn status(State(faucet): State<Arc<Faucet>>) -> Json<StatusBody> {
    // Before the welcome queue's lock: the first call of a day derives its
    // keys.
    let today = tokens::day_of(now());
    let token_keys = faucet.day_keys(today);
    let welcomes = faucet.welcomes.lock().unwrap();
    let reserved = faucet
        .welcome_amount
        .0
        .saturating_mul(welcomes.queue.len() as u64 + 1);
    Json(StatusBody {
        issuer: faucet.issuer_name.clone(),
        today,
        token_keys,
        private_google: faucet
            .private_google
            .as_ref()
            .map(|google| PrivateGoogleStatus {
                client_id: google.client_id().to_owned(),
                auth_url: google.auth_url().to_owned(),
                keys_url: google.keys_url().to_owned(),
            }),
        welcome_available: faucet.welcome_addr.is_some()
            && welcomes.queue.len() < MAX_WELCOMES
            && faucet.balance.load(Ordering::Relaxed) >= reserved,
        amount: faucet.amount.0,
        balance: faucet.balance.load(Ordering::Relaxed),
        providers: faucet.providers.iter().map(|p| p.name).collect(),
        welcome_amount: faucet.welcome_addr.map(|_| faucet.welcome_amount.0),
    })
}

/// Start a login with `provider` for the wallet's token requests.
async fn login(
    State(faucet): State<Arc<Faucet>>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    Query(query): Query<LoginQuery>,
) -> Response {
    // A user already signed in at the provider may pass its login at once,
    // so a link on another site would spend their period on its own requests.
    // A browser too old to send the header is let through.
    if headers
        .get("sec-fetch-site")
        .is_some_and(|site| site != "same-origin" && site != "same-site")
    {
        return (StatusCode::FORBIDDEN, "a login starts from the wallet app").into_response();
    }
    let Some(provider) = faucet.provider(&provider) else {
        return (StatusCode::NOT_FOUND, "no such login").into_response();
    };
    let Some(requests) = Faucet::period(&query.tokens, query.first, tokens::day_of(now())) else {
        return faucet.back(Outcome::Request).into_response();
    };
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let (url, state) = provider
        .client
        .authorize_url(CsrfToken::new_random)
        .add_scopes(provider.scopes.iter().map(|s| Scope::new(s.to_string())))
        .set_pkce_challenge(challenge)
        .url();
    let login = Login {
        provider: provider.name,
        requests,
        first: query.first,
        verifier,
        expires: Instant::now() + LOGIN_TTL,
    };
    let state = state.secret().clone();
    let cookie = faucet.cookie(&state, LOGIN_TTL.as_secs());
    faucet
        .logins
        .lock()
        .unwrap()
        .insert(state, login, Instant::now());
    ([(header::SET_COOKIE, cookie)], Redirect::to(url.as_str())).into_response()
}

/// Queue a welcome for the wallet app's server.
async fn welcome(State(faucet): State<Arc<Faucet>>, Json(body): Json<WelcomeBody>) -> Response {
    let (status, error) = match faucet.queue_welcome_status(&body.request) {
        Ok((queued, payment_status)) => {
            return (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "queued": queued, "payment_status": payment_status })),
            )
                .into_response();
        }
        Err(Unwelcome::Request) => (StatusCode::BAD_REQUEST, "request"),
        Err(Unwelcome::Empty) => (StatusCode::SERVICE_UNAVAILABLE, "empty"),
        Err(Unwelcome::Full) => (StatusCode::SERVICE_UNAVAILABLE, "full"),
    };
    (status, Json(serde_json::json!({ "error": error }))).into_response()
}

async fn callback(
    State(faucet): State<Arc<Faucet>>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let cookie = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE)?.strip_prefix('='));
    // In a task of its own, so a browser that leaves does not cancel the
    // login halfway through its record.
    let cookie = cookie.map(str::to_owned);
    let finishing = faucet.clone();
    let outcome =
        tokio::spawn(async move { finishing.finish(&provider, cookie.as_deref(), query).await })
            .await
            .unwrap_or(Outcome::Failed);
    let clear = faucet.cookie("", 0);
    ([(header::SET_COOKIE, clear)], faucet.back(outcome)).into_response()
}

/// Answer token requests on record: `{ start, tokens }`, the day the
/// period started and the responses in hex. `404` for requests no sign-in
/// put on record, or whose period is over. The responses are of use only to
/// the wallet whose seed blinded the requests.
async fn issue(State(faucet): State<Arc<Faucet>>, Json(body): Json<TokensBody>) -> Response {
    let today = tokens::day_of(now());
    let signed = match hex::decode(&body.tokens) {
        Ok(requests) => {
            faucet
                .issuer
                .sign(&faucet.secret, &requests, body.first, today)
                .await
        }
        Err(_) => None,
    };
    match signed {
        Some((start, responses)) => {
            Json(serde_json::json!({ "start": start, "tokens": hex::encode(responses) }))
                .into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "unknown" })),
        )
            .into_response(),
    }
}

fn no_private_login() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "error": "no such login" })),
    )
        .into_response()
}

/// Issue the nonce a private Google sign-in for these token requests
/// carries: `{ nonce, expiry }`.
async fn private_nonce(
    State(faucet): State<Arc<Faucet>>,
    Json(body): Json<TokensBody>,
) -> Response {
    if faucet.private_google.is_none() {
        return no_private_login();
    }
    match faucet.private_nonce(&body.tokens, body.first) {
        Some((nonce, expiry)) => {
            Json(serde_json::json!({ "nonce": nonce, "expiry": expiry })).into_response()
        }
        None => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "request" })),
        )
            .into_response(),
    }
}

/// Finish a private Google sign-in: `{ outcome }`, with `next` when the
/// account has another wallet's requests on record.
async fn private_join(
    State(faucet): State<Arc<Faucet>>,
    Json(body): Json<PrivateJoinBody>,
) -> Response {
    if faucet.private_google.is_none() {
        return no_private_login();
    }
    // In a task of its own, so a browser that leaves does not cancel the
    // sign-in halfway through its record.
    let joining = faucet.clone();
    let outcome = tokio::spawn(async move {
        let google = joining.private_google.as_ref().expect("checked above");
        joining.join_private(google, body).await
    })
    .await
    .unwrap_or(PrivateOutcome::Join(Outcome::Failed));
    let mut answer = serde_json::json!({ "outcome": outcome.code() });
    if let PrivateOutcome::Join(Outcome::Claimed { next }) = outcome {
        answer["next"] = next.into();
    }
    (outcome.status(), Json(answer)).into_response()
}

/// Spend today's token on a claim: `{ outcome }`.
async fn redeem(State(faucet): State<Arc<Faucet>>, Json(body): Json<RedeemBody>) -> Response {
    // In a task of its own, so a client that leaves while the claim waits
    // for a payout does not cancel it halfway, leaving the token held as
    // being paid until a restart.
    let redeeming = faucet.clone();
    let outcome = tokio::spawn(async move { redeeming.redeem(&body.token, &body.request).await })
        .await
        .unwrap_or(Redeemed::Failed);
    (
        outcome.status(),
        Json(serde_json::json!({ "outcome": outcome.code() })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_upload_acknowledgement_cannot_erase_a_newer_recovery_request() {
        let mut welcomes = Welcomes::default();
        let address = [7u8; 32];
        welcomes.request_recovery(address).unwrap();
        let uploading = welcomes.redeliver.clone();
        welcomes
            .recovery_started
            .insert(address, RecoveryInstant::now() - WAIT);
        welcomes.request_recovery(address).unwrap();
        let completed = HashSet::from([address]);
        welcomes.finish_recovery(&uploading, &completed);
        assert!(welcomes.redeliver.contains_key(&address));
        let latest = welcomes.redeliver.clone();
        welcomes.finish_recovery(&latest, &completed);
        assert!(welcomes.redeliver.is_empty());
    }

    #[test]
    fn requests_during_an_upload_coalesce_without_restarting_recovery() {
        let mut welcomes = Welcomes::default();
        let address = [8u8; 32];
        welcomes.request_recovery(address).unwrap();
        let uploading = welcomes.redeliver.clone();
        welcomes
            .recovery_started
            .insert(address, RecoveryInstant::now());
        let started = welcomes.recovery_started[&address];
        welcomes.request_recovery(address).unwrap();
        assert_eq!(welcomes.redeliver, uploading);
        assert_eq!(welcomes.recovery_started[&address], started);
        welcomes.finish_recovery(&uploading, &HashSet::from([address]));
        assert!(welcomes.redeliver.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn slow_delivery_does_not_accumulate_retry_ticks() {
        let due = Notify::new();
        // A slow pass uses up many polling periods before scheduling its wait.
        tokio::time::advance(POLL * 12).await;
        assert!(
            tokio::time::timeout(POLL - Duration::from_millis(1), wait_for_delivery(&due))
                .await
                .is_err()
        );
        due.notify_one();
        assert!(
            tokio::time::timeout(Duration::from_millis(1), wait_for_delivery(&due))
                .await
                .is_ok()
        );
    }

    #[test]
    fn expired_recovery_releases_admission_capacity() {
        let mut welcomes = Welcomes::default();
        for n in 0..MAX_WELCOMES {
            let mut address = [0; 32];
            address[..8].copy_from_slice(&(n as u64).to_le_bytes());
            welcomes.request_recovery(address).unwrap();
        }
        assert_eq!(welcomes.request_recovery([255; 32]), Err(Unwelcome::Full));
        for address in welcomes.redeliver.keys() {
            welcomes
                .recovery_started
                .insert(*address, RecoveryInstant::now() - WAIT);
        }
        welcomes.request_recovery([255; 32]).unwrap();
        assert_eq!(welcomes.redeliver.len(), 1);
        assert!(welcomes.recovery_started.is_empty());
        assert_eq!(welcomes.recovery_due.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn queued_recovery_does_not_expire_before_its_first_attempt() {
        let mut welcomes = Welcomes::default();
        let address = [9; 32];
        welcomes.request_recovery(address).unwrap();
        tokio::time::advance(WAIT * 2).await;
        welcomes.expire_recovery();
        assert!(welcomes.redeliver.contains_key(&address));
        assert!(!welcomes.recovery_started.contains_key(&address));
        assert!(welcomes.recovery_due[&address] <= RecoveryInstant::now());
    }

    #[tokio::test(start_paused = true)]
    async fn preparation_deadline_releases_a_recovery_without_any_http_attempt() {
        let mut welcomes = Welcomes::default();
        let address = [10; 32];
        welcomes.request_recovery(address).unwrap();
        let mut progress = RecoveryProgress::new(DeliveryBatch::new([0]));
        progress.preparation_failures = 1;
        progress.preparation_failed_at = Some(RecoveryInstant::now());
        welcomes.recovery_progress.insert(address, progress);
        tokio::time::advance(WAIT).await;
        welcomes.expire_recovery();
        assert!(!welcomes.redeliver.contains_key(&address));
        assert!(welcomes.recovery_progress.is_empty());
        assert!(welcomes.recovery_started.is_empty());
        assert!(welcomes.recovery_due.is_empty());
    }

    #[test]
    fn due_uploads_and_fresh_recoveries_can_yield_normal_delivery() {
        let mut welcomes = Welcomes::default();
        let address = [11; 32];
        welcomes.request_recovery(address).unwrap();
        assert!(welcomes.has_ready_recovery());
        welcomes
            .recovery_started
            .insert(address, RecoveryInstant::now());
        welcomes
            .recovery_due
            .insert(address, RecoveryInstant::now() + POLL);
        assert!(!welcomes.has_ready_recovery());
        welcomes
            .recovery_due
            .insert(address, RecoveryInstant::now());
        assert!(welcomes.has_ready_recovery());
        let mut progress = RecoveryProgress::new(DeliveryBatch::new([0]));
        progress.preparation_failures = 1;
        progress.preparation_failed_at = Some(RecoveryInstant::now());
        welcomes.recovery_progress.insert(address, progress);
        assert!(
            !welcomes.has_ready_recovery(),
            "a later preparation failure must not throttle normal delivery after earlier uploads"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn proof_preparation_failures_are_bounded_without_spending_upload_budget() {
        use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE};
        use glass_wallet::storage::MemoryStorage;
        let dir = std::env::temp_dir().join(format!("glass-proof-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let network = Network {
            publisher: "http://127.0.0.1:1".into(),
            courier: Some("http://127.0.0.1:1".into()),
            vrpc: None,
            archive: None,
            backup: None,
            chain: Chain::Local,
            validator: None,
            publisher_key: None,
            validator_url: None,
            consensus: Consensus::new(MAX_ANCHOR_AGE, MAX_ANCHOR_AGE),
            explorer: None,
            bridge: None,
            bridge_key: None,
        };
        let section = FaucetSection {
            url: Some("http://127.0.0.1:1".into()),
            app: Some("https://app.test/".into()),
            data_dir: Some(dir.clone()),
            total: Some(5),
            welcome_addr: Some("127.0.0.1:0".into()),
            ..Default::default()
        };
        let faucet = Faucet::open(network.clone(), &section).await.unwrap();
        let (mut recipient, _) = WalletService::create(
            network,
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap();
        let request = recipient.new_request(None, None).await.unwrap();
        {
            let mut wallet = faucet.wallet.lock().await;
            wallet
                .create_outgoing_coin(&request, Value(5))
                .await
                .unwrap();
            assert!(wallet.record_delivery(0, true).await.is_err());
            faucet.welcomes.lock().unwrap().record_paid(&wallet, 0);
        }
        // The coin exists but cannot be proven until it is finalized. There
        // is no upload to fail and no DeliveryFailed status to rescue it.
        // Its first delivery is still under way, so the retry is pending.
        assert_eq!(
            faucet.queue_welcome_status(&request.encode().unwrap()),
            Ok((0, WelcomeStatus::Pending))
        );
        tokio::time::timeout(Duration::from_millis(100), faucet.delivery_due.notified())
            .await
            .unwrap();
        faucet.welcomes.lock().unwrap().recovery_progress.insert(
            request.address.0,
            RecoveryProgress::new(DeliveryBatch::new([0])),
        );
        faucet.deliver_pending().await;
        assert!(
            faucet
                .welcomes
                .lock()
                .unwrap()
                .redeliver
                .contains_key(&request.address.0)
        );
        for n in 0..16 {
            faucet
                .welcomes
                .lock()
                .unwrap()
                .request_recovery([n; 32])
                .unwrap();
            faucet.deliver_pending().await;
            assert_eq!(
                faucet.welcomes.lock().unwrap().recovery_progress[&request.address.0].upload_rounds,
                0,
                "unrelated wake-ups must not spend this recovery's attempts"
            );
        }
        tokio::time::advance(POLL).await;
        {
            let mut welcomes = faucet.welcomes.lock().unwrap();
            assert_eq!(
                welcomes.recovery_progress[&request.address.0].preparation_failures,
                1
            );
            assert!(
                !welcomes.has_ready_recovery(),
                "a preparation-only retry must not throttle normal delivery even when due"
            );
        }
        faucet.deliver_pending().await;
        assert!(
            faucet
                .welcomes
                .lock()
                .unwrap()
                .redeliver
                .contains_key(&request.address.0)
        );
        for _ in 2..12 {
            tokio::time::advance(POLL).await;
            faucet.deliver_pending().await;
        }
        let welcomes = faucet.welcomes.lock().unwrap();
        assert!(
            welcomes.redeliver.is_empty(),
            "twelve preparation failures release admission capacity"
        );
        assert!(!welcomes.recovery_progress.contains_key(&request.address.0));
        assert!(!welcomes.recovery_started.contains_key(&request.address.0));
        drop(welcomes);
        assert_eq!(
            faucet.queue_welcome_status(&request.encode().unwrap()),
            Ok((0, WelcomeStatus::Pending)),
            "an undelivered payment stays pending after recovery gives up"
        );
        drop(faucet);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn login(provider: &'static str, expires: Instant) -> Login {
        Login {
            provider,
            requests: Vec::new(),
            first: 0,
            verifier: PkceCodeVerifier::new("v".repeat(43)),
            expires,
        }
    }

    #[test]
    fn a_login_is_taken_once_and_not_after_it_expires() {
        let start = Instant::now();
        let mut logins = Logins::default();
        logins.insert("a".into(), login("github", start + LOGIN_TTL), start);
        logins.insert("b".into(), login("github", start + LOGIN_TTL), start);
        assert!(logins.take("unknown", start).is_none());
        assert!(logins.take("a", start).is_some());
        assert!(logins.take("a", start).is_none());
        assert!(logins.take("b", start + LOGIN_TTL).is_none());
    }

    #[test]
    fn logins_are_bounded_by_dropping_the_oldest() {
        let start = Instant::now();
        let mut logins = Logins::default();
        let expires = |i: usize| start + LOGIN_TTL + Duration::from_millis(i as u64);
        for i in 0..MAX_LOGINS {
            logins.insert(i.to_string(), login("x", expires(i)), start);
        }
        logins.insert("one more".into(), login("x", expires(MAX_LOGINS)), start);
        assert_eq!(logins.0.len(), MAX_LOGINS);
        assert!(logins.take("0", start).is_none());
        assert!(logins.take("1", start).is_some());
        assert!(logins.take("one more", start).is_some());
        // Expired ones make room.
        let later = start + LOGIN_TTL * 2;
        logins.insert("later".into(), login("x", later + LOGIN_TTL), later);
        assert_eq!(logins.0.len(), 1);
    }
}
