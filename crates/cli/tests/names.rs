//! Tipping X handles end to end: the names service inside `glass faucet`,
//! an X sign-in at a mock OAuth provider, and wallets tipping, claiming and
//! taking tips back over a publisher, a vRPC, a validator and a courier on
//! local ports sharing one in-memory DA. The test drives the scan loop and
//! the service's background poll by hand.

use glass_morps::network::NetworkProver;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::{Json, Router};
use oauth2::{PkceCodeChallenge, PkceCodeVerifier};
use secp256k1::SecretKey;
use serde::Deserialize;
use tokio::sync::Mutex;

use glass_core::claim::sigil::PublisherKey;
use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE};
use glass_core::resource::value::Value;
use glass_core::vrpc::{FullVrpc, VrpcConfig};
use glass_node::config::{FaucetSection, NamesSection, ProviderSection};
use glass_node::courier::{CourierLimits, CourierStore};
use glass_node::da::memory::MemoryDa;
use glass_node::da::{NullifierDa, NullifierScanner};
use glass_node::publisher::{Publisher, PublisherConfig, server as publisher_server};
use glass_node::testing::spawn_router;
use glass_node::validator::{self as validator_server, ValidatorLedger};
use glass_wallet::names::{Lookup, NamesClient, Registration, Signed, TipState};
use glass_wallet::request::Chain;
use glass_wallet::service::{
    ConfirmedRoute, Error, Origin, Payout, PayoutState, Resolved, TipChange, TipRoute, TipStatus,
};
use glass_wallet::storage::{FileStorage, MemoryStorage};
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{EscrowState, Network, WalletService};

use glass_cli::faucet::Faucet;
use glass_cli::names::Names;

const WINDOW: u32 = MAX_ANCHOR_AGE;
const PROVER: NetworkProver = NetworkProver::Mock(glass_core::relations::Mock {
    uniqueness_window: WINDOW,
});

/// The network the nodes run, which the `glass wallet` binary derives from
/// its flags too: these windows, an empty DA marker and the publisher key
/// below. Its identity is bound ([`Network::id`]), so that the wallets made
/// in process and the binary's are on the nodes' network.
fn on_the_nodes_network(
    config: glass_core::ledger::LedgerConfig,
) -> glass_core::ledger::LedgerConfig {
    glass_core::ledger::LedgerConfig {
        consensus: Consensus::new(MAX_ANCHOR_AGE, WINDOW),
        unbound_for_testing: false,
        publisher: Some(PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public()),
        ..config
    }
}
const DAY: u64 = 86_400;
/// A courier that forgets fast: nothing an escrowed tip needs is left to
/// it, neither the hand-over, nor a take-back, nor a claim's payout.
const COURIER_TTL: u64 = 4;

struct Nodes {
    da: MemoryDa,
    publisher: Arc<Mutex<Publisher<MemoryDa>>>,
    vrpc: Arc<Mutex<FullVrpc>>,
    network: Network,
    scanned: u32,
    /// While set, the courier refuses backup uploads (`503`).
    backups_down: Arc<std::sync::atomic::AtomicBool>,
}

impl Nodes {
    /// The nodes, with a courier keeping entries `ttl_secs`.
    async fn spawn(dir: &std::path::Path, ttl_secs: u64) -> Self {
        let da = MemoryDa::default();
        let validator = glass_core::testing::validator_key(5);
        let vrpc = Arc::new(Mutex::new({
            let config = VrpcConfig {
                uniqueness_window: WINDOW,
                max_anchor_age: MAX_ANCHOR_AGE,
                retention: 2 * WINDOW,
            };
            FullVrpc::with_ledger(
                config,
                glass_core::ledger::share(glass_core::ledger::Ledger::new(on_the_nodes_network(
                    FullVrpc::ledger_config(config),
                ))),
            )
        }));
        let ledger = ValidatorLedger::Full(vrpc.lock().await.ledger().clone());
        let pinned = validator.service_key();
        let validator_url = spawn_router(validator_server::router(validator, ledger)).await;
        let publisher_key = PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap());
        let publisher = Arc::new(Mutex::new({
            let config = PublisherConfig {
                max_bundle_size: 4,
                max_queue: 10_000,
                uniqueness_window: WINDOW,
                max_anchor_age: MAX_ANCHOR_AGE,
            };
            Publisher::with_ledger(
                da.clone(),
                config,
                publisher_key.clone(),
                glass_core::ledger::share(glass_core::ledger::Ledger::new(on_the_nodes_network(
                    Publisher::<MemoryDa, glass_core::ledger::Pruned>::validator_config(config),
                ))),
            )
        }));
        let backups_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let courier = Arc::new(
            CourierStore::open(
                dir.join("courier"),
                CourierLimits {
                    ttl_secs,
                    ..CourierLimits::default()
                },
            )
            .unwrap(),
        );
        let network = Network {
            publisher: spawn_router(publisher_server::router(publisher.clone())).await,
            vrpc: Some(
                spawn_router(glass_node::vrpc::router(
                    vrpc.clone(),
                    Default::default(),
                    Default::default(),
                ))
                .await,
            ),
            archive: None,
            backup: None,
            courier: Some(
                glass_node::testing::spawn_courier_with(courier, {
                    let down = backups_down.clone();
                    move |router| {
                        router.layer(axum::middleware::from_fn(
                            move |request: axum::extract::Request, next: axum::middleware::Next| {
                                let refuse = down.load(Ordering::Relaxed)
                                    && request.method() == axum::http::Method::PUT
                                    && request.uri().path().contains("/backup/");
                                async move {
                                    if refuse {
                                        StatusCode::SERVICE_UNAVAILABLE.into_response()
                                    } else {
                                        next.run(request).await
                                    }
                                }
                            },
                        ))
                    }
                })
                .await,
            ),
            chain: Chain::Local,
            validator: Some(pinned),
            publisher_key: Some(publisher_key.public().0),
            validator_url: Some(validator_url),
            consensus: Consensus::new(MAX_ANCHOR_AGE, WINDOW),
            marker: String::new(),
            unbound_for_testing: false,
            explorer: None,
            withdraw: None,
            names: None,
        };
        Self {
            da,
            publisher,
            vrpc,
            network,
            scanned: 0,
            backups_down,
        }
    }

    /// Publish what the publisher holds as the next block and scan it.
    async fn flush_and_scan(&mut self) {
        self.publisher.lock().await.flush().await.unwrap();
        let mut scanner = self.da.scanner(self.scanned);
        let block = scanner.next_block().await.unwrap();
        self.publisher
            .lock()
            .await
            .commit_block(block.height, [0u8; 32], block.payloads.clone())
            .unwrap();
        self.vrpc
            .lock()
            .await
            .commit_block(block.height, [0u8; 32], block.payloads)
            .unwrap();
        self.scanned = block.height + 1;
    }
}

/// A mock X: `/authorize` signs in whoever `user` names (`<id>:<handle>`)
/// at once, `/token` checks the PKCE verifier, and `/user` answers X's way.
#[derive(Clone, Default)]
struct X {
    /// Code → (user, PKCE challenge).
    codes: Arc<StdMutex<HashMap<String, (String, String)>>>,
    /// Account id → (followers, posts), its `public_metrics`; an account
    /// not here has none in its user info.
    metrics: Arc<StdMutex<HashMap<String, (u64, u64)>>>,
}

#[derive(Deserialize)]
struct Authorize {
    redirect_uri: String,
    state: String,
    code_challenge: String,
    user: String,
}

#[derive(Deserialize)]
struct TokenForm {
    code: String,
    code_verifier: String,
}

fn x_router(x: X) -> Router {
    Router::new()
        .route(
            "/authorize",
            get(
                |State(x): State<X>, Query(q): Query<Authorize>| async move {
                    let code = format!("code-{}", q.state);
                    x.codes
                        .lock()
                        .unwrap()
                        .insert(code.clone(), (q.user, q.code_challenge));
                    Redirect::to(&format!("{}?code={code}&state={}", q.redirect_uri, q.state))
                },
            ),
        )
        .route(
            "/token",
            post(
                |State(x): State<X>, headers: HeaderMap, Form(f): Form<TokenForm>| async move {
                    // X takes the client's credentials in a Basic header.
                    assert!(headers.contains_key(header::AUTHORIZATION));
                    let Some((user, challenge)) = x.codes.lock().unwrap().remove(&f.code) else {
                        return StatusCode::BAD_REQUEST.into_response();
                    };
                    let verifier = PkceCodeVerifier::new(f.code_verifier);
                    if PkceCodeChallenge::from_code_verifier_sha256(&verifier).as_str() != challenge
                    {
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    Json(serde_json::json!({
                        "access_token": format!("token-{user}"),
                        "token_type": "bearer"
                    }))
                    .into_response()
                },
            ),
        )
        .route(
            "/user",
            get(|State(x): State<X>, headers: HeaderMap| async move {
                let auth = headers[header::AUTHORIZATION].to_str().unwrap();
                let user = auth.strip_prefix("Bearer token-").unwrap();
                let (id, handle) = user.split_once(':').unwrap();
                let mut data = serde_json::json!({
                    "id": id,
                    "username": handle,
                    "name": format!("{handle} (id {id})"),
                    "created_at": "2020-01-01T00:00:00Z"
                });
                if let Some((followers, posts)) = x.metrics.lock().unwrap().get(id) {
                    data["public_metrics"] = serde_json::json!({
                        "followers_count": followers,
                        "following_count": 0,
                        "tweet_count": posts,
                        "listed_count": 0
                    });
                }
                Json(serde_json::json!({ "data": data }))
            }),
        )
        .with_state(x)
}

/// The browser: follows a names sign-in through X by hand.
struct Browser {
    http: reqwest::Client,
    faucet: String,
}

fn location(response: &reqwest::Response) -> String {
    assert!(response.status().is_redirection(), "{}", response.status());
    response.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned()
}

impl Browser {
    /// Sign in to X as `id`, now `handle`, starting from `site` (the
    /// browser's `Sec-Fetch-Site`): where the faucet sends the browser back
    /// to.
    async fn sign_in_from(&self, site: &str, id: u64, handle: &str) -> String {
        location(&self.finish_at("/names/login/x", site, id, handle).await)
    }

    /// A names sign-in started at `path`, the callback's answer as it is.
    async fn finish_at(&self, path: &str, site: &str, id: u64, handle: &str) -> reqwest::Response {
        self.finish_from(&format!("{}{path}", self.faucet), site, id, handle)
            .await
    }

    /// [`Self::finish_at`], starting at the address `start` (a names
    /// sign-in's, as the CLI prints it).
    async fn finish_from(
        &self,
        start: &str,
        site: &str,
        id: u64,
        handle: &str,
    ) -> reqwest::Response {
        let (cookie, callback) = self.started_from(start, site, id, handle).await;
        self.http
            .get(callback)
            .header(header::COOKIE, cookie)
            .send()
            .await
            .unwrap()
    }

    /// A names sign-in started at `start` and signed in at X: its login
    /// cookie, and the callback X sends the browser back to.
    async fn started_from(
        &self,
        start: &str,
        site: &str,
        id: u64,
        handle: &str,
    ) -> (String, String) {
        let response = self
            .http
            .get(start)
            .header("sec-fetch-site", site)
            .send()
            .await
            .unwrap();
        let authorize = location(&response);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let response = self
            .http
            .get(format!("{authorize}&user={id}:{handle}"))
            .send()
            .await
            .unwrap();
        (cookie, location(&response))
    }

    async fn sign_in(&self, id: u64, handle: &str) -> String {
        self.sign_in_from("same-site", id, handle).await
    }

    /// The token requests, in hex, `wallet` makes of the faucet's campaign
    /// for an X sign-in today, or with `published`, as a wallet asks for
    /// its tokens, for every key published; and today.
    async fn x_requests(
        &self,
        wallet: &WalletService<NetworkProver>,
        published: bool,
    ) -> (String, u32) {
        let status: serde_json::Value = self
            .http
            .get(format!("{}/status", self.faucet))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let issuer = status["issuer"].as_str().unwrap().to_owned();
        let today = status["today"].as_u64().unwrap() as u32;
        let days: Vec<glass_wallet::faucet_tokens::DayKey> =
            serde_json::from_value(status["token_keys"].clone()).unwrap();
        let days: Vec<_> = days
            .into_iter()
            .filter(|key| published || key.day == 0 || key.day > today)
            .collect();
        let tokens = hex::encode(
            glass_wallet::faucet_tokens::requests(
                &wallet.wallet().faucet_token_key(),
                &issuer,
                "x",
                &days,
            )
            .unwrap(),
        );
        (tokens, today)
    }

    /// Whether the faucet holds `wallet`'s X token requests on record:
    /// `POST /tokens` answers them.
    async fn on_record(&self, wallet: &WalletService<NetworkProver>) -> bool {
        let (tokens, _) = self.x_requests(wallet, true).await;
        let response = self
            .http
            .post(format!("{}/tokens", self.faucet))
            .json(&serde_json::json!({ "tokens": tokens }))
            .send()
            .await
            .unwrap();
        match response.status() {
            StatusCode::OK => true,
            StatusCode::NOT_FOUND => false,
            status => panic!("POST /tokens answered {status}"),
        }
    }

    /// How X sign-ins have ended, by the faucet's `/status`, without
    /// `last_verified`.
    async fn x_sign_ins(&self) -> serde_json::Value {
        let status: serde_json::Value = self
            .http
            .get(format!("{}/status", self.faucet))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let mut x = status["sign_ins"]["providers"]["x"].clone();
        x.as_object_mut().unwrap().remove("last_verified");
        x.as_object_mut().unwrap().remove("activity");
        x
    }

    /// Sign in to the faucet's campaign with X as `id`, now `handle`, for
    /// `wallet`'s token requests, the visit launched by a wallet when
    /// `launched` (`names=1`): where the faucet sends the browser back to.
    async fn faucet_sign_in(
        &self,
        wallet: &WalletService<NetworkProver>,
        id: u64,
        handle: &str,
        launched: bool,
    ) -> String {
        let (tokens, today) = self.x_requests(wallet, false).await;
        let mut query = vec![("tokens", tokens), ("first", today.to_string())];
        if launched {
            query.push(("names", "1".into()));
        }
        let response = self
            .http
            .get(format!("{}/login/x", self.faucet))
            .query(&query)
            .header("sec-fetch-site", "same-origin")
            .send()
            .await
            .unwrap();
        let authorize = location(&response);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let response = self
            .http
            .get(format!("{authorize}&user={id}:{handle}"))
            .send()
            .await
            .unwrap();
        let callback = location(&response);
        let response = self
            .http
            .get(callback)
            .header(header::COOKIE, cookie)
            .send()
            .await
            .unwrap();
        location(&response)
    }

    /// Sign in as `id`, now `handle`, and register the code with `wallet`.
    async fn join(
        &self,
        wallet: &WalletService<NetworkProver>,
        id: u64,
        handle: &str,
    ) -> Registration {
        let back = self.sign_in(id, handle).await;
        wallet
            .register_name(&code_of(&back), &id_of(&back), false)
            .await
            .unwrap()
    }
}

/// The one-time code a names sign-in came back to the app with, in the
/// fragment: never in the query, which the app's server would see.
fn code_of(back: &str) -> String {
    let url = reqwest::Url::parse(back).unwrap();
    assert_eq!(url.query(), None, "{back}");
    let fragment: HashMap<String, String> =
        oauth2::url::form_urlencoded::parse(url.fragment().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    assert_eq!(fragment["names"], "signed_in", "{back}");
    fragment["code"].clone()
}

/// The X account's numeric id the sign-in came back with, beside its code:
/// what the wallet derives the account's name key from.
fn id_of(back: &str) -> String {
    let url = reqwest::Url::parse(back).unwrap();
    let fragment: HashMap<String, String> =
        oauth2::url::form_urlencoded::parse(url.fragment().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    fragment["id"].clone()
}

/// The command a names sign-in's result page shows, the one the CLI's
/// `name login-url` started (`glass wallet name register --code=C --id=I
/// --service="S"`): its arguments after `glass wallet`, unescaped from the
/// page's markup.
fn register_command(page: &str) -> Vec<String> {
    let start = page
        .find("glass wallet name register")
        .unwrap_or_else(|| panic!("no command on the page: {page}"));
    let line = &page[start..];
    let line = &line[..line.find('<').unwrap()];
    let unescaped = line
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    // Each value is joined to its flag, the origin in double quotes: the
    // words a shell hands on.
    unescaped
        .split_whitespace()
        .skip(2)
        .map(|word| word.replace('"', ""))
        .collect()
}

/// The value joined to `flag` (`flag=value`) in a command's arguments.
fn flag_value<'a>(command: &'a [String], flag: &str) -> &'a str {
    command
        .iter()
        .find_map(|arg| arg.strip_prefix(flag)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("no {flag} in {command:?}"))
}

/// The `glass wallet` flags for the nodes of `network`, with the names
/// service at `names`.
fn cli_flags(network: &Network, names: &str) -> Vec<String> {
    vec![
        format!("--publisher={}", network.publisher),
        format!("--vrpc={}", network.vrpc.clone().unwrap()),
        format!(
            "--validator={}",
            hex::encode(network.validator.unwrap().to_bytes())
        ),
        format!("--validator-url={}", network.validator_url.clone().unwrap()),
        format!(
            "--publisher-key={}",
            hex::encode(network.publisher_key.unwrap().serialize())
        ),
        format!("--uniqueness-window={WINDOW}"),
        format!("--max-anchor-age={MAX_ANCHOR_AGE}"),
        format!("--courier={}", network.courier.clone().unwrap()),
        format!("--names={names}"),
    ]
}

/// `glass wallet --keyfile <keyfile> <flags> <args>` run in `dir`: whether
/// it succeeded, and what it printed on stdout and stderr.
async fn run_glass(
    dir: &std::path::Path,
    keyfile: &std::path::Path,
    flags: &[String],
    args: &[&str],
) -> (bool, String, String) {
    let (dir, keyfile) = (dir.to_owned(), keyfile.to_owned());
    let flags = flags.to_vec();
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_glass"))
            .current_dir(&dir)
            .arg("wallet")
            .arg("--keyfile")
            .arg(&keyfile)
            .args(&flags)
            .args(&args)
            .output()
            .expect("the glass binary runs");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    })
    .await
    .unwrap()
}

/// A test clock: now, moved on by hand.
#[derive(Clone)]
struct Clock(Arc<AtomicU64>);

impl Clock {
    fn new() -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        Self(Arc::new(AtomicU64::new(now)))
    }

    fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    fn advance(&self, secs: u64) {
        self.0.fetch_add(secs, Ordering::Relaxed);
    }

    fn boxed(&self) -> Box<dyn Fn() -> u64 + Send + Sync> {
        let clock = self.clone();
        Box::new(move || clock.get())
    }
}

async fn wallet(network: &Network, clock: &Clock) -> WalletService<NetworkProver> {
    let mut wallet = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    wallet.set_clock(clock.boxed());
    wallet
}

struct Setup {
    nodes: Nodes,
    network: Network,
    names: Arc<Names>,
    browser: Browser,
    url: String,
    clock: Clock,
    dir: PathBuf,
}

async fn setup(name: &str, ttl_secs: u64) -> Setup {
    setup_with(name, ttl_secs, None).await
}

/// [`setup`], the names service sending sign-ins back to `app` when given:
/// a wallet app apart from the faucet's (`https://app.test/`).
async fn setup_with(name: &str, ttl_secs: u64, app: Option<&str>) -> Setup {
    setup_full(name, ttl_secs, app, false).await
}

/// The day, since the Unix epoch, now.
fn today() -> u32 {
    (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        / DAY) as u32
}

