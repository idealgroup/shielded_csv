//! `glass faucet`: a wallet run as a service that pays new users.
//!
//! The faucet's wallet is minted a fixed total once, when it is created
//! (unbacked demo issuance, like `wallet mint`), and pays each social login
//! a fixed amount at most once every 24 hours. The limit is on the login —
//! the provider and the account's id there — not on the wallet paid.
//!
//! ```text
//! GET /status                         { amount, balance, providers }
//! GET /login/{provider}?request=R     to the provider's login, with PKCE and a state
//! GET /callback/{provider}?code&state the provider's answer: check the limit, pay R,
//!                                     back to the app with ?faucet=<outcome>
//! ```
//!
//! A login is the OAuth 2.0 authorization-code flow with PKCE (the `oauth2`
//! crate). It starts only from a page of the faucet's own site, as far as
//! the browser's `Sec-Fetch-Site` tells, so a link elsewhere cannot start
//! one paying a request of its choice. The `state` names the login in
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
//! address (a previous login payout to that address also counts), and bounds
//! the queue's length. Welcomes are paid in batches, many payees on one sigil, each
//! time no payout is landing and no claim is waiting.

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
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, Notify};

use glass_core::account::BalanceError;
use glass_core::hash::Digest as AddressDigest;
use glass_core::resource::value::Value;
use glass_node::config::{Config, FaucetSection, ProviderSection};
use glass_wallet::request::{Chain, PaymentRequest};
use glass_wallet::service::{Destination, Error, Recipient};
use glass_wallet::storage::{FileStorage, Storage};
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{Direction, Network, Status, Wallet, WalletError, WalletService};

use crate::wallet::NetworkArgs;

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
/// How long a login waits between claims.
pub const DAY: u64 = 24 * 60 * 60;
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
    request: PaymentRequest,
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

/// When each login last claimed, in Unix seconds, keyed by the provider and
/// a hash of the account's id there; only the last day's are kept. A claim
/// still paying is held apart and not written out, so a restart before it
/// paid does not count it.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Claims {
    paid: HashMap<String, u64>,
    #[serde(skip)]
    paying: HashMap<String, u64>,
}

impl Claims {
    pub fn key(provider: &str, user: &str) -> String {
        format!(
            "{provider}:{}",
            hex::encode(Sha256::digest(user.as_bytes()))
        )
    }

    /// Start a claim by `key` at `now`, unless it claimed within the last
    /// day or is claiming: then the time it may claim again.
    pub fn claim(&mut self, key: &str, now: u64) -> Result<(), u64> {
        self.paid.retain(|_, last| *last + DAY > now);
        if let Some(last) = self.paid.get(key).or(self.paying.get(key)) {
            return Err(last + DAY);
        }
        self.paying.insert(key.to_owned(), now);
        Ok(())
    }

    /// The claim by `key` made a coin: it is recorded, from when it started.
    pub fn paid(&mut self, key: &str) {
        if let Some(at) = self.paying.remove(key) {
            self.paid.insert(key.to_owned(), at);
        }
    }

    /// Take back a claim nothing was paid for.
    pub fn unclaim(&mut self, key: &str) {
        self.paying.remove(key);
    }
}

/// How a claim ended, as the app reads it back: `?faucet=<code>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Paid: the coins arrive once the payout lands.
    Paid,
    /// This login claimed within the last day; it may claim again at `next`
    /// (Unix seconds).
    Claimed { next: u64 },
    /// The faucet holds less than a claim.
    Empty,
    /// The last payout did not land in time.
    Busy,
    /// No such login under way here: expired, used, cut short by newer
    /// ones, or started in another browser.
    Expired,
    /// The provider did not sign the user in.
    Denied,
    /// Not a payment request for this network, naming the faucet's courier
    /// and no other amount.
    Request,
    /// The provider or the network failed.
    Failed,
}