/// `day` (days since the Unix epoch) as `YYYY-MM-DD`.
fn date(day: u32) -> String {
    let z = i64::from(day) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, (mp + 2) % 12 + 1);
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The faucet's `[faucet]` section, at `url` with its data under `dir`,
/// signing in with the mock X at `x`; with `campaign`, a campaign that began
/// yesterday, else none.
fn faucet_section(url: &str, dir: &std::path::Path, x: &str, campaign: bool) -> FaucetSection {
    FaucetSection {
        url: Some(url.to_owned()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        campaign_start: campaign.then(|| date(today() - 1)),
        x: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{x}/authorize")),
            token_url: Some(format!("{x}/token")),
            userinfo_url: Some(format!("{x}/user")),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// [`setup_with`], with a faucet campaign under way when `campaign`.
async fn setup_full(name: &str, ttl_secs: u64, app: Option<&str>, campaign: bool) -> Setup {
    setup_x(name, ttl_secs, app, campaign, X::default(), |_| {}).await
}

/// [`setup_full`], signing in at the mock `x`, with the faucet's section
/// changed by `change`.
async fn setup_x(
    name: &str,
    ttl_secs: u64,
    app: Option<&str>,
    campaign: bool,
    x: X,
    change: impl FnOnce(&mut FaucetSection),
) -> Setup {
    let dir = std::env::temp_dir().join(format!("glass-names-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, ttl_secs).await;
    let x = spawn_router(x_router(x)).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // Without a campaign, the names service runs on its own.
    let mut section = faucet_section(&url, &dir, &x, campaign);
    change(&mut section);
    let names_section = NamesSection {
        enable: Some(true),
        data_dir: Some(dir.join("names")),
        max_bundles: Some(2),
        app: app.map(str::to_owned),
        ..Default::default()
    };
    let faucet = Arc::new(
        Faucet::open_with_names(
            nodes.network.clone(),
            NetworkProver::new(&nodes.network.consensus, None).unwrap(),
            &section,
            None,
            Some(&names_section),
            &[],
        )
        .await
        .unwrap(),
    );
    let names = faucet.names().unwrap().clone();
    let clock = Clock::new();
    names.set_clock(clock.boxed());
    let router = glass_cli::faucet::router(faucet);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let network = Network {
        names: Some(format!("{url}/names")),
        ..nodes.network.clone()
    };
    let browser = Browser {
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        faucet: url.clone(),
    };
    Setup {
        nodes,
        network,
        names,
        browser,
        url,
        clock,
        dir,
    }
}

/// A names data directory inside the faucet's own is refused before the
/// faucet touches anything: not even a keyfile of an older format, which the
/// faucet sets aside with its whole `wallet/` directory, moves it first.
#[tokio::test]
async fn an_overlapping_names_dir_is_refused_before_the_faucet_moves_anything() {
    let dir = std::env::temp_dir().join(format!("glass-names-overlap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let wallet_dir = dir.join("faucet/wallet");
    let names_dir = wallet_dir.join("names");
    std::fs::create_dir_all(&names_dir).unwrap();
    // Simulate a format older than the first release.
    std::fs::write(wallet_dir.join("wallet.bin"), [0u8]).unwrap();
    std::fs::write(names_dir.join("names.json"), b"kept").unwrap();
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        x: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let names_section = NamesSection {
        enable: Some(true),
        data_dir: Some(names_dir.clone()),
        ..Default::default()
    };
    let network = Network {
        publisher: "http://127.0.0.1:9".into(),
        vrpc: None,
        archive: None,
        backup: None,
        courier: Some("http://127.0.0.1:9".into()),
        chain: Chain::Local,
        validator: None,
        publisher_key: None,
        validator_url: None,
        consensus: Consensus::new(MAX_ANCHOR_AGE, WINDOW),
        marker: String::new(),
        unbound_for_testing: true,
        explorer: None,
        withdraw: None,
        names: None,
    };
    let prover = NetworkProver::new(&network.consensus, None).unwrap();
    let refused =
        Faucet::open_with_names(network, prover, &section, None, Some(&names_section), &[])
            .await
            .err()
            .expect("refused");
    assert!(format!("{refused:#}").contains("inside"), "{refused:#}");
    assert_eq!(
        std::fs::read(names_dir.join("names.json")).unwrap(),
        b"kept"
    );
    assert_eq!(std::fs::read(wallet_dir.join("wallet.bin")).unwrap(), [0u8]);
    let entries: Vec<_> = std::fs::read_dir(dir.join("faucet"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        entries,
        ["wallet"],
        "nothing set aside or made: {entries:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// Land what the publisher holds and ratchet `sender` on it, which keeps
/// its escrowed tips' coin proofs, then refresh its tips, which hands the
/// service each tip now final.
/// Where the names service under `dir` keeps `network`'s registry.
fn registry(dir: &std::path::Path, network: &Network) -> PathBuf {
    glass_cli::names::registry_dir(&dir.join("names"), &network.id())
}

async fn land(nodes: &mut Nodes, sender: &mut WalletService<NetworkProver>) -> Vec<TipChange> {
    nodes.flush_and_scan().await;
    sender.ratchet().await.unwrap();
    sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await
}

fn uploaded(changes: &[TipChange], handle: &str) -> usize {
    changes
        .iter()
        .filter(|c| matches!(c, TipChange::Uploaded { handle: h, .. } if h == handle))
        .count()
}

/// The amounts of a listing's tips in `state`, smallest first.
fn listed(tips: &[glass_wallet::names::WaitingTip], state: TipState) -> Vec<u64> {
    let mut amounts: Vec<u64> = tips
        .iter()
        .filter(|t| t.state == state)
        .map(|t| t.amount)
        .collect();
    amounts.sort();
    amounts
}

/// The amounts of the payouts collected that are credited and settled
/// (the service confirmed their acknowledgement), smallest first.
fn credited(payouts: &[Payout]) -> Vec<u64> {
    let mut amounts: Vec<u64> = payouts
        .iter()
        .filter(|p| {
            matches!(
                p.state,
                PayoutState::Credited {
                    acknowledged: true,
                    ..
                }
            )
        })
        .map(|p| p.amount.0)
        .collect();
    amounts.sort();
    amounts
}

/// A faucet sign-in with X that a wallet launched (`names=1`) and the
/// campaign admits also gets a names code for the account, beside the
/// faucet's outcome, in the fragment: the wallet registers it with its own
/// signature, as any names sign-in's. It is issued as a names sign-in's
/// code is, so a sign-in that shows a handle changed hands suspends the old
/// binding at once. Nothing is issued for a visit no wallet launched, for a
/// sign-in the campaign does not admit, or by a faucet without `[names]`;
/// and the campaign's own outcome is unchanged either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_faucet_sign_in_a_wallet_launched_also_gets_a_names_code() {
    let Setup {
        nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup_full(
        "faucet-offer",
        CourierLimits::default().ttl_secs,
        None,
        true,
    )
    .await;
    let fragment = |back: &str| -> Option<HashMap<String, String>> {
        let url = reqwest::Url::parse(back).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(
            query.get("faucet").map(String::as_str),
            Some("issued"),
            "{back}"
        );
        assert!(
            !query.contains_key("code"),
            "the code stays out of the query: {back}"
        );
        url.fragment().map(|f| {
            oauth2::url::form_urlencoded::parse(f.as_bytes())
                .into_owned()
                .collect()
        })
    };
    let mut fay = wallet(&network, &clock).await;
    let back = browser.faucet_sign_in(&fay, 51, "Fay", true).await;
    let offered = fragment(&back).expect("a names code for the launched X sign-in");
    assert_eq!(
        (
            offered["names"].as_str(),
            offered["handle"].as_str(),
            offered["id"].as_str()
        ),
        ("signed_in", "fay", "51")
    );
    // The return names the origin of the names service that issued the
    // code, this faucet's own: a label a wallet compares with its own
    // names service before it sends the code there.
    assert_eq!(
        offered.get("service"),
        glass_wallet::names::service_origin(network.names.as_deref().unwrap()).as_ref()
    );
    // Nothing is linked until the wallet registers it, with its own key.
    assert!(names.key("fay").await.is_err());
    let registration = fay
        .register_name(&offered["code"], &offered["id"], false)
        .await
        .unwrap();
    assert_eq!(registration.account.user_id, "51");
    fay.top_up_bundles("fay", "51", 2).await.unwrap();
    assert_eq!(
        names.key("fay").await.unwrap().key,
        hex::encode(fay.wallet().name_key("51").derive_pubkey().to_bytes())
    );
    // A visit no wallet launched gets the faucet's outcome alone.
    let gus = wallet(&network, &clock).await;
    let back = browser.faucet_sign_in(&gus, 52, "gus", false).await;
    assert_eq!(fragment(&back), None);
    // X gives @fay to another account, whose launched sign-in the campaign
    // admits: the binding to account 51 is suspended at that sign-in, as
    // the names service's own sign-in suspends it.
    let other = wallet(&network, &clock).await;
    let back = browser.faucet_sign_in(&other, 53, "fay", true).await;
    assert_eq!(fragment(&back).unwrap()["id"], "53");
    assert!(names.key("fay").await.is_err());
    // An account the campaign enrolled already is not admitted again, and
    // gets no code either.
    let again = wallet(&network, &clock).await;
    let back = browser.faucet_sign_in(&again, 52, "gus", true).await;
    let url = reqwest::Url::parse(&back).unwrap();
    assert!(url.query().unwrap().contains("faucet=claimed"), "{back}");
    assert_eq!(url.fragment(), None, "{back}");

    // A faucet without `[names]` issues none, launched or not.
    let x = spawn_router(x_router(X::default())).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let plain = dir.join("plain");
    let faucet = Arc::new(
        Faucet::open_with_names(
            nodes.network.clone(),
            NetworkProver::new(&nodes.network.consensus, None).unwrap(),
            &faucet_section(&url, &plain, &x, true),
            None,
            None,
            &[],
        )
        .await
        .unwrap(),
    );
    let router = glass_cli::faucet::router(faucet);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let browser = Browser {
        faucet: url,
        ..browser
    };
    let hal = wallet(&network, &clock).await;
    let back = browser.faucet_sign_in(&hal, 54, "hal", true).await;
    assert_eq!(fragment(&back), None);
    let _ = std::fs::remove_dir_all(dir);
}

/// With `min_followers` and `min_posts` under `[faucet.x]`, a campaign
/// sign-in's account must show that many followers and posts in X's user
/// info. One with fewer is turned away (`inactive`) with nothing put on
/// record, and enrols once it has enough; user info without the counts
/// fails the sign-in. A names sign-in is not held to them. `/status`
/// counts each turned away as `inactive` and `verified`, and each without
/// the counts as `failed`, not `verified`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn campaign_sign_ins_need_the_activity_x_minimums_ask_and_names_sign_ins_do_not() {
    let x = X::default();
    let Setup {
        network,
        browser,
        clock,
        dir,
        ..
    } = setup_x(
        "activity",
        CourierLimits::default().ttl_secs,
        None,
        true,
        x.clone(),
        |section| {
            section.x.min_followers = Some(10);
            section.x.min_posts = Some(5);
        },
    )
    .await;
    let active = |id: &str, followers: u64, posts: u64| {
        x.metrics
            .lock()
            .unwrap()
            .insert(id.into(), (followers, posts));
    };
    let counted = |verified: u64, failed: u64, inactive: u64| serde_json::json!({"verified": verified, "failed": failed, "denied": 0, "inactive": inactive, "young": 0});
    assert_eq!(browser.x_sign_ins().await, counted(0, 0, 0));
    let kay = wallet(&network, &clock).await;
    // Too few posts, then too few followers: turned away, nothing on
    // record, and a launched sign-in gets no names code.
    for (followers, posts) in [(10, 4), (9, 5), (0, 0)] {
        active("61", followers, posts);
        for launched in [false, true] {
            assert_eq!(
                browser.faucet_sign_in(&kay, 61, "kay", launched).await,
                "https://app.test/?faucet=inactive&provider=x"
            );
        }
        assert!(!browser.on_record(&kay).await);
    }
    // X verified each account it turned away.
    assert_eq!(browser.x_sign_ins().await, counted(6, 0, 6));
    // X's answer without the counts fails the sign-in, counted as failed
    // and not as verified.
    x.metrics.lock().unwrap().remove("61");
    assert_eq!(
        browser.faucet_sign_in(&kay, 61, "kay", false).await,
        "https://app.test/?faucet=failed"
    );
    assert!(!browser.on_record(&kay).await);
    assert_eq!(browser.x_sign_ins().await, counted(6, 1, 6));
    // At the minimums the same account enrols, and above them another.
    active("61", 10, 5);
    assert_eq!(
        browser.faucet_sign_in(&kay, 61, "kay", false).await,
        "https://app.test/?faucet=issued&provider=x"
    );
    assert!(browser.on_record(&kay).await);
    active("62", 5_000, 20_000);
    let lou = wallet(&network, &clock).await;
    assert_eq!(
        browser.faucet_sign_in(&lou, 62, "lou", false).await,
        "https://app.test/?faucet=issued&provider=x"
    );
    // A names sign-in for an account with no counts at all goes through,
    // counted as verified.
    let back = browser.sign_in(63, "mae").await;
    assert_eq!(id_of(&back), "63");
    assert!(!code_of(&back).is_empty());
    assert_eq!(browser.x_sign_ins().await, counted(9, 1, 6));
    // `/status` buckets the counts of the campaign sign-ins: the six turned
    // away, at (10, 4), (9, 5) and (0, 0) twice each, and the two enrolled,
    // at (10, 5) and (5 000, 20 000). The names sign-in is not counted.
    let status: serde_json::Value = browser
        .http
        .get(format!("{}/status", browser.faucet))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        status["sign_ins"]["providers"]["x"]["activity"],
        serde_json::json!({
            "passed": {
                "followers": {
                    "0-9": 0, "10-19": 1, "20-49": 0, "50-99": 0,
                    "100-199": 0, "200-499": 0, "500+": 1,
                },
                "posts": {"0-4": 0, "5-9": 1, "10-19": 0, "20-49": 0, "50-99": 0, "100+": 1},
            },
            "inactive": {
                "followers": {
                    "0-9": 4, "10-19": 2, "20-49": 0, "50-99": 0,
                    "100-199": 0, "200-499": 0, "500+": 0,
                },
                "posts": {"0-4": 4, "5-9": 2, "10-19": 0, "20-49": 0, "50-99": 0, "100+": 0},
            },
        })
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// One wallet links two X accounts. Each is bound to a name key of its
/// own, derived from the wallet's seed and the account's id, so the service
/// and senders see no key the two share; tips to both arrive, each key
/// lists, claims and tops up its own account only, and the addresses each
/// was handed are labelled by account. Restored from its words, from a
/// backup made before any of it, the wallet finds both accounts again from
/// their handles alone and recovers the addresses and payouts of each.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_wallet_links_two_accounts_with_a_key_each_and_recovers_both() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("two-accounts", CourierLimits::default().ttl_secs).await;
    let mut alice = wallet(&network, &clock).await;
    alice.mint(Value(1_000)).await.unwrap();
    // Escrowed before either account has a wallet.
    for (handle, amount) in [("ada", 30), ("ben", 40)] {
        alice
            .tip(
                handle,
                Value(amount),
                None,
                Duration::ZERO,
                tokio::time::sleep,
            )
            .await
            .unwrap();
        assert_eq!(uploaded(&land(&mut nodes, &mut alice).await, handle), 1);
    }

    let backed = Network {
        backup: network.courier.clone(),
        ..network.clone()
    };
    let (mut both, created) = WalletService::create_with_prover(
        backed.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap();
    both.set_clock(clock.boxed());
    let words = created.mnemonic.unwrap().to_string();
    // The backup predates every upload and claim below.
    both.back_up().await.unwrap();
    browser.join(&both, 61, "ada").await;
    browser.join(&both, 62, "ben").await;
    let seed_of = both.wallet().clone();
    let key = |account: &str| hex::encode(seed_of.name_key(account).derive_pubkey().to_bytes());
    assert_eq!(names.key("ada").await.unwrap().key, key("61"));
    assert_eq!(names.key("ben").await.unwrap().key, key("62"));
    assert_ne!(key("61"), key("62"));
    assert_eq!(
        both.own_account("@Ada").await.unwrap().as_deref(),
        Some("61")
    );
    assert_eq!(
        both.own_account("ben").await.unwrap().as_deref(),
        Some("62")
    );
    assert_eq!(both.own_account("nobody").await.unwrap(), None);
    // A key that is not the account's is refused, whichever call.
    let refused = |result: Result<_, Error>| {
        matches!(
            result,
            Err(Error::Names(glass_wallet::names::ClientError::Refused {
                status: 403,
                ..
            }))
        )
    };
    assert!(refused(
        both.top_up_bundles("ada", "62", 2).await.map(|_| ())
    ));
    assert!(refused(both.waiting_tips("ben", "61").await.map(|_| ())));
    assert!(refused(both.claim_tips("ben", "61").await.map(|_| ())));
    let ada = both.top_up_bundles("ada", "61", 2).await.unwrap();
    let ben = both.top_up_bundles("ben", "62", 2).await.unwrap();
    assert_eq!((ada.user_id.as_str(), ben.user_id.as_str()), ("61", "62"));
    // Each account's claim sweeps its own tip only.
    let swept = |claims: &glass_wallet::service::Claims| -> Vec<u64> {
        claims
            .attempts
            .iter()
            .map(|a| a.result.as_ref().unwrap().amount)
            .collect()
    };
    assert_eq!(swept(&both.claim_tips("ada", "61").await.unwrap()), [30]);
    assert_eq!(swept(&both.claim_tips("ben", "62").await.unwrap()), [40]);
    // Senders now pay each handle's bundles: different addresses, each
    // signed by its own account's key. Twice over, the second time to the
    // bundle the sender kept: a courier hands each coin to one pull, so the
    // linking wallet collects the first tips here and the copy restored
    // below the second.
    let mut paid = Vec::new();
    for round in 0..2 {
        for (handle, amount, account) in [("ada", 10, "61"), ("ben", 20, "62")] {
            // Shown by its account's key, with no bundle taken the first
            // round, and by the kept bundle the second.
            let (Resolved::Registered { key: signer, .. } | Resolved::Named { key: signer, .. }) =
                alice.resolve_handle(handle).await.unwrap()
            else {
                panic!("{handle} is registered");
            };
            assert_eq!(hex::encode(signer.to_bytes()), key(account));
            let tipped = alice
                .tip(
                    handle,
                    Value(amount),
                    None,
                    Duration::ZERO,
                    tokio::time::sleep,
                )
                .await
                .unwrap();
            let TipRoute::Registered { address, .. } = tipped.route else {
                panic!("{handle} is registered: {:?}", tipped.route);
            };
            paid.push(address);
            nodes.flush_and_scan().await;
            alice.ratchet().await.unwrap();
        }
        if round == 0 {
            both.receive(Origin::Courier).await.unwrap();
        }
    }
    assert_ne!(paid[0], paid[1]);
    assert_eq!(paid[..2], paid[2..]);
    // The claims' sweeps landed with those tips: the service ratchets on
    // them and keeps each payout's proof for its claimant.
    names.poll().await;

    // Restored from the words: the backup knows neither account, and the
    // handles find both.
    let mut restored = WalletService::restore_with_prover(
        backed.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
        PROVER,
    )
    .await
    .unwrap();
    restored.set_clock(clock.boxed());
    assert_eq!(restored.balance(), Value(0));
    for (handle, account) in [("ada", "61"), ("ben", "62")] {
        assert_eq!(
            restored.own_account(handle).await.unwrap().as_deref(),
            Some(account)
        );
        // Whether this moves the count depends on how far the restore's
        // own lookahead already reached; the tips credited below say both
        // accounts' addresses are watched.
        restored.recover_issued(account).await.unwrap();
    }
    restored.receive(Origin::Courier).await.unwrap();
    assert_eq!(restored.balance(), Value(30), "both direct tips");
    let mut owed = Vec::new();
    for account in ["61", "62"] {
        for payout in restored.collect_owed(account).await.unwrap() {
            assert!(
                matches!(payout.state, PayoutState::Credited { .. }),
                "{payout:?}"
            );
            owed.push((payout.handle, payout.amount.0));
        }
    }
    owed.sort();
    assert_eq!(owed, [("ada".to_owned(), 30), ("ben".to_owned(), 40)]);
    assert_eq!(restored.balance(), Value(100));

    // The wallet that linked them labels each payment it received by the
    // account and the role the address was handed out in.
    both.receive(Origin::Courier).await.unwrap();
    for account in ["61", "62"] {
        both.collect_owed(account).await.unwrap();
    }
    let received: Vec<_> = both
        .history()
        .iter()
        .filter(|t| t.direction == glass_wallet::Direction::Received)
        .cloned()
        .collect();
    let addresses: Vec<_> = received.iter().map(|t| t.counterparty).collect();
    let mut labels: Vec<_> = received
        .iter()
        .zip(both.wallet().named_use(&addresses))
        .map(|(t, label)| (t.amount.0, label.map(|(a, u)| (a.to_owned(), u))))
        .collect();
    labels.sort_by_key(|(amount, _)| *amount);
    use glass_wallet::NamedUse::{Bundle, Claim};
    assert_eq!(
        labels,
        [
            (10, Some(("61".to_owned(), Bundle))),
            (20, Some(("62".to_owned(), Bundle))),
            (30, Some(("61".to_owned(), Claim))),
            (40, Some(("62".to_owned(), Claim))),
        ]
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A tip to a handle with no wallet goes into an escrow account of its own,
/// which the service holds once the tip is final; the handle's account
/// signs in with a new wallet, claims it, and fetches the payout from the
/// service, which then drops the account. The sender sees its escrow
/// account spent (it cannot tell the claim from a take-back by another copy
/// of itself). A tip taken back before it is claimed leaves nothing to
/// claim.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_escrowed_tip_is_claimed_by_the_handles_new_wallet_or_taken_back() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        url,
        clock,
        dir,
    } = setup("escrow", CourierLimits::default().ttl_secs).await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(1_000)).await.unwrap();
    let mut second = wallet(&network, &clock).await;
    second.mint(Value(1_000)).await.unwrap();

    assert_eq!(
        sender.lookup_handle("@NewUser").await.unwrap(),
        Lookup::NotRegistered
    );
    let tipped = sender
        .tip(
            "@NewUser",
            Value(100),
            None,
            Duration::ZERO,
            tokio::time::sleep,
        )
        .await
        .unwrap();
    assert_eq!(tipped.handle, "newuser");
    let TipRoute::Escrow { address, .. } = tipped.route else {
        panic!("not escrowed: {:?}", tipped.route);
    };
    // Not final: nothing to hand over yet, and nothing is.
    assert!(matches!(
        sender.hand_over_tip(address).await,
        Err(Error::BadNameRequest(_))
    ));
    assert!(!sender.wallet().escrows()[0].uploaded);
    // Only the sender can move it, and it says so.
    assert_eq!(sender.tips()[0].status, TipStatus::Landing);
    // A second sender's tip goes to an escrow account of its own.
    let tipped = second
        .tip(
            "newuser",
            Value(40),
            None,
            Duration::ZERO,
            tokio::time::sleep,
        )
        .await
        .unwrap();
    assert!(matches!(tipped.route, TipRoute::Escrow { address: other, .. } if other != address));
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "newuser"), 1);
    second.ratchet().await.unwrap();
    assert_eq!(
        uploaded(
            &second
                .refresh_tips(Duration::ZERO, tokio::time::sleep)
                .await,
            "newuser"
        ),
        1
    );
    // The ratchet kept the escrow coin's proof, which went to the service.
    let escrow = &sender.wallet().escrows()[0];
    assert!(escrow.proof.is_some() && escrow.uploaded);
    let tips = sender.tips();
    assert_eq!(tips.len(), 1);
    assert_eq!(
        (
            tips[0].handle.as_str(),
            tips[0].escrow,
            tips[0].amount,
            tips[0].status
        ),
        ("newuser", address, Value(100), TipStatus::Waiting)
    );

    // The handle's owner makes a wallet and signs in: no campaign is
    // running, and none is needed.
    let mut recipient = wallet(&network, &clock).await;
    let back = browser.sign_in(7, "NewUser").await;
    assert!(back.ends_with("&handle=newuser&id=7"), "{back}");
    // The callback alone binds nothing: a tip now would still be escrowed.
    assert_eq!(
        recipient.lookup_handle("newuser").await.unwrap(),
        Lookup::NotRegistered
    );
    let registration = recipient
        .register_name(&code_of(&back), &id_of(&back), false)
        .await
        .unwrap();
    assert_eq!(
        (
            registration.outcome.as_str(),
            registration.account.handle.as_str(),
            registration.account.user_id.as_str()
        ),
        ("registered", "newuser", "7")
    );
    let account = recipient.top_up_bundles("newuser", "7", 2).await.unwrap();
    assert_eq!((account.unused, account.last_resort), (2, false));
    let waiting = recipient.waiting_tips("newuser", "7").await.unwrap();
    assert_eq!(listed(&waiting, TipState::Waiting), [40, 100]);
    // Another wallet's key cannot list or claim them.
    let stranger = wallet(&network, &clock).await;
    assert!(matches!(
        stranger.waiting_tips("newuser", "7").await,
        Err(Error::Names(glass_wallet::names::ClientError::Refused {
            status: 403,
            ..
        }))
    ));
    let claims = recipient.claim_tips("newuser", "7").await.unwrap();
    assert!(claims.payouts.is_empty());
    let keyfiles: Vec<PathBuf> = claims
        .attempts
        .iter()
        .map(|claim| registry(&dir, &network).join(format!("escrow/{}.bin", claim.escrow)))
        .collect();
    let mut swept: Vec<u64> = claims
        .attempts
        .iter()
        .map(|claim| claim.result.as_ref().unwrap().amount)
        .collect();
    swept.sort();
    assert_eq!(swept, [40, 100]);
    // Claimed, each is listed with its payout to this wallet's key.
    let waiting = recipient.waiting_tips("newuser", "7").await.unwrap();
    assert_eq!(listed(&waiting, TipState::Claimed), [40, 100]);
    assert!(waiting.iter().all(|t| t.payout.is_some()));
    // Each claim's answer names its sweep's coin, the one the listing names.
    for claim in &claims.attempts {
        let tip = waiting.iter().find(|t| t.escrow == claim.escrow).unwrap();
        let coin = claim.coin.expect("the answer carries the sweep's handoff");
        assert_eq!(hex::encode(coin), tip.payout.as_ref().unwrap().coin);
    }
    nodes.flush_and_scan().await;
    names.poll().await;
    let payouts = recipient.collect_payouts("newuser", "7").await.unwrap();
    assert_eq!(credited(&payouts), [40, 100]);
    assert_eq!(recipient.balance(), Value(140));
    // Once the service lists them no more, the wallet's own record of the
    // payouts' coins still tells they are in.
    for payout in &payouts {
        let coin = payout.coin.expect("the listing names the sweep's coin");
        assert!(recipient.wallet().has_received(&coin));
        assert!(claims.attempts.iter().any(|c| c.coin == Some(coin)));
    }
    // Acknowledged, the payouts and their accounts are gone.
    assert!(keyfiles.iter().all(|keyfile| !keyfile.exists()));
    assert!(
        recipient
            .waiting_tips("newuser", "7")
            .await
            .unwrap()
            .is_empty()
    );
    // The second sender, not yet aware, tries to take its tip back: the
    // claim landed first, so the take-back fails cleanly and records it.
    assert!(matches!(
        second
            .take_back("newuser", None, Duration::ZERO, tokio::time::sleep)
            .await,
        Err(Error::AlreadySwept)
    ));
    assert_eq!(second.tips()[0].status, TipStatus::Spent);
    assert_eq!(second.balance(), Value(960));
    // Claimed once: nothing more to claim.
    let claims = recipient.claim_tips("newuser", "7").await.unwrap();
    assert!(claims.attempts.is_empty() && claims.payouts.is_empty());
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(
        changes
            .iter()
            .any(|c| matches!(c, TipChange::Spent { handle, .. } if handle == "newuser")),
        "{changes:?}"
    );
    assert_eq!(sender.tips()[0].status, TipStatus::Spent);
    assert!(sender.wallet().escrows()[0].proof.is_none());

    // A tip to another handle, taken back before its owner claims it.
    let tipped = sender
        .tip("other", Value(50), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert!(matches!(tipped.route, TipRoute::Escrow { .. }));
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "other"), 1);
    let before = sender.balance();
    let taken = sender
        .take_back("@other", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!((taken.len(), taken[0].amount), (1, Value(50)));
    nodes.flush_and_scan().await;
    sender.receive(Origin::Courier).await.unwrap();
    assert_eq!(sender.balance(), Value(before.0 + 50));
    // The take-back finishes delivering on the next refresh.
    sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(sender.wallet().escrows()[1].sweep.is_none());
    let other = sender
        .tips()
        .into_iter()
        .find(|t| t.handle == "other")
        .unwrap();
    assert_eq!(other.status, TipStatus::TakenBack);
    // Its owner signs in. The listing answers from the service's book,
    // looking nothing up, so the take-back the service has not seen is
    // listed waiting; the claim finds the key spent and fails cleanly, and
    // the service records it: listed taken back from then on, nothing to
    // claim, and a claim of that escrow fails cleanly again.
    let mut late = wallet(&network, &clock).await;
    browser.join(&late, 8, "other").await;
    let waiting = late.waiting_tips("other", "8").await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].state, TipState::Waiting);
    let claims = late.claim_tips("other", "8").await.unwrap();
    assert_eq!(claims.attempts.len(), 1);
    assert!(matches!(
        &claims.attempts[0].result,
        Err(Error::Names(glass_wallet::names::ClientError::Refused { status: 410, error })) if error == "taken_back"
    ));
    let waiting = late.waiting_tips("other", "8").await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].state, TipState::TakenBack);
    assert!(
        late.claim_tips("other", "8")
            .await
            .unwrap()
            .attempts
            .is_empty()
    );
    let request = late
        .new_request(None, None)
        .await
        .unwrap()
        .encode()
        .unwrap();
    let client = NamesClient::with_transport(
        format!("{url}/names"),
        network.id(),
        ReqwestTransport::shared(),
    );
    let signed = Signed::new(
        &late.wallet().name_key("8"),
        &network.id(),
        "claim",
        "other",
        clock.get(),
        &[&waiting[0].escrow, &request, "00000000"],
    );
    assert!(matches!(
        client.claim(&signed, &waiting[0].escrow, &request, "00000000").await,
        Err(glass_wallet::names::ClientError::Refused { status: 410, error }) if error == "taken_back"
    ));
    // A take-back of a claimed tip is refused: nothing waits.
    assert!(matches!(
        sender
            .take_back("newuser", None, Duration::ZERO, tokio::time::sleep)
            .await,
        Err(Error::NoTipWaiting)
    ));
    // A week on, the taken-back account is no longer listed or kept.
    clock.advance(8 * DAY);
    names.poll().await;
    assert!(late.waiting_tips("other", "8").await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// `wallet`'s account in a wallet configured for `network`: the same seed,
/// and so the same name keys, as a copy of it left open on the network
/// before a restart is.
async fn copy_on(
    wallet: &WalletService<NetworkProver>,
    network: &Network,
    clock: &Clock,
) -> WalletService<NetworkProver> {
    use glass_wallet::storage::Storage;
    let keyfile =
        glass_wallet::Wallet::from_keyfile_with_prover(&wallet.wallet().to_keyfile(), PROVER)
            .unwrap()
            .on_network(network.id())
            .to_keyfile();
    let storage = MemoryStorage::new();
    storage.save(&keyfile).await.unwrap();
    let mut copy = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
        PROVER,
    )
    .await
    .unwrap();
    copy.set_clock(clock.boxed());
    copy
}

/// Whether `result` is the names service's refusal of a wallet of another
/// network.
fn of_another_network<T: std::fmt::Debug>(result: Result<T, Error>) -> bool {
    matches!(
        result,
        Err(Error::Names(
            glass_wallet::names::ClientError::OtherNetwork { .. }
        ))
    )
}

/// A wallet still configured for another network (the one before a
/// restart), signed in with X as the handle's own account, can neither bind
/// the account, nor upload bundles, nor list or claim the handle's escrowed
/// tips at this network's names service, which refuses every call it signs
/// as of another network; a raw claim signed for that network, or for it
/// but naming this one, is refused too. Nothing it asked is taken: the
/// sign-in's code still binds this network's copy, the escrowed tip still
/// waits to be claimed, and its sender can still take it back. A sender's
/// wallet of the other network is refused both routes before anything is
/// paid or any bundle taken.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_of_another_network_cannot_bind_upload_or_claim() {
    let Setup {
        mut nodes,
        network,
        names: _,
        browser,
        url,
        clock,
        dir,
    } = setup("other-network", CourierLimits::default().ttl_secs).await;
    // The network before a restart: another marker, its proof services gone.
    let previous = Network {
        marker: "5c05".into(),
        vrpc: None,
        validator_url: None,
        ..network.clone()
    };
    assert_ne!(previous.id(), network.id());
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(1_000)).await.unwrap();
    sender
        .tip(
            "newuser",
            Value(100),
            None,
            Duration::ZERO,
            tokio::time::sleep,
        )
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "newuser"), 1);

    let mut home = wallet(&network, &clock).await;
    let mut stale = copy_on(&home, &previous, &clock).await;
    let back = browser.sign_in(7, "newuser").await;
    assert!(of_another_network(
        stale
            .register_name(&code_of(&back), &id_of(&back), false)
            .await
    ));
    let refused = stale
        .register_name(&code_of(&back), &id_of(&back), false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("this wallet is on another network"),
        "{refused}"
    );
    // Refused before the code was read: it still binds this network's copy,
    // whose name key the stale copy shares.
    let registration = home
        .register_name(&code_of(&back), &id_of(&back), false)
        .await
        .unwrap();
    assert_eq!(registration.outcome, "registered");
    assert!(of_another_network(
        stale.top_up_bundles("newuser", "7", 2).await
    ));
    assert_eq!(home.name_account("newuser", "7").await.unwrap().unused, 0);
    assert!(of_another_network(stale.name_account("newuser", "7").await));
    assert!(of_another_network(stale.waiting_tips("newuser", "7").await));
    assert!(of_another_network(stale.claim_tips("newuser", "7").await));
    // A claim made by hand: signed for the other network, refused as such;
    // naming this one, its signature does not hold.
    let waiting = home.waiting_tips("newuser", "7").await.unwrap();
    assert_eq!(listed(&waiting, TipState::Waiting), [100]);
    let escrow = waiting[0].escrow.clone();
    let request = stale
        .new_request(None, None)
        .await
        .unwrap()
        .encode()
        .unwrap();
    let signed = Signed::new(
        &stale.wallet().name_key("7"),
        &previous.id(),
        "claim",
        "newuser",
        clock.get(),
        &[&escrow, &request, "00000000"],
    );
    let client = NamesClient::with_transport(
        format!("{url}/names"),
        previous.id(),
        ReqwestTransport::shared(),
    );
    assert!(matches!(
        client.claim(&signed, &escrow, &request, "00000000").await,
        Err(glass_wallet::names::ClientError::OtherNetwork { .. })
    ));
    let relabelled = Signed {
        network: network.id().to_string(),
        ..signed
    };
    assert!(matches!(
        client.claim(&relabelled, &escrow, &request, "00000000").await,
        Err(glass_wallet::names::ClientError::Refused { status: 401, error }) if error == "signature"
    ));
    // The status names the service's network, which the other network's
    // client refuses.
    assert!(matches!(
        client.status().await,
        Err(glass_wallet::names::ClientError::OtherNetwork { service: Some(service) })
            if service == network.id().to_string()
    ));
    assert_eq!(
        home.names_status().await.unwrap().network,
        network.id().to_string()
    );

    // A sender of the other network is refused before it pays: a direct
    // tip takes no bundle, and an escrowed one opens no escrow.
    home.top_up_bundles("newuser", "7", 2).await.unwrap();
    let mut stale_sender = wallet(&previous, &clock).await;
    // Funded, so that its tips get as far as asking the service.
    stale_sender.mint(Value(100)).await.unwrap();
    assert!(of_another_network(
        stale_sender
            .tip(
                "newuser",
                Value(10),
                None,
                Duration::ZERO,
                tokio::time::sleep
            )
            .await
    ));
    assert!(of_another_network(
        stale_sender.lookup_handle("newuser").await
    ));
    assert!(of_another_network(
        stale_sender.own_account("newuser").await
    ));
    assert_eq!(home.name_account("newuser", "7").await.unwrap().unused, 2);
    assert!(of_another_network(
        stale_sender
            .tip(
                "nobody",
                Value(10),
                None,
                Duration::ZERO,
                tokio::time::sleep
            )
            .await
    ));
    assert!(stale_sender.wallet().escrows().is_empty());
    assert!(stale_sender.history().is_empty());

    // The escrowed tip still waits, and its sender takes it back.
    let waiting = home.waiting_tips("newuser", "7").await.unwrap();
    assert_eq!(listed(&waiting, TipState::Waiting), [100]);
    let taken = sender
        .take_back("newuser", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!((taken.len(), taken[0].amount), (1, Value(100)));
    nodes.flush_and_scan().await;
    sender.receive(Origin::Courier).await.unwrap();
    assert_eq!(sender.balance(), Value(1_000));
    let _ = std::fs::remove_dir_all(dir);
}

/// A registered handle is paid straight to one of its bundles: two senders
/// get different addresses, no escrow is made, and once the bundles are
/// used up a new sender's tip goes into escrow, for the handle's wallet to
/// claim, until a refill. An escrowed tip past its expiry
/// is refused by the service and refunded by its sender's sync.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_handles_are_paid_directly_and_expired_tips_go_back() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        url,
        clock,
        dir,
    } = setup("direct", COURIER_TTL).await;
    let mut alice = wallet(&network, &clock).await;
    let mut bob = wallet(&network, &clock).await;
    alice.mint(Value(1_000)).await.unwrap();
    bob.mint(Value(1_000)).await.unwrap();

    let mut carol = wallet(&network, &clock).await;
    // A login another site starts goes to X as any other: it names no key,
    // so whoever registers its code decides the key, and here Carol does.
    let back = browser.sign_in_from("cross-site", 9, "Carol").await;
    assert_eq!(
        carol
            .register_name(&code_of(&back), &id_of(&back), false)
            .await
            .unwrap()
            .account
            .handle,
        "carol"
    );
    // A second wallet's key cannot take the name without asking to.
    let back = browser.sign_in(9, "Carol").await;
    assert!(matches!(
        bob.register_name(&code_of(&back), &id_of(&back), false).await,
        Err(Error::Names(glass_wallet::names::ClientError::Refused { status: 409, error })) if error == "bound"
    ));
    carol.top_up_bundles("carol", "9", 2).await.unwrap();

    let to_alice = alice
        .tip("carol", Value(10), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    let to_bob = bob
        .tip(
            "@CAROL",
            Value(20),
            None,
            Duration::ZERO,
            tokio::time::sleep,
        )
        .await
        .unwrap();
    let (
        TipRoute::Registered {
            address: a,
            last_resort: false,
            user_id,
            ..
        },
        TipRoute::Registered {
            address: b,
            last_resort: false,
            ..
        },
    ) = (&to_alice.route, &to_bob.route)
    else {
        panic!("not paid directly: {:?} {:?}", to_alice.route, to_bob.route);
    };
    assert_ne!(a, b);
    assert_eq!(user_id, "9");
    assert!(alice.wallet().escrows().is_empty() && bob.wallet().escrows().is_empty());
    assert!(alice.tips().is_empty());
    nodes.flush_and_scan().await;
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(carol.balance(), Value(30));
    // No escrow was made for carol.
    assert!(carol.waiting_tips("carol", "9").await.unwrap().is_empty());
    // The two bundles are used. A new sender is shown Carol's account,
    // taking nothing; its tip, confirmed for it, finds no bundle left and is
    // refused unpaid, and the handle then shows the escrow route. A tip
    // confirmed for that goes into escrow until Carol refills, held for her
    // wallet to claim, while Alice can resolve her existing address.
    let mut new_sender = wallet(&network, &clock).await;
    new_sender.mint(Value(1_000)).await.unwrap();
    let Resolved::Named {
        user_id: shown_id,
        key: shown_key,
        ..
    } = new_sender.resolve_handle("carol").await.unwrap()
    else {
        panic!("carol is shown by her account");
    };
    assert_eq!(shown_id, "9");
    assert!(matches!(
        new_sender
            .tip(
                "carol",
                Value(10),
                Some(ConfirmedRoute::Account {
                    user_id: shown_id,
                    key: shown_key
                }),
                Duration::ZERO,
                tokio::time::sleep
            )
            .await,
        Err(Error::TipRouteChanged { .. })
    ));
    assert_eq!(new_sender.balance(), Value(1_000));
    assert_eq!(
        new_sender.resolve_handle("carol").await.unwrap(),
        Resolved::Exhausted {
            handle: "carol".into()
        }
    );
    assert!(new_sender.wallet().payee("carol").is_none());
    let escrowed = new_sender
        .tip(
            "carol",
            Value(10),
            Some(ConfirmedRoute::Escrow),
            Duration::ZERO,
            tokio::time::sleep,
        )
        .await
        .unwrap();
    assert!(matches!(escrowed.route, TipRoute::Escrow { .. }));
    assert_eq!(new_sender.balance(), Value(990));
    assert_eq!(new_sender.wallet().escrows().len(), 1);
    assert!(new_sender.wallet().payee("carol").is_none());
    assert!(matches!(
        alice.resolve_handle("carol").await.unwrap(),
        Resolved::Registered { kept: true, request, .. } if request.opening.address() == *a
    ));
    // Handed over once final, it waits for Carol's wallet, which claims it
    // by its name key as any escrowed tip.
    assert_eq!(
        uploaded(&land(&mut nodes, &mut new_sender).await, "carol"),
        1
    );
    let waiting = carol.waiting_tips("carol", "9").await.unwrap();
    assert_eq!(listed(&waiting, TipState::Waiting), [10]);
    let claims = carol.claim_tips("carol", "9").await.unwrap();
    assert_eq!(claims.attempts.len(), 1);
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 10);
    nodes.flush_and_scan().await;
    names.poll().await;
    let payouts = carol.collect_payouts("carol", "9").await.unwrap();
    assert_eq!(credited(&payouts), [10]);
    assert_eq!(carol.balance(), Value(40));
    // Once Carol refills, the next tip, confirmed for escrow, takes a
    // bundle of her own and is refused unpaid, and the handle then shows
    // that bundle's address.
    let account = carol.top_up_bundles("carol", "9", 1).await.unwrap();
    assert_eq!(account.unused, 2);
    assert!(matches!(
        new_sender
            .tip(
                "carol",
                Value(10),
                Some(ConfirmedRoute::Escrow),
                Duration::ZERO,
                tokio::time::sleep
            )
            .await,
        Err(Error::TipRouteChanged { .. })
    ));
    assert_eq!(new_sender.balance(), Value(990));
    assert!(matches!(
        new_sender.resolve_handle("carol").await.unwrap(),
        Resolved::Registered { kept: true, request, .. }
            if request.opening.address() != *a && request.opening.address() != *b
    ));
    assert_eq!(carol.name_account("carol", "9").await.unwrap().unused, 1);
    alice.ratchet().await.unwrap();

    // A tip to a handle with no wallet, never claimed. Its payment names
    // the handle, as a direct tip's does.
    alice
        .tip("dave", Value(30), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(
        alice.wallet().last_transfer().unwrap().tip.as_deref(),
        Some("dave")
    );
    assert_eq!(uploaded(&land(&mut nodes, &mut alice).await, "dave"), 1);
    let mut dave = wallet(&network, &clock).await;
    browser.join(&dave, 10, "dave").await;
    // Fifteen days on, the service will not sweep it...
    clock.advance(15 * DAY);
    let waiting = dave.waiting_tips("dave", "10").await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].state, TipState::Expired);
    assert!(
        dave.claim_tips("dave", "10")
            .await
            .unwrap()
            .attempts
            .is_empty()
    );
    let request = dave
        .new_request(None, None)
        .await
        .unwrap()
        .encode()
        .unwrap();
    let client = NamesClient::with_transport(
        format!("{url}/names"),
        network.id(),
        ReqwestTransport::shared(),
    );
    let signed = Signed::new(
        &dave.wallet().name_key("10"),
        &network.id(),
        "claim",
        "dave",
        clock.get(),
        &[&waiting[0].escrow, &request, "00000000"],
    );
    assert!(matches!(
        client.claim(&signed, &waiting[0].escrow, &request, "00000000").await,
        Err(glass_wallet::names::ClientError::Refused { status: 410, error }) if error == "expired"
    ));
    // ...and Alice's next sync takes it back, from the proof her wallet
    // kept: the courier has dropped the coin by now.
    tokio::time::sleep(Duration::from_secs(COURIER_TTL + 1)).await;
    let before = alice.balance();
    let changes = alice.refresh_tips(Duration::ZERO, tokio::time::sleep).await;
    assert!(
        changes
            .iter()
            .any(|c| matches!(c, TipChange::TakenBack(t) if t.expired && t.amount == Value(30))),
        "{changes:?}"
    );
    nodes.flush_and_scan().await;
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(before.0 + 30));
    let dave_tip = alice
        .tips()
        .into_iter()
        .find(|t| t.handle == "dave")
        .unwrap();
    assert_eq!(dave_tip.status, TipStatus::Refunded);
    assert!(matches!(
        alice.wallet().escrows()[0].state,
        EscrowState::TakenBack { expired: true, .. }
    ));
    // The service, which looks nothing up for a listing, lists it expired:
    // never claimed, and its sender's to take back.
    names.poll().await;
    assert_eq!(
        dave.waiting_tips("dave", "10").await.unwrap()[0].state,
        TipState::Expired
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A faucet sign-in with X that a wallet launched (`names=1`) is X's word
/// on who holds a handle whatever the campaign answers: one the campaign
/// declines still suspends another account's binding under the handle, so
/// lookups stop handing out the former holder's bundles. It gets no names
/// code, and the campaign's outcome is the same whether or not the
/// suspension could be saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_declined_faucet_sign_in_still_suspends_the_handles_stale_binding() {
    let Setup {
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup_full(
        "faucet-declined",
        CourierLimits::default().ttl_secs,
        None,
        true,
    )
    .await;
    let mut carol = wallet(&network, &clock).await;
    browser.join(&carol, 9, "carol").await;
    carol.top_up_bundles("carol", "9", 2).await.unwrap();
    assert_eq!(names.key("carol").await.unwrap().user_id, "9");
    // Account 19 has claimed from the campaign already, as @dan.
    let dan = wallet(&network, &clock).await;
    let back = browser.faucet_sign_in(&dan, 19, "dan", false).await;
    assert!(back.contains("faucet=issued"), "{back}");
    let declined = |back: &str| {
        let url = reqwest::Url::parse(back).unwrap();
        assert!(url.query().unwrap().contains("faucet=claimed"), "{back}");
        assert_eq!(url.fragment(), None, "no names code: {back}");
    };
    // X now says @carol is account 19, whose launched sign-in the campaign
    // declines. While the registry cannot be saved, the stale binding is
    // refused all the same, and the campaign answers as ever.
    let blocked = registry(&dir, &network).join("names.json.tmp");
    std::fs::create_dir_all(&blocked).unwrap();
    let again = wallet(&network, &clock).await;
    declined(&browser.faucet_sign_in(&again, 19, "carol", true).await);
    assert_eq!(
        names.key("carol").await.unwrap_err().0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    std::fs::remove_dir(&blocked).unwrap();
    declined(&browser.faucet_sign_in(&again, 19, "carol", true).await);
    assert_eq!(
        names.key("carol").await.unwrap_err().0,
        StatusCode::NOT_FOUND
    );
    let fresh = wallet(&network, &clock).await;
    assert_eq!(
        fresh.lookup_handle("carol").await.unwrap(),
        Lookup::NotRegistered
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A names sign-in that cannot finish goes back to the wallet app it was
/// started for, never to the faucet's, where the two are apart: one whose
/// login cookie is gone (expired) or another's, one finished already, and
/// one X turned away all come back as `#names=…`. The state's word that a
/// names sign-in started it chooses only between the two configured apps:
/// one that does not say so is the faucet's, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_names_sign_in_that_cannot_finish_returns_to_the_wallet_app() {
    let Setup {
        nodes,
        browser,
        url,
        dir,
        ..
    } = setup_with("sign-in-exits", COURIER_TTL, Some("https://wallet.test/")).await;
    let started = || async {
        let response = browser
            .http
            .get(format!("{url}/names/login/x"))
            .header("sec-fetch-site", "same-site")
            .send()
            .await
            .unwrap();
        let authorize = location(&response);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let response = browser
            .http
            .get(format!("{authorize}&user=9:carol"))
            .send()
            .await
            .unwrap();
        (cookie, location(&response))
    };
    let http = browser.http.clone();
    let finish = |callback: String, cookie: String| {
        let http = http.clone();
        async move {
            let mut request = http.get(callback);
            if !cookie.is_empty() {
                request = request.header(header::COOKIE, cookie);
            }
            location(&request.send().await.unwrap())
        }
    };
    let expired = "https://wallet.test/#names=expired";
    let (cookie, callback) = started().await;
    let (_, other) = started().await;
    // Its cookie expired, or another login's.
    assert_eq!(finish(callback.clone(), String::new()).await, expired);
    assert_eq!(finish(other.clone(), cookie.clone()).await, expired);
    // Finished once, then again.
    let back = finish(callback.clone(), cookie.clone()).await;
    assert!(
        back.starts_with("https://wallet.test/#names=signed_in&"),
        "{back}"
    );
    assert_eq!(finish(callback.clone(), cookie.clone()).await, expired);
    // X turned the user away.
    let (cookie, callback) = started().await;
    let state = callback.split("state=").nth(1).unwrap();
    assert_eq!(
        finish(
            format!("{url}/callback/x?error=access_denied&state={state}"),
            cookie
        )
        .await,
        "https://wallet.test/#names=denied"
    );
    // A state no names sign-in made is the faucet's.
    assert_eq!(
        finish(
            format!("{url}/callback/x?code=c&state=forged"),
            String::new()
        )
        .await,
        "https://app.test/?faucet=expired"
    );
    drop(nodes);
    let _ = std::fs::remove_dir_all(dir);
}

/// The security headers of a names sign-in's result page.
fn assert_result_page(response: &reqwest::Response) {
    let headers = response.headers();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(headers.get(header::LOCATION).is_none(), "{headers:?}");
    assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(
        headers[header::CONTENT_SECURITY_POLICY],
        "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    // The login's cookie is cleared, as a redirect back clears it.
    assert!(
        headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .starts_with("glass_faucet_state=; Path=/; Max-Age=0;"),
        "{headers:?}"
    );
}

/// A sign-in the CLI started (`/names/login/x?cli=1`) ends at a page of
/// the names service's own, not at the wallet app: `200` HTML showing the
/// command that registers its code, the code in the page's body and in no
/// address, under headers that keep it out of caches, referrers and frames.
/// The mark is the login's, kept with it from its start: a callback whose
/// state is rewritten to say otherwise finds no login and issues no code.
/// One the CLI did not start redirects to the wallet app exactly as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cli_sign_in_ends_at_a_page_showing_the_register_command() {
    let Setup {
        nodes,
        network,
        browser,
        url,
        clock,
        dir,
        ..
    } = setup_with("cli-page", COURIER_TTL, Some("https://wallet.test/")).await;
    let response = browser
        .finish_at("/names/login/x?cli=1", "none", 9, "Carol")
        .await;
    assert_result_page(&response);
    let page = response.text().await.unwrap();
    assert!(page.contains("Signed in to X as @carol"), "{page}");
    let command = register_command(&page);
    assert_eq!(&command[..2], ["name", "register"], "{command:?}");
    assert_eq!(flag_value(&command, "--id"), "9");
    assert_eq!(flag_value(&command, "--service"), url);
    let code = flag_value(&command, "--code").to_owned();
    assert!(!code.is_empty());
    // The code is a sign-in's like any other: a wallet registers it.
    let carol = wallet(&network, &clock).await;
    let registration = carol.register_name(&code, "9", false).await.unwrap();
    assert_eq!(registration.account.handle, "carol");

    // A sign-in the CLI did not start goes back to the app as before.
    let back = browser.sign_in_from("none", 10, "Dave").await;
    assert!(
        back.starts_with("https://wallet.test/#names=signed_in&code="),
        "{back}"
    );
    assert_eq!(id_of(&back), "10");

    // A CLI sign-in that cannot finish says so on a page of its own, with
    // no code: one whose cookie is gone, and one X turned away.
    let cli = format!("{url}/names/login/x?cli=1");
    let (_, callback) = browser.started_from(&cli, "none", 11, "erin").await;
    let response = browser.http.get(&callback).send().await.unwrap();
    assert_result_page(&response);
    let page = response.text().await.unwrap();
    assert!(
        page.contains("This sign-in is no longer under way"),
        "{page}"
    );
    assert!(!page.contains("--code"), "{page}");
    let (cookie, callback) = browser.started_from(&cli, "none", 11, "erin").await;
    let state = callback.split("state=").nth(1).unwrap().to_owned();
    let response = browser
        .http
        .get(format!(
            "{url}/callback/x?error=access_denied&state={state}"
        ))
        .header(header::COOKIE, cookie)
        .send()
        .await
        .unwrap();
    assert_result_page(&response);
    let page = response.text().await.unwrap();
    assert!(page.contains("X did not sign you in"), "{page}");
    assert!(!page.contains("--code"), "{page}");

    // The mark cannot be taken off or put on at the callback: a state
    // rewritten either way, its cookie to match, is no login's, and comes
    // back with no code to the address the rewritten state names.
    let (_, callback) = browser.started_from(&cli, "none", 11, "erin").await;
    let state = callback.split("state=").nth(1).unwrap().to_owned();
    let unmarked = state.replacen("names.cli.", "names.", 1);
    assert_ne!(unmarked, state);
    let response = browser
        .http
        .get(callback.replace(&state, &unmarked))
        .header(header::COOKIE, format!("glass_faucet_state={unmarked}"))
        .send()
        .await
        .unwrap();
    assert_eq!(location(&response), "https://wallet.test/#names=expired");
    let plain = format!("{url}/names/login/x");
    let (_, callback) = browser.started_from(&plain, "none", 11, "erin").await;
    let state = callback.split("state=").nth(1).unwrap().to_owned();
    let marked = state.replacen("names.", "names.cli.", 1);
    let response = browser
        .http
        .get(callback.replace(&state, &marked))
        .header(header::COOKIE, format!("glass_faucet_state={marked}"))
        .send()
        .await
        .unwrap();
    assert_result_page(&response);
    let page = response.text().await.unwrap();
    assert!(
        page.contains("This sign-in is no longer under way"),
        "{page}"
    );
    assert!(!page.contains("--code"), "{page}");
    drop(nodes);
    let _ = std::fs::remove_dir_all(dir);
}

/// A sender takes no bundle to show a handle, keeps the one its first
/// confirmed tip takes, and tips it again without taking another; once the handle names another key, the
/// kept bundle is not replaced until the sender forgets it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sender_keeps_the_bundle_it_was_given_until_the_key_changes() {
    let Setup {
        mut nodes,
        network,
        browser,
        clock,
        dir,
        ..
    } = setup("kept", CourierLimits::default().ttl_secs).await;
    let mut alice = wallet(&network, &clock).await;
    alice.mint(Value(1_000)).await.unwrap();
    let mut carol = wallet(&network, &clock).await;
    browser.join(&carol, 9, "Carol").await;
    assert_eq!(
        carol.top_up_bundles("carol", "9", 2).await.unwrap().unused,
        2
    );

    // Resolving for display takes no bundle; the first tip, confirmed for
    // the account shown, takes one and keeps it; resolving again and the
    // next tip use the kept one.
    let Resolved::Named { user_id, key, .. } = alice.resolve_handle("@Carol").await.unwrap() else {
        panic!("carol is registered and nothing was kept");
    };
    assert_eq!(carol.name_account("carol", "9").await.unwrap().unused, 2);
    let shown = ConfirmedRoute::Account { user_id, key };
    let mut paid_to = Vec::new();
    for amount in [10, 20] {
        let tipped = alice
            .tip(
                "carol",
                Value(amount),
                Some(shown.clone()),
                Duration::ZERO,
                tokio::time::sleep,
            )
            .await
            .unwrap();
        let TipRoute::Registered { address, .. } = tipped.route else {
            panic!("carol is registered: {:?}", tipped.route);
        };
        paid_to.push(address);
        assert_eq!(carol.name_account("carol", "9").await.unwrap().unused, 1);
        nodes.flush_and_scan().await;
        alice.ratchet().await.unwrap();
    }
    assert_eq!(paid_to[0], paid_to[1]);
    let payee = alice.wallet().payee("carol").cloned().unwrap();
    assert_eq!(
        (payee.handle.as_str(), payee.user_id.as_str()),
        ("carol", "9")
    );
    let Resolved::Registered {
        payee: again,
        request,
        kept: true,
        ..
    } = alice.resolve_handle("carol").await.unwrap()
    else {
        panic!("the bundle was kept");
    };
    assert_eq!(again, payee);
    assert_eq!(request.opening.address(), paid_to[0]);
    assert_eq!(carol.name_account("carol", "9").await.unwrap().unused, 1);
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(carol.balance(), Value(30));
    // The kept bundle is in the keyfile.
    let reopened =
        glass_wallet::Wallet::from_keyfile_with_prover(&alice.wallet().to_keyfile(), PROVER)
            .unwrap();
    assert_eq!(reopened.payee("carol"), Some(&payee));
    // A handle with no wallet resolves to escrow, keeping nothing.
    assert_eq!(
        alice.resolve_handle("dave").await.unwrap(),
        Resolved::NotRegistered {
            handle: "dave".into()
        }
    );
    assert!(alice.wallet().payee("dave").is_none());

    // X gives @carol to another account (19), which has not registered
    // its code yet: the handle is suspended at that sign-in. A sender
    // with no kept bundle is answered unregistered (a tip would go to
    // escrow), and Alice, whose kept bundle pays account 9, is told and
    // pays nothing, rather than pay 9's address on.
    let balance = alice.balance();
    browser.sign_in(19, "carol").await;
    let fresh = wallet(&network, &clock).await;
    assert_eq!(
        fresh.lookup_handle("carol").await.unwrap(),
        glass_wallet::names::Lookup::NotRegistered
    );
    assert!(matches!(
        alice.resolve_handle("carol").await,
        Err(Error::NameKeyChanged { handle }) if handle == "carol"
    ));
    assert!(matches!(
        alice
            .tip("carol", Value(5), None, Duration::ZERO, tokio::time::sleep)
            .await,
        Err(Error::NameKeyChanged { .. })
    ));
    assert_eq!(alice.balance(), balance);
    // X gives @carol back to account 9, which signs in again below.

    // Carol's account moves to a new wallet's key: Alice's kept bundle
    // pays the old one, so she is told rather than switched over.
    let mut carol2 = wallet(&network, &clock).await;
    let back = browser.sign_in(9, "carol").await;
    assert_eq!(
        carol2
            .register_name(&code_of(&back), &id_of(&back), true)
            .await
            .unwrap()
            .outcome,
        "rekeyed"
    );
    carol2.top_up_bundles("carol", "9", 2).await.unwrap();
    for _ in 0..2 {
        assert!(matches!(
            alice.resolve_handle("carol").await,
            Err(Error::NameKeyChanged { handle }) if handle == "carol"
        ));
    }
    assert!(matches!(
        alice
            .tip("carol", Value(5), None, Duration::ZERO, tokio::time::sleep)
            .await,
        Err(Error::NameKeyChanged { .. })
    ));
    assert_eq!(alice.wallet().payee("carol"), Some(&payee));
    assert_eq!(carol2.name_account("carol", "9").await.unwrap().unused, 2);
    // Forgetting it shows the new wallet's account, and the next tip takes
    // its bundle.
    assert!(alice.forget_handle("@carol").await.unwrap());
    assert!(!alice.forget_handle("carol").await.unwrap());
    let Resolved::Named { key, .. } = alice.resolve_handle("carol").await.unwrap() else {
        panic!("carol is registered");
    };
    assert_eq!(key, carol2.wallet().name_key("9").derive_pubkey());
    assert_eq!(carol2.name_account("carol", "9").await.unwrap().unused, 2);
    // The earlier tips still name the handle they tipped: it is each
    // payment's own, not the forgotten bundle's. So does one to the new
    // wallet, and a reopened wallet keeps them all.
    alice
        .tip("carol", Value(5), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(carol2.name_account("carol", "9").await.unwrap().unused, 1);
    let tips = |wallet: &glass_wallet::Wallet<NetworkProver>| {
        wallet
            .history()
            .iter()
            .filter(|t| t.tip.is_some())
            .map(|t| (t.amount.0, t.tip.clone().unwrap()))
            .collect::<Vec<_>>()
    };
    let tipped = vec![
        (10, "carol".into()),
        (20, "carol".into()),
        (5, "carol".into()),
    ];
    assert_eq!(tips(alice.wallet()), tipped);
    let reopened =
        glass_wallet::Wallet::from_keyfile_with_prover(&alice.wallet().to_keyfile(), PROVER)
            .unwrap();
    assert_eq!(tips(&reopened), tipped);
    let _ = std::fs::remove_dir_all(dir);
}

/// A kept bundle is a plain local cache: it has no part in which copy's
/// backup is the later. Two copies of one wallet: the first keeps Carol's
/// bundle and backs it up; the second, which never looked Carol up, issues
/// addresses (saving more often) and replaces that backup as it is. A
/// wallet restored from the words keeps no bundle for Carol: once Carol's
/// account moves to another key, the copy that kept the bundle is told,
/// and the restored one takes the new key as a first lookup does (a known
/// limit, docs/status.md).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_from_a_copy_that_never_saw_a_kept_bundle_does_not_hold_it() {
    let Setup {
        nodes,
        network,
        browser,
        clock,
        dir,
        ..
    } = setup("kept-backup", COURIER_TTL).await;
    let network = Network {
        backup: network.courier.clone(),
        ..network
    };
    let carol = wallet(&network, &clock).await;
    browser.join(&carol, 9, "carol").await;
    let mut carol = carol;
    carol.top_up_bundles("carol", "9", 2).await.unwrap();
    let storage = Durable::default();
    let mut first = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    first.set_clock(clock.boxed());
    let words = first.wallet().mnemonic().unwrap().to_string();
    let copy = storage.0.lock().unwrap().clone();
    let mut second = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(copy)))),
        PROVER,
    )
    .await
    .unwrap();
    second.set_clock(clock.boxed());
    let Resolved::Registered { payee, .. } = first.take_handle("carol", None).await.unwrap() else {
        panic!("carol is registered");
    };
    first.back_up().await.unwrap();
    for _ in 0..3 {
        second.new_address().await.unwrap();
    }
    assert!(second.wallet().revision() > first.wallet().revision());
    second.back_up().await.unwrap();
    assert_eq!(second.wallet().payee("carol"), None);

    // Carol's account moves to another wallet's key.
    let carol2 = wallet(&network, &clock).await;
    let back = browser.sign_in(9, "carol").await;
    carol2
        .register_name(&code_of(&back), &id_of(&back), true)
        .await
        .unwrap();
    let mut carol2 = carol2;
    carol2.top_up_bundles("carol", "9", 2).await.unwrap();
    let mut restored = WalletService::restore_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
        PROVER,
    )
    .await
    .unwrap();
    restored.set_clock(clock.boxed());
    assert_eq!(restored.wallet().payee("carol"), None);
    let resolved = first.resolve_handle("carol").await;
    assert!(
        matches!(&resolved, Err(Error::NameKeyChanged { handle }) if handle == "carol"),
        "{resolved:?}"
    );
    let resolved = restored.resolve_handle("carol").await.unwrap();
    assert!(
        matches!(&resolved, Resolved::Named { key, .. } if hex::encode(key.to_bytes()) != payee.key)
    );
    drop(nodes);
    let _ = std::fs::remove_dir_all(dir);
}

/// `glass wallet` against the names service: tip a handle with no wallet,
/// list the tip, take it back and receive it, and print the sign-in address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_tips_lists_and_takes_back() {
    let Setup {
        mut nodes,
        network,
        dir,
        url,
        ..
    } = setup("cli", CourierLimits::default().ttl_secs).await;
    let keyfile = dir.join("cli.bin");
    let flags = vec![
        format!("--publisher={}", network.publisher),
        format!("--vrpc={}", network.vrpc.clone().unwrap()),
        format!(
            "--validator={}",
            hex::encode(network.validator.unwrap().to_bytes())
        ),
        format!("--validator-url={}", network.validator_url.clone().unwrap()),
        format!(
            "--publisher-key={}",
            hex::encode(network.publisher_key.unwrap().serialize())
        ),
        format!("--uniqueness-window={WINDOW}"),
        format!("--max-anchor-age={MAX_ANCHOR_AGE}"),
        format!("--courier={}", network.courier.clone().unwrap()),
        format!("--names={url}/names"),
    ];
    // `glass wallet <flags> <args>`: whether it succeeded, and what it
    // printed.
    let run_with = |flags: Vec<String>, args: Vec<String>| {
        let dir = dir.clone();
        let keyfile = keyfile.clone();
        async move {
            tokio::task::spawn_blocking(move || {
                let output = std::process::Command::new(env!("CARGO_BIN_EXE_glass"))
                    .current_dir(&dir)
                    .arg("wallet")
                    .arg("--keyfile")
                    .arg(&keyfile)
                    .args(&flags)
                    .args(&args)
                    .output()
                    .expect("the glass binary runs");
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                (output.status.success(), stdout, stderr)
            })
            .await
            .unwrap()
        }
    };
    let run = |args: Vec<String>| run_with(flags.clone(), args);
    let glass = |args: Vec<String>| async move {
        let (success, stdout, stderr) = run(args.clone()).await;
        assert!(success, "{args:?}: {stdout}\n{stderr}");
        stdout
    };
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    // The same flags, the names URL changed: to a path of the same origin
    // that serves no names service (a hand-over to it fails), or to
    // another origin (none is made).
    let names_at = |names: String| -> Vec<String> {
        flags
            .iter()
            .map(|flag| match flag.starts_with("--names=") {
                true => format!("--names={names}"),
                false => flag.clone(),
            })
            .collect()
    };
    let unreachable = names_at(format!("{url}/missing/names"));
    let elsewhere = names_at("http://127.0.0.1:9/names".to_owned());
    glass(args(&["init"])).await;
    glass(args(&["mint", "--amount", "100"])).await;
    let out = glass(args(&["tip", "@Erin", "25", "--timeout", "0"])).await;
    assert!(out.contains("tipped @erin 25 into escrow"), "{out}");
    nodes.flush_and_scan().await;
    glass(args(&["ratchet"])).await;
    let out = glass(args(&["tip", "@Erin", "15", "--timeout", "0"])).await;
    assert!(out.contains("tipped @erin 15 into escrow"), "{out}");
    // Not final yet: not with the names service.
    let out = glass(args(&["tips", "--timeout", "0"])).await;
    assert!(out.contains("@erin") && out.contains("landing"), "{out}");
    nodes.flush_and_scan().await;
    glass(args(&["ratchet"])).await;
    // With a names service of another origin, the escrows are sent nothing:
    // said so, listed as escrowed elsewhere, and nothing to retry.
    let (success, stdout, stderr) = run_with(elsewhere, args(&["tips", "--timeout", "0"])).await;
    assert!(success, "{stdout}\n{stderr}");
    assert!(stderr.contains("so nothing was sent"), "{stderr}");
    assert!(
        stdout.contains("not the names service configured now"),
        "{stdout}"
    );
    assert!(stdout.contains("landing"), "{stdout}");
    // A hand-over that fails is said so, the tips are still listed, and
    // the command fails: running it again hands them over.
    let (success, stdout, stderr) =
        run_with(unreachable.clone(), args(&["tips", "--timeout", "0"])).await;
    assert!(!success, "{stdout}\n{stderr}");
    assert!(stderr.contains("tried again next time"), "{stderr}");
    assert!(stderr.contains("run `tips` again"), "{stderr}");
    assert!(stdout.contains("landing"), "{stdout}");
    let out = glass(args(&["tips", "--timeout", "0"])).await;
    assert!(
        out.contains("handed the names service the escrow for @erin"),
        "{out}"
    );
    assert!(out.contains("@erin") && out.contains("waiting"), "{out}");
    // One tip taken back by its escrow, as `tips` lists it: the other
    // waits on.
    let escrow_of = |out: &str, amount: &str| {
        out.lines()
            .find(|line| line.split_whitespace().nth(2) == Some(amount))
            .and_then(|line| line.split("escrow ").nth(1))
            .map(|escrow| escrow.trim().to_owned())
            .unwrap_or_else(|| panic!("no {amount} tip listed: {out}"))
    };
    let escrow = escrow_of(&out, "25");
    let out = glass(args(&[
        "tip-take-back",
        "erin",
        "--escrow",
        &escrow,
        "--timeout",
        "0",
    ]))
    .await;
    assert!(out.contains("took back 25 from @erin"), "{out}");
    assert!(!out.contains("took back 15"), "{out}");
    nodes.flush_and_scan().await;
    let out = glass(args(&["tips", "--timeout", "0"])).await;
    assert!(out.contains("taken back"), "{out}");
    assert!(
        out.lines()
            .any(|line| line.contains(" 15 ") && line.contains("waiting")),
        "{out}"
    );
    // Without --escrow, every tip to the handle still in escrow.
    let out = glass(args(&["tip-take-back", "erin", "--timeout", "0"])).await;
    assert!(out.contains("took back 15 from @erin"), "{out}");
    nodes.flush_and_scan().await;
    glass(args(&["receive"])).await;
    glass(args(&["tips", "--timeout", "0"])).await;
    assert_eq!(glass(args(&["balance"])).await.trim(), "100");
    let out = glass(args(&["tips", "--timeout", "0"])).await;
    assert!(!out.contains("waiting"), "{out}");
    let out = glass(args(&["name", "login-url"])).await;
    assert!(out.contains(&format!("{url}/names/login/x")), "{out}");
    assert!(!out.contains("key="), "{out}");
    // A handle is read once: one `@` and the space around it come off, and
    // anything else in it is refused, never read as a shorter handle.
    let out = glass(args(&["tip-forget", " @Erin "])).await;
    assert_eq!(out.trim(), "no address was kept for @erin");
    for handle in ["@@erin", "@ erin", "er in", "@erin@"] {
        let (success, stdout, stderr) = run(args(&["tip", handle, "1", "--timeout", "0"])).await;
        assert!(!success, "{handle}: {stdout}");
        assert!(stderr.contains("not an X handle"), "{handle}: {stderr}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// The CLI's sign-in hand-off, as its user follows it: `name login-url`
/// prints a sign-in address, which ends, past X, at the names service's
/// page showing the `name register` command; run as shown, it binds the
/// account. The command names the service that issued the code, and
/// `name register` sends nothing unless it is the names service configured:
/// not with `--service` naming another, nor once `[wallet] names` has
/// changed since the sign-in started, nor without `--service`. The code
/// stays good for the service that issued it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_registers_a_name_from_its_sign_in_page() {
    let Setup {
        nodes,
        network,
        browser,
        url,
        dir,
        ..
    } = setup_with("cli-register", COURIER_TTL, Some("https://wallet.test/")).await;
    let keyfile = dir.join("cli.bin");
    let flags = cli_flags(&network, &format!("{url}/names"));
    let glass = |flags: Vec<String>, args: &'static [&'static str]| {
        let (dir, keyfile) = (dir.clone(), keyfile.clone());
        async move {
            let (success, stdout, stderr) = run_glass(&dir, &keyfile, &flags, args).await;
            assert!(success, "{args:?}: {stdout}\n{stderr}");
            stdout
        }
    };
    glass(flags.clone(), &["init"]).await;
    let out = glass(flags.clone(), &["name", "login-url"]).await;
    let start = out.lines().next().unwrap().to_owned();
    assert_eq!(start, format!("{url}/names/login/x?cli=1"), "{out}");
    assert!(out.contains("glass wallet name register"), "{out}");
    let response = browser.finish_from(&start, "none", 12, "Frank").await;
    assert_result_page(&response);
    let command = register_command(&response.text().await.unwrap());
    let args: Vec<&str> = command.iter().map(String::as_str).collect();
    assert_eq!(flag_value(&command, "--service"), url);

    // `[wallet] names` changed since the sign-in started: the code is not
    // sent to the service configured now, nor anything else.
    let (recorder, requests) = recording_service().await;
    let switched = cli_flags(&network, &format!("{recorder}/names"));
    let (success, stdout, stderr) = run_glass(&dir, &keyfile, &switched, &args).await;
    assert!(!success, "{stdout}\n{stderr}");
    assert!(
        stderr.contains(&format!(
            "the sign-in's code was issued by the names service at {url}, not the one \
             configured ({recorder})"
        )),
        "{stderr}"
    );
    assert!(stderr.contains("nothing was sent"), "{stderr}");
    // `--service` naming another origin than the one configured.
    let mut other = args.clone();
    let at = other
        .iter()
        .position(|arg| arg.starts_with("--service="))
        .unwrap();
    other[at] = "--service=http://other.test:8080/names";
    let (success, stdout, stderr) = run_glass(&dir, &keyfile, &switched, &other).await;
    assert!(!success, "{stdout}\n{stderr}");
    assert!(stderr.contains("nothing was sent"), "{stderr}");
    // `--service` is required.
    let mut without = args.clone();
    without.remove(at);
    let (success, stdout, stderr) = run_glass(&dir, &keyfile, &switched, &without).await;
    assert!(!success, "{stdout}\n{stderr}");
    assert!(stderr.contains("--service"), "{stderr}");
    assert!(requests.lock().unwrap().is_empty());

    // A code may start with `-` (it is URL-safe base64): joined to its
    // flag as the page shows it, it is read as the code, which the service
    // then answers for, and as no option.
    let mut hyphen = args.clone();
    let code = hyphen
        .iter()
        .position(|arg| arg.starts_with("--code="))
        .unwrap();
    hyphen[code] = "--code=-not-a-code-of-this-service";
    let (success, stdout, stderr) = run_glass(&dir, &keyfile, &flags, &hyphen).await;
    assert!(!success, "{stdout}\n{stderr}");
    assert!(!stderr.contains("unexpected argument"), "{stderr}");
    assert!(!stderr.contains("Usage:"), "{stderr}");

    // As the page shows it, with the configuration that started it.
    let (success, stdout, stderr) = run_glass(&dir, &keyfile, &flags, &args).await;
    assert!(success, "{stdout}\n{stderr}");
    assert!(stdout.contains("@frank"), "{stdout}");
    let out = glass(flags.clone(), &["name", "status", "@frank"]).await;
    assert!(out.contains("@frank"), "{out}");
    drop(nodes);
    let _ = std::fs::remove_dir_all(dir);
}