impl Outcome {
    fn code(self) -> &'static str {
        match self {
            Outcome::Paid => "paid",
            Outcome::Claimed { .. } => "claimed",
            Outcome::Empty => "empty",
            Outcome::Busy => "busy",
            Outcome::Expired => "expired",
            Outcome::Denied => "denied",
            Outcome::Request => "request",
            Outcome::Failed => "failed",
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
    /// [`MAX_WELCOMES`] are queued already.
    Full,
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
}

impl Welcomes {
    /// Record the payees of `wallet`'s sent transfers from position `from`.
    fn record_paid(&mut self, wallet: &WalletService, from: usize) {
        self.paid.extend(
            wallet.history()[from..]
                .iter()
                .filter(|t| t.direction == Direction::Sent)
                .map(|t| t.counterparty.0),
        );
    }
}

pub struct Faucet {
    wallet: Mutex<WalletService>,
    /// The wallet's balance after its last payout, for `/status` to read
    /// without waiting for a payout under way.
    balance: AtomicU64,
    claims: Mutex<Claims>,
    claims_file: FileStorage,
    logins: std::sync::Mutex<Logins>,
    providers: Vec<Provider>,
    http: reqwest::Client,
    chain: Chain,
    amount: Value,
    /// Welcomes queued, to be paid `welcome_amount` each by
    /// [`Self::pay_welcomes`], which `welcomed` wakes, and the addresses
    /// already paid. Never held across an await, so a welcome is answered
    /// at once even while a payout holds the wallet.
    welcomes: std::sync::Mutex<Welcomes>,
    welcomed: Notify,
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
    welcome_amount: Option<u64>,
    welcome_available: bool,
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
                _ = poll.tick() => settling.settle().await,
                () = settling.welcomed.notified() => {}
            }
            settling.pay_welcomes().await;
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
        anyhow::ensure!(
            !providers.is_empty() || welcome_addr.is_some(),
            "no login provider is configured: set client_id and client_secret in [faucet.github], \
             [faucet.google] or [faucet.x], or welcome_addr"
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
        let claims_file = FileStorage::open(dir.join("claims.json"))?;
        let claims = match claims_file.load().await.map_err(|e| anyhow::anyhow!(e))? {
            Some(bytes) => serde_json::from_slice(&bytes).context("reading the faucet's claims")?,
            None => Claims::default(),
        };
        let amount = Value(section.amount.unwrap_or(100));
        let welcome_amount = Value(section.welcome_amount.unwrap_or(5));
        anyhow::ensure!(
            welcome_amount.0 > 0,
            "[faucet] welcome_amount must be above 0"
        );
        let names: Vec<_> = providers.iter().map(|p| p.name).collect();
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
            claims: Mutex::new(claims),
            claims_file,
            logins: Default::default(),
            providers,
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

    /// The app, with the claim's outcome.
    fn back(&self, outcome: Outcome) -> Redirect {
        let mut url = self.app.clone();
        url.query_pairs_mut().append_pair("faucet", outcome.code());
        if let Outcome::Claimed { next } = outcome {
            url.query_pairs_mut().append_pair("next", &next.to_string());
        }
        Redirect::to(url.as_str())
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
    /// browser's `cookie`, then the claim.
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
        self.claim(&Claims::key(provider.name, &user), login.request)
            .await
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

    /// Pay `request` for the login `key`, unless it claimed within the last
    /// day. The claim is held in memory first, so two at once pay once, and
    /// recorded once a coin is made, or taken back if none was.
    async fn claim(&self, key: &str, request: PaymentRequest) -> Outcome {
        if let Err(next) = self.claims.lock().await.claim(key, now()) {
            return Outcome::Claimed { next };
        }
        let (outcome, paid) = self.pay(request).await;
        let mut claims = self.claims.lock().await;
        if !paid {
            claims.unclaim(key);
            return outcome;
        }
        claims.paid(key);
        if let Err(e) = self.save(&claims).await {
            eprintln!("faucet: could not record a claim: {e:#}");
        }
        outcome
    }

    async fn save(&self, claims: &Claims) -> anyhow::Result<()> {
        self.claims_file
            .save(&serde_json::to_vec(claims)?)
            .await
            .map_err(|e| anyhow::anyhow!(e))
    }

    /// Pay one claim, waiting up to [`WAIT`] for the last payout to land;
    /// with whether a coin was made, which the wallet then publishes, now
    /// or later ([`Self::settle`]).
    async fn pay(&self, request: PaymentRequest) -> (Outcome, bool) {
        self.claiming.fetch_add(1, Ordering::Relaxed);
        let outcome = self.pay_claim(request).await;
        self.claiming.fetch_sub(1, Ordering::Relaxed);
        outcome
    }

    async fn pay_claim(&self, request: PaymentRequest) -> (Outcome, bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            let mut wallet = self.wallet.lock().await;
            let made = wallet.history().len();
            let recipient = Recipient {
                to: request.clone(),
                amount: Some(self.amount),
                destination: None,
            };
            let result = wallet
                .pay(vec![recipient], Duration::ZERO, tokio::time::sleep)
                .await;
            let paid = wallet.history().len() > made;
            if paid {
                // Before the wallet is released, so a welcome batch after
                // this claim skips its payee.
                self.welcomes.lock().unwrap().record_paid(&wallet, made);
            }
            self.balance.store(wallet.balance().0, Ordering::Relaxed);
            match result {
                Ok(_) => {
                    wallet.announce().await;
                    return (Outcome::Paid, true);
                }
                Err(Error::Wallet(WalletError::PublicationPending))
                    if Instant::now() < deadline => {}
                Err(Error::Wallet(WalletError::PublicationPending)) => {
                    return (Outcome::Busy, false);
                }
                Err(Error::Balance(BalanceError::InsufficientBalance)) => {
                    return (Outcome::Empty, false);
                }
                Err(e) => {
                    eprintln!("faucet: a payout failed: {e}");
                    return (if paid { Outcome::Paid } else { Outcome::Failed }, paid);
                }
            }
            drop(wallet);
            tokio::time::sleep(POLL).await;
        }
    }

    /// Queue a welcome paying `request`, if the faucet holds enough for it
    /// and every welcome queued before it; how many are queued with it.
    /// Retries for an address already queued or paid are accepted without
    /// another payment. Sent history persists this decision across restarts.
    /// Never waits for the wallet: a payout under way does not delay it.
    pub fn queue_welcome(&self, request: &str) -> Result<usize, Unwelcome> {
        let request = self
            .payable(request, self.welcome_amount)
            .ok_or(Unwelcome::Request)?;
        // Under the queue's lock, which a batch paid holds while it takes
        // its welcomes off the queue into `paid`.
        let mut welcomes = self.welcomes.lock().unwrap();
        if welcomes.paid.contains(&request.address.0) {
            return Ok(0);
        }
        if welcomes.queued.contains(&request.address.0) {
            return Ok(welcomes.queue.len());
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
        Ok(queued)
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
        let result = wallet
            .pay(recipients, Duration::ZERO, tokio::time::sleep)
            .await;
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
                wallet.announce().await;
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
        let mut wallet = self.wallet.lock().await;
        let unpublished = wallet
            .history()
            .iter()
            .any(|t| t.direction == Direction::Sent && t.status == Status::Pending);
        if unpublished || (wallet.ratchet_pending() && !wallet.holds_receipt()) {
            match wallet.publish().await {
                Ok(_) => wallet.announce().await,
                Err(e) => eprintln!("faucet: publishing payouts: {e}"),
            }
        }
        if wallet.ratchet_pending()
            && let Err(e) = wallet.ratchet().await
        {
            eprintln!("faucet: ratcheting: {e}");
            return;
        }
        let undelivered: Vec<_> = wallet
            .history()
            .iter()
            .filter(|t| matches!(t.status, Status::Confirmed | Status::DeliveryFailed))
            .filter_map(|t| Some((t.id, t.courier.clone()?)))
            .collect();
        for (id, courier) in undelivered {
            if let Err(e) = wallet.deliver(id, Destination::Courier(courier)).await {
                eprintln!("faucet: delivering payout {id}: {e}");
            }
        }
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
    let welcomes = faucet.welcomes.lock().unwrap();
    let reserved = faucet
        .welcome_amount
        .0
        .saturating_mul(welcomes.queue.len() as u64 + 1);
    Json(StatusBody {
        welcome_available: faucet.welcome_addr.is_some()
            && welcomes.queue.len() < MAX_WELCOMES
            && faucet.balance.load(Ordering::Relaxed) >= reserved,
        amount: faucet.amount.0,
        balance: faucet.balance.load(Ordering::Relaxed),
        providers: faucet.providers.iter().map(|p| p.name).collect(),
        welcome_amount: faucet.welcome_addr.map(|_| faucet.welcome_amount.0),
    })
}

/// Start a login with `provider` for a claim paying `request`.
async fn login(
    State(faucet): State<Arc<Faucet>>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    Query(query): Query<LoginQuery>,
) -> Response {
    // A user already signed in at the provider may pass its login at once,
    // so a link on another site would pay its own request with their claim.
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
    let Some(request) = faucet.payable(&query.request, faucet.amount) else {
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
        request,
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
    let (status, error) = match faucet.queue_welcome(&body.request) {
        Ok(queued) => {
            return (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "queued": queued })),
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
    // In a task of its own, so a browser that leaves while the claim waits
    // for a payout does not cancel it halfway, leaving it held as paying
    // until a restart.
    let cookie = cookie.map(str::to_owned);
    let finishing = faucet.clone();
    let outcome =
        tokio::spawn(async move { finishing.finish(&provider, cookie.as_deref(), query).await })
            .await
            .unwrap_or(Outcome::Failed);
    let clear = faucet.cookie("", 0);
    ([(header::SET_COOKIE, clear)], faucet.back(outcome)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_claims_once_a_day() {
        let mut claims = Claims::default();
        let alice = Claims::key("github", "1");
        assert_eq!(claims.claim(&alice, 1_000), Ok(()));
        // Not again while it pays, nor once it paid.
        assert_eq!(claims.claim(&alice, 1_001), Err(1_000 + DAY));
        claims.paid(&alice);
        assert_eq!(claims.claim(&alice, 1_000 + DAY - 1), Err(1_000 + DAY));
        assert_eq!(claims.claim(&alice, 1_000 + DAY), Ok(()));
        // The limit is per provider and account.
        assert_eq!(
            claims.claim(&Claims::key("google", "1"), 1_000 + DAY),
            Ok(())
        );
        assert_eq!(
            claims.claim(&Claims::key("github", "2"), 1_000 + DAY),
            Ok(())
        );
    }

    #[test]
    fn only_paid_claims_are_written_out() {
        let mut claims = Claims::default();
        let key = Claims::key("google", "7");
        claims.claim(&key, 5).unwrap();
        assert_eq!(serde_json::to_string(&claims).unwrap(), "{}");
        claims.paid(&key);
        let kept: Claims = serde_json::from_slice(&serde_json::to_vec(&claims).unwrap()).unwrap();
        assert_eq!(kept, claims);
    }

    #[test]
    fn a_claim_taken_back_can_be_made_again() {
        let mut claims = Claims::default();
        let key = Claims::key("x", "42");
        claims.claim(&key, 5).unwrap();
        claims.unclaim(&key);
        assert_eq!(claims.claim(&key, 6), Ok(()));
    }

    #[test]
    fn only_the_last_days_claims_are_kept_and_no_account_id() {
        let mut claims = Claims::default();
        let octocat = Claims::key("github", "octocat");
        claims.claim(&octocat, 0).unwrap();
        claims.paid(&octocat);
        let someone = Claims::key("google", "someone");
        claims.claim(&someone, DAY).unwrap();
        claims.paid(&someone);
        let kept = serde_json::to_string(&claims).unwrap();
        assert!(!kept.contains("octocat") && !kept.contains("someone"));
        assert_eq!(claims.paid.len(), 1);
    }

    fn login(provider: &'static str, expires: Instant) -> Login {
        Login {
            provider,
            request: PaymentRequest::new(Chain::Local, glass_core::resource::id::Address([7; 32])),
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