/// A transport that can cut the next publisher submission short, as a
/// crash between signing and submitting would, and records each one.
struct Flaky {
    inner: glass_wallet::transport::SharedTransport,
    publisher: String,
    fail_next: std::sync::atomic::AtomicBool,
    submitted: StdMutex<Vec<Vec<u8>>>,
    /// Fail every escrow upload to the names service while set.
    fail_escrow: std::sync::atomic::AtomicBool,
    vrpc: String,
    /// Fail every inclusion proof asked of the proof service while set.
    fail_inclusion: std::sync::atomic::AtomicBool,
    /// Send escrow uploads to this origin's `/names/escrow` instead while set.
    escrow_detour: StdMutex<Option<String>>,
    /// Leave every escrow upload unanswered, for good, while set.
    hang_escrow: std::sync::atomic::AtomicBool,
    /// How many escrow uploads were asked, answered or not.
    escrow_asked: AtomicU64,
}

impl Flaky {
    fn new(network: &Network) -> Arc<Self> {
        Arc::new(Flaky {
            inner: ReqwestTransport::shared(),
            publisher: network.publisher.clone(),
            fail_next: Default::default(),
            submitted: Default::default(),
            fail_escrow: Default::default(),
            vrpc: network.vrpc.clone().unwrap_or_default(),
            fail_inclusion: Default::default(),
            escrow_detour: Default::default(),
            hang_escrow: Default::default(),
            escrow_asked: Default::default(),
        })
    }
}

impl Flaky {
    /// A `POST`, through the inner transport's `post_unforwarded` when
    /// `unforwarded`, so a names call keeps its redirect rule.
    fn sent<'a>(
        &'a self,
        unforwarded: bool,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        if self.fail_inclusion.load(Ordering::SeqCst)
            && url.starts_with(&format!("{}/inclusion/", self.vrpc))
        {
            return Box::pin(async { Err("the proof service is out of reach".into()) });
        }
        if url.ends_with("/names/escrow") || url.ends_with("/names/escrow/account") {
            self.escrow_asked.fetch_add(1, Ordering::SeqCst);
            if self.hang_escrow.load(Ordering::SeqCst) {
                return Box::pin(std::future::pending());
            }
        }
        if url.ends_with("/names/escrow") && self.fail_escrow.load(Ordering::SeqCst) {
            return Box::pin(async { Err("the names service is out of reach".into()) });
        }
        if url.ends_with("/names/escrow")
            && let Some(detour) = self.escrow_detour.lock().unwrap().clone()
        {
            return Box::pin(async move {
                let url = format!("{detour}/names/escrow");
                self.forward(unforwarded, &url, content_type, body, max_body)
                    .await
            });
        }
        if url == format!("{}/tx", self.publisher) {
            self.submitted.lock().unwrap().push(body.clone());
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Box::pin(async { Err("cut short before submitting".into()) });
            }
        }
        self.forward(unforwarded, url, content_type, body, max_body)
    }

    fn forward<'a>(
        &'a self,
        unforwarded: bool,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        if unforwarded {
            self.inner
                .post_unforwarded(url, content_type, body, max_body)
        } else {
            self.inner.post(url, content_type, body, max_body)
        }
    }
}

impl glass_wallet::transport::Transport for Flaky {
    fn request<'a>(
        &'a self,
        method: &'static str,
        url: &'a str,
        authorization: Option<String>,
        body: Vec<u8>,
        max_body: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        self.inner
            .request(method, url, authorization, body, max_body)
    }

    fn get<'a>(
        &'a self,
        url: &'a str,
        max_body: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        if self.fail_inclusion.load(Ordering::SeqCst)
            && url.starts_with(&format!("{}/inclusion/", self.vrpc))
        {
            return Box::pin(async { Err("the proof service is out of reach".into()) });
        }
        self.inner.get(url, max_body)
    }

    fn post<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        self.sent(false, url, content_type, body, max_body)
    }

    fn post_unforwarded<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        self.sent(true, url, content_type, body, max_body)
    }

    fn put<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        self.inner.put(url, content_type, body, max_body)
    }
}

/// Storage a test can open again after dropping the wallet, as a restart
/// would.
#[derive(Clone, Default)]
struct Durable(Arc<StdMutex<Option<Vec<u8>>>>);

impl glass_wallet::storage::Storage for Durable {
    fn load(
        &self,
    ) -> glass_wallet::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
    > {
        let bytes = self.0.lock().unwrap().clone();
        Box::pin(async move { Ok(bytes) })
    }

    fn save<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
    {
        *self.0.lock().unwrap() = Some(bytes.to_vec());
        Box::pin(async { Ok(()) })
    }

    fn describe(&self) -> String {
        "durable test storage".into()
    }
}

/// A take-back cut short after the escrow account signed its sweep, before
/// the sweep was submitted, leaves the signed sweep in the sender's stored
/// keyfile: after a restart the take-back resumes the same sigil instead of
/// signing afresh, and the tip comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_take_back_cut_short_after_signing_resumes_the_same_sigil() {
    let Setup {
        mut nodes,
        network,
        clock,
        dir,
        ..
    } = setup("resume", CourierLimits::default().ttl_secs).await;
    let flaky = Flaky::new(&network);
    let storage = Durable::default();
    let mut sender = WalletService::create_with_prover(
        network.clone(),
        flaky.clone(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("frank", Value(70), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "frank"), 1);

    flaky.fail_next.store(true, Ordering::SeqCst);
    assert!(
        sender
            .take_back("frank", None, Duration::ZERO, tokio::time::sleep)
            .await
            .is_err()
    );
    let first = flaky.submitted.lock().unwrap().last().unwrap().clone();
    drop(sender);
    // What storage holds is the escrow account with its signed sweep.
    let mut sender =
        WalletService::open_with_prover(network.clone(), flaky.clone(), Box::new(storage), PROVER)
            .await
            .unwrap();
    sender.set_clock(clock.boxed());
    let escrow = sender
        .wallet()
        .escrow_account(&sender.wallet().escrows()[0])
        .unwrap();
    assert!(escrow.ratchet_pending());
    assert_eq!(sender.tips()[0].status, TipStatus::Waiting);

    let taken = sender
        .take_back("frank", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(taken[0].amount, Value(70));
    let again = flaky.submitted.lock().unwrap().last().unwrap().clone();
    assert_eq!(again, first, "the same signed sweep is resubmitted");
    nodes.flush_and_scan().await;
    sender.receive(Origin::Courier).await.unwrap();
    assert_eq!(sender.balance(), Value(500));
    sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(sender.wallet().escrows()[0].sweep.is_none());
    assert_eq!(sender.tips()[0].status, TipStatus::TakenBack);
    let _ = std::fs::remove_dir_all(dir);
}

/// A take-back that stops before its sweep is signed (the proof service
/// out of reach for the inclusion check before it) sweeps, on every later attempt, to the refund address the
/// first one issued: failures, however many, issue one address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_take_back_stopped_before_signing_keeps_its_refund_address() {
    let Setup {
        mut nodes,
        network,
        clock,
        dir,
        ..
    } = setup("refund-address", CourierLimits::default().ttl_secs).await;
    let flaky = Flaky::new(&network);
    let mut sender = WalletService::create_with_prover(
        network.clone(),
        flaky.clone(),
        Box::new(Durable::default()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("frank", Value(70), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "frank"), 1);
    flaky.fail_inclusion.store(true, Ordering::SeqCst);
    let mut refund = None;
    for _ in 0..3 {
        let result = sender
            .take_back("frank", None, Duration::ZERO, tokio::time::sleep)
            .await;
        assert!(result.is_err());
        let escrow = &sender.wallet().escrows()[0];
        assert!(escrow.sweep.is_none(), "nothing signed");
        assert!(escrow.refund.is_some());
        assert_eq!(*refund.get_or_insert(escrow.refund), escrow.refund);
    }
    let issued = sender.wallet().addresses_issued();
    assert_eq!(refund.flatten(), Some(issued - 1), "one address issued");
    flaky.fail_inclusion.store(false, Ordering::SeqCst);
    let taken = sender
        .take_back("frank", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(taken[0].amount, Value(70));
    assert_eq!(sender.wallet().addresses_issued(), issued);
    nodes.flush_and_scan().await;
    sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    sender.receive(Origin::Courier).await.unwrap();
    assert_eq!(sender.balance(), Value(500));
    let _ = std::fs::remove_dir_all(dir);
}

/// The publisher's queue: how many bundles wait for its next block.
async fn queued(network: &Network) -> usize {
    WalletService::publisher_status(network, ReqwestTransport::shared())
        .await
        .unwrap()
        .pending
}

/// A take-back's signed sweep and refund address reach the sender's backup
/// before the sweep reaches the publisher: a sender lost while the
/// take-back awaits confirmation, restored from its words and the latest
/// backup, has the whole refund once the sweep lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_take_back_lost_before_it_lands_is_restored_from_the_backup() {
    let Setup {
        mut nodes,
        network,
        clock,
        dir,
        ..
    } = setup("take-back-restored", CourierLimits::default().ttl_secs).await;
    let backed = Network {
        backup: network.courier.clone(),
        ..network.clone()
    };
    let (mut sender, created) = WalletService::create_with_prover(
        backed.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap();
    sender.set_clock(clock.boxed());
    let words = created.mnemonic.unwrap().to_string();
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("vera", Value(70), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "vera"), 1);
    sender.back_up().await.unwrap();
    let taken = sender
        .take_back("vera", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!((taken[0].amount, taken[0].credited), (Value(70), false));
    assert_eq!(queued(&network).await, 1, "the sweep was submitted");
    // The device is lost before the sweep lands, and before any later
    // backup upload.
    drop(sender);
    nodes.flush_and_scan().await;
    let mut restored = WalletService::restore_with_prover(
        backed,
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
        PROVER,
    )
    .await
    .unwrap();
    restored.set_clock(clock.boxed());
    let changes = restored
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(
        changes
            .iter()
            .any(|c| matches!(c, TipChange::TakenBack(t) if t.amount == Value(70) && t.credited)),
        "{changes:?}"
    );
    restored.receive(Origin::Courier).await.unwrap();
    assert_eq!(restored.balance(), Value(500));
    assert_eq!(restored.tips()[0].status, TipStatus::TakenBack);
    let _ = std::fs::remove_dir_all(dir);
}

/// A take-back whose sender's backup cannot be uploaded submits nothing:
/// it fails, keeps its signed sweep, and a later attempt, once the backup
/// is uploaded, sends that very sweep. A backup the courier refuses as too
/// large never holds the wallet, which goes on from its keyfile alone, as
/// a payment does: that take-back is submitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_take_back_is_submitted_only_once_the_backup_holds_it() {
    let Setup {
        mut nodes,
        network,
        clock,
        dir,
        ..
    } = setup("take-back-gated", CourierLimits::default().ttl_secs).await;
    let backed = Network {
        backup: network.courier.clone(),
        ..network.clone()
    };
    let gate = Gate::new();
    let mut sender = gated_wallet(&backed, &gate, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    for amount in [70, 30] {
        sender
            .tip(
                "wren",
                Value(amount),
                None,
                Duration::ZERO,
                tokio::time::sleep,
            )
            .await
            .unwrap();
        assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "wren"), 1);
    }
    let escrow = |sender: &WalletService<NetworkProver>, amount: u64| {
        sender
            .tips()
            .into_iter()
            .find(|t| t.amount == Value(amount))
            .unwrap()
            .escrow
    };
    let first = escrow(&sender, 70);
    gate.block(|method, url| method == "PUT" && url.contains("/backup/"));
    assert!(
        sender
            .take_back("wren", Some(first), Duration::ZERO, tokio::time::sleep)
            .await
            .is_err()
    );
    assert_eq!(queued(&network).await, 0, "nothing was submitted");
    let record = sender
        .wallet()
        .escrows()
        .iter()
        .find(|e| e.address == first)
        .unwrap()
        .clone();
    assert!(record.sweep.is_some(), "the signed sweep is kept");
    assert_eq!(record.state, EscrowState::Open);
    gate.open();
    let taken = sender
        .take_back("wren", Some(first), Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(taken[0].amount, Value(70));
    assert_eq!(queued(&network).await, 1);
    nodes.flush_and_scan().await;
    sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    sender.receive(Origin::Courier).await.unwrap();
    assert_eq!(sender.balance(), Value(470));

    let second = escrow(&sender, 30);
    gate.refuse(413, |method, url| {
        method == "PUT" && url.contains("/backup/")
    });
    let taken = sender
        .take_back("wren", Some(second), Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(taken[0].amount, Value(30));
    assert_eq!(
        queued(&network).await,
        1,
        "submitted from the keyfile alone"
    );
    assert!(matches!(sender.back_up().await, Err(Error::BackupTooLarge)));
    nodes.flush_and_scan().await;
    sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    sender.receive(Origin::Courier).await.unwrap();
    assert_eq!(sender.balance(), Value(500));
    let _ = std::fs::remove_dir_all(dir);
}

/// Land more than `MAX_ANCHOR_AGE` blocks of other sigils: every sigil
/// signed before is anchored too far back for any block to take it.
async fn age_past_every_anchor(nodes: &mut Nodes) {
    for height in 0..=MAX_ANCHOR_AGE {
        let root = nodes.vrpc.lock().await.ledger().lock().unwrap().tip();
        nodes
            .publisher
            .lock()
            .await
            .submit(glass_core::testing::sigil_anchored(
                91_000 + u128::from(height),
                root,
            ))
            .unwrap();
        nodes.flush_and_scan().await;
    }
}

/// The sweep the sender's first escrow record holds signed, if any.
fn signed_sweep(sender: &WalletService<NetworkProver>) -> Option<glass_core::claim::sigil::Sigil> {
    let account = sender
        .wallet()
        .escrow_account(&sender.wallet().escrows()[0])
        .ok()?;
    account.pending_sigil().cloned()
}

/// A take-back signed and backed up whose submission fails, and that is
/// resumed only once its anchor is too old to land: the take-back signs a
/// replacement sweep, and the sender's backup holds that replacement before
/// it is submitted. A sender lost while the replacement awaits its block,
/// restored from its words and the latest backup, has the whole refund.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_take_back_signed_again_is_backed_up_again_before_it_is_submitted() {
    let Setup {
        mut nodes,
        network,
        clock,
        dir,
        ..
    } = setup("take-back-resigned", CourierLimits::default().ttl_secs).await;
    let backed = Network {
        backup: network.courier.clone(),
        ..network.clone()
    };
    let gate = Gate::new();
    let (mut sender, created) = WalletService::create_with_prover(
        backed.clone(),
        gate.clone(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap();
    sender.set_clock(clock.boxed());
    let words = created.mnemonic.unwrap().to_string();
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("yuri", Value(70), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "yuri"), 1);
    let publisher = network.publisher.trim_end_matches('/').to_string();
    gate.block(move |method, url| {
        method == "POST" && url.starts_with(&publisher) && url.ends_with("/tx")
    });
    assert!(
        sender
            .take_back("yuri", None, Duration::ZERO, tokio::time::sleep)
            .await
            .is_err()
    );
    let signed = signed_sweep(&sender);
    assert!(signed.is_some(), "the signed sweep is kept");
    assert_eq!(queued(&network).await, 0);
    age_past_every_anchor(&mut nodes).await;
    gate.open();
    let taken = sender
        .take_back("yuri", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!((taken[0].amount, taken[0].credited), (Value(70), false));
    assert_ne!(
        signed_sweep(&sender),
        signed,
        "a replacement sweep was signed"
    );
    assert_eq!(queued(&network).await, 1, "the replacement was submitted");
    // The device is lost before the replacement lands, and before any later
    // backup upload.
    drop(sender);
    nodes.flush_and_scan().await;
    let mut restored = WalletService::restore_with_prover(
        backed,
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
        PROVER,
    )
    .await
    .unwrap();
    restored.set_clock(clock.boxed());
    let changes = restored
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(
        changes
            .iter()
            .any(|c| matches!(c, TipChange::TakenBack(t) if t.amount == Value(70) && t.credited)),
        "{changes:?}"
    );
    restored.receive(Origin::Courier).await.unwrap();
    assert_eq!(restored.balance(), Value(500));
    assert_eq!(restored.tips()[0].status, TipStatus::TakenBack);
    let _ = std::fs::remove_dir_all(dir);
}

/// A replacement sweep whose backup upload fails is not submitted: the
/// sweep backed up earlier is dead, and the replacement waits, signed and
/// saved, for an attempt whose backup holds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacement_take_back_waits_for_its_own_backup() {
    let Setup {
        mut nodes,
        network,
        clock,
        dir,
        ..
    } = setup(
        "take-back-resigned-gated",
        CourierLimits::default().ttl_secs,
    )
    .await;
    let backed = Network {
        backup: network.courier.clone(),
        ..network.clone()
    };
    let gate = Gate::new();
    let mut sender = gated_wallet(&backed, &gate, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("zane", Value(70), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "zane"), 1);
    let publisher = network.publisher.trim_end_matches('/').to_string();
    gate.block(move |method, url| {
        method == "POST" && url.starts_with(&publisher) && url.ends_with("/tx")
    });
    assert!(
        sender
            .take_back("zane", None, Duration::ZERO, tokio::time::sleep)
            .await
            .is_err()
    );
    let signed = signed_sweep(&sender);
    assert!(signed.is_some());
    age_past_every_anchor(&mut nodes).await;
    // The next backup upload goes through, every later one fails.
    let puts = Arc::new(AtomicU64::new(0));
    let counted = puts.clone();
    gate.block(move |method, url| {
        method == "PUT" && url.contains("/backup/") && counted.fetch_add(1, Ordering::SeqCst) >= 1
    });
    assert!(
        sender
            .take_back("zane", None, Duration::ZERO, tokio::time::sleep)
            .await
            .is_err()
    );
    assert_eq!(
        puts.load(Ordering::SeqCst),
        2,
        "the replacement's upload failed"
    );
    assert_eq!(queued(&network).await, 0, "nothing was submitted");
    let replacement = signed_sweep(&sender);
    assert!(replacement.is_some(), "the replacement is kept");
    assert_ne!(replacement, signed, "a replacement was signed");
    assert_eq!(sender.wallet().escrows()[0].state, EscrowState::Open);
    gate.open();
    let taken = sender
        .take_back("zane", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(taken[0].amount, Value(70));
    assert_eq!(
        signed_sweep(&sender),
        replacement,
        "that replacement was sent"
    );
    assert_eq!(queued(&network).await, 1);
    nodes.flush_and_scan().await;
    sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    sender.receive(Origin::Courier).await.unwrap();
    assert_eq!(sender.balance(), Value(500));
    let _ = std::fs::remove_dir_all(dir);
}

/// A names service on its own address that answers nothing (`404`) and
/// records every request made to it: its path and body.
async fn recording_service() -> (String, Arc<StdMutex<Vec<(String, Vec<u8>)>>>) {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let recorded = seen.clone();
    let router = Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
        let recorded = recorded.clone();
        async move {
            recorded
                .lock()
                .unwrap()
                .push((uri.path().to_owned(), body.to_vec()));
            StatusCode::NOT_FOUND
        }
    });
    (spawn_router(router).await, seen)
}

/// A tip escrowed with one names service is handed to no other. The
/// wallet's names URL changes to another service while two tips wait for
/// their hand-over: the next refresh sends that service nothing at all
/// (no request reaches it, so neither escrow's secret does), says so for
/// each, and leaves both landing; one is taken back meanwhile, which needs
/// no names service. With the first service configured again, the other
/// is handed over there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_escrow_goes_only_to_the_names_service_it_was_escrowed_with() {
    let Setup {
        mut nodes,
        network,
        clock,
        dir,
        ..
    } = setup("moved", CourierLimits::default().ttl_secs).await;
    let (other, seen) = recording_service().await;
    let keyfile = dir.join("sender.bin");
    let escrowed_with = glass_wallet::names::service_origin(network.names.as_deref().unwrap());
    let mut sender = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(glass_wallet::storage::FileStorage::open(&keyfile).unwrap()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();
    for (handle, amount) in [("ivy", 100), ("jo", 50)] {
        let tipped = sender
            .tip(
                handle,
                Value(amount),
                None,
                Duration::ZERO,
                tokio::time::sleep,
            )
            .await
            .unwrap();
        assert!(matches!(tipped.route, TipRoute::Escrow { .. }));
        // Final, its proof kept, but not handed over: no refresh yet.
        nodes.flush_and_scan().await;
        sender.ratchet().await.unwrap();
    }
    assert!(
        sender
            .wallet()
            .escrows()
            .iter()
            .all(|e| e.proof.is_some() && !e.uploaded)
    );
    drop(sender);
    let reopen = |names: Option<String>| {
        let network = Network {
            names,
            ..network.clone()
        };
        let keyfile = keyfile.clone();
        let clock = clock.boxed();
        async move {
            let mut wallet = WalletService::open_with_prover(
                network,
                ReqwestTransport::shared(),
                Box::new(glass_wallet::storage::FileStorage::open(&keyfile).unwrap()),
                PROVER,
            )
            .await
            .unwrap();
            wallet.set_clock(clock);
            wallet
        }
    };

    let mut sender = reopen(Some(format!("{other}/names"))).await;
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert!(
        changes
            .iter()
            .all(|c| matches!(c, TipChange::OtherService { escrowed, .. }
            if Some(escrowed) == escrowed_with.as_ref())),
        "{changes:?}"
    );
    assert!(
        seen.lock().unwrap().is_empty(),
        "the other service was sent nothing"
    );
    for tip in sender.tips() {
        assert_eq!(tip.status, TipStatus::Landing);
        assert_eq!(tip.other_service, escrowed_with);
    }
    assert!(sender.wallet().escrows().iter().all(|e| !e.uploaded));
    // Taken back with the wallet's own copy of the escrow account.
    let taken = sender
        .take_back("jo", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(taken[0].amount, Value(50));
    nodes.flush_and_scan().await;
    sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(seen.lock().unwrap().is_empty());
    drop(sender);

    let mut sender = reopen(network.names.clone()).await;
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert_eq!(uploaded(&changes, "ivy"), 1, "{changes:?}");
    assert_eq!(uploaded(&changes, "jo"), 0);
    let ivy = sender
        .tips()
        .into_iter()
        .find(|t| t.handle == "ivy")
        .unwrap();
    assert_eq!((ivy.status, ivy.other_service), (TipStatus::Waiting, None));
    assert!(seen.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// A take-back sweeps an escrow account only once its tip is credited to
/// it: a tip not final yet is not taken back, the account left open, until
/// it lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_take_back_waits_for_its_tip_to_land() {
    let Setup {
        mut nodes,
        network,
        clock,
        dir,
        ..
    } = setup("landing", CourierLimits::default().ttl_secs).await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("ivy", Value(100), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert!(matches!(
        sender
            .take_back("ivy", None, Duration::ZERO, tokio::time::sleep)
            .await,
        Err(Error::TipsLanding { handle }) if handle == "ivy"
    ));
    let escrow = &sender.wallet().escrows()[0];
    assert_eq!(
        (escrow.state, escrow.proof.is_none(), escrow.sweep.is_none()),
        (EscrowState::Open, true, true)
    );
    assert_eq!(sender.tips()[0].status, TipStatus::Landing);
    // Once it has landed it comes back, though the service never held it.
    nodes.flush_and_scan().await;
    sender.ratchet().await.unwrap();
    let taken = sender
        .take_back("ivy", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(taken[0].amount, Value(100));
    nodes.flush_and_scan().await;
    sender.receive(Origin::Courier).await.unwrap();
    assert_eq!(sender.balance(), Value(500));
    let _ = std::fs::remove_dir_all(dir);
}

/// The service says it holds an escrow only once its copy of the
/// account has credited the tip's coin: an upload it cannot credit yet
/// (here its proof services are out of reach) is refused as retryable with
/// nothing kept, and the sender, which counts a tip handed over only on the
/// service's success, keeps the proof and hands it over again. An upload
/// that fails on the way leaves the tip landing, its proof kept, and the
/// next refresh hands it over; the wallet keeps the earlier of its own
/// expiry and the service's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_escrow_is_acknowledged_only_once_the_service_credited_its_coin() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("credited", CourierLimits::default().ttl_secs).await;
    let flaky = Flaky::new(&network);
    let mut sender = WalletService::create_with_prover(
        network.clone(),
        flaky.clone(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("jo", Value(50), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    flaky.fail_escrow.store(true, Ordering::SeqCst);
    let changes = land(&mut nodes, &mut sender).await;
    assert!(
        matches!(&changes[..], [TipChange::Failed { handle, .. }] if handle == "jo"),
        "{changes:?}"
    );
    let escrow = sender.wallet().escrows()[0].clone();
    assert!(!escrow.uploaded && escrow.proof.is_some());
    assert_eq!(sender.tips()[0].status, TipStatus::Landing);

    // A service whose proof services are out of reach cannot credit the
    // proof: it refuses, retryably, and keeps nothing.
    let lagging = Names::open(
        Network {
            vrpc: Some("http://127.0.0.1:9".into()),
            ..network.clone()
        },
        ReqwestTransport::shared(),
        NetworkProver::new(&network.consensus, None).unwrap(),
        &NamesSection {
            enable: Some(true),
            data_dir: Some(dir.join("lagging")),
            ..Default::default()
        },
        &[("the faucet's data_dir", &dir.join("faucet"))],
        &reqwest::Url::parse("https://app.test/").unwrap(),
        network.courier.as_deref().unwrap(),
    )
    .await
    .unwrap();
    let secret = sender.wallet().escrow_secret("jo", 0);
    let proof = escrow.proof.as_ref().unwrap().to_string();
    assert_eq!(
        lagging
            .upload_escrow("jo", &secret, &proof)
            .await
            .unwrap_err(),
        glass_cli::names::Refused(axum::http::StatusCode::SERVICE_UNAVAILABLE, "retry")
    );
    assert_eq!(
        std::fs::read_dir(
            glass_cli::names::registry_dir(&dir.join("lagging"), &network.id()).join("escrow")
        )
        .unwrap()
        .count(),
        0,
        "nothing claimable is kept"
    );

    // The service that can credit it takes it, once.
    flaky.fail_escrow.store(false, Ordering::SeqCst);
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert_eq!(uploaded(&changes, "jo"), 1, "{changes:?}");
    let escrow = sender.wallet().escrows()[0].clone();
    assert!(escrow.uploaded);
    assert_eq!(sender.tips()[0].status, TipStatus::Waiting);
    let again = names.upload_escrow("jo", &secret, &proof).await.unwrap();
    assert!(!again.new, "the same coin again is the same escrow");
    let jo = wallet(&network, &clock).await;
    browser.join(&jo, 11, "jo").await;
    let waiting = jo.waiting_tips("jo", "11").await.unwrap();
    assert_eq!(listed(&waiting, TipState::Waiting), [50]);
    assert_eq!(
        Some(waiting[0].expires_at.min(escrow.expires_at.unwrap())),
        escrow.expires_at
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A tip the user confirmed as escrowed, revocable, is not paid to a wallet
/// the handle registered in between: it fails with nothing paid, and the
/// route resolved afresh is what a new confirmation pays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tip_is_paid_only_by_the_route_the_user_confirmed() {
    let Setup {
        network,
        browser,
        clock,
        dir,
        ..
    } = setup("route", CourierLimits::default().ttl_secs).await;
    let mut alice = wallet(&network, &clock).await;
    alice.mint(Value(1_000)).await.unwrap();
    assert_eq!(
        alice.resolve_handle("kim").await.unwrap(),
        Resolved::NotRegistered {
            handle: "kim".into()
        }
    );
    // Kim links a wallet before Alice's tip goes.
    let mut kim = wallet(&network, &clock).await;
    browser.join(&kim, 12, "kim").await;
    kim.top_up_bundles("kim", "12", 2).await.unwrap();
    assert!(matches!(
        alice
            .tip(
                "kim",
                Value(10),
                Some(ConfirmedRoute::Escrow),
                Duration::ZERO,
                tokio::time::sleep
            )
            .await,
        Err(Error::TipRouteChanged { handle }) if handle == "kim"
    ));
    assert!(
        alice
            .history()
            .iter()
            .all(|t| t.direction != glass_wallet::Direction::Sent),
        "nothing was paid"
    );
    assert!(alice.wallet().escrows().is_empty());
    assert_eq!(alice.balance(), Value(1_000));
    let Resolved::Registered { request, .. } = alice.resolve_handle("kim").await.unwrap() else {
        panic!("kim is registered");
    };
    // An address other than the one shown is refused as well.
    assert!(matches!(
        alice
            .tip(
                "kim",
                Value(10),
                Some(ConfirmedRoute::Registered {
                    address: kim.address()
                }),
                Duration::ZERO,
                tokio::time::sleep
            )
            .await,
        Err(Error::TipRouteChanged { .. })
    ));
    let tipped = alice
        .tip(
            "kim",
            Value(10),
            Some(ConfirmedRoute::Registered {
                address: request.opening.address(),
            }),
            Duration::ZERO,
            tokio::time::sleep,
        )
        .await
        .unwrap();
    assert!(
        matches!(tipped.route, TipRoute::Registered { address, .. } if address == request.opening.address())
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tip_batch_rechecks_every_route_and_resumes_the_saved_payments() {
    let Setup {
        mut nodes,
        network,
        browser,
        clock,
        dir,
        ..
    } = setup("tip-batch", CourierLimits::default().ttl_secs).await;
    let path = dir.join("batch-wallet");
    let gate = Gate::new();
    let mut sender = WalletService::create_with_prover(
        network.clone(),
        gate.clone(),
        Box::new(FileStorage::open(&path).unwrap()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();

    let batch = [19; 16];
    // Each row is tipped its own amount.
    let mut routes: Vec<(String, ConfirmedRoute, Value)> = vec![
        ("bea".into(), ConfirmedRoute::Escrow, Value(10)),
        ("@KIM".into(), ConfirmedRoute::Escrow, Value(20)),
        ("eli".into(), ConfirmedRoute::Escrow, Value(5)),
    ];
    // The balance covers each row (200) but not their sum (600).
    let costly = routes
        .iter()
        .map(|(handle, route, _)| (handle.clone(), route.clone(), Value(200)))
        .collect();
    assert!(matches!(
        sender.tip_many(batch, costly).await,
        Err(Error::Balance(_))
    ));
    let mut free = routes.clone();
    free[2].2 = Value(0);
    assert!(matches!(
        sender.tip_many(batch, free).await,
        Err(Error::BadTipBatch(_))
    ));
    assert!(matches!(
        sender
            .tip_many(
                batch,
                vec![
                    routes[0].clone(),
                    ("@BEA".into(), ConfirmedRoute::Escrow, Value(1))
                ],
            )
            .await,
        Err(Error::BadTipBatch(_))
    ));
    assert!(matches!(
        sender
            .tip_many(
                batch,
                (0..26)
                    .map(|i| (format!("user{i}"), ConfirmedRoute::Escrow, Value(1)))
                    .collect(),
            )
            .await,
        Err(Error::BadTipBatch(_))
    ));

    // Kim links after preview. An earlier row would have used escrow, but
    // the changed route refuses the whole batch before creating any coin.
    assert!(matches!(
        sender.resolve_handle("kim").await.unwrap(),
        Resolved::NotRegistered { .. }
    ));
    let mut kim = wallet(&network, &clock).await;
    browser.join(&kim, 12, "kim").await;
    kim.top_up_bundles("kim", "12", 2).await.unwrap();
    assert!(matches!(
        sender.tip_many(batch, routes.clone()).await,
        Err(Error::TipRouteChanged { handle }) if handle == "kim"
    ));
    assert!(sender.history().is_empty());
    assert!(sender.wallet().escrows().is_empty());
    assert_eq!(sender.balance(), Value(500));

    let Resolved::Registered { request, .. } = sender.resolve_handle("kim").await.unwrap() else {
        panic!("kim is registered");
    };
    routes[1].1 = ConfirmedRoute::Registered {
        address: request.opening.address(),
    };

    // The publisher accepted the signed batch but its response was lost.
    let publisher = network.publisher.clone();
    gate.lose(move |method, url| method == "POST" && url == format!("{publisher}/tx"));
    let Err(Error::PaymentAfterSpend { ids, .. }) = sender.tip_many(batch, routes.clone()).await
    else {
        panic!("the response was lost after the coins were saved");
    };
    let nullifier = sender.pending_nullifier().unwrap();
    assert_eq!(ids.len(), 3);
    drop(sender);

    let offline_names = Gate::new();
    let names_url = network.names.clone().unwrap();
    offline_names.block(move |_, url| url.starts_with(&names_url));
    let mut sender = WalletService::open_with_prover(
        network,
        offline_names.clone(),
        Box::new(FileStorage::open(&path).unwrap()),
        PROVER,
    )
    .await
    .unwrap();
    sender.set_clock(clock.boxed());
    assert_eq!(sender.tip_batch_ids(batch), ids);
    // Resuming pays nothing again: the recorded rows, amounts included,
    // come back as the same payments.
    assert_eq!(sender.tip_many(batch, routes.clone()).await.unwrap(), ids);
    // One row's amount changed, or two rows' amounts traded (the same
    // total): neither is the list the token was paid for.
    let mut raised = routes.clone();
    raised[2].2 = Value(6);
    assert!(matches!(
        sender.tip_many(batch, raised).await,
        Err(Error::BadTipBatch(_))
    ));
    let mut traded = routes.clone();
    (traded[0].2, traded[1].2) = (traded[1].2, traded[0].2);
    assert!(matches!(
        sender.tip_many(batch, traded).await,
        Err(Error::BadTipBatch(_))
    ));
    // The same handles and amounts, but a destination changed: an escrowed
    // recipient now paid at an address, or two rows swapped. Neither is
    // the list the token was paid for, and no payment ids come back.
    let mut redirected = routes.clone();
    let escrowed = redirected
        .iter()
        .position(|(_, route, _)| *route == ConfirmedRoute::Escrow)
        .unwrap();
    redirected[escrowed].1 = ConfirmedRoute::Registered {
        address: request.opening.address(),
    };
    assert!(matches!(
        sender.tip_many(batch, redirected).await,
        Err(Error::BadTipBatch(_))
    ));
    let mut swapped = routes.clone();
    swapped.swap(0, 2);
    assert!(matches!(
        sender.tip_many(batch, swapped).await,
        Err(Error::BadTipBatch(_))
    ));
    assert_eq!(sender.balance(), Value(465));
    assert_eq!(sender.pending_nullifier(), Some(nullifier));
    assert_eq!(sender.history().len(), 3);
    assert_eq!(
        sender
            .history()
            .iter()
            .map(|t| t.tip.as_deref().unwrap())
            .collect::<Vec<_>>(),
        ["bea", "kim", "eli"]
    );
    assert_eq!(
        sender
            .history()
            .iter()
            .map(|t| t.amount)
            .collect::<Vec<_>>(),
        [Value(10), Value(20), Value(5)]
    );
    assert!(
        sender
            .history()
            .iter()
            .all(|t| t.nullifier == Some(nullifier))
    );
    assert_eq!(sender.history()[1].counterparty, request.opening.address());
    let escrows = sender.wallet().escrows();
    assert_eq!(escrows.len(), 2);
    assert_eq!((escrows[0].epoch, escrows[1].epoch), (0, 1));
    assert_ne!(escrows[0].address, escrows[1].address);

    offline_names.open();
    // The normal wallet cycle retries the existing sigil and delivers each
    // direct or escrow proof independently.
    sender.publish().await.unwrap();
    let changes = land(&mut nodes, &mut sender).await;
    assert_eq!(uploaded(&changes, "bea"), 1);
    assert_eq!(uploaded(&changes, "eli"), 1);
    for id in ids {
        sender
            .deliver(
                id,
                glass_wallet::service::Destination::Courier(
                    sender.history()[id as usize].courier.clone().unwrap(),
                ),
            )
            .await
            .unwrap();
    }
    assert!(sender.history().iter().all(|t| t.proof_delivered));
    kim.receive(Origin::Courier).await.unwrap();
    assert_eq!(kim.balance(), Value(20));
    let _ = std::fs::remove_dir_all(dir);
}

/// Every tip into escrow opens an account of its own, the handle's next
/// epoch, so no account is paid twice; one claim sweeps every one waiting,
/// and each tip is listed, and claimed, on its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_tip_opens_an_escrow_of_its_own() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("own", CourierLimits::default().ttl_secs).await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    let mut addresses = Vec::new();
    for (epoch, amount) in [(0, 100), (1, 50), (2, 25)] {
        let tipped = sender
            .tip(
                "lee",
                Value(amount),
                None,
                Duration::ZERO,
                tokio::time::sleep,
            )
            .await
            .unwrap();
        let TipRoute::Escrow {
            address, epoch: e, ..
        } = tipped.route
        else {
            panic!("not escrowed: {:?}", tipped.route);
        };
        assert_eq!(e, epoch);
        addresses.push(address);
        assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "lee"), 1);
    }
    addresses.dedup();
    assert_eq!(addresses.len(), 3);
    assert!(sender.tips().iter().all(|t| t.status == TipStatus::Waiting));
    let mut lee = wallet(&network, &clock).await;
    browser.join(&lee, 12, "lee").await;
    let claims = lee.claim_tips("lee", "12").await.unwrap();
    assert_eq!(claims.attempts.len(), 3);
    assert!(claims.attempts.iter().all(|a| a.result.is_ok()));
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(
        credited(&lee.collect_payouts("lee", "12").await.unwrap()),
        [25, 50, 100]
    );
    assert_eq!(lee.balance(), Value(175));
    sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(sender.tips().iter().all(|t| t.status == TipStatus::Spent));
    let _ = std::fs::remove_dir_all(dir);
}

/// Storage that keeps every save, so a test can reopen the wallet from any
/// point a crash could have left it at.
#[derive(Clone, Default)]
struct Recorded(Arc<StdMutex<Vec<Vec<u8>>>>);

impl glass_wallet::storage::Storage for Recorded {
    fn load(
        &self,
    ) -> glass_wallet::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
    > {
        let bytes = self.0.lock().unwrap().last().cloned();
        Box::pin(async move { Ok(bytes) })
    }

    fn save<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
    {
        self.0.lock().unwrap().push(bytes.to_vec());
        Box::pin(async { Ok(()) })
    }

    fn describe(&self) -> String {
        "recorded test storage".into()
    }
}

/// A take-back whose sweep was delivered just before a crash, before the
/// wallet cleared its record, is recognised as done on the next refresh:
/// the record is cleared and the tip is taken back, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_take_back_delivered_before_its_record_cleared_completes_on_refresh() {
    let Setup {
        mut nodes,
        network,
        names,
        clock,
        dir,
        ..
    } = setup("cleared", CourierLimits::default().ttl_secs).await;
    let storage = Recorded::default();
    let mut sender = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("quinn", Value(70), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    sender.ratchet().await.unwrap();
    names.poll().await;
    let taken = sender
        .take_back("quinn", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert!(!taken[0].credited);
    nodes.flush_and_scan().await;
    sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(sender.wallet().escrows()[0].sweep.is_none());
    // The last save with the sweep delivered and its record not yet cleared.
    let delivered = |keyfile: &Vec<u8>| {
        let wallet = glass_wallet::Wallet::from_keyfile_with_prover(keyfile, PROVER).unwrap();
        wallet.escrows()[0].sweep.as_ref().is_some_and(|_| {
            let escrow = wallet.escrow_account(&wallet.escrows()[0]).unwrap();
            let sent: Vec<_> = escrow
                .history()
                .iter()
                .filter(|t| t.direction == glass_wallet::Direction::Sent)
                .collect();
            !escrow.ratchet_pending() && !sent.is_empty() && sent.iter().all(|t| t.proof_delivered)
        })
    };
    let interrupted = storage
        .0
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|keyfile| delivered(keyfile))
        .cloned()
        .expect("a save between the delivery and the record's clearing");
    drop(sender);
    let mut sender = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(interrupted))))),
        PROVER,
    )
    .await
    .unwrap();
    sender.set_clock(clock.boxed());
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(
        changes
            .iter()
            .any(|c| matches!(c, TipChange::TakenBack(t) if t.amount == Value(70) && t.credited)),
        "{changes:?}"
    );
    assert!(sender.wallet().escrows()[0].sweep.is_none());
    assert_eq!(sender.tips()[0].status, TipStatus::TakenBack);
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(changes.is_empty(), "{changes:?}");
    let _ = std::fs::remove_dir_all(dir);
}

/// Which requests a [`Gate`] fails: by method (`GET`, `POST`, `PUT`) and URL.
type Rule = Box<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// A transport that fails every request its rule names, as a host out of
/// reach would, while the rule is set.
struct Gate {
    inner: glass_wallet::transport::SharedTransport,
    rule: StdMutex<Option<Rule>>,
    /// Requests sent and answered whose answer is then lost, as a
    /// connection dropped after the server acted would.
    lose: StdMutex<Option<Rule>>,
    /// `PUT`s answered with this status, unsent, as a server refusing them.
    refuse: StdMutex<Option<(Rule, u16)>>,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Gate {
            inner: ReqwestTransport::shared(),
            rule: StdMutex::new(None),
            lose: StdMutex::new(None),
            refuse: StdMutex::new(None),
        })
    }

    fn refuse(&self, status: u16, rule: impl Fn(&str, &str) -> bool + Send + Sync + 'static) {
        *self.refuse.lock().unwrap() = Some((Box::new(rule), status));
    }

    fn refused(&self, method: &str, url: &str) -> Option<u16> {
        self.refuse
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(rule, _)| rule(method, url))
            .map(|(_, status)| *status)
    }

    fn lose(&self, rule: impl Fn(&str, &str) -> bool + Send + Sync + 'static) {
        *self.lose.lock().unwrap() = Some(Box::new(rule));
    }

    fn lost(&self, method: &str, url: &str) -> bool {
        self.lose
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|rule| rule(method, url))
    }

    fn block(&self, rule: impl Fn(&str, &str) -> bool + Send + Sync + 'static) {
        *self.rule.lock().unwrap() = Some(Box::new(rule));
    }

    fn open(&self) {
        *self.rule.lock().unwrap() = None;
    }

    fn blocked(&self, method: &str, url: &str) -> bool {
        self.rule
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|rule| rule(method, url))
    }
}

type Answered = glass_wallet::transport::BoxFuture<
    'static,
    Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
>;

fn out_of_reach() -> Answered {
    Box::pin(async { Err("out of reach".into()) })
}

impl Gate {
    /// A `POST` the inner transport would send, as the rules let it: not
    /// sent while blocked, its answer dropped while lost.
    fn gated<'a>(
        &self,
        url: &str,
        sent: glass_wallet::transport::BoxFuture<
            'a,
            Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
        >,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        if self.blocked("POST", url) {
            return out_of_reach();
        }
        if self.lost("POST", url) {
            return Box::pin(async move {
                let _ = sent.await;
                Err("the answer was lost".into())
            });
        }
        sent
    }
}

impl glass_wallet::transport::Transport for Gate {
    /// A courier's signed request, under the same rules as the plain calls.
    fn request<'a>(
        &'a self,
        method: &'static str,
        url: &'a str,
        authorization: Option<String>,
        body: Vec<u8>,
        max_body: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        if self.blocked(method, url) {
            return out_of_reach();
        }
        if let Some(status) = self.refused(method, url) {
            return Box::pin(async move {
                Ok(glass_wallet::transport::Response {
                    status,
                    body: b"refused".to_vec(),
                    date: None,
                })
            });
        }
        let sent = self
            .inner
            .request(method, url, authorization, body, max_body);
        if self.lost(method, url) {
            return Box::pin(async move {
                let _ = sent.await;
                Err("the answer was lost".into())
            });
        }
        sent
    }

    fn get<'a>(
        &'a self,
        url: &'a str,
        max_body: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        if self.blocked("GET", url) {
            return out_of_reach();
        }
        self.inner.get(url, max_body)
    }

    fn post<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        self.gated(url, self.inner.post(url, content_type, body, max_body))
    }

    fn post_unforwarded<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        self.gated(
            url,
            self.inner
                .post_unforwarded(url, content_type, body, max_body),
        )
    }

    fn put<'a>(
        &'a self,
        url: &'a str,
        content_type: &'static str,
        body: Vec<u8>,
        max_body: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        if self.blocked("PUT", url) {
            return out_of_reach();
        }
        if let Some(status) = self.refused("PUT", url) {
            return Box::pin(async move {
                Ok(glass_wallet::transport::Response {
                    status,
                    body: b"refused".to_vec(),
                    date: None,
                })
            });
        }
        self.inner.put(url, content_type, body, max_body)
    }
}

async fn gated_wallet(
    network: &Network,
    gate: &Arc<Gate>,
    clock: &Clock,
) -> WalletService<NetworkProver> {
    let mut wallet = WalletService::create_with_prover(
        network.clone(),
        gate.clone(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    wallet.set_clock(clock.boxed());
    wallet
}

/// A tip is handed to the service once it is final, whether or not its coin
/// reached the courier: the service credits it from the proof the upload
/// carries. Until then the sender sees it landing and the service has
/// nothing of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_escrow_is_handed_over_once_its_tip_is_final() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("final", CourierLimits::default().ttl_secs).await;
    let gate = Gate::new();
    let mut sender = gated_wallet(&network, &gate, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    let courier = network.courier.clone().unwrap();
    gate.block(move |method, url| method == "POST" && url.starts_with(&courier));
    let tipped = sender
        .tip("sue", Value(70), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert!(matches!(tipped.route, TipRoute::Escrow { .. }));
    // Before it is final there is nothing to hand over.
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(changes.is_empty(), "{changes:?}");
    assert_eq!(sender.tips()[0].status, TipStatus::Landing);
    let sue = wallet(&network, &clock).await;
    browser.join(&sue, 16, "sue").await;
    assert!(sue.waiting_tips("sue", "16").await.unwrap().is_empty());

    // Final, with its courier still out of reach: handed over all the same.
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "sue"), 1);
    assert_eq!(sender.tips()[0].status, TipStatus::Waiting);
    names.poll().await;
    let waiting = sue.waiting_tips("sue", "16").await.unwrap();
    assert_eq!(listed(&waiting, TipState::Waiting), [70]);
    let _ = std::fs::remove_dir_all(dir);
}

/// A tip whose hand-over fails keeps its proof, and stays
/// landing, whatever becomes of the handle's other tips: here another tip
/// of the same sender is claimed, and seen spent, in the very refresh
/// whose hand-over of this one fails. The next refresh hands it over —
/// after the claimed one's account is gone from the service — and the
/// handle claims it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_hand_over_keeps_the_tip_after_another_is_claimed() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("kept-proof", CourierLimits::default().ttl_secs).await;
    let flaky = Flaky::new(&network);
    let mut sender = WalletService::create_with_prover(
        network.clone(),
        flaky.clone(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("mo", Value(100), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "mo"), 1);
    // A second tip, whose hand-over fails.
    sender
        .tip("mo", Value(50), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    flaky.fail_escrow.store(true, Ordering::SeqCst);
    land(&mut nodes, &mut sender).await;
    let mut mo = wallet(&network, &clock).await;
    browser.join(&mo, 13, "mo").await;
    let claims = mo.claim_tips("mo", "13").await.unwrap();
    assert_eq!(claims.attempts.len(), 1);
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 100);
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(
        credited(&mo.collect_payouts("mo", "13").await.unwrap()),
        [100]
    );
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(
        changes.iter().any(|c| matches!(c, TipChange::Spent { .. }))
            && changes
                .iter()
                .any(|c| matches!(c, TipChange::Failed { .. })),
        "{changes:?}"
    );
    let second = &sender.wallet().escrows()[1];
    assert_eq!(
        (second.state, second.uploaded, second.proof.is_some()),
        (EscrowState::Open, false, true)
    );
    let statuses: Vec<TipStatus> = sender.tips().iter().map(|t| t.status).collect();
    assert_eq!(statuses, [TipStatus::Spent, TipStatus::Landing]);

    flaky.fail_escrow.store(false, Ordering::SeqCst);
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert_eq!(uploaded(&changes, "mo"), 1, "{changes:?}");
    let claims = mo.claim_tips("mo", "13").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 50);
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(
        credited(&mo.collect_payouts("mo", "13").await.unwrap()),
        [50]
    );
    assert_eq!(mo.balance(), Value(150));
    let _ = std::fs::remove_dir_all(dir);
}

/// A names endpoint that redirects the escrow hand-over to another origin
/// with a 307 or 308, which would resend the escrow secret there, gets
/// nothing: the other origin is never asked, the hand-over fails as any
/// other does, and the tip stays landing and the sender's to take back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_escrow_secret_is_never_resent_to_another_origin() {
    let Setup {
        mut nodes,
        network,
        clock,
        dir,
        ..
    } = setup("redirected", CourierLimits::default().ttl_secs).await;
    let asked = Arc::new(AtomicU64::new(0));
    let other = spawn_router(Router::new().fallback({
        let asked = asked.clone();
        move || async move {
            asked.fetch_add(1, Ordering::SeqCst);
            Json(serde_json::json!({}))
        }
    }))
    .await;
    let flaky = Flaky::new(&network);
    let mut sender = WalletService::create_with_prover(
        network.clone(),
        flaky.clone(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();
    for (n, permanent) in [false, true].into_iter().enumerate() {
        let to = format!("{other}/names/escrow");
        let detour = spawn_router(Router::new().route(
            "/names/escrow",
            post(move || async move {
                if permanent {
                    Redirect::permanent(&to)
                } else {
                    Redirect::temporary(&to)
                }
            }),
        ))
        .await;
        *flaky.escrow_detour.lock().unwrap() = Some(detour);
        sender
            .tip("rex", Value(100), None, Duration::ZERO, tokio::time::sleep)
            .await
            .unwrap();
        let changes = land(&mut nodes, &mut sender).await;
        assert!(
            changes.iter().any(|c| matches!(
                c,
                TipChange::Failed { error, .. } if error.to_string().contains("redirect")
            )),
            "{changes:?}"
        );
        let escrow = &sender.wallet().escrows()[n];
        assert_eq!(
            (escrow.state, escrow.uploaded, escrow.proof.is_some()),
            (EscrowState::Open, false, true)
        );
        assert_eq!(sender.tips()[n].status, TipStatus::Landing);
    }
    assert_eq!(asked.load(Ordering::SeqCst), 0);
    *flaky.escrow_detour.lock().unwrap() = None;
    let taken = sender
        .take_back("rex", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(taken.len(), 2);
    nodes.flush_and_scan().await;
    sender.receive(Origin::Courier).await.unwrap();
    assert_eq!(sender.balance(), Value(500));
    let _ = std::fs::remove_dir_all(dir);
}

/// A tip is never left in an account nobody can spend: each has
/// its own, which the service takes only funded and keeps until its payout
/// is acknowledged. Here a second tip's hand-over is held up past its
/// expiry — long after the first was claimed and its account dropped — and
/// its sender's own copy refunds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tip_handed_over_too_late_goes_back_to_its_sender() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("too-late", CourierLimits::default().ttl_secs).await;
    let flaky = Flaky::new(&network);
    let mut sender = WalletService::create_with_prover(
        network.clone(),
        flaky.clone(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("nia", Value(100), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "nia"), 1);
    sender
        .tip("nia", Value(50), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    flaky.fail_escrow.store(true, Ordering::SeqCst);
    land(&mut nodes, &mut sender).await;
    let mut nia = wallet(&network, &clock).await;
    browser.join(&nia, 14, "nia").await;
    nia.claim_tips("nia", "14").await.unwrap();
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(
        credited(&nia.collect_payouts("nia", "14").await.unwrap()),
        [100]
    );

    clock.advance(105 * DAY);
    names.poll().await;
    flaky.fail_escrow.store(false, Ordering::SeqCst);
    let before = sender.balance();
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(
        changes
            .iter()
            .any(|c| matches!(c, TipChange::TakenBack(t) if t.expired && t.amount == Value(50))),
        "{changes:?}"
    );
    nodes.flush_and_scan().await;
    sender.receive(Origin::Courier).await.unwrap();
    assert_eq!(sender.balance(), Value(before.0 + 50));
    let statuses: Vec<TipStatus> = sender.tips().iter().map(|t| t.status).collect();
    assert_eq!(statuses, [TipStatus::Spent, TipStatus::Refunded]);
    assert!(nia.waiting_tips("nia", "14").await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// A claim's payout is served by the service until the claimant
/// says it is credited, not only through the courier the sweep is
/// delivered to: here the claim's answer is lost and the claimant, on a
/// courier of its own, is away past the service's courier's retention. On
/// its return the listing names the payout with its proof, which it
/// credits; the service then drops it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payout_is_fetched_from_the_service_whatever_the_courier_kept() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("payout", COURIER_TTL).await;
    let other = glass_node::testing::spawn_courier(Arc::new(
        CourierStore::open(dir.join("other-courier"), CourierLimits::default()).unwrap(),
    ))
    .await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("pia", Value(60), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "pia"), 1);

    let own = Network {
        courier: Some(other),
        ..network.clone()
    };
    let gate = Gate::new();
    let mut pia = gated_wallet(&own, &gate, &clock).await;
    browser.join(&pia, 15, "pia").await;
    gate.lose(|method, url| method == "POST" && url.ends_with("/names/claim"));
    let claims = pia.claim_tips("pia", "15").await.unwrap();
    assert!(claims.attempts[0].result.is_err());
    let address = claims.attempts[0].address;
    *gate.lose.lock().unwrap() = None;
    nodes.flush_and_scan().await;
    names.poll().await;
    // Away past the courier's retention, and past the service's own
    // freshness window for a signed call.
    tokio::time::sleep(Duration::from_secs(COURIER_TTL + 1)).await;
    clock.advance(30 * DAY);
    names.poll().await;
    let waiting = pia.waiting_tips("pia", "15").await.unwrap();
    let payout = waiting[0].payout.as_ref().unwrap();
    assert_eq!(
        (waiting[0].state, payout.to.clone(), payout.amount),
        (TipState::Claimed, hex::encode(address.to_bytes()), 60)
    );
    let payouts = pia.collect_payouts("pia", "15").await.unwrap();
    assert_eq!(credited(&payouts), [60]);
    assert_eq!(payouts[0].address, Some(address));
    assert_eq!(pia.balance(), Value(60));
    assert!(pia.waiting_tips("pia", "15").await.unwrap().is_empty());
    assert_eq!(
        std::fs::read_dir(registry(&dir, &network).join("escrow"))
            .unwrap()
            .count(),
        0
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A payout credited is not settled until the service confirms the
/// acknowledgement: one whose `received` fails is reported credited and
/// not acknowledged, stays listed and counted against the service's
/// escrows, and is acknowledged by the next collection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payout_is_settled_only_once_the_service_confirms_it() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("unacknowledged", CourierLimits::default().ttl_secs).await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("quin", Value(25), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "quin"), 1);
    let gate = Gate::new();
    let mut quin = gated_wallet(&network, &gate, &clock).await;
    browser.join(&quin, 16, "quin").await;
    let claims = quin.claim_tips("quin", "16").await.unwrap();
    assert!(claims.attempts[0].result.is_ok());
    nodes.flush_and_scan().await;
    names.poll().await;
    gate.block(|method, url| method == "POST" && url.ends_with("/names/received"));
    let payouts = quin.collect_owed("16").await.unwrap();
    assert_eq!(quin.balance(), Value(25));
    assert!(
        matches!(
            payouts[0].state,
            PayoutState::Credited {
                acknowledged: false,
                awaiting_backup: false,
            }
        ),
        "{:?}",
        payouts[0].state
    );
    assert_eq!(credited(&payouts), [] as [u64; 0]);
    assert_eq!(quin.waiting_tips("quin", "16").await.unwrap().len(), 1);
    gate.open();
    let payouts = quin.collect_payouts("quin", "16").await.unwrap();
    assert_eq!(credited(&payouts), [25]);
    assert!(quin.waiting_tips("quin", "16").await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// A wallet with a backup courier, its backup holding the X account it
/// linked, whose claim's tip escrowed `amount` to `handle` is credited
/// while its backup cannot be uploaded: the wallet, its words, and the
/// gate that blocks the upload.
async fn credited_before_its_backup(
    setup: &mut Setup,
    handle: &str,
    id: u64,
    amount: u64,
) -> (WalletService<NetworkProver>, String, Arc<Gate>) {
    let Setup {
        nodes,
        network,
        names,
        browser,
        clock,
        ..
    } = setup;
    let mut sender = wallet(network, clock).await;
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip(
            handle,
            Value(amount),
            None,
            Duration::ZERO,
            tokio::time::sleep,
        )
        .await
        .unwrap();
    assert_eq!(uploaded(&land(nodes, &mut sender).await, handle), 1);
    let backed = Network {
        backup: network.courier.clone(),
        ..network.clone()
    };
    let gate = Gate::new();
    let (mut wallet, created) = WalletService::create_with_prover(
        backed,
        gate.clone(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap();
    wallet.set_clock(clock.boxed());
    let words = created.mnemonic.unwrap().to_string();
    browser.join(&wallet, id, handle).await;
    // The backup holds the linked account, and nothing after it.
    wallet.back_up().await.unwrap();
    gate.block(|method, url| method == "PUT" && url.contains("/backup/"));
    let account = id.to_string();
    let claims = wallet.claim_tips(handle, &account).await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, amount);
    nodes.flush_and_scan().await;
    names.poll().await;
    let payouts = wallet.collect_payouts(handle, &account).await.unwrap();
    assert_eq!(wallet.balance(), Value(amount));
    assert!(
        matches!(
            payouts[0].state,
            PayoutState::Credited {
                acknowledged: false,
                awaiting_backup: true,
            }
        ),
        "{:?}",
        payouts[0].state
    );
    // Not told: the service still lists the payout, with the claim's hint.
    let waiting = wallet.waiting_tips(handle, &account).await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert!(waiting[0].payout.is_some());
    (wallet, words, gate)
}

/// A payout credited is not acknowledged until a backup holding the credit
/// is uploaded: a wallet lost before that upload, restored from its words
/// and the backup it made before the claim, finds the payout still listed
/// and collects it in full.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payout_credited_before_its_backup_survives_a_lost_wallet() {
    let mut setup = setup("unbacked-lost", CourierLimits::default().ttl_secs).await;
    let (wallet, words, _gate) = credited_before_its_backup(&mut setup, "rhea", 18, 25).await;
    // The device is lost before any further upload.
    drop(wallet);
    let backed = Network {
        backup: setup.network.courier.clone(),
        ..setup.network.clone()
    };
    let mut restored = WalletService::restore_with_prover(
        backed,
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
        PROVER,
    )
    .await
    .unwrap();
    restored.set_clock(setup.clock.boxed());
    assert_eq!(restored.balance(), Value(0));
    // The address the claim named, past what the backup issued, is taken
    // up from the claim's hint.
    assert_eq!(credited(&restored.collect_owed("18").await.unwrap()), [25]);
    assert_eq!(restored.balance(), Value(25));
    assert!(
        restored
            .waiting_tips("rhea", "18")
            .await
            .unwrap()
            .is_empty()
    );
    let _ = std::fs::remove_dir_all(&setup.dir);
}

/// Once a backup holding a credited payout is uploaded, the next collection
/// acknowledges it and the service drops it: a wallet restored from that
/// backup holds the credit, and nothing pays it twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payout_is_acknowledged_once_a_backup_holds_its_credit() {
    let mut setup = setup("unbacked-uploaded", CourierLimits::default().ttl_secs).await;
    let (mut wallet, words, gate) = credited_before_its_backup(&mut setup, "sol", 19, 35).await;
    // Collected again while the upload still fails: still not told.
    let payouts = wallet.collect_payouts("sol", "19").await.unwrap();
    assert!(
        matches!(
            payouts[0].state,
            PayoutState::Credited {
                acknowledged: false,
                awaiting_backup: true,
            }
        ),
        "{:?}",
        payouts[0].state
    );
    assert_eq!(wallet.waiting_tips("sol", "19").await.unwrap().len(), 1);
    gate.open();
    assert_eq!(
        credited(&wallet.collect_payouts("sol", "19").await.unwrap()),
        [35]
    );
    assert!(wallet.waiting_tips("sol", "19").await.unwrap().is_empty());
    assert_eq!(
        std::fs::read_dir(registry(&setup.dir, &setup.network).join("escrow"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(wallet.balance(), Value(35));
    let backed = Network {
        backup: setup.network.courier.clone(),
        ..setup.network.clone()
    };
    let mut restored = WalletService::restore_with_prover(
        backed,
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
        PROVER,
    )
    .await
    .unwrap();
    restored.set_clock(setup.clock.boxed());
    assert_eq!(restored.balance(), Value(35), "the backup holds the credit");
    assert!(restored.collect_owed("19").await.unwrap().is_empty());
    restored.receive(Origin::Courier).await.unwrap();
    assert_eq!(restored.balance(), Value(35), "nothing is paid twice");
    let _ = std::fs::remove_dir_all(&setup.dir);
}

/// A backup the courier refuses as too large never holds the credit, so
/// the service is not told of a payout credited then, as for any other
/// failed upload: it stays listed, with the claim's hint, and a wallet
/// lost then, restored from its words and the last backup the courier
/// took, collects it in full.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payout_is_kept_listed_while_the_backup_is_too_large_to_hold_it() {
    let mut setup = setup("unbacked-too-large", CourierLimits::default().ttl_secs).await;
    let (mut wallet, words, gate) = credited_before_its_backup(&mut setup, "tam", 20, 15).await;
    gate.open();
    gate.refuse(413, |method, url| {
        method == "PUT" && url.contains("/backup/")
    });
    let payouts = wallet.collect_payouts("tam", "20").await.unwrap();
    assert!(
        matches!(
            payouts[0].state,
            PayoutState::Credited {
                acknowledged: false,
                awaiting_backup: true,
            }
        ),
        "{:?}",
        payouts[0].state
    );
    assert!(matches!(wallet.back_up().await, Err(Error::BackupTooLarge)));
    let waiting = wallet.waiting_tips("tam", "20").await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert!(waiting[0].payout.is_some());
    assert_eq!(wallet.balance(), Value(15));
    // The device is lost: the last backup taken predates the claim.
    drop(wallet);
    let backed = Network {
        backup: setup.network.courier.clone(),
        ..setup.network.clone()
    };
    let mut restored = WalletService::restore_with_prover(
        backed,
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
        PROVER,
    )
    .await
    .unwrap();
    restored.set_clock(setup.clock.boxed());
    assert_eq!(restored.balance(), Value(0));
    assert_eq!(credited(&restored.collect_owed("20").await.unwrap()), [15]);
    assert_eq!(restored.balance(), Value(15));
    let _ = std::fs::remove_dir_all(&setup.dir);
}

/// A wallet keeps nothing about its claims, so claims that never
/// reached the service — however many, against an escrow the service has
/// since dropped — never stop a later claim: each claim names a fresh
/// address, saved first, and the service's listing is all there is to
/// settle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_lost_against_a_removed_escrow_never_block_a_later_claim() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("unblocked", CourierLimits::default().ttl_secs).await;
    let mut first = wallet(&network, &clock).await;
    first.mint(Value(500)).await.unwrap();
    first
        .tip("ugo", Value(40), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut first).await, "ugo"), 1);
    let mut second = wallet(&network, &clock).await;
    second.mint(Value(500)).await.unwrap();
    second
        .tip("ugo", Value(30), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    second.ratchet().await.unwrap();

    let gate = Gate::new();
    let mut ugo = gated_wallet(&network, &gate, &clock).await;
    browser.join(&ugo, 16, "ugo").await;
    gate.block(|method, url| method == "POST" && url.ends_with("/names/claim"));
    let issued = ugo.wallet().addresses_issued();
    for _ in 0..70 {
        let claims = ugo.claim_tips("ugo", "16").await.unwrap();
        assert_eq!(claims.attempts.len(), 1);
        assert!(claims.attempts[0].result.is_err());
    }
    assert_eq!(ugo.wallet().addresses_issued(), issued + 70);
    // Its sender takes the tip back. The listing, answered from the
    // service's book, shows it waiting until a claim that reaches the
    // service finds the key spent; from then on it is listed taken back,
    // and a week on the service drops it.
    first
        .take_back("ugo", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    let waiting = ugo.waiting_tips("ugo", "16").await.unwrap();
    assert_eq!(waiting[0].state, TipState::Waiting);
    gate.open();
    let claims = ugo.claim_tips("ugo", "16").await.unwrap();
    assert_eq!(claims.attempts.len(), 1);
    assert!(matches!(
        &claims.attempts[0].result,
        Err(Error::Names(glass_wallet::names::ClientError::Refused { status: 410, error })) if error == "taken_back"
    ));
    let waiting = ugo.waiting_tips("ugo", "16").await.unwrap();
    assert_eq!(waiting[0].state, TipState::TakenBack);
    clock.advance(8 * DAY);
    names.poll().await;
    assert!(ugo.waiting_tips("ugo", "16").await.unwrap().is_empty());
    // Another tip, handed over now, is claimed at once.
    second
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    gate.open();
    let claims = ugo.claim_tips("ugo", "16").await.unwrap();
    assert_eq!(claims.attempts.len(), 1);
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 30);
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(
        credited(&ugo.collect_payouts("ugo", "16").await.unwrap()),
        [30]
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A first tip to a handle with no wallet that the wallet cannot pay leaves
/// no escrow record behind, so declined tips never fill the wallet's
/// records.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_declined_first_tip_leaves_no_escrow_record() {
    let Setup {
        network,
        clock,
        dir,
        ..
    } = setup("unpaid", CourierLimits::default().ttl_secs).await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    assert!(matches!(
        sender
            .tip(
                "vic",
                Value(10_000),
                None,
                Duration::ZERO,
                tokio::time::sleep
            )
            .await,
        Err(Error::Balance(_))
    ));
    assert!(sender.wallet().escrows().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// Storage whose saves fail while a test says so, keeping what was saved
/// last, as a full disk would.
#[derive(Clone, Default)]
struct Failing {
    saved: Durable,
    fail: Arc<std::sync::atomic::AtomicBool>,
}

impl glass_wallet::storage::Storage for Failing {
    fn load(
        &self,
    ) -> glass_wallet::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
    > {
        self.saved.load()
    }

    fn save<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
    {
        if self.fail.load(Ordering::SeqCst) {
            return Box::pin(async { Err("the disk is full".into()) });
        }
        self.saved.save(bytes)
    }

    fn describe(&self) -> String {
        "failing test storage".into()
    }
}

/// A claim is sent only once the address it names is saved: with saves
/// failing, no claim goes out, however often it is retried, and once they
/// succeed the claim's address survives a restart and its payout, fetched
/// from the service, comes in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_is_sent_only_once_its_address_is_saved() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("unsaved", CourierLimits::default().ttl_secs).await;
    let other = glass_node::testing::spawn_courier(Arc::new(
        CourierStore::open(dir.join("other-courier"), CourierLimits::default()).unwrap(),
    ))
    .await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("yan", Value(60), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "yan"), 1);

    let own = Network {
        courier: Some(other),
        ..network.clone()
    };
    let storage = Failing::default();
    let mut recipient = WalletService::create_with_prover(
        own.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    recipient.set_clock(clock.boxed());
    browser.join(&recipient, 23, "yan").await;
    storage.fail.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        assert!(recipient.claim_tips("yan", "23").await.is_err());
    }
    let waiting = recipient.waiting_tips("yan", "23").await.unwrap();
    assert_eq!(waiting[0].state, TipState::Waiting, "nothing was claimed");

    storage.fail.store(false, Ordering::SeqCst);
    let claims = recipient.claim_tips("yan", "23").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 60);
    drop(recipient);
    let mut recipient = WalletService::open_with_prover(
        own.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
        PROVER,
    )
    .await
    .unwrap();
    recipient.set_clock(clock.boxed());
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(
        credited(&recipient.collect_payouts("yan", "23").await.unwrap()),
        [60]
    );
    assert_eq!(recipient.balance(), Value(60));
    let _ = std::fs::remove_dir_all(dir);
}

/// `tip` returns as soon as its payment does, asking nothing of the names
/// service after it: here the service's escrow route never answers, and a
/// tip final within its timeout returns all the same, with no payment
/// attempt recorded and its escrow saved with the tip's coin proof, not
/// handed over. `hand_over_tip` then hands it over, once however often it
/// is asked, and `refresh_tips` hands over a tip it was never asked for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tip_returns_with_its_payment_and_is_handed_over_after() {
    let Setup {
        mut nodes,
        network,
        clock,
        dir,
        ..
    } = setup("returns", CourierLimits::default().ttl_secs).await;
    let flaky = Flaky::new(&network);
    let mut sender = WalletService::create_with_prover(
        network.clone(),
        flaky.clone(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();
    flaky.hang_escrow.store(true, Ordering::SeqCst);
    // The tip waits for its block only once its sigil is submitted: the
    // block is made then.
    let waiting = std::sync::atomic::AtomicBool::new(false);
    let done = std::sync::atomic::AtomicBool::new(false);
    let (tipped, ()) = tokio::join!(
        async {
            let tipped = tokio::time::timeout(
                Duration::from_secs(60),
                sender.tip("kai", Value(70), None, Duration::from_secs(30), |d| {
                    waiting.store(true, Ordering::SeqCst);
                    tokio::time::sleep(d)
                }),
            )
            .await;
            done.store(true, Ordering::SeqCst);
            tipped
        },
        async {
            while !waiting.load(Ordering::SeqCst) && !done.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if !done.load(Ordering::SeqCst) {
                nodes.flush_and_scan().await;
            }
        }
    );
    let tipped = tipped
        .expect("the tip waited on the names service")
        .unwrap();
    let TipRoute::Escrow { address, .. } = tipped.route else {
        panic!("not escrowed: {:?}", tipped.route);
    };
    assert!(tipped.paid.ratcheted.is_some(), "final within its timeout");
    assert_eq!(flaky.escrow_asked.load(Ordering::SeqCst), 0);
    assert!(sender.wallet().interrupted_payment().is_none());
    let escrow = &sender.wallet().escrows()[0];
    assert!(escrow.address == address && escrow.proof.is_some() && !escrow.uploaded);
    assert_eq!(sender.tips()[0].status, TipStatus::Landing);

    flaky.hang_escrow.store(false, Ordering::SeqCst);
    sender.hand_over_tip(address).await.unwrap();
    assert_eq!(flaky.escrow_asked.load(Ordering::SeqCst), 1);
    assert!(sender.wallet().escrows()[0].uploaded);
    assert_eq!(sender.tips()[0].status, TipStatus::Waiting);
    // Handed over already: nothing is asked again, here or by a refresh.
    sender.hand_over_tip(address).await.unwrap();
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert_eq!(uploaded(&changes, "kai"), 0, "{changes:?}");
    assert_eq!(flaky.escrow_asked.load(Ordering::SeqCst), 1);

    // A tip never handed over by the call is handed over by a refresh.
    let tipped = sender
        .tip("lio", Value(30), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert!(matches!(tipped.route, TipRoute::Escrow { .. }));
    assert_eq!(flaky.escrow_asked.load(Ordering::SeqCst), 1);
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "lio"), 1);
    assert_eq!(flaky.escrow_asked.load(Ordering::SeqCst), 2);
    assert!(sender.wallet().escrows().iter().all(|e| e.uploaded));
    // An address that is no escrow of this wallet's has nothing to hand
    // over.
    let own = sender.new_address().await.unwrap();
    assert!(matches!(
        sender.hand_over_tip(own).await,
        Err(Error::NoTipWaiting)
    ));
    let _ = std::fs::remove_dir_all(dir);
}

/// An escrow handed to the service after its courier dropped the tip's coin
/// is funded at the service all the same: the upload carries the coin proof
/// the sender kept, which is all the service takes it from, and the handle
/// claims it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_escrow_uploaded_after_its_courier_forgot_the_tip_is_claimable() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("forgot", COURIER_TTL).await;
    let flaky = Flaky::new(&network);
    let mut sender = WalletService::create_with_prover(
        network.clone(),
        flaky.clone(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();
    flaky.fail_escrow.store(true, Ordering::SeqCst);
    let tipped = sender
        .tip("zed", Value(70), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert!(matches!(tipped.route, TipRoute::Escrow { .. }));
    nodes.flush_and_scan().await;
    sender.ratchet().await.unwrap();
    sender.deliver_completed().await;
    // The courier forgets the coin before the service is back.
    tokio::time::sleep(Duration::from_secs(COURIER_TTL + 1)).await;
    flaky.fail_escrow.store(false, Ordering::SeqCst);
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(
        changes
            .iter()
            .any(|c| matches!(c, TipChange::Uploaded { handle, .. } if handle == "zed")),
        "{changes:?}"
    );
    names.poll().await;
    let mut recipient = wallet(&network, &clock).await;
    browser.join(&recipient, 24, "zed").await;
    let waiting = recipient.waiting_tips("zed", "24").await.unwrap();
    assert_eq!(
        waiting
            .iter()
            .map(|t| (t.amount, t.state))
            .collect::<Vec<_>>(),
        [(70, TipState::Waiting)]
    );
    let claims = recipient.claim_tips("zed", "24").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 70);
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(
        credited(&recipient.collect_payouts("zed", "24").await.unwrap()),
        [70]
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A payout to an address a wallet issued, and saved, before its claim, is
/// collected by the same wallet restored from a keyfile saved before that
/// address was issued: the address is one of the next the wallet would
/// issue, and it issues it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payout_to_an_address_a_restore_forgot_is_still_collected() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("restored", CourierLimits::default().ttl_secs).await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("vic", Value(45), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "vic"), 1);
    let storage = Recorded::default();
    let mut vic = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    vic.set_clock(clock.boxed());
    browser.join(&vic, 17, "vic").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    let claims = vic.claim_tips("vic", "17").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 45);
    nodes.flush_and_scan().await;
    names.poll().await;
    drop(vic);
    let mut vic = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(before))))),
        PROVER,
    )
    .await
    .unwrap();
    vic.set_clock(clock.boxed());
    assert_eq!(
        credited(&vic.collect_payouts("vic", "17").await.unwrap()),
        [45]
    );
    assert_eq!(vic.balance(), Value(45));
    let _ = std::fs::remove_dir_all(dir);
}

/// A take-back's refund is credited to its
/// sender from the escrow account's own handoff of it, and the record keeps
/// that account's keyfile until it is: a sender away past its courier's
/// retention, its sweep delivered there and forgotten, still has the refund
/// once it is back, whatever the courier kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refund_is_credited_whatever_the_courier_kept() {
    let Setup {
        mut nodes,
        network,
        names,
        clock,
        dir,
        ..
    } = setup("refund", COURIER_TTL).await;
    let storage = Durable::default();
    let mut sender = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("rae", Value(70), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "rae"), 1);
    names.poll().await;
    let taken = sender
        .take_back("rae", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    // Not landed: the record keeps the escrow account, sweep and all.
    assert!(!taken[0].credited);
    assert!(sender.wallet().escrows()[0].sweep.is_some());
    nodes.flush_and_scan().await;
    // Away until the courier has forgotten the sweep's coin.
    drop(sender);
    tokio::time::sleep(Duration::from_secs(COURIER_TTL + 1)).await;
    let mut sender = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
        PROVER,
    )
    .await
    .unwrap();
    sender.set_clock(clock.boxed());
    let _ = sender.receive(Origin::Courier).await;
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(
        changes
            .iter()
            .any(|c| matches!(c, TipChange::TakenBack(t) if t.amount == Value(70) && t.credited)),
        "{changes:?}"
    );
    assert_eq!(sender.tips()[0].status, TipStatus::TakenBack);
    assert_eq!(sender.balance(), Value(500));
    // Credited, the record lets the escrow account go, and nothing is left
    // to do.
    assert!(sender.wallet().escrows()[0].sweep.is_none());
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(changes.is_empty(), "{changes:?}");
    assert_eq!(sender.balance(), Value(500));
    let _ = std::fs::remove_dir_all(dir);
}

/// A take-back names the tip it takes back
/// by its escrow: of two tips waiting for one handle, Activity's row for one
/// takes back that one alone, and the other waits on until it is taken back
/// too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_take_back_of_one_tip_leaves_the_others_waiting() {
    let Setup {
        mut nodes,
        network,
        names,
        clock,
        dir,
        ..
    } = setup("one-of-two", CourierLimits::default().ttl_secs).await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    for amount in [100, 50] {
        sender
            .tip(
                "sid",
                Value(amount),
                None,
                Duration::ZERO,
                tokio::time::sleep,
            )
            .await
            .unwrap();
        nodes.flush_and_scan().await;
        sender.ratchet().await.unwrap();
    }
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert_eq!(uploaded(&changes, "sid"), 2);
    names.poll().await;
    let tip = |sender: &WalletService<NetworkProver>, amount: u64| {
        sender
            .tips()
            .into_iter()
            .find(|t| t.amount == Value(amount))
            .unwrap()
    };
    let hundred = tip(&sender, 100).escrow;
    let taken = sender
        .take_back("sid", Some(hundred), Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(
        taken
            .iter()
            .map(|t| (t.escrow, t.amount))
            .collect::<Vec<_>>(),
        [(hundred, Value(100))]
    );
    assert_eq!(tip(&sender, 100).status, TipStatus::TakenBack);
    assert_eq!(tip(&sender, 50).status, TipStatus::Waiting);
    // The same escrow again, or another handle's, has no tip waiting.
    assert!(matches!(
        sender
            .take_back("sid", Some(hundred), Duration::ZERO, tokio::time::sleep)
            .await,
        Err(Error::NoTipWaiting)
    ));
    let fifty = tip(&sender, 50).escrow;
    assert!(matches!(
        sender
            .take_back("other", Some(fifty), Duration::ZERO, tokio::time::sleep)
            .await,
        Err(Error::NoTipWaiting)
    ));
    assert_eq!(tip(&sender, 50).status, TipStatus::Waiting);
    nodes.flush_and_scan().await;
    sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert_eq!(sender.balance(), Value(450));
    let taken = sender
        .take_back("sid", Some(fifty), Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(taken[0].amount, Value(50));
    nodes.flush_and_scan().await;
    sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert_eq!(sender.balance(), Value(500));
    let _ = std::fs::remove_dir_all(dir);
}

/// On the CLI's path: A wallet whose claim
/// is still arriving when its handle is bound to another wallet collects
/// it all the same: the service lists a key the payouts it claimed whoever
/// the handle names now, and `name claim` (`claim_tips`) and
/// `collect_payouts` ask as the key, not as the binding. The new wallet sees
/// none of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payout_is_collected_after_the_handle_moves_to_another_wallet() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("moved", CourierLimits::default().ttl_secs).await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("max", Value(35), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "max"), 1);
    let mut first = wallet(&network, &clock).await;
    browser.join(&first, 31, "max").await;
    let claims = first.claim_tips("max", "31").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 35);
    // Arriving, then the handle moves to another wallet.
    let payouts = first.collect_payouts("max", "31").await.unwrap();
    assert!(
        matches!(payouts[0].state, PayoutState::Arriving),
        "{payouts:?}"
    );
    let second = wallet(&network, &clock).await;
    let back = browser.sign_in(31, "max").await;
    second
        .register_name(&code_of(&back), &id_of(&back), true)
        .await
        .unwrap();
    assert!(matches!(
        first.top_up_bundles("max", "31", 1).await,
        Err(Error::Names(glass_wallet::names::ClientError::Refused {
            status: 403,
            ..
        }))
    ));
    assert!(second.waiting_tips("max", "31").await.unwrap().is_empty());
    nodes.flush_and_scan().await;
    names.poll().await;
    let claims = first.claim_tips("max", "31").await.unwrap();
    assert_eq!(credited(&claims.payouts), [35]);
    assert_eq!(first.balance(), Value(35));
    // Acknowledged: nothing is owed to the first wallet's key any more, and
    // the service says so.
    assert!(matches!(
        first.collect_payouts("max", "31").await,
        Err(Error::Names(glass_wallet::names::ClientError::Refused {
            status: 403,
            ..
        }))
    ));
    let _ = std::fs::remove_dir_all(dir);
}

/// The listing is served in pages,
/// each its own signed call naming where it starts, and a wallet reads them
/// in turn: claiming every waiting tip, then collecting every payout, each
/// page's credited and acknowledged before the next is read, however many
/// pages there are.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_listing_is_claimed_and_collected_a_page_at_a_time() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("pages", CourierLimits::default().ttl_secs).await;
    names.set_page(1);
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    for amount in [11, 12, 13] {
        sender
            .tip(
                "pat",
                Value(amount),
                None,
                Duration::ZERO,
                tokio::time::sleep,
            )
            .await
            .unwrap();
        nodes.flush_and_scan().await;
        sender.ratchet().await.unwrap();
    }
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert_eq!(uploaded(&changes, "pat"), 3);
    let mut pat = wallet(&network, &clock).await;
    browser.join(&pat, 41, "pat").await;
    assert_eq!(
        listed(
            &pat.waiting_tips("pat", "41").await.unwrap(),
            TipState::Waiting
        ),
        [11, 12, 13]
    );
    let claims = pat.claim_tips("pat", "41").await.unwrap();
    let mut claimed: Vec<u64> = claims
        .attempts
        .iter()
        .map(|a| a.result.as_ref().unwrap().amount)
        .collect();
    claimed.sort();
    assert_eq!(claimed, [11, 12, 13]);
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(
        credited(&pat.collect_payouts("pat", "41").await.unwrap()),
        [11, 12, 13]
    );
    assert_eq!(pat.balance(), Value(36));
    // Every page's payouts were acknowledged: the service holds none.
    assert!(pat.waiting_tips("pat", "41").await.unwrap().is_empty());
    assert_eq!(
        std::fs::read_dir(registry(&dir, &network).join("escrow"))
            .unwrap()
            .count(),
        0
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A payout to an address far past those a
/// restored keyfile issued — 300 on, beyond any window a wallet could scan
/// — is collected at once: the claim carried the address's index, masked,
/// which the service lists back with the payout, and the wallet takes the
/// address up from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payout_far_past_a_restored_keyfile_is_still_collected() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("far", CourierLimits::default().ttl_secs).await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("ned", Value(45), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "ned"), 1);
    let storage = Recorded::default();
    let mut ned = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    ned.set_clock(clock.boxed());
    browser.join(&ned, 18, "ned").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    for _ in 0..300 {
        ned.new_address().await.unwrap();
    }
    let claims = ned.claim_tips("ned", "18").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 45);
    let address = claims.attempts[0].address;
    let issued = ned.wallet().addresses_issued();
    nodes.flush_and_scan().await;
    names.poll().await;
    drop(ned);
    let mut ned = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(before))))),
        PROVER,
    )
    .await
    .unwrap();
    ned.set_clock(clock.boxed());
    assert!(ned.wallet().addresses_issued() + 300 < issued);
    let payouts = ned.collect_payouts("ned", "18").await.unwrap();
    assert_eq!(credited(&payouts), [45], "{payouts:?}");
    assert_eq!(payouts[0].address, Some(address));
    assert_eq!(ned.balance(), Value(45));
    // Taken up as issued, so no later address of this wallet's reuses it.
    assert_eq!(ned.wallet().addresses_issued(), issued);
    let _ = std::fs::remove_dir_all(dir);
}

/// A wallet restored from a keyfile saved before it uploaded its bundles
/// still receives a direct tip paid to one of them: its next top-up takes
/// up the highest address its uploads named, from the hint the service
/// keeps, so its courier sync watches every one, and the bundles it
/// uploads after are on addresses it never uploaded before. A sender sees
/// the account's own name, as X gave it at the sign-in, beside its bundle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_wallet_still_receives_tips_to_bundles_it_uploaded() {
    let Setup {
        mut nodes,
        network,
        browser,
        clock,
        dir,
        ..
    } = setup("restored-bundles", CourierLimits::default().ttl_secs).await;
    let mut alice = wallet(&network, &clock).await;
    alice.mint(Value(1_000)).await.unwrap();
    let storage = Recorded::default();
    let mut carol = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    carol.set_clock(clock.boxed());
    browser.join(&carol, 9, "Carol").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    carol.top_up_bundles("carol", "9", 2).await.unwrap();
    let (Resolved::Registered { name, .. } | Resolved::Named { name, .. }) =
        alice.resolve_handle("carol").await.unwrap()
    else {
        panic!("carol is registered");
    };
    assert_eq!(name, "Carol (id 9)");
    let tipped = alice
        .tip("carol", Value(10), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert!(matches!(
        tipped.route,
        TipRoute::Registered {
            last_resort: false,
            ..
        }
    ));
    nodes.flush_and_scan().await;
    drop(carol);
    let mut carol = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(before))))),
        PROVER,
    )
    .await
    .unwrap();
    carol.set_clock(clock.boxed());
    // The restored keyfile has not issued the bundle's address.
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(carol.balance(), Value(0));
    // Its top-up takes the addresses up again and uploads only new ones.
    let account = carol.top_up_bundles("carol", "9", 2).await.unwrap();
    assert_eq!((account.unused, account.last_resort), (2, false));
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(carol.balance(), Value(10));
    let _ = std::fs::remove_dir_all(dir);
}

/// A wallet whose bundles named a courier of its own, restored where its
/// configuration names another, still receives a direct tip paid to one
/// of them: recovering its uploads' range also names the couriers those
/// uploads named, each in a bundle its own name key signed, and the wallet
/// pulls from them. A courier no bundle of its key named is never named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_wallet_finds_tips_at_the_courier_its_bundles_named() {
    let Setup {
        mut nodes,
        network,
        browser,
        clock,
        dir,
        ..
    } = setup("restored-courier", CourierLimits::default().ttl_secs).await;
    let own = glass_node::testing::spawn_courier(Arc::new(
        CourierStore::open(dir.join("own-courier"), CourierLimits::default()).unwrap(),
    ))
    .await;
    let mut alice = wallet(&network, &clock).await;
    alice.mint(Value(1_000)).await.unwrap();
    let storage = Recorded::default();
    let mut carol = WalletService::create_with_prover(
        Network {
            courier: Some(own.clone()),
            ..network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    carol.set_clock(clock.boxed());
    browser.join(&carol, 9, "carol").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    carol.top_up_bundles("carol", "9", 2).await.unwrap();
    alice
        .tip("carol", Value(10), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    drop(carol);
    // Restored from before its upload, with the network's courier.
    let mut carol = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(before))))),
        PROVER,
    )
    .await
    .unwrap();
    carol.set_clock(clock.boxed());
    let recovered = carol.recover_issued("9").await.unwrap();
    assert!(recovered.moved);
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        carol.balance(),
        Value(0),
        "nothing at the network's courier"
    );
    assert_eq!(recovered.couriers, std::slice::from_ref(&own));
    for courier in &recovered.couriers {
        carol.set_courier(Some(courier.clone())).unwrap();
        carol.receive(Origin::Courier).await.unwrap();
    }
    assert_eq!(carol.balance(), Value(10));
    let _ = std::fs::remove_dir_all(dir);
}

/// `glass wallet name recover` on a keyfile saved before its uploads, whose
/// bundles named the very courier its configuration names: it takes the
/// uploaded range up, pulls from every courier its bundles named, its own
/// included, and the balance it prints counts the direct tip paid there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_recovery_pulls_from_the_courier_it_names_too() {
    let Setup {
        mut nodes,
        network,
        browser,
        clock,
        dir,
        url,
        ..
    } = setup("cli-recover", CourierLimits::default().ttl_secs).await;
    let mut alice = wallet(&network, &clock).await;
    alice.mint(Value(1_000)).await.unwrap();
    let storage = Recorded::default();
    let mut carol = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    carol.set_clock(clock.boxed());
    browser.join(&carol, 9, "carol").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    carol.top_up_bundles("carol", "9", 2).await.unwrap();
    alice
        .tip("carol", Value(10), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    drop(carol);
    let keyfile = dir.join("carol.bin");
    std::fs::write(&keyfile, &before).unwrap();
    let flags = vec![
        format!("--publisher={}", network.publisher),
        format!("--vrpc={}", network.vrpc.clone().unwrap()),
        format!(
            "--validator={}",
            hex::encode(network.validator.unwrap().to_bytes())
        ),
        format!("--validator-url={}", network.validator_url.clone().unwrap()),
        format!(
            "--publisher-key={}",
            hex::encode(network.publisher_key.unwrap().serialize())
        ),
        format!("--uniqueness-window={WINDOW}"),
        format!("--max-anchor-age={MAX_ANCHOR_AGE}"),
        format!("--courier={}", network.courier.clone().unwrap()),
        format!("--names={url}/names"),
    ];
    let out = tokio::task::spawn_blocking(move || {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_glass"))
            .current_dir(&dir)
            .arg("wallet")
            .arg("--keyfile")
            .arg(&keyfile)
            .args(&flags)
            .args(["name", "recover", "carol"])
            .output()
            .expect("the glass binary runs");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{stdout}\n{stderr}");
        let _ = std::fs::remove_dir_all(dir);
        stdout
    })
    .await
    .unwrap();
    assert!(
        out.contains("took up the addresses this wallet's uploads for @carol named"),
        "{out}"
    );
    assert!(
        out.lines()
            .any(|line| line.split_whitespace().eq(["balance:", "10"])),
        "{out}"
    );
}

/// `glass wallet name recover` that cannot read a courier its bundles named
/// fails, so a tip delivered there is never left uncredited behind a
/// successful exit: the other couriers are still pulled and the payouts
/// still collected, and the command run again once the courier answers
/// credits the tip.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_recovery_fails_when_a_courier_cannot_be_read() {
    let Setup {
        mut nodes,
        network,
        browser,
        clock,
        dir,
        url,
        ..
    } = setup("cli-recover-fail", CourierLimits::default().ttl_secs).await;
    let down = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let own = glass_node::testing::spawn_courier_with(
        Arc::new(CourierStore::open(dir.join("own-courier"), CourierLimits::default()).unwrap()),
        |router| {
            router.layer(axum::middleware::from_fn({
                let down = down.clone();
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let down = down.load(Ordering::Relaxed);
                    async move {
                        if down {
                            StatusCode::SERVICE_UNAVAILABLE.into_response()
                        } else {
                            next.run(request).await
                        }
                    }
                }
            }))
        },
    )
    .await;
    let mut alice = wallet(&network, &clock).await;
    alice.mint(Value(1_000)).await.unwrap();
    let storage = Recorded::default();
    let mut carol = WalletService::create_with_prover(
        Network {
            courier: Some(own.clone()),
            ..network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    carol.set_clock(clock.boxed());
    browser.join(&carol, 9, "carol").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    carol.top_up_bundles("carol", "9", 2).await.unwrap();
    alice
        .tip("carol", Value(10), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    drop(carol);
    let keyfile = dir.join("carol.bin");
    std::fs::write(&keyfile, &before).unwrap();
    let flags = vec![
        format!("--publisher={}", network.publisher),
        format!("--vrpc={}", network.vrpc.clone().unwrap()),
        format!(
            "--validator={}",
            hex::encode(network.validator.unwrap().to_bytes())
        ),
        format!("--validator-url={}", network.validator_url.clone().unwrap()),
        format!(
            "--publisher-key={}",
            hex::encode(network.publisher_key.unwrap().serialize())
        ),
        format!("--uniqueness-window={WINDOW}"),
        format!("--max-anchor-age={MAX_ANCHOR_AGE}"),
        format!("--courier={}", network.courier.clone().unwrap()),
        format!("--names={url}/names"),
    ];
    let recover = || {
        let (dir, keyfile, flags) = (dir.clone(), keyfile.clone(), flags.clone());
        tokio::task::spawn_blocking(move || {
            let output = std::process::Command::new(env!("CARGO_BIN_EXE_glass"))
                .current_dir(&dir)
                .arg("wallet")
                .arg("--keyfile")
                .arg(&keyfile)
                .args(&flags)
                .args(["name", "recover", "carol"])
                .output()
                .expect("the glass binary runs");
            (
                output.status.success(),
                String::from_utf8_lossy(&output.stdout).into_owned(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
            )
        })
    };
    let balance = |out: &str, amount: &str| {
        out.lines()
            .any(|line| line.split_whitespace().eq(["balance:", amount]))
    };
    down.store(true, Ordering::Relaxed);
    let (success, out, err) = recover().await.unwrap();
    assert!(!success, "{out}\n{err}");
    assert!(err.contains(&format!("could not pull from {own}")), "{err}");
    assert!(balance(&out, "0"), "{out}");
    down.store(false, Ordering::Relaxed);
    let (success, out, err) = recover().await.unwrap();
    assert!(success, "{out}\n{err}");
    assert!(balance(&out, "10"), "{out}");
    let _ = std::fs::remove_dir_all(dir);
}

/// `glass wallet name recover` fails when a payout ready to collect cannot
/// be credited, here because the keyfile cannot be written, and `name
/// claim` when a tip cannot be claimed, here because the names service
/// does not answer the claim: everything is still tried and printed, the
/// balance included, and the command run again once the write or the claim
/// can go through credits the payout or claims the tip.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_fails_when_a_payout_or_a_claim_does_not_go_through() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        url,
        ..
    } = setup("cli-uncollected", CourierLimits::default().ttl_secs).await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    for _ in 0..2 {
        sender
            .tip("vic", Value(25), None, Duration::ZERO, tokio::time::sleep)
            .await
            .unwrap();
        assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "vic"), 1);
    }
    // Vic claims one of the two tips; the claim of the other is never
    // sent. The claimed tip's sweep lands: its payout is ready to collect.
    let gate = Gate::new();
    let storage = Recorded::default();
    let mut vic = WalletService::create_with_prover(
        network.clone(),
        gate.clone(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    vic.set_clock(clock.boxed());
    browser.join(&vic, 31, "vic").await;
    let sent = Arc::new(AtomicU64::new(0));
    gate.block({
        let sent = sent.clone();
        move |method, url| {
            method == "POST"
                && url.ends_with("/names/claim")
                && sent.fetch_add(1, Ordering::Relaxed) > 0
        }
    });
    let claims = vic.claim_tips("vic", "31").await.unwrap();
    assert_eq!(
        claims
            .attempts
            .iter()
            .map(|a| a.result.is_ok())
            .collect::<Vec<_>>(),
        [true, false]
    );
    nodes.flush_and_scan().await;
    names.poll().await;
    let keyfile = dir.join("vic.bin");
    std::fs::write(&keyfile, storage.0.lock().unwrap().last().unwrap()).unwrap();
    drop(vic);
    // The names service behind a proxy that, while `refuse` is set, does
    // not answer a claim.
    let refuse = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let proxy = spawn_router(Router::new().fallback({
        let (refuse, url) = (refuse.clone(), url.clone());
        move |method: axum::http::Method,
              uri: axum::http::Uri,
              headers: HeaderMap,
              body: axum::body::Bytes| {
            let (refuse, url) = (refuse.clone(), url.clone());
            async move {
                if refuse.load(Ordering::Relaxed) && uri.path().ends_with("/claim") {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                let mut request = reqwest::Client::new()
                    .request(method, format!("{url}{uri}"))
                    .body(body);
                if let Some(kind) = headers.get(header::CONTENT_TYPE) {
                    request = request.header(header::CONTENT_TYPE, kind);
                }
                let response = request.send().await.unwrap();
                let status = response.status();
                let kind = response.headers().get(header::CONTENT_TYPE).cloned();
                let mut answer = (status, response.bytes().await.unwrap()).into_response();
                if let Some(kind) = kind {
                    answer.headers_mut().insert(header::CONTENT_TYPE, kind);
                }
                answer
            }
        }
    }))
    .await;
    let flags = vec![
        format!("--publisher={}", network.publisher),
        format!("--vrpc={}", network.vrpc.clone().unwrap()),
        format!(
            "--validator={}",
            hex::encode(network.validator.unwrap().to_bytes())
        ),
        format!("--validator-url={}", network.validator_url.clone().unwrap()),
        format!(
            "--publisher-key={}",
            hex::encode(network.publisher_key.unwrap().serialize())
        ),
        format!("--uniqueness-window={WINDOW}"),
        format!("--max-anchor-age={MAX_ANCHOR_AGE}"),
        format!("--courier={}", network.courier.clone().unwrap()),
        format!("--names={proxy}/names"),
    ];
    let name = |command: &'static str| {
        let (dir, keyfile, flags) = (dir.clone(), keyfile.clone(), flags.clone());
        tokio::task::spawn_blocking(move || {
            let output = std::process::Command::new(env!("CARGO_BIN_EXE_glass"))
                .current_dir(&dir)
                .arg("wallet")
                .arg("--keyfile")
                .arg(&keyfile)
                .args(&flags)
                .args(["name", command, "vic"])
                .output()
                .expect("the glass binary runs");
            (
                output.status.success(),
                String::from_utf8_lossy(&output.stdout).into_owned(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
            )
        })
    };
    let balance = |out: &str, amount: &str| {
        out.lines()
            .any(|line| line.split_whitespace().eq(["balance:", amount]))
    };
    // A directory where the keyfile's replacement is written: no write of
    // the keyfile succeeds, so the payout cannot be credited.
    let blocked = dir.join("vic.bin.tmp");
    std::fs::create_dir(&blocked).unwrap();
    let (success, out, err) = name("recover").await.unwrap();
    assert!(!success, "{out}\n{err}");
    assert!(err.contains("could not collect"), "{err}");
    assert!(balance(&out, "0"), "{out}");
    std::fs::remove_dir(&blocked).unwrap();
    let (success, out, err) = name("recover").await.unwrap();
    assert!(success, "{out}\n{err}");
    assert!(balance(&out, "25"), "{out}");
    // The other tip, while the service does not answer its claim.
    refuse.store(true, Ordering::Relaxed);
    let (success, out, err) = name("claim").await.unwrap();
    assert!(!success, "{out}\n{err}");
    assert!(err.contains("could not claim"), "{err}");
    assert!(balance(&out, "25"), "{out}");
    refuse.store(false, Ordering::Relaxed);
    let (success, out, err) = name("claim").await.unwrap();
    assert!(success, "{out}\n{err}");
    assert!(out.contains("claimed 25 from"), "{out}");
    let _ = std::fs::remove_dir_all(dir);
}

/// `glass wallet name recover` credits a payout while its courier refuses
/// the backup upload, says the names service is not told until the backup
/// holds it, and succeeds: nothing failed, and the service still lists the
/// payout. Run again once the upload goes through, it tells the service,
/// which drops the payout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_tells_the_service_of_a_payout_once_its_backup_is_uploaded() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        url,
        ..
    } = setup("cli-unbacked", CourierLimits::default().ttl_secs).await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("wyn", Value(25), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "wyn"), 1);
    let storage = Recorded::default();
    let mut wyn = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    wyn.set_clock(clock.boxed());
    browser.join(&wyn, 41, "wyn").await;
    let claims = wyn.claim_tips("wyn", "41").await.unwrap();
    assert!(claims.attempts[0].result.is_ok());
    nodes.flush_and_scan().await;
    names.poll().await;
    let keyfile = dir.join("wyn.bin");
    std::fs::write(&keyfile, storage.0.lock().unwrap().last().unwrap()).unwrap();
    drop(wyn);
    // The courier, the CLI's backup courier too, refuses backup uploads
    // while `down` is set.
    let courier = network.courier.clone().unwrap();
    let down = nodes.backups_down.clone();
    down.store(true, Ordering::Relaxed);
    let flags = vec![
        format!("--publisher={}", network.publisher),
        format!("--vrpc={}", network.vrpc.clone().unwrap()),
        format!(
            "--validator={}",
            hex::encode(network.validator.unwrap().to_bytes())
        ),
        format!("--validator-url={}", network.validator_url.clone().unwrap()),
        format!(
            "--publisher-key={}",
            hex::encode(network.publisher_key.unwrap().serialize())
        ),
        format!("--uniqueness-window={WINDOW}"),
        format!("--max-anchor-age={MAX_ANCHOR_AGE}"),
        format!("--courier={courier}"),
        format!("--names={url}/names"),
    ];
    let recover = || {
        let (dir, keyfile, flags) = (dir.clone(), keyfile.clone(), flags.clone());
        tokio::task::spawn_blocking(move || {
            let output = std::process::Command::new(env!("CARGO_BIN_EXE_glass"))
                .current_dir(&dir)
                .arg("wallet")
                .arg("--keyfile")
                .arg(&keyfile)
                .args(&flags)
                .args(["name", "recover"])
                .output()
                .expect("the glass binary runs");
            (
                output.status.success(),
                String::from_utf8_lossy(&output.stdout).into_owned(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
            )
        })
    };
    let escrows = || {
        std::fs::read_dir(registry(&dir, &network).join("escrow"))
            .unwrap()
            .count()
    };
    let held = escrows();
    assert!(held > 0);
    let (success, out, err) = recover().await.unwrap();
    assert!(success, "{out}\n{err}");
    assert!(
        out.contains("received 25 from") && out.contains("until the wallet's backup holds it"),
        "{out}"
    );
    assert!(err.contains("backup was not updated"), "{err}");
    assert_eq!(escrows(), held, "the service still holds the payout");
    down.store(false, Ordering::Relaxed);
    let (success, out, err) = recover().await.unwrap();
    assert!(success, "{out}\n{err}");
    assert!(
        out.lines()
            .any(|line| line.starts_with("received 25 from") && line.ends_with("(@wyn)")),
        "{out}"
    );
    assert_eq!(escrows(), 0, "told, the service dropped the payout");
    let _ = std::fs::remove_dir_all(dir);
}

/// Two copies of one wallet: the first takes a tip back, and its sweep
/// lands before its refund is credited; the second then finds the escrow
/// account's key spent and records the tip spent, saying neither claimed
/// nor taken back, since it cannot tell which. Holding neither the
/// refund nor the signed sweep, the second copy is not a later state of
/// the first, however often it saves: it never replaces the backup that
/// holds the sweep. The first, once it has credited its refund, is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_saw_a_take_back_land_does_not_succeed_the_copy_owed_its_refund() {
    let Setup {
        mut nodes,
        network,
        names,
        clock,
        dir,
        ..
    } = setup("two-copies", COURIER_TTL).await;
    let storage = Durable::default();
    let mut first = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    first.set_clock(clock.boxed());
    first.mint(Value(500)).await.unwrap();
    first
        .tip("rae", Value(70), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut first).await, "rae"), 1);
    names.poll().await;
    // A second copy of the wallet, as it was saved then.
    let copy = storage.0.lock().unwrap().clone();
    let mut second = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(copy)))),
        PROVER,
    )
    .await
    .unwrap();
    second.set_clock(clock.boxed());
    let taken = first
        .take_back("rae", None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert!(!taken[0].credited);
    let owed = first.wallet().clone();
    nodes.flush_and_scan().await;
    // The second copy finds the key spent, and records the tip spent.
    let changes = second
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(
        changes.iter().any(|c| matches!(c, TipChange::Spent { .. })),
        "{changes:?}"
    );
    assert!(second.wallet().escrows()[0].sweep.is_none());
    // It cannot tell whose sweep that was: it says neither.
    assert_eq!(second.tips()[0].status, TipStatus::Spent);
    assert!(matches!(
        second.wallet().escrows()[0].state,
        EscrowState::Spent { .. }
    ));
    for _ in 0..20 {
        second.new_address().await.unwrap();
    }
    assert!(second.wallet().revision() > owed.revision());
    assert_eq!(second.balance(), Value(430));
    assert!(!owed.precedes(second.wallet()));
    // The first credits its refund, and so succeeds itself.
    let changes = first.refresh_tips(Duration::ZERO, tokio::time::sleep).await;
    assert!(
        changes
            .iter()
            .any(|c| matches!(c, TipChange::TakenBack(t) if t.credited)),
        "{changes:?}"
    );
    assert_eq!(first.balance(), Value(500));
    assert!(first.wallet().escrows()[0].sweep.is_none());
    assert!(owed.precedes(first.wallet()));
    let _ = std::fs::remove_dir_all(dir);
}

/// A handle's account moves to another wallet: the wallet it was bound to
/// before, restored from a keyfile saved before it uploaded its bundles,
/// still receives a tip paid to one of them before the move. Its own hint
/// is kept for its key, which can still read it, and the new wallet's
/// uploads do not replace it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_former_wallet_still_receives_tips_paid_before_its_handle_moved() {
    let Setup {
        mut nodes,
        network,
        browser,
        clock,
        dir,
        ..
    } = setup("former-bundles", CourierLimits::default().ttl_secs).await;
    let mut alice = wallet(&network, &clock).await;
    alice.mint(Value(1_000)).await.unwrap();
    let storage = Recorded::default();
    let mut carol = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    carol.set_clock(clock.boxed());
    browser.join(&carol, 9, "carol").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    carol.top_up_bundles("carol", "9", 2).await.unwrap();
    alice
        .tip("carol", Value(10), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    drop(carol);
    // The account signs in with another wallet, which replaces the binding
    // and uploads bundles of its own.
    let mut dave = wallet(&network, &clock).await;
    let back = browser.sign_in(9, "carol").await;
    let registration = dave
        .register_name(&code_of(&back), &id_of(&back), true)
        .await
        .unwrap();
    assert_eq!(registration.outcome, "rekeyed");
    dave.top_up_bundles("carol", "9", 2).await.unwrap();
    // The first wallet, restored from before its upload.
    let mut carol = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(before))))),
        PROVER,
    )
    .await
    .unwrap();
    carol.set_clock(clock.boxed());
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(carol.balance(), Value(0));
    // Its top-up is refused, the handle bound elsewhere, once it has taken
    // up its own uploads' addresses.
    assert!(carol.top_up_bundles("carol", "9", 2).await.is_err());
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(carol.balance(), Value(10));
    let _ = std::fs::remove_dir_all(dir);
}

/// A handle another X account signs in with, with a wallet of its own: the
/// wallet bound to the account that held it before, restored from a keyfile
/// saved before it uploaded its bundles, still receives a tip paid to one
/// of them. Its hint is kept for its key, not for the handle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_still_receives_tips_paid_before_another_account_took_its_handle() {
    let Setup {
        mut nodes,
        network,
        browser,
        clock,
        dir,
        ..
    } = setup("handle-taken", CourierLimits::default().ttl_secs).await;
    let mut alice = wallet(&network, &clock).await;
    alice.mint(Value(1_000)).await.unwrap();
    let storage = Recorded::default();
    let mut carol = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    carol.set_clock(clock.boxed());
    browser.join(&carol, 9, "carol").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    carol.top_up_bundles("carol", "9", 2).await.unwrap();
    alice
        .tip("carol", Value(10), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    drop(carol);
    // Another account signs in as the handle, with another wallet.
    let mut dave = wallet(&network, &clock).await;
    browser.join(&dave, 77, "carol").await;
    dave.top_up_bundles("carol", "77", 2).await.unwrap();
    let mut carol = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(before))))),
        PROVER,
    )
    .await
    .unwrap();
    carol.set_clock(clock.boxed());
    assert!(carol.top_up_bundles("carol", "9", 2).await.is_err());
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(carol.balance(), Value(10));
    let _ = std::fs::remove_dir_all(dir);
}

/// `glass wallet restore` recovers by the X accounts its backup saved, not
/// by the handles it holds now: a wallet whose uploads named a courier of
/// its own, its account since registered by another wallet, restored from
/// its words and latest backup where its configuration names another
/// courier, pulls the direct tip paid before from the courier its uploads
/// named, though no handle names this wallet any more and none is typed.
/// `name recover` with no handle recovers the same accounts again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_recovers_its_saved_accounts_whoever_holds_the_handle() {
    let Setup {
        mut nodes,
        network,
        browser,
        clock,
        dir,
        url,
        ..
    } = setup("restore-saved", CourierLimits::default().ttl_secs).await;
    let own = glass_node::testing::spawn_courier(Arc::new(
        CourierStore::open(dir.join("own-courier"), CourierLimits::default()).unwrap(),
    ))
    .await;
    let mut alice = wallet(&network, &clock).await;
    alice.mint(Value(1_000)).await.unwrap();
    let (mut wes, created) = WalletService::create_with_prover(
        Network {
            courier: Some(own.clone()),
            backup: network.courier.clone(),
            ..network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap();
    wes.set_clock(clock.boxed());
    let words = created.mnemonic.unwrap().to_string();
    browser.join(&wes, 7, "wes").await;
    wes.top_up_bundles("wes", "7", 2).await.unwrap();
    // The latest backup, which names account 7's addresses.
    wes.back_up().await.unwrap();
    alice
        .tip("wes", Value(10), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    drop(wes);
    // Account 7 is registered by another wallet.
    let other = wallet(&network, &clock).await;
    let back = browser.sign_in(7, "wes").await;
    other
        .register_name(&code_of(&back), "7", true)
        .await
        .unwrap();

    let keyfile = dir.join("wes.bin");
    let flags = vec![
        format!("--publisher={}", network.publisher),
        format!("--vrpc={}", network.vrpc.clone().unwrap()),
        format!(
            "--validator={}",
            hex::encode(network.validator.unwrap().to_bytes())
        ),
        format!("--validator-url={}", network.validator_url.clone().unwrap()),
        format!(
            "--publisher-key={}",
            hex::encode(network.publisher_key.unwrap().serialize())
        ),
        format!("--uniqueness-window={WINDOW}"),
        format!("--max-anchor-age={MAX_ANCHOR_AGE}"),
        format!("--courier={}", network.courier.clone().unwrap()),
        format!("--names={url}/names"),
    ];
    let run = |args: Vec<&'static str>| {
        let dir = dir.clone();
        let keyfile = keyfile.clone();
        let flags = flags.clone();
        let words = words.clone();
        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_glass"))
                .current_dir(&dir)
                .arg("wallet")
                .arg("--keyfile")
                .arg(&keyfile)
                .args(&flags)
                .args(&args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("the glass binary runs");
            writeln!(child.stdin.take().unwrap(), "{words}").unwrap();
            let output = child.wait_with_output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(output.status.success(), "{args:?}: {stdout}\n{stderr}");
            stdout
        })
    };
    // The last balance printed.
    let balance = |out: &str, amount: &str| {
        out.lines()
            .rev()
            .find(|line| line.split_whitespace().next() == Some("balance:"))
            .is_some_and(|line| line.split_whitespace().eq(["balance:", amount]))
    };
    let out = run(vec!["restore"]).await.unwrap();
    assert!(out.contains(&format!("pulled from {own}")), "{out}");
    assert!(balance(&out, "10"), "{out}");
    let out = run(vec!["name", "recover"]).await.unwrap();
    assert!(out.contains(&format!("pulled from {own}")), "{out}");
    assert!(balance(&out, "10"), "{out}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A take-back signed and cut short before it was submitted, which the
/// handle's claim then beats, finds on resuming that another sigil holds
/// the escrow account's key: the record is closed naming the sweep that
/// lost, as is the wallet's list of lost sweeps, and that is what lets this
/// copy succeed the one that still held the sweep signed. A copy that only
/// saw the key spent names none, and does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_take_back_beaten_by_a_claim_names_the_sweep_it_lost() {
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("beaten", CourierLimits::default().ttl_secs).await;
    let flaky = Flaky::new(&network);
    let storage = Durable::default();
    let mut sender = WalletService::create_with_prover(
        network.clone(),
        flaky.clone(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();
    sender
        .tip("gina", Value(70), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "gina"), 1);
    let unsigned = sender.wallet().clone();
    flaky.fail_next.store(true, Ordering::SeqCst);
    assert!(
        sender
            .take_back("gina", None, Duration::ZERO, tokio::time::sleep)
            .await
            .is_err()
    );
    let held = sender.wallet().clone();
    assert!(held.escrows()[0].sweep.is_some());
    // The handle's wallet claims the tip, and the service's sweep lands.
    let mut gina = wallet(&network, &clock).await;
    browser.join(&gina, 11, "gina").await;
    let claims = gina.claim_tips("gina", "11").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 70);
    nodes.flush_and_scan().await;
    names.poll().await;
    assert!(matches!(
        sender
            .take_back("gina", None, Duration::ZERO, tokio::time::sleep)
            .await,
        Err(Error::AlreadySwept)
    ));
    let record = &sender.wallet().escrows()[0];
    assert!(matches!(record.state, EscrowState::TakeBackLost { .. }));
    assert_eq!(sender.wallet().lost_sweeps().len(), 1);
    assert!(record.sweep.is_none());
    assert_eq!(sender.tips()[0].status, TipStatus::Spent);
    assert!(held.precedes(sender.wallet()));
    // A copy from before the take-back sees the key spent, and names no
    // sweep of its own: it does not succeed the copy holding one.
    let mut other = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(
            unsigned.to_keyfile(),
        ))))),
        PROVER,
    )
    .await
    .unwrap();
    other.set_clock(clock.boxed());
    other.refresh_tips(Duration::ZERO, tokio::time::sleep).await;
    assert!(matches!(
        other.wallet().escrows()[0].state,
        EscrowState::Spent { .. }
    ));
    assert!(other.wallet().lost_sweeps().is_empty());
    for _ in 0..20 {
        other.new_address().await.unwrap();
    }
    assert!(!held.precedes(other.wallet()));
    let _ = std::fs::remove_dir_all(dir);
}

/// A wallet restored from a keyfile saved before it signed in and claimed
/// knows neither the handle nor the address its claim named: asked by its
/// name key alone, the service lists every payout it keeps for that key,
/// naming each one's handle, and the wallet takes the address up from the
/// claim's hint, credits the payout and acknowledges it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_wallet_collects_its_payouts_by_key_alone() {
    use glass_wallet::storage::Storage;
    let Setup {
        mut nodes,
        network,
        names,
        browser,
        clock,
        dir,
        ..
    } = setup("by-key", CourierLimits::default().ttl_secs).await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(1_000)).await.unwrap();
    sender
        .tip("carol", Value(45), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "carol"), 1);
    let mut carol = wallet(&network, &clock).await;
    let before = carol.wallet().to_keyfile();
    browser.join(&carol, 9, "carol").await;
    let claims = carol.claim_tips("carol", "9").await.unwrap();
    assert_eq!(claims.attempts.len(), 1);
    assert!(claims.attempts[0].result.is_ok());
    nodes.flush_and_scan().await;
    names.poll().await;
    // Restored elsewhere from the keyfile saved before all that.
    let storage = MemoryStorage::new();
    storage.save(&before).await.unwrap();
    let mut restored = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
        PROVER,
    )
    .await
    .unwrap();
    restored.set_clock(clock.boxed());
    let payouts = restored.collect_owed("9").await.unwrap();
    assert_eq!(credited(&payouts), [45]);
    assert_eq!(payouts[0].handle, "carol");
    assert_eq!(restored.balance(), Value(45));
    // Acknowledged: nothing is owed any more, by key or under the handle.
    assert!(restored.collect_owed("9").await.unwrap().is_empty());
    assert!(carol.waiting_tips("carol", "9").await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// A sender with no courier of its own still has an expired escrowed tip
/// refunded: the take-back goes through the escrow's courier, which its
/// record names, and the refund is credited from the escrow account's own
/// handoff.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_tip_is_refunded_to_a_sender_with_no_courier() {
    let Setup {
        mut nodes,
        network,
        clock,
        dir,
        ..
    } = setup("no-courier", CourierLimits::default().ttl_secs).await;
    let mut sender = wallet(&network, &clock).await;
    sender.mint(Value(1_000)).await.unwrap();
    sender.set_courier(None).unwrap();
    sender
        .tip("dora", Value(20), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "dora"), 1);
    assert_eq!(sender.balance(), Value(980));
    clock.advance(15 * DAY);
    let issued = sender.wallet().addresses_issued();
    // Swept back at once; the refund is credited once its sweep landed.
    for landed in [false, true] {
        if landed {
            nodes.flush_and_scan().await;
        }
        let changes = sender
            .refresh_tips(Duration::ZERO, tokio::time::sleep)
            .await;
        assert!(
            matches!(&changes[..], [TipChange::TakenBack(t)] if t.expired && t.credited == landed),
            "{changes:?}"
        );
    }
    assert_eq!(sender.balance(), Value(1_000));
    assert_eq!(sender.tips()[0].status, TipStatus::Refunded);
    // One refund address, however many refreshes it took.
    assert_eq!(sender.wallet().addresses_issued(), issued + 1);
    let _ = std::fs::remove_dir_all(dir);
}
