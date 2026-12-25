//! The faucet end to end: a login at a mock OAuth provider, the claim paid
//! into a wallet through its courier, and the once-a-day limit; and the
//! welcomes the wallet app's server asks for, paid in batches; over a
//! publisher, a vRPC, a validator and a courier on local ports sharing one
//! in-memory DA. The test drives the scan loop and the faucet's background
//! step by hand.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::{Json, Router};
use oauth2::{PkceCodeChallenge, PkceCodeVerifier};
use secp256k1::SecretKey;
use serde::Deserialize;
use tokio::sync::Mutex;

use glass_core::claim::deposit::GenesisDeposit;
use glass_core::claim::sigil::PublisherKey;
use glass_core::ledger::{Ledger, LedgerConfig, share};
use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE};
use glass_core::relations::Mock;
use glass_core::resource::value::Value;
use glass_core::validator::ValidatorKey;
use glass_core::vrpc::{FullVrpc, VrpcConfig};
use glass_morps::network::NetworkProver;
use glass_node::config::{
    FaucetSection, ProviderSection, WithdrawalRules, WithdrawalsGithubSection, WithdrawalsSection,
};
use glass_node::courier::{CourierLimits, CourierStore};
use glass_node::da::memory::MemoryDa;
use glass_node::da::{NullifierDa, NullifierScanner};
use glass_node::publisher::{Publisher, PublisherConfig, server as publisher_server};
use glass_node::testing::spawn_router;
use glass_node::validator::{self as validator_server, ValidatorLedger};
use glass_wallet::request::Chain;
use glass_wallet::service::{Origin, Recipient};
use glass_wallet::storage::MemoryStorage;
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{Network, WalletService};

use glass_cli::faucet::{Faucet, MAX_WELCOMES, Redeemed, Unwelcome, WelcomeStatus};
use glass_wallet::faucet_tokens::{self, DayKey, DayToken};

const WINDOW: u32 = MAX_ANCHOR_AGE;
/// The prover of every network here: Mock, as `Consensus::new` names.
const PROVER: NetworkProver = NetworkProver::Mock(Mock {
    uniqueness_window: WINDOW,
});
/// The most sigils the test publisher puts in a bundle, one bundle a block.
const BUNDLE: usize = 4;
const AMOUNT: u64 = 100;
/// The day the first token's key is listed under.
const FIRST: u32 = 0;

fn today() -> u32 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    (now.as_secs() / 86_400) as u32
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

/// A campaign that began yesterday and runs fourteen days.
fn campaign(section: FaucetSection) -> FaucetSection {
    FaucetSection {
        campaign_start: Some(date(today() - 1)),
        ..section
    }
}

struct Nodes {
    da: MemoryDa,
    publisher: Arc<Mutex<Publisher<MemoryDa>>>,
    vrpc: Arc<Mutex<FullVrpc>>,
    network: Network,
    courier_dir: PathBuf,
    courier: Arc<CourierStore>,
    scanned: u32,
}

/// The network's keys, with no service to reach: what a faucet's wallet is
/// made under before the network starts.
fn offline_network() -> Network {
    Network {
        publisher: "http://127.0.0.1:1".into(),
        vrpc: None,
        archive: None,
        backup: None,
        courier: None,
        chain: Chain::Local,
        validator: Some(validator_key().service_key()),
        publisher_key: Some(publisher_key().public().0),
        validator_url: None,
        consensus: Consensus::new(MAX_ANCHOR_AGE, WINDOW),
        marker: String::new(),
        unbound_for_testing: true,
        explorer: None,
        withdraw: None,
        names: None,
    }
}

fn validator_key() -> ValidatorKey {
    glass_core::testing::validator_key(5)
}

fn publisher_key() -> PublisherKey {
    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap())
}

/// Nodes whose genesis deposit pays `total` to the faucet whose wallet is
/// made in `data_dir` first, as a deployment does it: the faucet's address,
/// then the network.
async fn funded(
    dir: &std::path::Path,
    data_dir: &std::path::Path,
    total: u64,
) -> (Nodes, GenesisDeposit) {
    let section = FaucetSection {
        data_dir: Some(data_dir.to_owned()),
        ..Default::default()
    };
    let recipient = glass_cli::faucet::address(offline_network(), PROVER, &section)
        .await
        .unwrap();
    let deposit = GenesisDeposit {
        recipient,
        amount: Value(total),
    };
    (Nodes::spawn(dir, Some(deposit)).await, deposit)
}

impl Nodes {
    async fn spawn(dir: &std::path::Path, genesis_deposit: Option<GenesisDeposit>) -> Self {
        let da = MemoryDa::default();
        let validator = validator_key();
        let deposited = |config: LedgerConfig| LedgerConfig {
            genesis_deposit,
            scan_start_height: Some(0),
            ..config
        };
        let vrpc_config = VrpcConfig {
            uniqueness_window: WINDOW,
            max_anchor_age: MAX_ANCHOR_AGE,
            retention: 2 * WINDOW,
        };
        let vrpc = Arc::new(Mutex::new(FullVrpc::with_ledger(
            vrpc_config,
            share(Ledger::new(deposited(FullVrpc::ledger_config(vrpc_config)))),
        )));
        let ledger = ValidatorLedger::Full(vrpc.lock().await.ledger().clone());
        let pinned = validator.service_key();
        let validator_url = spawn_router(validator_server::router(validator, ledger)).await;
        let publisher_key = publisher_key();
        let publisher_config = PublisherConfig {
            max_bundle_size: BUNDLE,
            max_queue: 10_000,
            uniqueness_window: WINDOW,
            max_anchor_age: MAX_ANCHOR_AGE,
        };
        let publisher = Arc::new(Mutex::new(Publisher::with_ledger(
            da.clone(),
            publisher_config,
            publisher_key.clone(),
            share(Ledger::new(deposited(
                Publisher::<MemoryDa>::validator_config(publisher_config),
            ))),
        )));
        let courier_dir = dir.join("courier");
        let courier =
            Arc::new(CourierStore::open(courier_dir.clone(), CourierLimits::default()).unwrap());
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
            courier: Some(glass_node::testing::spawn_courier(courier.clone()).await),
            chain: Chain::Local,
            validator: Some(pinned),
            publisher_key: Some(publisher_key.public().0),
            validator_url: Some(validator_url),
            consensus: Consensus::new(MAX_ANCHOR_AGE, WINDOW),
            marker: String::new(),
            unbound_for_testing: true,
            explorer: None,
            withdraw: None,
            names: None,
        };
        let mut nodes = Self {
            da,
            publisher,
            vrpc,
            network,
            courier_dir,
            courier,
            scanned: 0,
        };
        // Block 1, which carries the genesis deposit, leads the first DA
        // block scanned: the nodes scan one before any faucet starts.
        nodes.da.mine(Vec::new());
        nodes.flush_and_scan().await;
        nodes
    }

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

/// The first of the mock provider's accounts too new for the faucet.
const YOUNG: u64 = 9_000;
/// The mock provider's account whose user info it refuses, with an error
/// body.
const FORBIDDEN: u64 = 8_999;

/// The mock provider's account whose user info it refuses (403).
const REFUSED: u64 = 7_403;

/// A mock OAuth provider: `/authorize` signs in whoever `user` names at
/// once, `/token` checks the PKCE verifier against the challenge, and
/// `/user` answers GitHub's way, refusing [`REFUSED`]'s. `/graphql` counts
/// contributions GitHub's way, from `contributions`, and merged pull
/// requests, from `merged`. Under `/x` the same, but `/x/user` answers X's
/// way ([`x_user`]).
#[derive(Clone, Default)]
struct Provider {
    /// Code → (user, PKCE challenge).
    codes: Arc<StdMutex<HashMap<String, (String, String)>>>,
    /// User → how `/graphql` answers for them; a user not here has made
    /// no contribution.
    contributions: Arc<StdMutex<HashMap<u64, Contributions>>>,
    /// User → how many of their pull requests were merged elsewhere.
    merged: Arc<StdMutex<HashMap<u64, u64>>>,
    /// Every query `/graphql` was asked, with the user whose token asked.
    queries: Arc<StdMutex<Vec<(u64, String)>>>,
}

/// How the mock's `/graphql` answers for one user.
#[derive(Clone, Copy, Debug)]
enum Contributions {
    /// These counts, all in the last span asked for, and so also in the
    /// year before the cutoff; zeros in the others.
    Counts {
        repositories: u64,
        issues: u64,
        pull_requests: u64,
        reviews: u64,
        commits: u64,
    },
    /// This many issues, all in the first span asked for: none in the year
    /// before the cutoff.
    Dormant(u64),
    /// A body with GraphQL `errors`.
    Errors,
    /// A refusal: 502 with an error body.
    Refused,
}

impl Contributions {
    const NONE: Contributions = Contributions::Counts {
        repositories: 0,
        issues: 0,
        pull_requests: 0,
        reviews: 0,
        commits: 0,
    };
}

/// The `(from, to)` of each `contributionsCollection` in `query`, in order:
/// the spans since the account was made, then the year before the cutoff.
fn spans_asked(query: &str) -> Vec<(String, String)> {
    query
        .split("contributionsCollection(from: \"")
        .skip(1)
        .map(|rest| {
            let (from, rest) = rest.split_once("\", to: \"").unwrap();
            let (to, _) = rest.split_once('"').unwrap();
            (from.to_owned(), to.to_owned())
        })
        .collect()
}

#[derive(Deserialize)]
struct Authorize {
    redirect_uri: String,
    state: String,
    code_challenge: String,
    code_challenge_method: String,
    prompt: Option<String>,
    user: String,
}

#[derive(Deserialize)]
struct TokenForm {
    code: String,
    code_verifier: String,
    /// GitHub's way; X's credentials are in a Basic header.
    client_secret: Option<String>,
}

/// The user info of the mock's X account `user`: one no profile rule of the
/// withdrawal sign-in hits, made 200 days before the next account, but with
/// an empty profile from [`BLANK`] on, and made after today from [`YOUNG`]
/// on.
fn x_user(user: u64) -> serde_json::Value {
    let created = match user {
        YOUNG.. => "2999-01-01".into(),
        _ => date(14_000 + 200 * (user % 10) as u32),
    };
    serde_json::json!({ "data": {
        "id": user.to_string(),
        "created_at": format!("{created}T00:00:00.000Z"),
        "username": format!("Some_One{user}"),
        "description": if user >= BLANK { "" } else { "a bio" },
        "profile_image_url": "https://pbs.example/profile_images/1/x_normal.jpg",
        "public_metrics": {
            "followers_count": 200, "following_count": 100, "tweet_count": 500,
            "listed_count": 1, "like_count": 100,
        },
    } })
}

/// The first of the mock's X accounts with an empty bio.
const BLANK: u64 = 5_000;

fn provider_router(provider: Provider) -> Router {
    Router::new()
        .route(
            "/x/authorize",
            get(|State(p): State<Provider>, Query(q): Query<Authorize>| async move {
                assert_eq!((&*q.code_challenge_method, q.prompt), ("S256", None));
                let code = format!("code-{}", q.state);
                p.codes
                    .lock()
                    .unwrap()
                    .insert(code.clone(), (q.user, q.code_challenge));
                Redirect::to(&format!("{}?code={code}&state={}", q.redirect_uri, q.state))
            }),
        )
        .route(
            "/x/user",
            get(|headers: HeaderMap| async move {
                let auth = headers[header::AUTHORIZATION].to_str().unwrap();
                let user = auth.strip_prefix("Bearer token-").unwrap();
                Json(x_user(user.parse().unwrap()))
            }),
        )
        .route(
            "/authorize",
            get(|State(p): State<Provider>, Query(q): Query<Authorize>| async move {
                assert_eq!(q.code_challenge_method, "S256");
                // The stand-in is GitHub's: its account picker is asked for.
                assert_eq!(q.prompt.as_deref(), Some("select_account"));
                let code = format!("code-{}", q.state);
                p.codes
                    .lock()
                    .unwrap()
                    .insert(code.clone(), (q.user, q.code_challenge));
                Redirect::to(&format!("{}?code={code}&state={}", q.redirect_uri, q.state))
            }),
        )
        .route(
            "/token",
            post(|State(p): State<Provider>, Form(f): Form<TokenForm>| async move {
                let Some((user, challenge)) = p.codes.lock().unwrap().remove(&f.code) else {
                    return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "invalid_grant"}))).into_response();
                };
                let verifier = PkceCodeVerifier::new(f.code_verifier);
                if f.client_secret.is_some_and(|secret| secret != "shh")
                    || PkceCodeChallenge::from_code_verifier_sha256(&verifier).as_str() != challenge
                {
                    return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "invalid_grant"}))).into_response();
                }
                Json(serde_json::json!({"access_token": format!("token-{user}"), "token_type": "bearer"}))
                    .into_response()
            }),
        )
        .route(
            "/user",
            get(|headers: HeaderMap| async move {
                let auth = headers[header::AUTHORIZATION].to_str().unwrap();
                let user = auth.strip_prefix("Bearer token-").unwrap();
                let user = user.parse::<u64>().unwrap();
                if user == REFUSED || user == FORBIDDEN {
                    let body = serde_json::json!({"title": "Forbidden", "detail": "line one\nline two"});
                    return (StatusCode::FORBIDDEN, Json(body)).into_response();
                }
                // Accounts from YOUNG on were made after today; the rest
                // long ago.
                let created = if user >= YOUNG { "2999-01-01T00:00:00Z" } else { "2020-01-01T00:00:00Z" };
                Json(serde_json::json!({"id": user, "created_at": created, "login": "someone"})).into_response()
            }),
        )
        .route(
            "/graphql",
            post(|State(p): State<Provider>, headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
                let auth = headers[header::AUTHORIZATION].to_str().unwrap();
                let user = auth.strip_prefix("Bearer token-").unwrap().parse::<u64>().unwrap();
                let query = body["query"].as_str().unwrap().to_owned();
                if query.contains("search(") {
                    assert_eq!(
                        body["variables"]["q"],
                        "is:pr is:merged is:public author:someone -user:someone"
                    );
                    let merged = p.merged.lock().unwrap().get(&user).copied().unwrap_or(0);
                    return Json(serde_json::json!({"data": {"search": {"issueCount": merged}}})).into_response();
                }
                let spans = spans_asked(&query).len() - 1;
                p.queries.lock().unwrap().push((user, query));
                let answer = p.contributions.lock().unwrap().get(&user).copied();
                let mut dormant = 0;
                let (repositories, issues, pull_requests, reviews, commits) = match answer.unwrap_or(Contributions::NONE) {
                    Contributions::Counts { repositories, issues, pull_requests, reviews, commits } => {
                        (repositories, issues, pull_requests, reviews, commits)
                    }
                    Contributions::Dormant(issues) => {
                        dormant = issues;
                        (0, 0, 0, 0, 0)
                    }
                    Contributions::Errors => {
                        let errors = serde_json::json!({"errors": [{"message": "Something went wrong\nwhile executing your query."}]});
                        return Json(errors).into_response();
                    }
                    Contributions::Refused => {
                        return (StatusCode::BAD_GATEWAY, "upstream\nunavailable").into_response();
                    }
                };
                let counts = |made: u64, dormant: u64| serde_json::json!({
                    "totalRepositoryContributions": repositories * made,
                    "totalIssueContributions": issues * made + dormant,
                    "totalPullRequestContributions": pull_requests * made,
                    "totalPullRequestReviewContributions": reviews * made,
                    "totalCommitContributions": commits * made,
                });
                let mut viewer = serde_json::Map::new();
                for i in 0..spans {
                    let first = if i == 0 { dormant } else { 0 };
                    viewer.insert(format!("c{i}"), counts(u64::from(i + 1 == spans), first));
                }
                viewer.insert("recent".into(), counts(1, 0));
                Json(serde_json::json!({"data": {"viewer": viewer}})).into_response()
            }),
        )
        .with_state(provider)
}

/// The browser: follows the login through the provider by hand, carrying
/// the faucet's cookie.
#[derive(Clone)]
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
    async fn status(&self) -> serde_json::Value {
        self.http
            .get(format!("{}/status", self.faucet))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    /// The faucet's name as an issuer, the day, and the keys a sign-in
    /// today asks for: the first token's and those of the days after.
    async fn keys(&self) -> (String, u32, Vec<DayKey>) {
        let (issuer, today, published) = self.published().await;
        let mine = published
            .into_iter()
            .filter(|key| key.day == FIRST || key.day > today)
            .collect();
        (issuer, today, mine)
    }

    /// As [`Self::keys`], with every day key the faucet publishes.
    async fn published(&self) -> (String, u32, Vec<DayKey>) {
        let status = self.status().await;
        (
            status["issuer"].as_str().unwrap().to_owned(),
            status["today"].as_u64().unwrap() as u32,
            serde_json::from_value(status["token_keys"].clone()).unwrap(),
        )
    }

    /// The token requests `wallet` makes of this faucet for a GitHub
    /// login, in hex.
    async fn requests(&self, wallet: &WalletService<NetworkProver>) -> String {
        self.requests_for(wallet, "github").await
    }

    async fn requests_for(&self, wallet: &WalletService<NetworkProver>, slot: &str) -> String {
        let (issuer, _, days) = self.keys().await;
        let key = wallet.wallet().faucet_token_key();
        hex::encode(faucet_tokens::requests(&key, &issuer, slot, &days).unwrap())
    }

    /// Start a login for the token requests `tokens` as `user`, from the
    /// app on the faucet's own site; the faucet's cookie and the callback
    /// the provider sends the browser to.
    async fn sign_in(&self, tokens: &str, user: u64) -> (String, String) {
        self.sign_in_with("github", tokens, user).await
    }

    /// As [`Self::sign_in`], with the login `provider`.
    async fn sign_in_with(&self, provider: &str, tokens: &str, user: u64) -> (String, String) {
        let response = self
            .http
            .get(format!("{}/login/{provider}", self.faucet))
            .query(&[
                ("tokens", tokens),
                ("first", &self.keys().await.1.to_string()),
            ])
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
            .get(format!("{authorize}&user={user}"))
            .send()
            .await
            .unwrap();
        (cookie, location(&response))
    }

    /// Where the faucet sends the browser back to, from `callback`.
    async fn finish(&self, callback: &str, cookie: &str) -> String {
        let response = self
            .http
            .get(callback)
            .header(header::COOKIE, cookie)
            .send()
            .await
            .unwrap();
        location(&response)
    }

    /// Sign in as `user` for `wallet`'s token requests: where the faucet
    /// sends the browser back to.
    async fn join(&self, wallet: &WalletService<NetworkProver>, user: u64) -> String {
        let (cookie, callback) = self.sign_in(&self.requests(wallet).await, user).await;
        self.finish(&callback, &cookie).await
    }

    /// `wallet`'s tokens, if its requests are on record, and today.
    async fn tokens(&self, wallet: &WalletService<NetworkProver>) -> Option<(Vec<DayToken>, u32)> {
        self.tokens_for(wallet, "github").await
    }

    async fn tokens_for(
        &self,
        wallet: &WalletService<NetworkProver>,
        slot: &str,
    ) -> Option<(Vec<DayToken>, u32)> {
        let (issuer, today, days) = self.keys().await;
        let (_, _, published) = self.published().await;
        let key = wallet.wallet().faucet_token_key();
        // As a wallet asks: with a request for every key published.
        let all = hex::encode(faucet_tokens::requests(&key, &issuer, slot, &published).unwrap());
        let response = self
            .http
            .post(format!("{}/tokens", self.faucet))
            .json(&serde_json::json!({ "tokens": all }))
            .send()
            .await
            .unwrap();
        if response.status() == StatusCode::NOT_FOUND {
            return None;
        }
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["start"], today);
        let responses = hex::decode(body["tokens"].as_str().unwrap()).unwrap();
        let tokens = faucet_tokens::tokens(&key, &issuer, slot, &days, &responses).unwrap();
        Some((tokens, today))
    }

    /// `wallet`'s token for `day`.
    async fn token(&self, wallet: &WalletService<NetworkProver>, day: u32) -> String {
        let (tokens, _) = self.tokens(wallet).await.unwrap();
        tokens.into_iter().find(|t| t.day == day).unwrap().token
    }

    /// Spend `token` on a claim paying `request`: the status and outcome.
    async fn redeem(&self, token: &str, request: &str) -> (StatusCode, String) {
        let response = self
            .http
            .post(format!("{}/redeem", self.faucet))
            .json(&serde_json::json!({ "token": token, "request": request }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: serde_json::Value = response.json().await.unwrap();
        (status, body["outcome"].as_str().unwrap().to_owned())
    }

    /// The whole of a first claim: sign in as `user`, fetch `wallet`'s
    /// tokens and spend the first on `request`.
    async fn claim(
        &self,
        wallet: &WalletService<NetworkProver>,
        request: &str,
        user: u64,
    ) -> String {
        let back = self.join(wallet, user).await;
        assert_eq!(back, "https://app.test/?faucet=issued&provider=github");
        self.redeem(&self.token(wallet, FIRST).await, request)
            .await
            .1
    }
}

/// How many tokens the faucet in `dir` has written out as spent.
fn spent(dir: &std::path::Path) -> usize {
    match std::fs::read(dir.join("faucet/wallet/spent.json")) {
        Ok(bytes) => {
            let spent: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            spent["nonces"].as_array().unwrap().len() + spent["first"].as_array().unwrap().len()
        }
        Err(_) => 0,
    }
}

async fn wallet(network: &Network) -> WalletService<NetworkProver> {
    WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap()
    .0
}

/// The keys of the mailboxes `request` issued, by address: what lets a layer
/// over the courier read the handoffs posted to them, which are sealed.
static MAILBOX_KEYS: std::sync::OnceLock<
    StdMutex<HashMap<[u8; 32], glass_core::resource::id::PrivateKey>>,
> = std::sync::OnceLock::new();

/// A new payment request of `wallet`, whose mailbox `posted_proof` can read.
async fn request(wallet: &mut WalletService<NetworkProver>) -> String {
    let request = wallet.new_request(None, None).await.unwrap();
    let account = wallet.wallet();
    let index = account.addresses_issued() - 1;
    MAILBOX_KEYS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(account.address_at(index).0, account.mailbox_key(index));
    request.encode().unwrap()
}

/// The coin proof a courier post carries, if it is a handoff to a mailbox
/// `request` issued: the opening, then the sealed message.
fn posted_proof(body: &[u8]) -> Option<Box<glass_core::relations::coin::SentCoin<NetworkProver>>> {
    use glass_core::claim::coin::CoinHandoff;
    use glass_wallet::message::{CourierMessage, open_message_for};
    let (opening, envelope) = body.split_first_chunk::<64>()?;
    let opening = glass_core::resource::id::MailboxOpening::from_bytes(opening).ok()?;
    let key = *MAILBOX_KEYS
        .get()?
        .lock()
        .unwrap()
        .get(&opening.address().0)?;
    match open_message_for::<NetworkProver>(Chain::Local.hrp(), &opening, &key, None, envelope)? {
        CourierMessage::Handoff {
            handoff: CoinHandoff::Coin(proof),
        } => Some(proof),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_gets_thirty_days_of_tokens_and_claims_once_a_day_until_the_faucet_runs_dry() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), AMOUNT * 5 / 2).await;
    let provider = spawn_router(provider_router(Provider::default())).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // The HTTP host can move without changing the seed-derived requests or
    // challenge of a campaign already enrolled under this issuer name.
    let original_issuer = "https://original.example/faucet";
    let section = campaign(FaucetSection {
        url: Some(url.clone()),
        issuer: Some(original_issuer.into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        // Two claims and a half.
        created_before: Some("2025-01-01".into()),
        enrolment_cap: Some(3),
        github: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{provider}/authorize")),
            token_url: Some(format!("{provider}/token")),
            userinfo_url: Some(format!("{provider}/user")),
            ..Default::default()
        },
        ..Default::default()
    });
    let faucet = Arc::new(
        Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
            .await
            .unwrap(),
    );
    let router = glass_cli::faucet::router(faucet.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let browser = Browser {
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        faucet: url.clone(),
    };
    let status = browser.status().await;
    let (issuer, today, days) = browser.keys().await;
    assert_eq!(issuer, original_issuer);
    let (_, _, published) = browser.published().await;
    // The campaign began yesterday: the first token's key and one for each
    // of the thirteen days after its first. A sign-in today asks for the
    // first token and the twelve days after today.
    assert_eq!(published.len(), 14);
    assert_eq!(
        (published[0].day, published[1].day, published[13].day),
        (FIRST, today, today + 12)
    );
    assert_eq!(days.len(), 13);
    assert_eq!(
        (days[0].day, days[1].day, days[12].day),
        (FIRST, today + 1, today + 12)
    );
    let unread = serde_json::json!({"prior_contributions": {"0": 0, "1": 0, "2-4": 0, "5-9": 0, "10-19": 0, "20-29": 0, "30-49": 0, "50-99": 0, "100+": 0}, "recent_contributions": {"0": 0, "1": 0, "2-4": 0, "5-9": 0, "10-19": 0, "20-49": 0, "50+": 0}});
    assert_eq!(
        status,
        serde_json::json!({"amount": AMOUNT, "balance": AMOUNT * 5 / 2, "providers": ["github"], "issuer": issuer, "today": today, "campaign": {"start": today - 1, "days": 14}, "first_amount": AMOUNT, "daily_claims": true, "token_keys": published, "places": 3, "created_before": "2025-01-01", "welcome_amount": null, "welcome_available": false, "welcomed": 0, "enrolled": 0, "request": status["request"], "sign_ins": {"since": status["sign_ins"]["since"], "providers": {"github": {"verified": 0, "failed": 0, "denied": 0, "inactive": 0, "young": 0, "last_verified": null, "activity": {"passed": unread, "inactive": unread}}}}})
    );

    // A login started from another site, or typed in, is refused: it could
    // spend the user's month on requests they never made.
    let mut alice = wallet(&nodes.network).await;
    let to = request(&mut alice).await;
    for site in ["cross-site", "none"] {
        let response = browser
            .http
            .get(format!("{url}/login/github"))
            .query(&[
                ("tokens", browser.requests(&alice).await),
                ("first", today.to_string()),
            ])
            .header("sec-fetch-site", site)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    // Nothing is on record before a login.
    assert!(browser.tokens(&alice).await.is_none());

    // An account made after the cutoff is turned away, with nothing put on
    // record for it.
    assert_eq!(
        browser.join(&alice, YOUNG).await,
        "https://app.test/?faucet=young&before=2025-01-01"
    );
    assert!(browser.tokens(&alice).await.is_none());
    // `/status` counts it as young, and as verified: the provider worked.
    let github = &browser.status().await["sign_ins"]["providers"]["github"];
    assert_eq!(
        (&github["young"], &github["verified"]),
        (&1.into(), &1.into())
    );
    // A provider that refuses the user info fails the sign-in (its status
    // and error body go to the log), with nothing put on record.
    assert_eq!(
        browser.join(&alice, FORBIDDEN).await,
        "https://app.test/?faucet=failed"
    );
    assert!(browser.tokens(&alice).await.is_none());

    // Alice signs in and claims with her first token, and the coins arrive
    // through her courier once the payout lands. The login pays nothing by
    // itself and never sees her payment request.
    assert_eq!(browser.claim(&alice, &to, 1).await, "paid");
    let alices = browser.token(&alice, FIRST).await;
    assert_eq!(
        browser.redeem(&alices, &to).await,
        (StatusCode::CONFLICT, "spent".into())
    );
    // A later day's token is not today's, and is not used up by the try.
    if let Some(other) = days.iter().find(|key| key.day != FIRST) {
        let token = browser.token(&alice, other.day).await;
        assert_eq!(
            browser.redeem(&token, &to).await,
            (StatusCode::BAD_REQUEST, "token".into())
        );
    }
    assert_eq!(spent(&dir), 1);
    // Another login's claim waits for that payout to land, and its token
    // is not recorded as spent until it is paid. Its browser gives up
    // meanwhile, which does not cancel the claim: it is paid and recorded
    // all the same.
    let mut bob = wallet(&nodes.network).await;
    let to = request(&mut bob).await;
    assert_eq!(
        browser.join(&bob, 2).await,
        "https://app.test/?faucet=issued&provider=github"
    );
    let bobs = browser.token(&bob, FIRST).await;
    let waiting = tokio::spawn({
        let (browser, to, bobs) = (browser.clone(), to.clone(), bobs.clone());
        async move { browser.redeem(&bobs, &to).await }
    });
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(!waiting.is_finished());
    // While it is being paid it cannot be spent a second time, and the
    // faucet says the first claim is still under way, not that it paid.
    assert_eq!(
        browser.redeem(&bobs, &to).await,
        (StatusCode::CONFLICT, "pending".into())
    );
    waiting.abort();
    assert_eq!(spent(&dir), 1);
    nodes.flush_and_scan().await;
    faucet.settle().await;
    let received = alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(received.received.len(), 1);
    assert_eq!(alice.balance(), Value(AMOUNT));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while spent(&dir) != 2 {
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    nodes.flush_and_scan().await;
    faucet.settle().await;
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.balance(), Value(AMOUNT));
    assert_eq!(browser.status().await["balance"], AMOUNT / 2);

    // The same login again, for another wallet: refused for the campaign.
    let carol = wallet(&nodes.network).await;
    assert_eq!(
        browser.join(&carol, 1).await,
        "https://app.test/?faucet=claimed"
    );
    assert!(browser.tokens(&carol).await.is_none());
    // For the same wallet it is let through, to the same tokens: the first
    // stays spent.
    assert_eq!(
        browser.join(&alice, 1).await,
        "https://app.test/?faucet=issued&provider=github"
    );
    assert_eq!(browser.token(&alice, FIRST).await, alices);
    // A wallet restored elsewhere does not know when it signed in: it asks
    // with a request for every published key, and is answered with the
    // tokens of its sign-in.
    let all = hex::encode(
        faucet_tokens::requests(
            &alice.wallet().faucet_token_key(),
            &issuer,
            "github",
            &published,
        )
        .unwrap(),
    );
    let response = browser
        .http
        .post(format!("{url}/tokens"))
        .json(&serde_json::json!({ "tokens": all }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let restored: serde_json::Value = response.json().await.unwrap();
    assert_eq!(restored["start"], today);
    assert_eq!(restored["tokens"].as_str().unwrap().len(), 13 * 145 * 2);
    assert_eq!(
        browser.redeem(&alices, &to).await,
        (StatusCode::CONFLICT, "spent".into())
    );
    // The record names no account, and no wallet either.
    let issued = std::fs::read_to_string(dir.join("faucet/wallet/issued.json")).unwrap();
    let record: serde_json::Value = serde_json::from_str(&issued).unwrap();
    assert_eq!(record["accounts"].as_object().unwrap().len(), 2, "{issued}");
    assert!(
        !issued.contains("someone") && !issued.contains("github"),
        "{issued}"
    );

    // A login finished in another browser than the one that started it,
    // with another login's cookie or none, is refused.
    let asked = browser.requests(&carol).await;
    let (_, callback) = browser.sign_in(&asked, 3).await;
    let (cookie, other) = browser.sign_in(&asked, 3).await;
    for cookie in [cookie.as_str(), ""] {
        assert_eq!(
            browser.finish(&callback, cookie).await,
            "https://app.test/?faucet=expired"
        );
    }
    assert_eq!(
        browser.finish(&other, &cookie).await,
        "https://app.test/?faucet=issued&provider=github"
    );
    // A login is finished once.
    assert_eq!(
        browser.finish(&other, &cookie).await,
        "https://app.test/?faucet=expired"
    );
    // The provider turned the user away.
    let (cookie, callback) = browser.sign_in(&asked, 4).await;
    let state = callback.split("state=").nth(1).unwrap();
    assert_eq!(
        browser
            .finish(
                &format!("{url}/callback/github?error=access_denied&state={state}"),
                &cookie
            )
            .await,
        "https://app.test/?faucet=denied"
    );
    // Token requests that are not those of a sign-in today start no login.
    for (tokens, first) in [
        (&asked[..asked.len() - 104], today),
        ("", today),
        ("zz", today),
        (&asked[..], today + 1),
        (&asked[..], today - 2),
    ] {
        let response = browser
            .http
            .get(format!("{url}/login/github"))
            .query(&[("tokens", tokens), ("first", &first.to_string())])
            .send()
            .await
            .unwrap();
        assert_eq!(location(&response), "https://app.test/?faucet=request");
    }

    // A request naming another courier, or another amount, is not paid,
    // and the token is not used up.
    // Carol took the third and last place: no one else can enrol, and the
    // faucet says so.
    let status = browser.status().await;
    assert_eq!(
        (&status["places"], &status["enrolled"]),
        (&0.into(), &3.into())
    );
    let dave = wallet(&nodes.network).await;
    assert_eq!(
        browser.join(&dave, 5).await,
        "https://app.test/?faucet=full"
    );
    let carols = browser.token(&carol, FIRST).await;
    let mut elsewhere = bob.new_request(None, None).await.unwrap();
    elsewhere.courier = Some("http://127.0.0.1:1".into());
    let other_amount = bob.new_request(Some(Value(1)), None).await.unwrap();
    let foreign_network = Network {
        vrpc: None,
        archive: None,
        validator_url: None,
        marker: "5c06".into(),
        unbound_for_testing: false,
        ..nodes.network.clone()
    };
    let mut foreign = wallet(&foreign_network).await;
    foreign.set_courier(nodes.network.courier.clone()).unwrap();
    let other_deployment = foreign.new_request(None, None).await.unwrap();
    assert_eq!(other_deployment.chain, nodes.network.chain);
    assert_ne!(other_deployment.network, nodes.network.id());
    for request in [elsewhere, other_amount, other_deployment] {
        assert_eq!(
            browser.redeem(&carols, &request.encode().unwrap()).await,
            (StatusCode::BAD_REQUEST, "request".into())
        );
    }
    // Half a claim left: the faucet says it is empty, and the token is
    // still good for when it is not.
    for _ in 0..2 {
        assert_eq!(
            browser.redeem(&carols, &to).await,
            (StatusCode::SERVICE_UNAVAILABLE, "empty".into())
        );
    }
    assert_eq!(spent(&dir), 2);

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A first token pays `first_amount`, a day's token `amount`, and a sign-in
/// is taken only while there is a place for it today.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_token_pays_more_and_places_open_by_the_day() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-first-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 10_000).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let section = campaign(FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        amount: Some(230),
        first_amount: Some(800),
        // One place on the first day and one more each day: two by today,
        // the campaign's second.
        enrolment_cap: Some(10),
        enrolments_first_day: Some(1),
        enrolments_per_day: Some(1),
        github: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{provider}/authorize")),
            token_url: Some(format!("{provider}/token")),
            userinfo_url: Some(format!("{provider}/user")),
            ..Default::default()
        },
        ..Default::default()
    });
    let faucet = Arc::new(
        Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
            .await
            .unwrap(),
    );
    let router = glass_cli::faucet::router(faucet.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let browser = Browser {
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        faucet: url.clone(),
    };
    let status = browser.status().await;
    assert_eq!(
        (status["amount"].as_u64(), status["first_amount"].as_u64()),
        (Some(230), Some(800))
    );
    assert_eq!(status["places"], 2);

    let mut alice = wallet(&nodes.network).await;
    let to = request(&mut alice).await;
    assert_eq!(browser.claim(&alice, &to, 1).await, "paid");
    nodes.flush_and_scan().await;
    faucet.settle().await;
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(800));
    // A request for a day's amount is not what a first token pays.
    let bob = wallet(&nodes.network).await;
    assert_eq!(
        browser.join(&bob, 2).await,
        "https://app.test/?faucet=issued&provider=github"
    );
    let mut payee = wallet(&nodes.network).await;
    let daily = payee.new_request(Some(Value(230)), None).await.unwrap();
    assert_eq!(
        browser
            .redeem(&browser.token(&bob, FIRST).await, &daily.encode().unwrap())
            .await,
        (StatusCode::BAD_REQUEST, "request".into())
    );
    // Today's two places are taken: a third account waits for tomorrow.
    assert_eq!(browser.status().await["places"], 0);
    let carol = wallet(&nodes.network).await;
    assert_eq!(
        browser.join(&carol, 3).await,
        "https://app.test/?faucet=later"
    );
    assert!(browser.tokens(&carol).await.is_none());

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// With daily claims off, a first token is still paid and day tokens are
/// still issued, but a day's token is refused as `paused` and kept unspent:
/// once daily claims are back on, after a restart, it is paid.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daily_claims_off_pays_first_tokens_and_keeps_day_tokens_for_later() {
    let utc_hour = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        % 86_400
        / 3_600;
    // The sign-in is made on a campaign day that starts at 23:00 UTC, so
    // that it is still yesterday's and today's token is among its own; at
    // 23:00 UTC that day has begun too, and there is no such sign-in.
    if utc_hour == 23 {
        eprintln!("skipped: no sign-in on yesterday's campaign day at 23:00 UTC");
        return;
    }
    let dir = std::env::temp_dir().join(format!("glass-faucet-paused-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 10_000).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    let section = |url: &str, hour: u8, daily_claims: bool| {
        campaign(FaucetSection {
            url: Some(url.into()),
            // Each start serves on a port of its own: the tokens' issuer
            // stays.
            issuer: Some("https://faucet.test/".into()),
            app: Some("https://app.test/".into()),
            data_dir: Some(dir.join("faucet")),
            amount: Some(230),
            first_amount: Some(800),
            campaign_start_hour_utc: Some(hour),
            daily_claims: Some(daily_claims),
            github: ProviderSection {
                client_id: Some("faucet".into()),
                client_secret: Some("shh".into()),
                auth_url: Some(format!("{provider}/authorize")),
                token_url: Some(format!("{provider}/token")),
                userinfo_url: Some(format!("{provider}/user")),
                ..Default::default()
            },
            ..Default::default()
        })
    };
    let network = nodes.network.clone();
    let serve = |hour: u8, daily_claims: bool| {
        let (network, section) = (network.clone(), &section);
        async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let faucet = Arc::new(
                Faucet::open(
                    network,
                    PROVER,
                    &section(&url, hour, daily_claims),
                    Some(deposit),
                )
                .await
                .unwrap(),
            );
            let router = glass_cli::faucet::router(faucet.clone());
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let browser = Browser {
                http: reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .unwrap(),
                faucet: url,
            };
            (faucet, browser, server)
        }
    };
    // Stopped, and its files unlocked, as in a restart.
    async fn stop(faucet: Arc<Faucet>, browser: Browser, server: tokio::task::JoinHandle<()>) {
        server.abort();
        let _ = server.await;
        drop(browser);
        let stopped = async {
            while Arc::strong_count(&faucet) > 1 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), stopped)
            .await
            .expect("the faucet is stopped");
    }

    // Alice signs in on the campaign's first day, yesterday's, and is
    // issued her first token and one for each day after, today's among
    // them. Turning daily claims off issues the same.
    let (faucet, browser, server) = serve(23, false).await;
    let status = browser.status().await;
    assert_eq!(status["today"], today() - 1);
    assert_eq!(status["daily_claims"], false);
    let mut alice = wallet(&nodes.network).await;
    let to = request(&mut alice).await;
    assert_eq!(
        browser.join(&alice, 1).await,
        "https://app.test/?faucet=issued&provider=github"
    );
    let first = browser.token(&alice, FIRST).await;
    let todays = browser.token(&alice, today()).await;
    stop(faucet, browser, server).await;

    // Today, with daily claims still off: the faucet says so, with the same
    // keys and amounts as with them on. The first token is paid; today's
    // is refused as paused and not used up, so the refusal repeats.
    let (faucet, browser, server) = serve(0, false).await;
    let off = browser.status().await;
    assert_eq!(off["today"], today());
    assert_eq!(off["daily_claims"], false);
    assert_eq!(
        (off["amount"].as_u64(), off["first_amount"].as_u64()),
        (Some(230), Some(800))
    );
    assert_eq!(
        browser.redeem(&first, &to).await,
        (StatusCode::OK, "paid".into())
    );
    for _ in 0..2 {
        assert_eq!(
            browser.redeem(&todays, &to).await,
            (StatusCode::FORBIDDEN, "paused".into())
        );
    }
    assert_eq!(spent(&dir), 1);
    nodes.flush_and_scan().await;
    faucet.settle().await;
    stop(faucet, browser, server).await;

    // Back on after a restart: the same keys, and today's token is paid.
    let (faucet, browser, server) = serve(0, true).await;
    let on = browser.status().await;
    assert_eq!(on["daily_claims"], true);
    assert_eq!(on["token_keys"], off["token_keys"]);
    assert_eq!(on["amount"], off["amount"]);
    assert_eq!(
        browser.redeem(&todays, &to).await,
        (StatusCode::OK, "paid".into())
    );
    assert_eq!(spent(&dir), 2);
    nodes.flush_and_scan().await;
    faucet.settle().await;
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(800 + 230));
    stop(faucet, browser, server).await;

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// Before its first day a campaign takes no sign-in; once it is over the
/// token secret and the records of who enrolled are deleted, and stay so.
#[tokio::test]
async fn a_campaign_takes_sign_ins_only_on_its_days_and_leaves_no_records() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-over-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, None).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    let section = |name: &str, start: u32| FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join(name)),
        campaign_start: Some(date(start)),
        github: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{provider}/authorize")),
            token_url: Some(format!("{provider}/token")),
            userinfo_url: Some(format!("{provider}/user")),
            ..Default::default()
        },
        ..Default::default()
    };
    let files = ["tokens.key", "issued.json", "spent.json"]
        .map(|name| dir.join("faucet/wallet").join(name));
    // The faucet behind its router, which keeps it open for the test.
    let serve = |section: FaucetSection| {
        let network = nodes.network.clone();
        async move {
            let faucet = Arc::new(Faucet::open(network, PROVER, &section, None).await.unwrap());
            Browser {
                http: reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .unwrap(),
                faucet: spawn_router(glass_cli::faucet::router(faucet)).await,
            }
        }
    };
    let closed = |browser: Browser| async move {
        let response = browser
            .http
            .get(format!("{}/login/github", browser.faucet))
            .query(&[("tokens", "00"), ("first", &today().to_string())])
            .header("sec-fetch-site", "same-origin")
            .send()
            .await
            .unwrap();
        location(&response)
    };

    // Starting tomorrow: the keys are published, and no sign-in is taken.
    let browser = serve(section("upcoming", today() + 1)).await;
    let status = browser.status().await;
    assert_eq!(status["campaign"]["start"], today() + 1);
    assert_eq!(status["token_keys"].as_array().unwrap().len(), 14);
    assert_eq!(closed(browser).await, "https://app.test/?faucet=closed");

    // A campaign under way keeps its secret and records on disk, all made
    // when it opens.
    let faucet = Faucet::open(
        nodes.network.clone(),
        PROVER,
        &section("faucet", today()),
        None,
    )
    .await
    .unwrap();
    assert!(files.iter().all(|file| file.exists()));
    drop(faucet);
    std::fs::write(&files[1], br#"{"accounts":{}}"#).unwrap();
    std::fs::write(&files[2], br#"{"day":0,"nonces":[]}"#).unwrap();

    // Over since yesterday: nothing is left, and nothing is made again.
    let browser = serve(section("faucet", today() - 14)).await;
    for file in &files {
        assert!(!file.exists(), "{}", file.display());
    }
    let status = browser.status().await;
    assert!(status["campaign"].is_null());
    assert_eq!(status["token_keys"], serde_json::json!([]));
    assert!(status["enrolled"].is_null());
    assert_eq!(
        closed(browser.clone()).await,
        "https://app.test/?faucet=closed"
    );
    let response = browser
        .http
        .post(format!("{}/tokens", browser.faucet))
        .json(&serde_json::json!({ "tokens": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(!files[0].exists());

    // A login provider needs a campaign.
    let none = FaucetSection {
        campaign_start: None,
        ..section("none", 0)
    };
    assert!(
        Faucet::open(nodes.network.clone(), PROVER, &none, None)
            .await
            .is_err()
    );
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// `/status` counts how sign-ins ended at each provider since the faucet
/// started: verified when the provider gave the account, whatever the
/// campaign answers; failed when its user info was refused; denied when the
/// user turned it away. A callback with no login on record counts nothing.
#[tokio::test]
async fn status_counts_verified_failed_and_denied_sign_ins_by_provider() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-sign-ins-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, None).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let section = FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        campaign_start: Some(date(today())),
        github: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{provider}/authorize")),
            token_url: Some(format!("{provider}/token")),
            userinfo_url: Some(format!("{provider}/user")),
            ..Default::default()
        },
        ..Default::default()
    };
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let faucet = Arc::new(
        Faucet::open(nodes.network.clone(), PROVER, &section, None)
            .await
            .unwrap(),
    );
    let router = glass_cli::faucet::router(faucet);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let browser = Browser {
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        faucet: url,
    };
    let sign_ins = |status: serde_json::Value| status["sign_ins"].clone();

    // Nothing yet, for the one provider configured.
    let status = sign_ins(browser.status().await);
    let since = status["since"].as_u64().unwrap();
    assert!(since >= started, "{since} < {started}");
    assert_eq!(
        status["providers"],
        serde_json::json!({
            "github": {"verified": 0, "failed": 0, "denied": 0, "inactive": 0, "young": 0, "last_verified": null, "activity": {"passed": {"prior_contributions": {"0": 0, "1": 0, "2-4": 0, "5-9": 0, "10-19": 0, "20-29": 0, "30-49": 0, "50-99": 0, "100+": 0}, "recent_contributions": {"0": 0, "1": 0, "2-4": 0, "5-9": 0, "10-19": 0, "20-49": 0, "50+": 0}}, "inactive": {"prior_contributions": {"0": 0, "1": 0, "2-4": 0, "5-9": 0, "10-19": 0, "20-29": 0, "30-49": 0, "50-99": 0, "100+": 0}, "recent_contributions": {"0": 0, "1": 0, "2-4": 0, "5-9": 0, "10-19": 0, "20-49": 0, "50+": 0}}}}
        })
    );

    // Verified, then verified again for an account the campaign has
    // already enrolled: both are the provider's word on the account.
    let first = wallet(&nodes.network).await;
    assert_eq!(
        browser.join(&first, 1).await,
        "https://app.test/?faucet=issued&provider=github"
    );
    let second = wallet(&nodes.network).await;
    assert_eq!(
        browser.join(&second, 1).await,
        "https://app.test/?faucet=claimed"
    );
    // The provider refuses the user info: failed.
    let third = wallet(&nodes.network).await;
    assert_eq!(
        browser.join(&third, REFUSED).await,
        "https://app.test/?faucet=failed"
    );
    // The user turns the provider away: denied, which is no failure.
    let asked = browser.requests(&third).await;
    let (cookie, callback) = browser.sign_in(&asked, 2).await;
    let state = callback.split("state=").nth(1).unwrap();
    let denied = format!(
        "{}/callback/github?error=access_denied&state={state}",
        browser.faucet
    );
    assert_eq!(
        browser.finish(&denied, &cookie).await,
        "https://app.test/?faucet=denied"
    );
    // Its record is used, so the same callback again counts nothing.
    assert_eq!(
        browser.finish(&denied, &cookie).await,
        "https://app.test/?faucet=expired"
    );

    let status = sign_ins(browser.status().await);
    assert_eq!(status["since"], since);
    let github = &status["providers"]["github"];
    assert_eq!(github["verified"], 2);
    assert_eq!(github["failed"], 1);
    assert_eq!(github["denied"], 1);
    let last = github["last_verified"].as_u64().unwrap();
    assert!(last >= since, "{last} < {since}");
    assert_eq!(status["providers"].as_object().unwrap().len(), 1);

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A faucet whose campaign and cutoff date are today, for sign-ins at the
/// mock `provider` with these `min_prior_contributions` and
/// `min_recent_contributions`.
async fn contributions_faucet(
    nodes: &Nodes,
    data_dir: std::path::PathBuf,
    provider: &str,
    min_prior_contributions: Option<u64>,
    min_recent_contributions: Option<u64>,
) -> Browser {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let section = FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(data_dir),
        campaign_start: Some(date(today())),
        created_before: Some(date(today())),
        github: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{provider}/authorize")),
            token_url: Some(format!("{provider}/token")),
            userinfo_url: Some(format!("{provider}/user")),
            graphql_url: Some(format!("{provider}/graphql")),
            min_prior_contributions,
            min_recent_contributions,
            ..Default::default()
        },
        ..Default::default()
    };
    let faucet = Arc::new(
        Faucet::open(nodes.network.clone(), PROVER, &section, None)
            .await
            .unwrap(),
    );
    let router = glass_cli::faucet::router(faucet);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Browser {
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        faucet: url,
    }
}

/// `/status`'s `activity` tallies of one gate outcome: how many sign-ins in
/// each bucket of the two GitHub numbers.
fn contribution_buckets(prior: [u64; 9], recent: [u64; 7]) -> serde_json::Value {
    let tally = |labels: &[&str], counts: &[u64]| -> serde_json::Value {
        labels
            .iter()
            .zip(counts)
            .map(|(label, count)| (label.to_string(), (*count).into()))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    serde_json::json!({
        "prior_contributions": tally(
            &["0", "1", "2-4", "5-9", "10-19", "20-29", "30-49", "50-99", "100+"],
            &prior,
        ),
        "recent_contributions": tally(
            &["0", "1", "2-4", "5-9", "10-19", "20-49", "50+"],
            &recent,
        ),
    })
}

/// With `min_prior_contributions` under `[faucet.github]`, a campaign
/// sign-in's GitHub account must show that many contributions dated before
/// `[faucet] created_before`, counted in one GraphQL query with the user's
/// own token: repositories created, issues and pull requests opened and
/// reviews given, never commits. One with fewer is turned away (`inactive`,
/// with the provider) with nothing put on record, and enrols
/// once it has enough; a count GitHub will not give fails the sign-in. No
/// query is made for a young account or one already enrolled. `/status`
/// counts each turned away as `inactive` and `verified`, a young one as
/// `young` and `verified`, and each whose count failed as `failed`, not
/// `verified`. The contributions of the year before the cutoff are read in
/// the same query and bucketed, but with `min_recent_contributions` unset
/// turn no one away.
#[tokio::test]
async fn campaign_sign_ins_need_github_contributions_before_the_cutoff() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-prior-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, None).await;
    let mock = Provider::default();
    let provider = spawn_router(provider_router(mock.clone())).await;
    let cutoff = date(today());
    let data_dir = dir.join("faucet");
    let browser = contributions_faucet(&nodes, data_dir, &provider, Some(1), None).await;
    let contributed = |user: u64, contributions: Contributions| {
        mock.contributions
            .lock()
            .unwrap()
            .insert(user, contributions);
    };
    let asked = |user: u64| {
        mock.queries
            .lock()
            .unwrap()
            .iter()
            .filter(|(asker, _)| *asker == user)
            .count()
    };
    let counted = |verified: u64, failed: u64, inactive: u64, young: u64| {
        let browser = browser.clone();
        async move {
            let mut github = browser.status().await["sign_ins"]["providers"]["github"].clone();
            github.as_object_mut().unwrap().remove("last_verified");
            github.as_object_mut().unwrap().remove("activity");
            assert_eq!(
                github,
                serde_json::json!({"verified": verified, "failed": failed, "denied": 0, "inactive": inactive, "young": young})
            );
        }
    };
    let inactive = "https://app.test/?faucet=inactive&provider=github";
    let issued = "https://app.test/?faucet=issued&provider=github";

    // No contribution at all, then commits alone, however many: turned
    // away, with nothing on record.
    let kay = wallet(&nodes.network).await;
    assert_eq!(browser.join(&kay, 1).await, inactive);
    assert!(browser.tokens(&kay).await.is_none());
    contributed(
        1,
        Contributions::Counts {
            repositories: 0,
            issues: 0,
            pull_requests: 0,
            reviews: 0,
            commits: 500,
        },
    );
    assert_eq!(browser.join(&kay, 1).await, inactive);
    assert!(browser.tokens(&kay).await.is_none());
    counted(2, 0, 2, 0).await;

    // The query asked with the account's token: one collection a span of
    // at most a year, from the day the account was made (2020-01-01) to the
    // end of the day before the cutoff, each the day after the last; and
    // never commits.
    let queries = mock.queries.lock().unwrap().clone();
    assert_eq!(queries.len(), 2);
    for (user, query) in &queries {
        assert_eq!(*user, 1);
        assert!(!query.contains("Commit"), "{query}");
        assert!(query.starts_with("query { viewer { c0: "), "{query}");
        let mut spans = spans_asked(query);
        // Last, the year before the cutoff.
        let recent = spans.pop().unwrap();
        assert_eq!(
            recent,
            (
                format!("{}T00:00:00Z", date(today() - 365)),
                format!("{}T23:59:59Z", date(today() - 1))
            )
        );
        assert!(query.contains(&format!(
            " recent: contributionsCollection(from: \"{}\"",
            recent.0
        )));
        let day = |at: &str| glass_core::date::day_of_date(at).unwrap();
        assert_eq!(spans[0].0, "2020-01-01T00:00:00Z");
        assert_eq!(
            spans.last().unwrap().1,
            format!("{}T23:59:59Z", date(today() - 1))
        );
        for (i, (from, to)) in spans.iter().enumerate() {
            assert!(from.ends_with("T00:00:00Z") && to.ends_with("T23:59:59Z"));
            assert!(day(to) - day(from) < 365, "{from} to {to}");
            assert!(query.contains(&format!("c{i}: contributionsCollection(from: \"{from}\"")));
            if let Some((next, _)) = spans.get(i + 1) {
                assert_eq!(day(next), day(to) + 1);
            }
        }
    }

    // A repository made before the cutoff: the same account enrols.
    contributed(
        1,
        Contributions::Counts {
            repositories: 1,
            issues: 0,
            pull_requests: 0,
            reviews: 0,
            commits: 0,
        },
    );
    assert_eq!(browser.join(&kay, 1).await, issued);
    assert!(browser.tokens(&kay).await.is_some());
    // So does one with one issue, one pull request or one review.
    for (user, counts) in [(2, (0, 1, 0, 0)), (3, (0, 0, 1, 0)), (4, (0, 0, 0, 1))] {
        let (repositories, issues, pull_requests, reviews) = counts;
        contributed(
            user,
            Contributions::Counts {
                repositories,
                issues,
                pull_requests,
                reviews,
                commits: 0,
            },
        );
        let wallet = wallet(&nodes.network).await;
        assert_eq!(browser.join(&wallet, user).await, issued, "{counts:?}");
    }
    // And one whose contributions are all years old: with no minimum for
    // the year before the cutoff, that count is only recorded.
    contributed(7, Contributions::Dormant(12));
    let dormant = wallet(&nodes.network).await;
    assert_eq!(browser.join(&dormant, 7).await, issued);
    counted(7, 0, 2, 0).await;

    // Enrolled already: not counted again, with the same wallet or another.
    let before = asked(1);
    assert_eq!(browser.join(&kay, 1).await, issued);
    let other = wallet(&nodes.network).await;
    assert_eq!(
        browser.join(&other, 1).await,
        "https://app.test/?faucet=claimed"
    );
    assert_eq!(asked(1), before);

    // Too young: the cutoff answers, with no query made.
    assert_eq!(
        browser.join(&other, YOUNG).await,
        format!("https://app.test/?faucet=young&before={cutoff}")
    );
    assert_eq!(asked(YOUNG), 0);
    counted(10, 0, 2, 1).await;

    // GitHub answers errors, or refuses: failed, counted as failed and not
    // verified, with nothing on record.
    contributed(5, Contributions::Errors);
    contributed(6, Contributions::Refused);
    for user in [5, 6] {
        let wallet = wallet(&nodes.network).await;
        assert_eq!(
            browser.join(&wallet, user).await,
            "https://app.test/?faucet=failed"
        );
        assert!(browser.tokens(&wallet).await.is_none());
        assert_eq!(asked(user), 1);
    }
    counted(10, 2, 2, 1).await;

    // `/status` buckets the counts read: the two turned away had none, and
    // of the five enrolled four had one, a recent one, and the dormant one
    // twelve, none recent. No count was read for the sign-ins of an
    // account enrolled already, the young one, or those that failed.
    assert_eq!(
        browser.status().await["sign_ins"]["providers"]["github"]["activity"],
        serde_json::json!({
            "passed": contribution_buckets([0, 4, 0, 0, 1, 0, 0, 0, 0], [1, 4, 0, 0, 0, 0, 0]),
            "inactive": contribution_buckets([2, 0, 0, 0, 0, 0, 0, 0, 0], [2, 0, 0, 0, 0, 0, 0]),
        })
    );

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// With `min_recent_contributions` under `[faucet.github]`, a campaign
/// sign-in's GitHub account must also show that many contributions in the
/// year before the cutoff: one with enough before it but none in that year
/// is turned away as `inactive`, as is one with a recent one but too few in
/// all, and one that meets both enrols. Set alone, it has the counts read
/// and gates by itself.
#[tokio::test]
async fn campaign_sign_ins_need_github_contributions_in_the_year_before_the_cutoff() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-recent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, None).await;
    let mock = Provider::default();
    let provider = spawn_router(provider_router(mock.clone())).await;
    let issues = |issues: u64| Contributions::Counts {
        repositories: 0,
        issues,
        pull_requests: 0,
        reviews: 0,
        commits: 0,
    };
    mock.contributions.lock().unwrap().extend([
        (1, Contributions::Dormant(12)),
        (2, issues(1)),
        (3, issues(2)),
    ]);
    let inactive = "https://app.test/?faucet=inactive&provider=github";
    let issued = "https://app.test/?faucet=issued&provider=github";

    // Both minimums: twelve but none recent, one recent but too few in all,
    // and two recent.
    let both = contributions_faucet(&nodes, dir.join("both"), &provider, Some(2), Some(1)).await;
    for (user, outcome) in [(1, inactive), (2, inactive), (3, issued)] {
        let wallet = wallet(&nodes.network).await;
        assert_eq!(both.join(&wallet, user).await, outcome, "{user}");
        assert_eq!(both.tokens(&wallet).await.is_some(), outcome == issued);
    }
    // One query a sign-in reads both counts.
    assert_eq!(mock.queries.lock().unwrap().len(), 3);
    let github = both.status().await["sign_ins"]["providers"]["github"].clone();
    assert_eq!(
        (&github["verified"], &github["failed"], &github["inactive"]),
        (&3.into(), &0.into(), &2.into())
    );
    assert_eq!(
        github["activity"],
        serde_json::json!({
            "passed": contribution_buckets([0, 0, 1, 0, 0, 0, 0, 0, 0], [0, 0, 1, 0, 0, 0, 0]),
            "inactive": contribution_buckets([0, 1, 0, 0, 1, 0, 0, 0, 0], [1, 1, 0, 0, 0, 0, 0]),
        })
    );

    // The recent minimum alone.
    let recent = contributions_faucet(&nodes, dir.join("recent"), &provider, None, Some(1)).await;
    for (user, outcome) in [(1, inactive), (2, issued)] {
        let wallet = wallet(&nodes.network).await;
        assert_eq!(recent.join(&wallet, user).await, outcome, "{user}");
    }

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A repeating campaign never ends: `/status` gives the window under way,
/// and a start finds which window the secret and records on disk are for.
/// Those of an earlier window, or of none they name, are deleted and made
/// afresh; a restart within the window keeps them.
#[tokio::test]
async fn a_repeating_campaign_starts_each_window_afresh_and_never_ends() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-repeat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, None).await;
    let section = |name: &str, start: u32, repeat: Option<bool>| FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join(name)),
        campaign_start: Some(date(start)),
        campaign_days: Some(3),
        campaign_repeat: repeat,
        github: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    // The faucet behind its router, which keeps it open for the test.
    let status = |section: FaucetSection| {
        let network = nodes.network.clone();
        async move {
            let faucet = Arc::new(Faucet::open(network, PROVER, &section, None).await.unwrap());
            let browser = Browser {
                http: reqwest::Client::new(),
                faucet: spawn_router(glass_cli::faucet::router(faucet)).await,
            };
            browser.status().await
        }
    };
    let open = |section: FaucetSection| {
        let network = nodes.network.clone();
        async move { drop(Faucet::open(network, PROVER, &section, None).await.unwrap()) }
    };
    // Over long ago as one campaign, but repeating: the window under way,
    // the fifth, today its second day.
    let start = today() - 13;
    let now = status(section("served", start, Some(true))).await;
    assert_eq!(
        now["campaign"],
        serde_json::json!({ "start": today() - 1, "days": 3, "repeat": true })
    );
    assert_eq!(now["token_keys"].as_array().unwrap().len(), 3);
    let once = status(section("served-once", today(), None)).await;
    assert_eq!(
        once["campaign"],
        serde_json::json!({ "start": today(), "days": 3 })
    );

    let wallet_dir = dir.join("faucet/wallet");
    let [secret, issued, spent, window] =
        ["tokens.key", "issued.json", "spent.json", "window.json"]
            .map(|name| wallet_dir.join(name));
    let records = || {
        std::fs::write(
            &issued,
            br#"{"accounts":{"n":{"start":1,"requests":"00"}}}"#,
        )
        .unwrap();
        std::fs::write(&spent, br#"{"day":0,"nonces":[]}"#).unwrap();
    };
    let key = || std::fs::read(&secret).unwrap();
    // A window's records, written empty when it opens: none of an earlier
    // window's accounts or spent tokens.
    let fresh = || {
        let read = |file: &std::path::Path| {
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(file).unwrap()).unwrap()
        };
        read(&issued)["accounts"].as_object().unwrap().is_empty()
            && read(&spent)["nonces"].as_array().unwrap().is_empty()
    };
    // The window `window.json` names.
    let named =
        || serde_json::from_slice::<serde_json::Value>(&std::fs::read(&window).unwrap()).unwrap();
    // No welcome is paid here: each window opens with none paid.
    let window_of =
        |start: u32, days: u32| serde_json::json!({ "start": start, "days": days, "welcomed": 0 });
    let repeating = || section("faucet", start, Some(true));
    open(repeating()).await;
    assert_eq!(named(), window_of(today() - 1, 3));
    let made = key();

    // A restart within the window keeps its secret and records.
    records();
    open(repeating()).await;
    assert_eq!(key(), made);
    assert!(issued.exists() && spent.exists());
    // And what welcomes had paid when it opened, which its welcomes count
    // from.
    let opened_with = serde_json::json!({ "start": today() - 1, "days": 3, "welcomed": 7 });
    std::fs::write(&window, opened_with.to_string()).unwrap();
    open(repeating()).await;
    assert_eq!(key(), made);
    assert_eq!(named(), opened_with);
    // A record from before it was kept: what welcomes have paid now.
    std::fs::write(
        &window,
        serde_json::json!({ "start": today() - 1, "days": 3 }).to_string(),
    )
    .unwrap();
    open(repeating()).await;
    assert_eq!(key(), made);
    assert_eq!(named(), window_of(today() - 1, 3));

    // The files of an earlier window: deleted, and this window's made.
    std::fs::write(&window, window_of(today() - 4, 3).to_string()).unwrap();
    open(repeating()).await;
    assert_ne!(key(), made);
    assert!(fresh());
    assert_eq!(named(), window_of(today() - 1, 3));

    // A window of other days from the same first day (`campaign_days`
    // changed, 13 days after the start either way): its keys differ, so
    // its files are deleted and every account enrols afresh.
    let made = key();
    records();
    let longer = || FaucetSection {
        campaign_days: Some(4),
        ..repeating()
    };
    open(longer()).await;
    assert_ne!(key(), made);
    assert!(fresh());
    assert_eq!(named(), window_of(today() - 1, 4));
    // And back.
    let made = key();
    records();
    open(repeating()).await;
    assert_ne!(key(), made);
    assert!(fresh());
    assert_eq!(named(), window_of(today() - 1, 3));
    // A record that cannot be read names no window this one could be.
    let made = key();
    records();
    std::fs::write(&window, (today() - 1).to_string()).unwrap();
    open(repeating()).await;
    assert_ne!(key(), made);
    assert!(fresh());
    assert_eq!(named(), window_of(today() - 1, 3));

    // A secret with no window named (the campaign before it repeated) is
    // not taken for this window's.
    let made = key();
    records();
    std::fs::remove_file(&window).unwrap();
    open(repeating()).await;
    assert_ne!(key(), made);
    assert!(fresh());
    // A stop after an ended window's files were deleted and before the new
    // window was written: the next start makes this window's.
    std::fs::write(&window, window_of(today() - 4, 3).to_string()).unwrap();
    for file in [&secret, &issued, &spent] {
        std::fs::remove_file(file).unwrap_or_default();
    }
    open(repeating()).await;
    assert!(secret.exists());
    assert_eq!(named(), window_of(today() - 1, 3));
    // A stop between a new window's records, made first, and its secret:
    // the records are empty, and the next start makes the secret.
    std::fs::remove_file(&secret).unwrap();
    assert!(fresh());
    open(repeating()).await;
    assert!(secret.exists() && fresh());

    // Back to one campaign: a repeating window's files are not its own.
    let made = key();
    records();
    open(section("faucet", today(), None)).await;
    assert_ne!(key(), made);
    assert!(fresh() && !window.exists());

    // Repeating needs a campaign to repeat.
    let none = FaucetSection {
        campaign_start: None,
        github: ProviderSection::default(),
        ..section("none", 0, Some(true))
    };
    assert!(
        Faucet::open(nodes.network.clone(), PROVER, &none, None)
            .await
            .is_err()
    );
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// Welcomes are paid from their budget and no more, an even share of it
/// released each day of the campaign.
#[tokio::test]
async fn welcomes_stop_at_the_days_share_of_their_budget() {
    let dir = std::env::temp_dir().join(format!("glass-welcome-budget-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 1_000).await;
    let section = |budget: u64| FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        // Two days, today the first: half the budget is out today.
        campaign_start: Some(date(today())),
        campaign_days: Some(2),
        welcome_budget: Some(budget),
        ..Default::default()
    };
    let faucet = Faucet::open(
        nodes.network.clone(),
        PROVER,
        &section(4 * WELCOME),
        Some(deposit),
    )
    .await
    .unwrap();
    let mut requests = Vec::new();
    for _ in 0..3 {
        let mut payee = wallet(&nodes.network).await;
        requests.push(request(&mut payee).await);
    }
    assert_eq!(faucet.queue_welcome(&requests[0]), Ok(1));
    assert_eq!(faucet.queue_welcome(&requests[1]), Ok(2));
    // The third would pass today's share, though the faucet holds plenty.
    assert_eq!(faucet.queue_welcome(&requests[2]), Err(Unwelcome::Empty));
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    faucet.settle().await;
    // Paid welcomes still count, across a restart too.
    assert_eq!(faucet.queue_welcome(&requests[2]), Err(Unwelcome::Empty));
    drop(faucet);
    let faucet = Faucet::open(
        nodes.network.clone(),
        PROVER,
        &section(4 * WELCOME),
        Some(deposit),
    )
    .await
    .unwrap();
    assert_eq!(faucet.queue_welcome(&requests[2]), Err(Unwelcome::Empty));
    // One already paid is still let through, to recover its proof.
    assert!(faucet.queue_welcome(&requests[0]).is_ok());
    drop(faucet);
    // A larger budget has room again.
    let faucet = Faucet::open(
        nodes.network.clone(),
        PROVER,
        &section(6 * WELCOME),
        Some(deposit),
    )
    .await
    .unwrap();
    assert_eq!(faucet.queue_welcome(&requests[2]), Ok(1));

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

const WELCOME: u64 = 5;
/// The deployed faucet's welcome amount (deploy/glass_coins.toml).
const DEPLOYED_WELCOME: u64 = 2;

/// The deployed network's genesis deposit, the faucet's whole balance
/// (deploy/glass_coins.toml).
const DEPLOYED_TOTAL: u64 = 2_100_000_000_000_000;

/// The deployed faucet's welcomes (deploy/glass_coins.toml, social sign-in
/// off as on main): ₿ 2 a welcome and no welcome budget, so nothing but its
/// queue and batches bounds them.
fn deployed_section(dir: &std::path::Path) -> FaucetSection {
    FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(DEPLOYED_WELCOME),
        ..Default::default()
    }
}

/// Red team, with the deployed faucet: a welcome is paid once per address,
/// and nothing ties an address to a new wallet, so one wallet issuing a
/// fresh address for each welcome fills the whole queue, is paid it in
/// batches, and is let in again once they are out. Only payout throughput
/// bounds it. This asks the faucet's listener as the app's server does once
/// a wallet is let through; web/tests/create.test.js shows one client let
/// through for each captcha it solves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "red team: pays 1,000 welcomes (about 80 s); run with --ignored"]
async fn one_wallet_on_fresh_addresses_fills_the_deployed_welcome_queue() {
    use glass_cli::faucet::WELCOME_BATCH;

    let dir = std::env::temp_dir().join(format!("glass-welcome-drain-one-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), DEPLOYED_TOTAL).await;
    let faucet = Arc::new(
        Faucet::open(
            nodes.network.clone(),
            PROVER,
            &deployed_section(&dir),
            Some(deposit),
        )
        .await
        .unwrap(),
    );
    let welcomes = spawn_router(glass_cli::faucet::welcome_router(faucet.clone())).await;

    let mut attacker = wallet(&nodes.network).await;
    let mut taken = Vec::new();
    loop {
        let to = request(&mut attacker).await;
        let (status, body) = welcome(&welcomes, &to).await;
        if status != StatusCode::ACCEPTED {
            assert_eq!(
                (status, body),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    serde_json::json!({ "error": "full" })
                )
            );
            break;
        }
        taken.push(to);
    }
    assert_eq!(taken.len(), MAX_WELCOMES);
    for _ in 0..MAX_WELCOMES.div_ceil(WELCOME_BATCH) {
        faucet.pay_welcomes().await;
        nodes.flush_and_scan().await;
        faucet.settle().await;
    }
    // Checked at the faucet: a wallet's receive slows with its addresses
    // (about 25 s for 100 and 100 s for 200 in a debug build), so receiving
    // a whole queue would take most of an hour; the sweep test below
    // receives a batch.
    for to in &taken {
        let (status, body) = welcome_status(&welcomes, to).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["payment_coins"].as_array().unwrap().len(), 1);
    }

    let (status, _) = welcome(&welcomes, &request(&mut attacker).await).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// Red team, with the deployed faucet: the same with a new wallet for each
/// welcome, as an attacker would need if a wallet could ask for one welcome
/// only. A batch of them each sweep their welcome to one wallet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_wallets_take_a_deployed_welcome_batch_and_sweep_it_to_one() {
    use glass_cli::faucet::WELCOME_BATCH;
    use glass_wallet::service::Recipient;

    let dir = std::env::temp_dir().join(format!("glass-welcome-drain-many-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), DEPLOYED_TOTAL).await;
    let faucet = Arc::new(
        Faucet::open(
            nodes.network.clone(),
            PROVER,
            &deployed_section(&dir),
            Some(deposit),
        )
        .await
        .unwrap(),
    );
    let welcomes = spawn_router(glass_cli::faucet::welcome_router(faucet.clone())).await;

    let mut sybils = Vec::new();
    for _ in 0..WELCOME_BATCH {
        let mut sybil = wallet(&nodes.network).await;
        let (status, _) = welcome(&welcomes, &request(&mut sybil).await).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        sybils.push(sybil);
    }
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    faucet.settle().await;

    // Each sweeps to a fresh address of the attacker's: the courier keeps at
    // most 64 messages a mailbox, and a sweep posts its proof at once.
    let mut attacker = wallet(&nodes.network).await;
    for sybil in &mut sybils {
        let to = attacker.new_request(None, None).await.unwrap();
        sybil.receive(Origin::Courier).await.unwrap();
        assert_eq!(sybil.balance(), Value(DEPLOYED_WELCOME));
        sybil
            .pay(
                vec![Recipient {
                    to,
                    amount: Some(Value(DEPLOYED_WELCOME)),
                    destination: None,
                    tell_sender: false,
                    intent: None,
                    attach_card: None,
                    expect: None,
                    require_unpaid: false,
                    listed: None,
                    note: None,
                }],
                std::time::Duration::ZERO,
                |_| async {},
            )
            .await
            .unwrap();
    }
    // The test publisher lands BUNDLE sigils a block.
    for _ in 0..WELCOME_BATCH.div_ceil(BUNDLE) {
        nodes.flush_and_scan().await;
    }
    let received = attacker.receive(Origin::Courier).await.unwrap().received;
    assert_eq!(received.len(), WELCOME_BATCH);
    assert_eq!(
        attacker.balance(),
        Value(WELCOME_BATCH as u64 * DEPLOYED_WELCOME)
    );

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// POST a welcome for `request` to the listener at `url`: its status and
/// body.
async fn welcome(url: &str, request: &str) -> (StatusCode, serde_json::Value) {
    let response = reqwest::Client::new()
        .post(format!("{url}/welcome"))
        .json(&serde_json::json!({ "request": request }))
        .send()
        .await
        .unwrap();
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
    (status, response.json().await.unwrap_or_default())
}

async fn welcome_status(url: &str, request: &str) -> (StatusCode, serde_json::Value) {
    let response = reqwest::Client::new()
        .post(format!("{url}/welcome-status"))
        .json(&serde_json::json!({ "request": request }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
    (status, response.json().await.unwrap_or_default())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn welcome_status_reads_targets_without_admission_or_proof_redelivery() {
    let dir = std::env::temp_dir().join(format!("glass-welcome-status-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), WELCOME).await;
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let faucet = Arc::new(
        Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
            .await
            .unwrap(),
    );
    let public = spawn_router(glass_cli::faucet::router(faucet.clone())).await;
    let listener = spawn_router(glass_cli::faucet::welcome_router(faucet.clone())).await;
    let mut recipient = wallet(&nodes.network).await;
    let to = request(&mut recipient).await;
    let parsed =
        glass_wallet::request::PaymentRequest::parse(&to, nodes.network.chain, nodes.network.id())
            .unwrap();
    let private_only = reqwest::Client::new()
        .post(format!("{public}/welcome-status"))
        .json(&serde_json::json!({ "request": to }))
        .send()
        .await
        .unwrap();
    assert_eq!(private_only.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        welcome_status(&listener, "invalid").await,
        (
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "request" })
        )
    );
    for _ in 0..2 {
        assert_eq!(
            welcome_status(&listener, &to).await,
            (
                StatusCode::OK,
                serde_json::json!({ "payment_coins": [], "queued": false })
            )
        );
    }
    assert_eq!(
        faucet.queue_welcome_status(&to),
        Ok((1, WelcomeStatus::New)),
        "inspection must not admit a welcome or reserve its coins"
    );
    assert_eq!(
        welcome_status(&listener, &to).await.1,
        serde_json::json!({ "payment_coins": [], "queued": true })
    );
    faucet.pay_welcomes().await;
    let made = welcome_status(&listener, &to).await.1;
    assert_eq!(made["payment_coins"].as_array().unwrap().len(), 1);
    assert_eq!(made["queued"], false);
    nodes.flush_and_scan().await;
    faucet.settle().await;
    assert_eq!(
        recipient
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .len(),
        1
    );
    assert_eq!(
        made,
        serde_json::json!({
            "payment_coins": [hex::encode(recipient.history()[0].coin)],
            "queued": false
        })
    );
    // The recipient's pull deleted what it credited; expire whatever else.
    nodes.courier.sweep(u64::MAX).unwrap();
    assert!(nodes.courier.list(&parsed.mailbox(), 0).unwrap().is_empty());
    for _ in 0..2 {
        assert_eq!(
            welcome_status(&listener, &to).await,
            (StatusCode::OK, made.clone())
        );
    }
    // A paid address remains inspectable with no balance left, but reading it
    // must not restart delivery after the courier's stored proof has expired.
    faucet.settle().await;
    assert!(nodes.courier.list(&parsed.mailbox(), 0).unwrap().is_empty());
    let mut other = wallet(&nodes.network).await;
    assert_eq!(
        welcome_status(&listener, &request(&mut other).await).await,
        (
            StatusCode::OK,
            serde_json::json!({ "payment_coins": [], "queued": false })
        )
    );
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn welcomes_queue_on_loopback_and_go_out_together() {
    let dir = std::env::temp_dir().join(format!("glass-welcome-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), WELCOME * 9 / 2).await;
    let section = |welcome_addr: &str, data_dir: &str| FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join(data_dir)),
        welcome_addr: Some(welcome_addr.into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };

    // Anyone who reaches the welcome listener is paid, so it binds nothing
    // but a loopback address.
    for addr in ["0.0.0.0:8141", "[::]:8141", "192.0.2.1:8141"] {
        let refused = Faucet::open(
            nodes.network.clone(),
            PROVER,
            &section(addr, "faucet"),
            None,
        )
        .await;
        let error = format!("{:#}", refused.err().expect(addr));
        assert!(error.contains("loopback"), "{error}");
    }

    // Four welcomes and a half; no login is needed with welcomes on.
    let faucet = Arc::new(
        Faucet::open(
            nodes.network.clone(),
            PROVER,
            &section("127.0.0.1:0", "faucet"),
            Some(deposit),
        )
        .await
        .unwrap(),
    );
    let public = spawn_router(glass_cli::faucet::router(faucet.clone())).await;
    let welcomes = spawn_router(glass_cli::faucet::welcome_router(faucet.clone())).await;
    // The public API, which Caddy proxies, takes no welcome.
    let (status, _) = welcome(&public, "anything").await;
    assert!(
        status.is_client_error() && status != StatusCode::BAD_REQUEST,
        "{status}"
    );

    // Three wallets are welcomed at once: the faucet answers as soon as each
    // is queued, and pays them all on one sigil.
    let mut wallets = Vec::new();
    for queued in 1..=3 {
        let mut new = wallet(&nodes.network).await;
        let to = request(&mut new).await;
        let (status, body) = welcome(&welcomes, &to).await;
        // Simulate losing the first HTTP response and retrying concurrently.
        let (retry, parallel) = tokio::join!(welcome(&welcomes, &to), welcome(&welcomes, &to));
        assert_eq!(retry.0, StatusCode::ACCEPTED);
        assert_eq!(parallel.0, StatusCode::ACCEPTED);
        assert_eq!(
            retry.1,
            serde_json::json!({ "queued": queued, "payment_status": "pending", "payment_coins": [] })
        );
        assert_eq!(parallel.1["payment_status"], "pending");
        assert_eq!(
            (status, body),
            (
                StatusCode::ACCEPTED,
                serde_json::json!({ "queued": queued, "payment_status": "new", "payment_coins": [] })
            )
        );
        wallets.push(new);
    }
    faucet.pay_welcomes().await;
    // Faucet delivery is deferred outside its wallet lock. No handoff is
    // uploaded before the sigil lands and its account is ratcheted.
    for new in &mut wallets {
        assert!(
            new.receive(Origin::Courier)
                .await
                .unwrap()
                .received
                .is_empty()
        );
        assert!(new.incoming().next().is_none());
        assert_eq!(new.balance(), Value::default());
    }
    // A fourth while that sigil lands waits for it. A 202 reserves a
    // welcome's coins: with one and a half welcomes left, a fifth is
    // refused rather than queued and dropped with the fourth.
    let mut late = wallet(&nodes.network).await;
    let (status, _) = welcome(&welcomes, &request(&mut late).await).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let reserved_status: serde_json::Value = reqwest::get(format!("{public}/status"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reserved_status["welcome_available"], false);
    assert!(reserved_status["balance"].as_u64().unwrap() >= WELCOME);
    let mut fifth = wallet(&nodes.network).await;
    let (status, body) = welcome(&welcomes, &request(&mut fifth).await).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "empty" })
        )
    );
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    faucet.settle().await;
    for new in &mut wallets {
        assert_eq!(
            new.receive(Origin::Courier).await.unwrap().received.len(),
            1
        );
        assert_eq!(new.balance(), Value(WELCOME));
    }
    assert!(
        late.receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .is_empty()
    );
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    faucet.settle().await;
    assert_eq!(
        late.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(late.balance(), Value(WELCOME));
    // The status counts what the four welcomes paid.
    let paid_status: serde_json::Value = reqwest::get(format!("{public}/status"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(paid_status["welcomed"].as_u64(), Some(4 * WELCOME));

    // A request naming another courier, or another amount, is refused; so
    // is any once the faucet holds less than a welcome.
    let mut elsewhere = late.new_request(None, None).await.unwrap();
    elsewhere.courier = Some("http://127.0.0.1:1".into());
    let other_amount = late
        .new_request(Some(Value(WELCOME + 1)), None)
        .await
        .unwrap();
    for request in [elsewhere, other_amount] {
        let (status, body) = welcome(&welcomes, &request.encode().unwrap()).await;
        assert_eq!(
            (status, body),
            (
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "error": "request" })
            )
        );
    }
    let (status, body) = welcome(&welcomes, &request(&mut late).await).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "empty" })
        )
    );

    // The queue is bounded, however much the faucet holds: a faucet of a
    // network of its own, funded with plenty, on the same courier.
    let (rich, rich_deposit) = funded(
        &dir.join("rich"),
        &dir.join("full"),
        WELCOME * 2 * MAX_WELCOMES as u64,
    )
    .await;
    let full = Faucet::open(
        Network {
            courier: nodes.network.courier.clone(),
            ..rich.network.clone()
        },
        PROVER,
        &section("127.0.0.1:0", "full"),
        Some(rich_deposit),
    )
    .await
    .unwrap();
    let to = request(&mut late).await;
    let first = request(&mut late).await;
    full.queue_welcome(&first).unwrap();
    for _ in 1..MAX_WELCOMES {
        let distinct = request(&mut late).await;
        full.queue_welcome(&distinct).unwrap();
    }
    // A duplicate still succeeds when the queue has no room for new payees.
    assert_eq!(full.queue_welcome(&first), Ok(MAX_WELCOMES));
    assert_eq!(full.queue_welcome(&to), Err(Unwelcome::Full));

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// `glass faucet address` makes the faucet's wallet only where there is no
/// keyfile, and prints the same address on every run. A keyfile it cannot
/// open as this network's current-format wallet (an older format, another
/// network's) is refused and left as it is: the deposit pays that wallet, so
/// nothing is set aside and no other wallet made in its place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn faucet_address_never_sets_a_wallet_aside() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-address-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let data_dir = dir.join("faucet");
    // Bound, as a deployed network is, so that the marker is part of its
    // identity.
    let network = |marker: &str| Network {
        marker: marker.into(),
        unbound_for_testing: false,
        ..offline_network()
    };
    let section = FaucetSection {
        data_dir: Some(data_dir.clone()),
        ..Default::default()
    };
    let made = glass_cli::faucet::address(network(""), PROVER, &section)
        .await
        .unwrap();
    let again = glass_cli::faucet::address(network(""), PROVER, &section)
        .await
        .unwrap();
    assert_eq!(made, again);
    let keyfile = data_dir.join("wallet").join("wallet.bin");
    let saved = std::fs::read(&keyfile).unwrap();
    let entries = || -> Vec<_> {
        let mut names: Vec<_> = std::fs::read_dir(&data_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = entries();

    // Another network's: the same keys and settings under another marker.
    let refused = glass_cli::faucet::address(network("5c06"), PROVER, &section).await;
    let message = format!("{:#}", refused.expect_err("another network's wallet"));
    assert!(message.contains("was made on another network"), "{message}");
    assert!(message.contains("genesis deposit pays"), "{message}");
    assert!(std::fs::read(&keyfile).unwrap() == saved);
    assert_eq!(entries(), before);

    // Any other error opening it (here a newer format) is refused just the
    // same, changing nothing.
    let mut newer = saved.clone();
    newer[0] += 1;
    std::fs::write(&keyfile, &newer).unwrap();
    let refused = glass_cli::faucet::address(network(""), PROVER, &section).await;
    let message = format!("{:#}", refused.expect_err("a newer wallet"));
    assert!(
        message.contains("keyfile is not a valid wallet"),
        "{message}"
    );
    assert!(std::fs::read(&keyfile).unwrap() == newer);
    assert_eq!(entries(), before);

    // An older format's.
    let mut older = saved.clone();
    older[0] = 0;
    std::fs::write(&keyfile, &older).unwrap();
    let refused = glass_cli::faucet::address(network(""), PROVER, &section).await;
    let message = format!("{:#}", refused.expect_err("an older wallet"));
    assert!(
        message.contains("was saved by an older version"),
        "{message}"
    );
    assert!(message.contains("genesis deposit pays"), "{message}");
    assert!(std::fs::read(&keyfile).unwrap() == older);
    assert_eq!(entries(), before);

    // Restored, it is read again: the same address.
    std::fs::write(&keyfile, &saved).unwrap();
    assert_eq!(
        glass_cli::faucet::address(network(""), PROVER, &section)
            .await
            .unwrap(),
        made
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A genesis-backed faucet leaves an unreadable keyfile and its claims in
/// place. A faucet without a configured deposit still sets apart an
/// unsupported older wallet and makes a fresh one. All writes stay inside
/// `data_dir`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsupported_older_keyfile_is_set_aside_only_without_a_genesis_deposit() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-older-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let parent = dir.join("state");
    let data_dir = parent.join("faucet");
    let (nodes, deposit) = funded(&dir, &data_dir, AMOUNT * 3).await;
    let wallet_dir = data_dir.join("wallet");
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(data_dir.clone()),
        welcome_addr: Some("127.0.0.1:0".into()),
        ..Default::default()
    };
    let faucet = Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
        .await
        .unwrap();
    let keyfile = wallet_dir.join("wallet.bin");
    let saved = std::fs::read(&keyfile).unwrap();
    std::fs::write(wallet_dir.join("claims.json"), b"{}").unwrap();
    drop(faucet);

    // From here on the faucet may write inside `data_dir` only.
    #[cfg(unix)]
    let read_only = |read_only: bool| {
        use std::os::unix::fs::PermissionsExt;
        let mode = if read_only { 0o555 } else { 0o755 };
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    #[cfg(unix)]
    read_only(true);

    // Corrupt with the format intact (a newer format, or a truncated body):
    // the faucet refuses to touch the directory. Only the leading format
    // tells older from corrupt, so a corrupted format byte itself would
    // count as older; nothing is deleted either way.
    let mut newer = saved.clone();
    newer[0] += 1;
    for corrupt in [newer, saved[..saved.len() - 1].to_vec()] {
        std::fs::write(&keyfile, &corrupt).unwrap();
        let refused = Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit)).await;
        assert!(
            format!("{:#}", refused.err().expect("corrupt keyfile"))
                .contains("keyfile is not a valid wallet")
        );
        assert!(std::fs::read(&keyfile).unwrap() == corrupt);
    }

    // Another faucet starting from the same directory holds its lock: this
    // one does not get as far as reading the keyfile.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data_dir.join("faucet.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let busy = Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit)).await;
    assert!(format!("{:#}", busy.err().expect("locked")).contains("another faucet is starting"));
    drop(lock);

    // A configured deposit requires the existing wallet. Without a deposit
    // the old wallet moves to a `wallet.bak-` sibling inside `data_dir`.
    let mut older = saved.clone();
    older[0] = 0;
    std::fs::write(&keyfile, &older).unwrap();
    let refused = Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit)).await;
    assert!(
        format!("{:#}", refused.err().expect("unsupported older keyfile"))
            .contains("was saved by an older version")
    );
    assert!(std::fs::read(&keyfile).unwrap() == older);
    assert!(wallet_dir.join("claims.json").exists());
    let faucet = Arc::new(
        Faucet::open(nodes.network.clone(), PROVER, &section, None)
            .await
            .unwrap(),
    );
    let url = spawn_router(glass_cli::faucet::router(faucet.clone())).await;
    let status: serde_json::Value = reqwest::get(format!("{url}/status"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["balance"].as_u64(), Some(0));
    let fresh = std::fs::read(&keyfile).unwrap();
    assert!(fresh != older);
    assert!(!wallet_dir.join("claims.json").exists());
    let aside: Vec<_> = std::fs::read_dir(&data_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("wallet.bak-"))
        })
        .collect();
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert!(std::fs::read(aside[0].join("wallet.bin")).unwrap() == older);
    assert!(aside[0].join("claims.json").exists());
    let above: Vec<_> = std::fs::read_dir(&parent)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(above, ["faucet"], "nothing is written beside data_dir");
    drop(faucet);

    #[cfg(unix)]
    read_only(false);
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A lost welcome response can be retried after payout and restart. The
/// wallet's persisted sent history is the deduplication record, even before
/// the original sigil lands. Changing the memo does not make a new welcome.
#[tokio::test]
async fn welcome_retry_after_restart_does_not_pay_twice() {
    welcome_retry_after_restart(false).await;
    welcome_retry_after_restart(true).await;
}

async fn welcome_retry_after_restart(failed_submit: bool) {
    let dir = std::env::temp_dir().join(format!(
        "glass-welcome-retry-{}-{failed_submit}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), WELCOME).await;
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let mut recipient = wallet(&nodes.network).await;
    let to = request(&mut recipient).await;
    let faucet = Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
        .await
        .unwrap();
    // Restarting before payout loses only the in-memory queue: retry is safe.
    faucet.queue_welcome(&to).unwrap();
    drop(faucet);
    let mut payout_network = nodes.network.clone();
    if failed_submit {
        payout_network.publisher = spawn_router(Router::new()).await;
    }
    let faucet = Faucet::open(payout_network, PROVER, &section, Some(deposit))
        .await
        .unwrap();
    faucet.queue_welcome(&to).unwrap();
    faucet.pay_welcomes().await;
    // Paid but not yet delivered: the first delivery is still under way.
    assert_eq!(
        faucet.queue_welcome_status(&to),
        Ok((0, WelcomeStatus::Pending))
    );
    let pending_coins = faucet
        .queue_welcome_receipt(&to, 0)
        .unwrap()
        .payment_coins
        .unwrap();
    assert_eq!(pending_coins.len(), 1);
    drop(faucet);
    let faucet = Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
        .await
        .unwrap();
    let mut changed =
        glass_wallet::request::PaymentRequest::parse(&to, nodes.network.chain, nodes.network.id())
            .unwrap();
    changed.memo = Some("retry with a different memo".into());
    let changed = recipient.resign(&changed).unwrap();
    // The undelivered state is rebuilt from persisted sent history.
    assert_eq!(
        faucet.queue_welcome_status(&changed.encode().unwrap()),
        Ok((0, WelcomeStatus::Pending))
    );
    assert_eq!(
        faucet.queue_welcome_receipt(&to, 0).unwrap().payment_coins,
        Some(pending_coins.clone()),
        "exact targets are reconstructed from the saved sender history"
    );
    faucet.pay_welcomes().await;
    if failed_submit {
        // Retry publication of the persisted coin, rather than paying again.
        faucet.settle().await;
    }
    nodes.flush_and_scan().await;
    faucet.settle().await;
    assert_eq!(
        recipient
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .len(),
        1
    );
    assert_eq!(recipient.balance(), Value(WELCOME));
    let activity = recipient.history().to_vec();
    assert_eq!(pending_coins, vec![hex::encode(activity[0].coin)]);
    assert_eq!(
        faucet.queue_welcome_status(&to),
        Ok((0, WelcomeStatus::Redelivering))
    );
    assert_eq!(
        recipient.history(),
        activity.as_slice(),
        "acceptance is not a received payment"
    );
    faucet.pay_welcomes().await;
    // No new sigil was made, so there is no second DA block to scan.
    faucet.settle().await;
    assert!(
        recipient
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .is_empty()
    );
    assert_eq!(recipient.balance(), Value(WELCOME));
    assert_eq!(
        recipient.history(),
        activity.as_slice(),
        "proof redelivery must not add Activity entries"
    );
    drop(faucet);
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A login payout to an address queued for a welcome takes it off the
/// queue: the welcome check no longer holds the wallet, so the batch skips
/// a payee a claim paid since it was queued, and later retries are paid.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_paying_a_queued_welcome_address_skips_the_welcome() {
    let dir = std::env::temp_dir().join(format!("glass-welcome-claim-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let total = AMOUNT + 2 * WELCOME;
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), total).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let section = campaign(FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        github: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{provider}/authorize")),
            token_url: Some(format!("{provider}/token")),
            userinfo_url: Some(format!("{provider}/user")),
            ..Default::default()
        },
        ..Default::default()
    });
    let faucet = Arc::new(
        Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
            .await
            .unwrap(),
    );
    let router = glass_cli::faucet::router(faucet.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let browser = Browser {
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        faucet: url.clone(),
    };
    let balance = || async {
        let status: serde_json::Value = reqwest::get(format!("{url}/status"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        status["balance"].as_u64().unwrap()
    };

    let mut recipient = wallet(&nodes.network).await;
    let to = request(&mut recipient).await;
    assert_eq!(faucet.queue_welcome(&to), Ok(1));
    let mut newcomer = wallet(&nodes.network).await;
    let other = request(&mut newcomer).await;
    assert_eq!(faucet.queue_welcome(&other), Ok(2));
    assert_eq!(browser.claim(&recipient, &to, 1).await, "paid");
    // No background payout worker in this test: both transfers were made
    // by the claim itself, before a second sigil could land.
    assert_eq!(balance().await, total - AMOUNT - WELCOME);
    // The claim's payee counts as paid at once, without the wallet.
    assert_eq!(faucet.queue_welcome(&to), Ok(0));
    nodes.flush_and_scan().await;
    faucet.settle().await;
    faucet.pay_welcomes().await;
    assert_eq!(balance().await, total - AMOUNT - WELCOME);
    newcomer.receive(Origin::Courier).await.unwrap();
    assert_eq!(newcomer.balance(), Value(WELCOME));

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// The genesis deposit funds the faucet: block 1 holds the deposit sigil
/// alone, paying the address the faucet's wallet was made with before the
/// network, and the faucet credits it with ReceiveDeposit on its first
/// start, and pays a user from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_genesis_deposit_funds_the_faucet_which_pays_a_user() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-genesis-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 3 * WELCOME).await;
    {
        let vrpc = nodes.vrpc.lock().await;
        let ledger = vrpc.ledger().lock().unwrap();
        assert_eq!(ledger.history_leaf_count(), 2, "genesis and block 1");
        let network = ledger.network();
        let genesis = glass_core::ledger::LedgerRef::genesis_of(&network);
        let inclusion = ledger
            .prove_nullifier_inclusion(&glass_core::claim::deposit::nullifier(&genesis))
            .unwrap();
        assert_eq!(inclusion.block.ordinal, 1);
        assert_eq!(inclusion.record, deposit.record(&network));
        assert_eq!(inclusion.record.publisher, None);
    }
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let faucet = Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
        .await
        .unwrap();
    drop(faucet);
    let saved = std::fs::read(dir.join("faucet/wallet/wallet.bin")).unwrap();
    let payer = glass_wallet::Wallet::from_keyfile_with_prover(&saved, PROVER).unwrap();
    assert_eq!(payer.balance(), Value(3 * WELCOME));
    assert!(matches!(
        payer.received_coins(),
        [glass_core::claim::coin::Received::Deposit(_)]
    ));
    // Opened again, it credits nothing twice.
    let faucet = Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
        .await
        .unwrap();
    let mut user = wallet(&nodes.network).await;
    faucet.queue_welcome(&request(&mut user).await).unwrap();
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    faucet.settle().await;
    assert_eq!(
        user.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(user.balance(), Value(WELCOME));
    drop(faucet);
    let saved = std::fs::read(dir.join("faucet/wallet/wallet.bin")).unwrap();
    let payer = glass_wallet::Wallet::from_keyfile_with_prover(&saved, PROVER).unwrap();
    assert_eq!(payer.balance(), Value(2 * WELCOME));
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A welcome marked delivered can expire while its recipient is offline.
/// Recovery proves the existing coin from current state after another payout and restart,
/// and repeated recovery never creates another transfer or credits it twice.
#[tokio::test]
async fn welcome_recovery_redelivers_expired_proof_without_another_payment() {
    let dir = std::env::temp_dir().join(format!("glass-welcome-expiry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 2 * WELCOME).await;
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let mut recipient = wallet(&nodes.network).await;
    let to = request(&mut recipient).await;
    let opening =
        glass_wallet::request::PaymentRequest::parse(&to, nodes.network.chain, nodes.network.id())
            .unwrap()
            .opening;
    let address = opening.mailbox();
    // The coin proof a stored envelope holds for the recipient.
    let proof_in =
        |envelope: &[u8]| posted_proof(&[&opening.to_bytes()[..], envelope].concat()).unwrap();
    let faucet = Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
        .await
        .unwrap();
    faucet.queue_welcome(&to).unwrap();
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    faucet.settle().await;
    let entries = nodes.courier.list(&address, 0).unwrap();
    // Keep the actual serialized proof, not the earlier announcement.
    let original: Vec<_> = entries
        .iter()
        .map(|entry| {
            proof_in(
                &nodes
                    .courier
                    .fetch(&address, &entry.id, 0)
                    .unwrap()
                    .unwrap(),
            )
        })
        .collect();
    assert!(!original.is_empty());
    let mut later = wallet(&nodes.network).await;
    faucet.queue_welcome(&request(&mut later).await).unwrap();
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    faucet.settle().await;
    assert!(nodes.courier.sweep(u64::MAX).unwrap() > 0);
    assert!(
        recipient
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .is_empty()
    );
    drop(faucet);
    let faucet = Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
        .await
        .unwrap();
    // There is no balance left for another payment. Admission still succeeds,
    // and repeated requests coalesce while waiting for settlement.
    assert_eq!(faucet.queue_welcome(&to), Ok(0));
    assert_eq!(faucet.queue_welcome(&to), Ok(0));
    faucet.settle().await;
    let entries = nodes.courier.list(&address, 0).unwrap();
    assert_eq!(entries.len(), 1);
    let recovered = proof_in(
        &nodes
            .courier
            .fetch(&address, &entries[0].id, 0)
            .unwrap()
            .unwrap(),
    );
    assert!(
        original.contains(&recovered),
        "the coin is handed over again under a prepare proof of its own finalisation, \
         whatever the account finalised since"
    );
    let received = recipient.receive(Origin::Courier).await.unwrap().received;
    assert_eq!(received.len(), 1);
    assert_eq!(recipient.balance(), Value(WELCOME));
    let coin = recipient.history()[0].coin;
    assert_eq!(faucet.queue_welcome(&to), Ok(0));
    faucet.settle().await;
    assert!(
        recipient
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .is_empty()
    );
    assert_eq!(recipient.balance(), Value(WELCOME));
    assert_eq!(recipient.history()[0].coin, coin);
    // Inspect only public transfer metadata; never print the keyfile.
    let saved = std::fs::read(dir.join("faucet/wallet/wallet.bin")).unwrap();
    let payer = glass_wallet::Wallet::from_keyfile_with_prover(&saved, PROVER).unwrap();
    // The genesis deposit, then the one welcome.
    assert_eq!(payer.history().len(), 3);
    assert_eq!(payer.history()[1].coin, coin);
    assert_eq!(payer.balance(), Value(0));
    drop(faucet);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A stalled recovery upload must not hold the wallet or the welcome batch.
#[tokio::test]
async fn slow_recovery_upload_does_not_block_new_welcomes() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Notify;
    let dir = std::env::temp_dir().join(format!("glass-slow-recovery-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 2 * WELCOME).await;
    let gate = Arc::new(AtomicBool::new(false));
    let posts = Arc::new(AtomicUsize::new(0));
    let observed = posts.clone();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (g, s, r) = (gate.clone(), started.clone(), release.clone());
    nodes.network.courier = Some(
        glass_node::testing::spawn_courier_with(nodes.courier.clone(), |router| {
            router.layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let (g, s, r) = (g.clone(), s.clone(), r.clone());
                    let observed = observed.clone();
                    async move {
                        let (parts, body) = req.into_parts();
                        let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                        if posted_proof(&bytes).is_some() {
                            observed.fetch_add(1, Ordering::SeqCst);
                        }
                        if parts.method == axum::http::Method::POST
                            && posted_proof(&bytes).is_some()
                            && g.swap(false, Ordering::SeqCst)
                        {
                            s.notify_one();
                            r.notified().await;
                        }
                        next.run(axum::extract::Request::from_parts(
                            parts,
                            axum::body::Body::from(bytes),
                        ))
                        .await
                    }
                },
            ))
        })
        .await,
    );
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        ..Default::default()
    };
    let faucet = Arc::new(
        Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
            .await
            .unwrap(),
    );
    let mut first = wallet(&nodes.network).await;
    let to = request(&mut first).await;
    faucet.queue_welcome(&to).unwrap();
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    faucet.settle().await;
    gate.store(true, Ordering::SeqCst);
    faucet.queue_welcome(&to).unwrap();
    let worker = faucet.clone();
    let upload = tokio::spawn(async move {
        worker.settle().await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    // A retry received during the upload coalesces with that active recovery.
    faucet.queue_welcome(&to).unwrap();
    let mut second = wallet(&nodes.network).await;
    faucet.queue_welcome(&request(&mut second).await).unwrap();
    let batch =
        tokio::time::timeout(std::time::Duration::from_secs(2), faucet.pay_welcomes()).await;
    release.notify_one();
    upload.await.unwrap();
    assert!(
        batch.is_ok(),
        "new payment must proceed while a proof upload is stalled"
    );
    nodes.flush_and_scan().await;
    faucet.settle().await;
    assert_eq!(
        second
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .len(),
        1
    );
    assert_eq!(
        first.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(first.balance(), Value(WELCOME));
    faucet.settle().await;
    assert_eq!(
        posts.load(Ordering::SeqCst),
        3,
        "no replay of the acknowledged recovery"
    );
    drop(faucet);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A failed recovery of an old transfer must not capture or delay a later
/// login payout to that same recipient address.
#[tokio::test]
async fn an_active_recovery_does_not_delay_a_later_payment_to_the_same_address() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = std::env::temp_dir().join(format!(
        "glass-recovery-same-address-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), AMOUNT + WELCOME).await;
    let reject = Arc::new(AtomicBool::new(false));
    let gate = reject.clone();
    nodes.network.courier = Some(
        glass_node::testing::spawn_courier_with(nodes.courier.clone(), |router| {
            router.layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let gate = gate.clone();
                    async move {
                        let (parts, body) = req.into_parts();
                        let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                        if gate.load(Ordering::SeqCst)
                            && posted_proof(&bytes)
                                .is_some_and(|proof| proof.coin.amount == Value(WELCOME))
                        {
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        next.run(axum::extract::Request::from_parts(
                            parts,
                            axum::body::Body::from(bytes),
                        ))
                        .await
                    }
                },
            ))
        })
        .await,
    );
    let provider = spawn_router(provider_router(Provider::default())).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let section = campaign(FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        github: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{provider}/authorize")),
            token_url: Some(format!("{provider}/token")),
            userinfo_url: Some(format!("{provider}/user")),
            ..Default::default()
        },
        ..Default::default()
    });
    let faucet = Arc::new(
        Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
            .await
            .unwrap(),
    );
    let router = glass_cli::faucet::router(faucet.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let browser = Browser {
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        faucet: url,
    };
    let mut recipient = wallet(&nodes.network).await;
    let to = request(&mut recipient).await;
    faucet.queue_welcome(&to).unwrap();
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    faucet.settle().await;
    assert_eq!(
        recipient
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .len(),
        1
    );
    reject.store(true, Ordering::SeqCst);
    faucet.queue_welcome(&to).unwrap();
    faucet.settle().await;
    assert_eq!(browser.claim(&recipient, &to, 1).await, "paid");
    nodes.flush_and_scan().await;
    faucet.settle().await;
    assert_eq!(
        recipient
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .len(),
        1,
        "deliver the later claim while recovery of the old welcome keeps failing"
    );
    assert_eq!(recipient.balance(), Value(AMOUNT + WELCOME));
    let mut expected: Vec<_> = recipient
        .history()
        .iter()
        .map(|transfer| hex::encode(transfer.coin))
        .collect();
    expected.sort_unstable();
    assert_eq!(expected.len(), 2);
    assert_eq!(
        faucet.queue_welcome_receipt(&to, 0).unwrap().payment_coins,
        Some(expected),
        "a completed daily claim does not replace the welcome in the recovery target set"
    );
    reject.store(false, Ordering::SeqCst);
    faucet.settle().await;
    assert!(
        recipient
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .is_empty()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn recovery_gets_a_turn_before_the_normal_delivery_backlog() {
    let dir = std::env::temp_dir().join(format!("glass-recovery-priority-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 3 * WELCOME).await;
    let uploads = Arc::new(StdMutex::new(Vec::new()));
    let observed = uploads.clone();
    nodes.network.courier = Some(
        glass_node::testing::spawn_courier_with(nodes.courier.clone(), |router| {
            router.layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let observed = observed.clone();
                    async move {
                        let (parts, body) = req.into_parts();
                        let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                        if let Some(proof) = posted_proof(&bytes) {
                            let delayed = {
                                let mut uploads = observed.lock().unwrap();
                                uploads.push(proof.opening.path.index);
                                uploads.len() == 2 && proof.opening.path.index == 0
                            };
                            if delayed {
                                tokio::time::sleep(std::time::Duration::from_secs(6)).await;
                            }
                        }
                        next.run(axum::extract::Request::from_parts(
                            parts,
                            axum::body::Body::from(bytes),
                        ))
                        .await
                    }
                },
            ))
        })
        .await,
    );
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let faucet = Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
        .await
        .unwrap();
    let mut first = wallet(&nodes.network).await;
    let to = request(&mut first).await;
    faucet.queue_welcome(&to).unwrap();
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    faucet.settle().await;
    let mut later = Vec::new();
    for _ in 0..2 {
        let mut other = wallet(&nodes.network).await;
        let request = request(&mut other).await;
        faucet.queue_welcome(&request).unwrap();
        later.push(request);
    }
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    faucet.queue_welcome(&to).unwrap();
    // This request waits behind the six-second replay. Its payout is already
    // confirmed, so normal delivery must handle it even before recovery's turn.
    faucet.queue_welcome(&later[0]).unwrap();
    faucet.settle().await;
    let uploads = uploads.lock().unwrap();
    assert_eq!(uploads.len(), 4);
    assert_eq!(
        &uploads[..2],
        &[0, 0],
        "recover the original payment before uploading the normal backlog"
    );
    let mut normal = uploads[2..].to_vec();
    normal.sort_unstable();
    assert_eq!(
        normal,
        // The two later welcomes share one Send, slots 0 and 1.
        vec![0, 1],
        "normal delivery gets a turn in the same pass"
    );
    drop(uploads);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn ordinary_delivery_drains_without_a_turn_limit_when_no_recovery_waits() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = std::env::temp_dir().join(format!("glass-normal-drain-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 2 * WELCOME).await;
    let slow_first = Arc::new(AtomicBool::new(true));
    nodes.network.courier = Some(
        glass_node::testing::spawn_courier_with(nodes.courier.clone(), |router| {
            router.layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let slow_first = slow_first.clone();
                    async move {
                        let (parts, body) = req.into_parts();
                        let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                        if posted_proof(&bytes).is_some()
                            && slow_first.swap(false, Ordering::SeqCst)
                        {
                            tokio::time::sleep(std::time::Duration::from_secs(6)).await;
                        }
                        next.run(axum::extract::Request::from_parts(
                            parts,
                            axum::body::Body::from(bytes),
                        ))
                        .await
                    }
                },
            ))
        })
        .await,
    );
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let faucet = Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
        .await
        .unwrap();
    let mut first = wallet(&nodes.network).await;
    let mut second = wallet(&nodes.network).await;
    faucet.queue_welcome(&request(&mut first).await).unwrap();
    faucet.queue_welcome(&request(&mut second).await).unwrap();
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    // One pass must deliver both, despite the first upload taking six seconds.
    faucet.settle().await;
    assert_eq!(
        first.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(
        second
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .len(),
        1
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A faucet with a GitHub login at `provider`, serving on a local port, and
/// a browser for it. The section opens the same faucet again after a stop.
async fn serving(
    network: &Network,
    dir: &std::path::Path,
    provider: &str,
    deposit: GenesisDeposit,
) -> (
    Arc<Faucet>,
    FaucetSection,
    Browser,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let section = campaign(FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        github: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{provider}/authorize")),
            token_url: Some(format!("{provider}/token")),
            userinfo_url: Some(format!("{provider}/user")),
            ..Default::default()
        },
        ..Default::default()
    });
    let faucet = Arc::new(
        Faucet::open(network.clone(), PROVER, &section, Some(deposit))
            .await
            .unwrap(),
    );
    let router = glass_cli::faucet::router(faucet.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let browser = Browser {
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        faucet: url,
    };
    (faucet, section, browser, server)
}

/// A faucet killed while a claim's payout is being published has saved the
/// coin and publishes it after the restart. The token that paid for it is
/// spent all the same: the claim's retry, which saw only a lost connection,
/// is not paid a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_cut_short_while_publishing_is_not_paid_again_after_a_restart() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-killed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 3 * AMOUNT).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    // A publisher that takes a request and never answers: the faucet is
    // stopped while it waits, as a kill or a redeploy would stop it.
    let arrived = Arc::new(tokio::sync::Notify::new());
    let stalled = spawn_router(Router::new().fallback({
        let arrived = arrived.clone();
        move || {
            arrived.notify_one();
            std::future::pending::<()>()
        }
    }))
    .await;
    let mut stalling = nodes.network.clone();
    stalling.publisher = stalled;
    let (faucet, section, browser, server) = serving(&stalling, &dir, &provider, deposit).await;

    let mut alice = wallet(&nodes.network).await;
    let to = request(&mut alice).await;
    assert_eq!(
        browser.join(&alice, 1).await,
        "https://app.test/?faucet=issued&provider=github"
    );
    let token = browser.token(&alice, FIRST).await;
    let claim = tokio::spawn({
        let (faucet, token, to) = (faucet.clone(), token.clone(), to.clone());
        async move { faucet.redeem(&token, &to).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), arrived.notified())
        .await
        .expect("the payout reaches the publisher");
    for task in [claim.abort_handle(), server.abort_handle()] {
        task.abort();
    }
    let _ = (claim.await, server.await);
    // The browser's open connections keep the server's handle on the
    // faucet: closed with it, they let go, and the faucet's files unlock.
    drop(browser);
    let stopped = async {
        while Arc::strong_count(&faucet) > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), stopped)
        .await
        .expect("the faucet is stopped");
    drop(faucet);
    assert_eq!(spent(&dir), 0);

    // Restarted, the faucet publishes the coin it had saved, and the claim's
    // retry finds its token spent.
    let faucet = Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
        .await
        .unwrap();
    faucet.settle().await;
    nodes.flush_and_scan().await;
    faucet.settle().await;
    assert_eq!(faucet.redeem(&token, &to).await, Redeemed::Spent);
    assert_eq!(spent(&dir), 1);
    // One coin, the one the first claim made.
    assert_eq!(
        alice.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(alice.balance(), Value(AMOUNT));
    drop(faucet);

    // A secret without one of its records, as earlier releases left a
    // window until its first sign-in or claim: a start makes the record,
    // empty. It cannot tell that from a restore that lost the record, which
    // the mainnet faucet's unit refuses before it starts
    // (deploy/mainnet/check-faucet-records.py).
    let wallet_dir = dir.join("faucet/wallet");
    let [key, issued, spent_file] =
        ["tokens.key", "issued.json", "spent.json"].map(|name| wallet_dir.join(name));
    let open = || Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit));
    for lost in [&spent_file, &issued] {
        let kept = std::fs::read(lost).unwrap();
        std::fs::remove_file(lost).unwrap();
        drop(open().await.unwrap());
        assert!(lost.exists());
        assert_ne!(std::fs::read(lost).unwrap(), kept);
        std::fs::write(lost, kept).unwrap();
    }
    // The records without the secret they were made under: a new secret
    // would let the account enrol again.
    let secret = std::fs::read(&key).unwrap();
    std::fs::remove_file(&key).unwrap();
    let refused = open()
        .await
        .err()
        .expect("a start refuses records without their secret");
    assert!(
        format!("{refused:#}").contains("restore tokens.key, issued.json and spent.json"),
        "{refused:#}"
    );
    assert!(!key.exists());
    std::fs::write(&key, &secret).unwrap();
    // Restored together, the faucet starts and the token stays spent.
    let faucet = open().await.unwrap();
    assert_eq!(faucet.redeem(&token, &to).await, Redeemed::Spent);
    drop(faucet);

    // A lost welcome record counts all the wallet has paid as welcomes:
    // never less than they paid.
    let welcomed = wallet_dir.join("welcomed.json");
    assert_eq!(std::fs::read_to_string(&welcomed).unwrap(), "0");
    std::fs::remove_file(&welcomed).unwrap();
    drop(open().await.unwrap());
    assert_eq!(
        std::fs::read_to_string(&welcomed).unwrap(),
        AMOUNT.to_string()
    );

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A claim whose token cannot be put on record is not paid: a coin made for
/// a token the record does not hold would be paid again after a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_is_not_paid_when_its_token_cannot_be_recorded() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-unrecorded-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 3 * AMOUNT).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    let (faucet, _, browser, _) = serving(&nodes.network, &dir, &provider, deposit).await;
    let balance = || async { browser.status().await["balance"].as_u64().unwrap() };

    let mut alice = wallet(&nodes.network).await;
    let to = request(&mut alice).await;
    assert_eq!(
        browser.join(&alice, 1).await,
        "https://app.test/?faucet=issued&provider=github"
    );
    let token = browser.token(&alice, FIRST).await;
    // The record is written to a temporary file beside it and renamed: a
    // directory in that file's place fails every write of the record, and
    // of nothing else.
    let blocked = dir.join("faucet/wallet/spent.json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    assert_eq!(
        browser.redeem(&token, &to).await,
        (StatusCode::BAD_GATEWAY, "failed".into())
    );
    assert_eq!(balance().await, 3 * AMOUNT, "no coin was made");
    // The token is kept: once the record can be written, it is paid.
    std::fs::remove_dir(&blocked).unwrap();
    assert_eq!(
        browser.redeem(&token, &to).await,
        (StatusCode::OK, "paid".into())
    );
    assert_eq!(balance().await, 2 * AMOUNT);
    assert_eq!(spent(&dir), 1);
    nodes.flush_and_scan().await;
    faucet.settle().await;
    assert_eq!(
        alice.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// With local delivery on, a claim that ratchets on the last payout
/// itself starts delivering that payout's proof: its payee is credited with
/// no settlement or retry pass run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claims_ratchet_starts_delivering_the_landed_payout() {
    let dir =
        std::env::temp_dir().join(format!("glass-faucet-claim-ratchet-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 3 * AMOUNT).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    let (faucet, _, browser, _) = serving(&nodes.network, &dir, &provider, deposit).await;
    let courier = nodes.network.courier.as_deref().unwrap();
    let addr = courier
        .strip_prefix("http://")
        .unwrap()
        .trim_end_matches('/')
        .parse()
        .unwrap();
    faucet.enable_local_delivery(addr).await.unwrap();

    let mut alice = wallet(&nodes.network).await;
    let to = request(&mut alice).await;
    assert_eq!(
        browser.join(&alice, 1).await,
        "https://app.test/?faucet=issued&provider=github"
    );
    let token = browser.token(&alice, FIRST).await;
    assert_eq!(
        browser.redeem(&token, &to).await,
        (StatusCode::OK, "paid".into())
    );
    nodes.flush_and_scan().await;
    // Bob's claim ratchets on Alice's payout, which has landed.
    let mut bob = wallet(&nodes.network).await;
    let to = request(&mut bob).await;
    assert_eq!(
        browser.join(&bob, 2).await,
        "https://app.test/?faucet=issued&provider=github"
    );
    let token = browser.token(&bob, FIRST).await;
    assert_eq!(
        browser.redeem(&token, &to).await,
        (StatusCode::OK, "paid".into())
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while alice
        .receive(Origin::Courier)
        .await
        .unwrap()
        .received
        .is_empty()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the claim's ratchet delivers the landed payout"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(alice.balance(), Value(AMOUNT));

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A ratchet worker's group is released to the ordinary retry pass once it
/// is recorded: with seventeen payouts, the first upload refused and the
/// seventeenth stalled, a full pass meanwhile delivers the refused payout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorded_group_returns_its_failed_payouts_to_the_retry_pass() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;
    const PAYOUTS: usize = 17;
    let dir =
        std::env::temp_dir().join(format!("glass-faucet-group-release-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), PAYOUTS as u64 * WELCOME).await;
    let posts = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (p, s, r) = (posts.clone(), started.clone(), release.clone());
    let courier = glass_node::testing::spawn_courier_with(nodes.courier.clone(), |router| {
        router.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let (p, s, r) = (p.clone(), s.clone(), r.clone());
                async move {
                    let (parts, body) = req.into_parts();
                    let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                    if posted_proof(&bytes).is_some() {
                        match p.fetch_add(1, Ordering::SeqCst) {
                            0 => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                            n if n == PAYOUTS - 1 => {
                                s.notify_one();
                                r.notified().await;
                            }
                            _ => {}
                        }
                    }
                    next.run(axum::extract::Request::from_parts(
                        parts,
                        axum::body::Body::from(bytes),
                    ))
                    .await
                }
            },
        ))
    })
    .await;
    nodes.network.courier = Some(courier.clone());
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let faucet = Arc::new(
        Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
            .await
            .unwrap(),
    );
    let addr = courier
        .strip_prefix("http://")
        .unwrap()
        .trim_end_matches('/')
        .parse()
        .unwrap();
    faucet.enable_local_delivery(addr).await.unwrap();
    let mut recipients = Vec::new();
    for _ in 0..PAYOUTS {
        let mut recipient = wallet(&nodes.network).await;
        faucet
            .queue_welcome(&request(&mut recipient).await)
            .unwrap();
        recipients.push(recipient);
    }
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    // The ratchet starts the worker, which owns every payout meanwhile.
    faucet.settle().await;
    tokio::time::timeout(std::time::Duration::from_secs(30), started.notified())
        .await
        .expect("the worker reaches the last upload");
    // The first group is recorded and the last upload stalls: a full pass
    // retries the refused payout.
    faucet.settle().await;
    let mut received = 0;
    for recipient in &mut recipients {
        received += recipient
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .len();
    }
    assert_eq!(received, PAYOUTS - 1, "only the stalled upload is pending");
    release.notify_one();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while received < PAYOUTS {
        assert!(
            std::time::Instant::now() < deadline,
            "the stalled upload completes"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        for recipient in &mut recipients {
            received += recipient
                .receive(Origin::Courier)
                .await
                .unwrap()
                .received
                .len();
        }
    }
    assert_eq!(received, PAYOUTS);
    assert_eq!(posts.load(Ordering::SeqCst), PAYOUTS + 1);
    drop(faucet);
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// How many coins each of `payees` takes from its courier now.
async fn received(payees: &mut [WalletService<NetworkProver>]) -> Vec<usize> {
    let mut counts = Vec::with_capacity(payees.len());
    for payee in payees {
        counts.push(payee.receive(Origin::Courier).await.unwrap().received.len());
    }
    counts
}

/// The statuses of the payouts the faucet in `dir` has saved, oldest
/// first: public transfer metadata only, never the keyfile itself.
fn payout_statuses(dir: &std::path::Path) -> Vec<glass_wallet::Status> {
    let saved = std::fs::read(dir.join("faucet/wallet/wallet.bin")).unwrap();
    let payer = glass_wallet::Wallet::from_keyfile_with_prover(&saved, PROVER).unwrap();
    payer
        .history()
        .iter()
        .filter(|t| t.direction == glass_wallet::Direction::Sent)
        .map(|t| t.status)
        .collect()
}

/// The mailbox address of a request.
fn address_of(request: &str, network: &Network) -> [u8; 32] {
    glass_wallet::request::PaymentRequest::parse(request, network.chain, network.id())
        .unwrap()
        .opening
        .address()
        .0
}

/// The mailbox address a courier post is for, if it is a coin proof to a
/// mailbox `request` issued.
fn posted_to(body: &[u8]) -> Option<[u8; 32]> {
    posted_proof(body)?;
    let opening = glass_core::resource::id::MailboxOpening::from_bytes(body.first_chunk::<64>()?);
    Some(opening.ok()?.address().0)
}

/// Without local delivery no ratchet starts a worker: confirmed claim
/// payouts wait for the ordinary retry pass ([`Faucet::settle`]), and one
/// pass delivers them all, a group for each sigil. A payout the courier
/// refuses is left `DeliveryFailed` while the others are delivered, and the
/// next pass delivers it. A `503` sets no backoff (only a full mailbox or a
/// rate limit does, 15 s on the faucet's system clock, which a test cannot
/// set), so the next pass may retry at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_wait_for_the_retry_pass_which_delivers_a_refused_payout_next_time() {
    use glass_wallet::Status::{Delivered, DeliveryFailed};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = std::env::temp_dir().join(format!("glass-faucet-retry-pass-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 3 * AMOUNT).await;
    let posts = Arc::new(AtomicUsize::new(0));
    let p = posts.clone();
    nodes.network.courier = Some(
        glass_node::testing::spawn_courier_with(nodes.courier.clone(), |router| {
            router.layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let p = p.clone();
                    async move {
                        let (parts, body) = req.into_parts();
                        let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                        // The first coin proof posted is refused.
                        if posted_proof(&bytes).is_some() && p.fetch_add(1, Ordering::SeqCst) == 0 {
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        next.run(axum::extract::Request::from_parts(
                            parts,
                            axum::body::Body::from(bytes),
                        ))
                        .await
                    }
                },
            ))
        })
        .await,
    );
    let provider = spawn_router(provider_router(Provider::default())).await;
    let (faucet, _, browser, _) = serving(&nodes.network, &dir, &provider, deposit).await;
    let mut payees = Vec::new();
    for user in 1..=3 {
        let mut payee = wallet(&nodes.network).await;
        let to = request(&mut payee).await;
        assert_eq!(browser.claim(&payee, &to, user).await, "paid");
        // Each payout lands before the next claim ratchets on it.
        nodes.flush_and_scan().await;
        payees.push(payee);
    }
    assert_eq!(
        posts.load(Ordering::SeqCst),
        0,
        "no ratchet starts a worker"
    );
    assert_eq!(received(&mut payees).await, [0, 0, 0]);

    faucet.settle().await;
    // The pass goes in history order: the first claim's payout is refused.
    assert_eq!(received(&mut payees).await, [0, 1, 1]);
    assert_eq!(
        payout_statuses(&dir),
        [DeliveryFailed, Delivered, Delivered]
    );
    assert_eq!(posts.load(Ordering::SeqCst), 3);

    faucet.settle().await;
    assert_eq!(received(&mut payees).await, [1, 0, 0]);
    for payee in &payees {
        assert_eq!(payee.balance(), Value(AMOUNT));
    }
    assert_eq!(payout_statuses(&dir), [Delivered; 3]);
    assert_eq!(
        posts.load(Ordering::SeqCst),
        4,
        "only the refused payout again"
    );

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A normal pass told to yield to recovery after its group's first upload
/// keeps the group's other handoffs, prepared and never uploaded, and the
/// next pass posts them: each payout is posted once. Whether that pass
/// proved again is not visible here (the faucet's Mock prover counts
/// nothing); `a_kept_delivery_batch_posts_prepared_handoffs_without_proving_again`
/// in the wallet service's tests counts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_that_yields_leaves_its_prepared_handoffs_to_the_next() {
    yielded_handoffs(false).await;
}

/// The handoffs a yielding pass kept are only in memory: a faucet opened
/// again on the same data directory proves those payouts afresh and
/// delivers them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn payouts_whose_kept_handoffs_a_restart_lost_are_delivered() {
    yielded_handoffs(true).await;
}

async fn yielded_handoffs(restart: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;
    let dir = std::env::temp_dir().join(format!(
        "glass-faucet-kept-{restart}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 4 * WELCOME).await;
    let posted = Arc::new(StdMutex::new(Vec::new()));
    let hold = Arc::new(AtomicBool::new(false));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (o, h, s, r) = (
        posted.clone(),
        hold.clone(),
        started.clone(),
        release.clone(),
    );
    nodes.network.courier = Some(
        glass_node::testing::spawn_courier_with(nodes.courier.clone(), |router| {
            router.layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let (o, h, s, r) = (o.clone(), h.clone(), s.clone(), r.clone());
                    async move {
                        let (parts, body) = req.into_parts();
                        let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                        if let Some(address) = posted_to(&bytes) {
                            o.lock().unwrap().push(address);
                            if h.swap(false, Ordering::SeqCst) {
                                s.notify_one();
                                r.notified().await;
                            }
                        }
                        next.run(axum::extract::Request::from_parts(
                            parts,
                            axum::body::Body::from(bytes),
                        ))
                        .await
                    }
                },
            ))
        })
        .await,
    );
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let network = nodes.network.clone();
    let open = || Faucet::open(network.clone(), PROVER, &section, Some(deposit));
    let mut faucet = Arc::new(open().await.unwrap());
    // A welcome delivered: asked for again, it is recovery work.
    let mut first = wallet(&nodes.network).await;
    let first_to = request(&mut first).await;
    faucet.queue_welcome(&first_to).unwrap();
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    faucet.settle().await;
    assert_eq!(received(std::slice::from_mut(&mut first)).await, [1]);
    // Three welcomes on one sigil: one group, under one proof.
    let mut payees = Vec::new();
    let mut addresses = Vec::new();
    for _ in 0..3 {
        let mut payee = wallet(&nodes.network).await;
        let to = request(&mut payee).await;
        faucet.queue_welcome(&to).unwrap();
        addresses.push(address_of(&to, &nodes.network));
        payees.push(payee);
    }
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;

    hold.store(true, Ordering::SeqCst);
    let pass = tokio::spawn({
        let faucet = faucet.clone();
        async move { faucet.settle().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), started.notified())
        .await
        .expect("the pass uploads its group's first handoff");
    // Recovery is asked for, and the upload is held past the pass's turn
    // (five seconds from before its first upload, on a monotonic clock):
    // the pass ends after that upload, posting no more of its group.
    faucet.queue_welcome(&first_to).unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    release.notify_one();
    pass.await.unwrap();
    assert_eq!(
        received(&mut payees).await.iter().sum::<usize>(),
        1,
        "the pass yields after its first upload"
    );
    assert_eq!(posted.lock().unwrap().len(), 2);

    if restart {
        drop(faucet);
        faucet = Arc::new(open().await.unwrap());
    }
    faucet.settle().await;
    assert_eq!(received(&mut payees).await.iter().sum::<usize>(), 2);
    for payee in &payees {
        assert_eq!(payee.balance(), Value(WELCOME));
    }
    // The uploaded handoff is not posted again; the two kept are posted.
    let posted = posted.lock().unwrap().clone();
    for address in &addresses {
        assert_eq!(posted.iter().filter(|a| *a == address).count(), 1);
    }
    // Recovery replays the first welcome (before a restart, which forgets
    // the request) and credits it no second time.
    let first_address = address_of(&first_to, &nodes.network);
    let replays = posted.iter().filter(|a| **a == first_address).count();
    assert_eq!(replays, if restart { 1 } else { 2 });
    assert_eq!(received(std::slice::from_mut(&mut first)).await, [0]);
    assert_eq!(first.balance(), Value(WELCOME));
    drop(faucet);
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// The background loop settles with [`Faucet::settle`]'s first step, whose
/// ratchet, with local delivery on, hands a landed sigil's payouts to the
/// worker: the settlement returns while the worker's first upload is held,
/// its retry pass posts none of those payouts meanwhile, and once released
/// the worker delivers and records them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settling_with_local_delivery_leaves_landed_payouts_to_the_worker() {
    use glass_wallet::Status::Delivered;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;
    let dir =
        std::env::temp_dir().join(format!("glass-faucet-settle-worker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 2 * WELCOME).await;
    let posts = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (stored, mut stores) = tokio::sync::mpsc::unbounded_channel();
    let (p, s, r) = (posts.clone(), started.clone(), release.clone());
    let courier = glass_node::testing::spawn_courier_with(nodes.courier.clone(), |router| {
        router.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let (p, s, r, stored) = (p.clone(), s.clone(), r.clone(), stored.clone());
                async move {
                    let (parts, body) = req.into_parts();
                    let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                    let proof = posted_proof(&bytes).is_some();
                    if proof && p.fetch_add(1, Ordering::SeqCst) == 0 {
                        s.notify_one();
                        r.notified().await;
                    }
                    let response = next
                        .run(axum::extract::Request::from_parts(
                            parts,
                            axum::body::Body::from(bytes),
                        ))
                        .await;
                    if proof {
                        let _ = stored.send(());
                    }
                    response
                }
            },
        ))
    })
    .await;
    nodes.network.courier = Some(courier.clone());
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let faucet = Arc::new(
        Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
            .await
            .unwrap(),
    );
    let addr = courier
        .strip_prefix("http://")
        .unwrap()
        .trim_end_matches('/')
        .parse()
        .unwrap();
    faucet.enable_local_delivery(addr).await.unwrap();
    let mut payees = Vec::new();
    for _ in 0..2 {
        let mut payee = wallet(&nodes.network).await;
        faucet.queue_welcome(&request(&mut payee).await).unwrap();
        payees.push(payee);
    }
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;

    tokio::time::timeout(std::time::Duration::from_secs(30), faucet.settle())
        .await
        .expect("the settlement does not wait on the worker's uploads");
    tokio::time::timeout(std::time::Duration::from_secs(30), started.notified())
        .await
        .expect("the worker posts the landed payouts");
    assert_eq!(
        posts.load(Ordering::SeqCst),
        1,
        "the retry pass skips the payouts the worker holds"
    );
    assert_eq!(received(&mut payees).await, [0, 0]);
    release.notify_one();
    for _ in 0..2 {
        tokio::time::timeout(std::time::Duration::from_secs(30), stores.recv())
            .await
            .expect("the worker posts the second payout")
            .unwrap();
    }
    assert_eq!(received(&mut payees).await, [1, 1]);
    // The worker holds the faucet until it has recorded its group.
    let finished = async {
        while Arc::strong_count(&faucet) > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), finished)
        .await
        .expect("the worker exits");
    assert_eq!(payout_statuses(&dir), [Delivered; 2]);
    faucet.settle().await;
    assert_eq!(posts.load(Ordering::SeqCst), 2, "nothing is posted again");
    drop(faucet);
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// The faucet's own request takes coins sent back: its loop pulls them from
/// its courier and they count towards what it can pay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coins_paid_to_the_faucets_own_request_are_received() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-request-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 1_000).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let section = FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        ..Default::default()
    };
    let faucet = Arc::new(
        Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
            .await
            .unwrap(),
    );
    let router = glass_cli::faucet::router(faucet.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let browser = Browser {
        http: reqwest::Client::new(),
        faucet: url,
    };

    // `/status` gives a request for any amount on the faucet's courier.
    let mut alice = wallet(&nodes.network).await;
    let request = alice
        .parse_request(browser.status().await["request"].as_str().unwrap())
        .unwrap();
    assert_eq!(request.amount, None);
    assert_eq!(request.courier, nodes.network.courier);
    alice.mint(Value(10)).await.unwrap();
    alice
        .pay(
            vec![Recipient {
                to: request,
                amount: Some(Value(3)),
                destination: None,
                tell_sender: false,
                intent: None,
                attach_card: None,
                expect: None,
                require_unpaid: false,
                listed: None,
                note: None,
            }],
            std::time::Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    faucet.settle().await;
    assert_eq!(browser.status().await["balance"], 1_003);

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A pull can save a coin sent back to the faucet and then fail to fetch a
/// later entry of its mailbox, and so return an error: `/status` gives the
/// balance the faucet's wallet saved all the same, and goes on giving it
/// after a later pull that finds nothing new.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_gives_the_balance_saved_when_a_pull_fails_after_a_coin() {
    use axum::response::IntoResponse;
    let dir = std::env::temp_dir().join(format!("glass-faucet-partial-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (mut nodes, deposit) = funded(&dir, &dir.join("faucet"), 1_000).await;
    // The faucet's courier, failing a fetch of the entry `blocked` names.
    let blocked: Arc<StdMutex<Option<String>>> = Arc::default();
    let courier = glass_node::testing::spawn_courier_with(nodes.courier.clone(), {
        let blocked = blocked.clone();
        move |router| {
            router.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let refused = request.method() == axum::http::Method::GET
                        && blocked.lock().unwrap().as_deref() == Some(request.uri().path());
                    async move {
                        if refused {
                            StatusCode::SERVICE_UNAVAILABLE.into_response()
                        } else {
                            next.run(request).await
                        }
                    }
                },
            ))
        }
    })
    .await;
    let network = Network {
        courier: Some(courier),
        ..nodes.network.clone()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let section = FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        ..Default::default()
    };
    let faucet = Arc::new(
        Faucet::open(network, PROVER, &section, Some(deposit))
            .await
            .unwrap(),
    );
    let router = glass_cli::faucet::router(faucet.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let browser = Browser {
        http: reqwest::Client::new(),
        faucet: url,
    };
    let balance = || async { browser.status().await["balance"].as_u64().unwrap() };
    assert_eq!(balance().await, 1_000);

    // Alice sends 3 back; after her coin the mailbox holds an entry whose
    // fetch fails.
    let mut alice = wallet(&nodes.network).await;
    let request = alice
        .parse_request(browser.status().await["request"].as_str().unwrap())
        .unwrap();
    alice.mint(Value(10)).await.unwrap();
    alice
        .pay(
            vec![Recipient {
                to: request.clone(),
                amount: Some(Value(3)),
                destination: None,
                tell_sender: false,
                intent: None,
                attach_card: None,
                expect: None,
                require_unpaid: false,
                listed: None,
                note: None,
            }],
            std::time::Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let later = nodes
        .courier
        .post(&request.mailbox(), b"not a message", now)
        .unwrap();
    *blocked.lock().unwrap() = Some(format!(
        "/{}/{}",
        hex::encode(request.mailbox().0),
        hex::encode(later.id)
    ));
    nodes.flush_and_scan().await;
    // The pull saves the coin, then fails on the later entry.
    faucet.settle().await;
    assert_eq!(balance().await, 1_003);
    // The next pull finds nothing new.
    *blocked.lock().unwrap() = None;
    faucet.settle().await;
    assert_eq!(balance().await, 1_003);

    drop(faucet);
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A welcome payout whose save fails, storage then unreadable, stays in the
/// faucet's memory, and `/status` keeps the balance it gave, since nothing is
/// known saved. The next background cycle publishes the payout, saving its
/// debit, and the sigil has yet to land, so the ratchet is pending: `/status`
/// gives the balance saved all the same, read back at the end of every
/// cycle whatever it did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_gives_the_balance_a_publish_saved_while_its_ratchet_is_pending() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-pending-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (nodes, deposit) = funded(&dir, &dir.join("faucet"), 1_000).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let section = FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let faucet = Arc::new(
        Faucet::open(nodes.network.clone(), PROVER, &section, Some(deposit))
            .await
            .unwrap(),
    );
    let router = glass_cli::faucet::router(faucet.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let browser = Browser {
        http: reqwest::Client::new(),
        faucet: url,
    };
    let balance = || async { browser.status().await["balance"].as_u64().unwrap() };
    assert_eq!(balance().await, 1_000);

    // A directory where the keyfile was: a save cannot be renamed onto it,
    // and storage cannot be read.
    let keyfile = dir.join("faucet").join("wallet").join("wallet.bin");
    let stored = std::fs::read(&keyfile).unwrap();
    std::fs::remove_file(&keyfile).unwrap();
    std::fs::create_dir(&keyfile).unwrap();
    std::fs::write(keyfile.join("in the way"), b"").unwrap();
    let mut payee = wallet(&nodes.network).await;
    faucet.queue_welcome(&request(&mut payee).await).unwrap();
    faucet.pay_welcomes().await;
    assert_eq!(balance().await, 1_000);

    // Storage is back. The cycle publishes the payout, which is saved, and
    // its sigil has not landed.
    std::fs::remove_dir_all(&keyfile).unwrap();
    std::fs::write(&keyfile, &stored).unwrap();
    faucet.settle().await;
    assert_eq!(balance().await, 1_000 - WELCOME);
    let saved =
        glass_wallet::Wallet::from_keyfile_with_prover(&std::fs::read(&keyfile).unwrap(), PROVER)
            .unwrap();
    assert_eq!(saved.balance(), Value(1_000 - WELCOME));
    assert!(saved.ratchet_pending());

    drop(faucet);
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// The bridge a withdrawal sign-in here is for.
const AUDIENCE: &str = "https://bridge.test";
/// The post secret of the wallet that signs in.
const POST_SECRET: [u8; 32] = [7; 32];

/// A faucet with no campaign, serving the withdrawal sign-in `withdrawals`
/// with X and GitHub logins at the mock `provider`.
struct Withdrawing {
    faucet: Arc<Faucet>,
    server: tokio::task::JoinHandle<()>,
    browser: Browser,
}

impl Withdrawing {
    fn section(
        data_dir: PathBuf,
        provider: &str,
        withdrawals: WithdrawalsSection,
    ) -> FaucetSection {
        let login = |user_info: &str, auth: &str| ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{provider}{auth}")),
            token_url: Some(format!("{provider}/token")),
            userinfo_url: Some(format!("{provider}{user_info}")),
            ..Default::default()
        };
        FaucetSection {
            app: Some("https://app.test/".into()),
            data_dir: Some(data_dir),
            created_before: Some(date(today())),
            github: ProviderSection {
                graphql_url: Some(format!("{provider}/graphql")),
                ..login("/user", "/authorize")
            },
            x: login("/x/user", "/x/authorize"),
            withdrawals: WithdrawalsSection {
                audience: Some(AUDIENCE.into()),
                epoch: Some("test".into()),
                key: Some("05".repeat(32)),
                ..withdrawals
            },
            ..Default::default()
        }
    }

    async fn start(nodes: &Nodes, section: FaucetSection) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let section = FaucetSection {
            url: Some(url.clone()),
            ..section
        };
        let faucet = Arc::new(
            Faucet::open(nodes.network.clone(), PROVER, &section, None)
                .await
                .unwrap(),
        );
        let router = glass_cli::faucet::router(faucet.clone());
        Self {
            faucet,
            server: tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
            browser: Browser {
                http: reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .unwrap(),
                faucet: url,
            },
        }
    }

    /// Stop it, letting go of its files.
    async fn stop(self) {
        self.server.abort();
        let _ = self.server.await;
        drop(self.browser);
        let stopped = async {
            while Arc::strong_count(&self.faucet) > 1 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), stopped)
            .await
            .expect("the faucet is stopped");
    }

    /// Start a sign-in with `provider` as `user`: the cookie and callback.
    async fn begin(&self, provider: &str, user: u64) -> (String, String) {
        let Browser { http, faucet } = &self.browser;
        let code = glass_node::gate::post_code(&POST_SECRET);
        let response = http
            .get(format!("{faucet}/withdraw/login/{provider}?code={code}"))
            .header("sec-fetch-site", "same-origin")
            .send()
            .await
            .unwrap();
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        let cookie = cookie.split(';').next().unwrap().to_owned();
        let authorize = format!("{}&user={user}", location(&response));
        let response = http.get(authorize).send().await.unwrap();
        (cookie, location(&response))
    }

    /// Sign in with `provider` as `user`: what the app gets back.
    async fn sign_in(&self, provider: &str, user: u64) -> HashMap<String, String> {
        let (cookie, callback) = self.begin(provider, user).await;
        self.fragment(&callback, &cookie).await
    }

    /// Sign in to the campaign with `provider` as `user`, for the token
    /// requests of a wallet of that user's own: the `faucet=` outcome.
    async fn enrol(&self, provider: &str, user: u64) -> String {
        let (issuer, _, days) = self.browser.keys().await;
        let mut key = [0; 32];
        key[..8].copy_from_slice(&user.to_le_bytes());
        let tokens = hex::encode(faucet_tokens::requests(&key, &issuer, provider, &days).unwrap());
        let (cookie, callback) = self.browser.sign_in_with(provider, &tokens, user).await;
        let back = self.browser.finish(&callback, &cookie).await;
        let query = back.strip_prefix("https://app.test/?faucet=").unwrap();
        query.split('&').next().unwrap().to_owned()
    }

    async fn fragment(&self, callback: &str, cookie: &str) -> HashMap<String, String> {
        let back = self.browser.finish(callback, cookie).await;
        let fragment = back.strip_prefix("https://app.test/#").unwrap();
        oauth2::url::form_urlencoded::parse(fragment.as_bytes())
            .into_owned()
            .collect()
    }

    /// The pass of a sign-in that got one, as the bridge's gate reads it.
    async fn pass(&self, provider: &str, user: u64) -> glass_node::pass::Pass {
        let back = self.sign_in(provider, user).await;
        assert_eq!(back["withdraw"], "pass");
        assert_eq!(back["provider"], provider);
        let key = SecretKey::from_slice(&[5; 32]).unwrap();
        let key = key.x_only_public_key(secp256k1::SECP256K1).0;
        let now = unix_now();
        let pass = glass_node::pass::Pass::verify(
            &back["pass"],
            &glass_node::pass::Expected {
                key: &glass_core::resource::id::PublicKey(key),
                issuer: &self.browser.faucet,
                audience: AUDIENCE,
                epoch: "test",
                code: &glass_node::gate::post_code(&POST_SECRET),
                now,
            },
        )
        .unwrap();
        assert!((now + 595..=now + 600).contains(&pass.expires));
        assert_eq!(pass.provider.to_string(), provider);
        pass
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn outcome(outcome: &str, provider: &str) -> HashMap<String, String> {
    [("withdraw", outcome), ("provider", provider)]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into()
}

/// An operator's copy, in `dir`, of the records of a campaign that enrolled
/// `accounts`.
async fn prior_records(dir: &std::path::Path, accounts: &[(&str, u64)]) {
    use glass_cli::faucet::tokens::{Secret, nullifier};
    let file = glass_wallet::storage::FileStorage::open(dir.join("tokens.key")).unwrap();
    let secret = Secret::open(&file).await.unwrap();
    let accounts: serde_json::Map<_, _> = accounts
        .iter()
        .map(|(provider, id)| {
            let enrolled = serde_json::json!({ "start": 1, "requests": "00" });
            (nullifier(&secret, provider, &id.to_string()), enrolled)
        })
        .collect();
    let issued = serde_json::json!({ "accounts": accounts }).to_string();
    std::fs::write(dir.join("issued.json"), issued).unwrap();
}

/// No thresholds that the pace of a test would meet.
fn unhurried() -> WithdrawalRules {
    WithdrawalRules {
        fast_seconds: 0,
        ..Default::default()
    }
}

/// With no campaign at all: an X account an earlier campaign enrolled gets a
/// pass at once, one it did not waits from its first sign-in, over a
/// restart, and then gets one naming the same account; a young account and
/// a login for something else than a post code get none.
#[tokio::test]
async fn a_withdrawal_sign_in_passes_earlier_users_and_has_others_wait() {
    let dir = std::env::temp_dir().join(format!("glass-withdraw-x-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, None).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    let prior = dir.join("prior");
    prior_records(&prior, &[("x", 1)]).await;
    let section = || {
        let withdrawals = WithdrawalsSection {
            prior_records: Some(prior.clone()),
            rules: unhurried(),
            ..Default::default()
        };
        Withdrawing::section(dir.join("faucet"), &provider, withdrawals)
    };
    let faucet = Withdrawing::start(&nodes, section()).await;
    let status = faucet.browser.status().await;
    assert_eq!(
        status["withdrawals"],
        serde_json::json!({ "providers": ["github", "x"], "wait_days": 7 })
    );
    assert!(status["campaign"].is_null());

    let pass = faucet.pass("x", 1).await;
    assert_eq!(pass.handle, "some_one1");
    assert!(pass.hold.is_empty());

    // The wait runs from the first sign-in, not a later one.
    let before = unix_now();
    let back = faucet.sign_in("x", 2).await;
    let at: u64 = back["at"].parse().unwrap();
    assert!((before..=unix_now()).contains(&(at - 7 * 86_400)));
    assert_eq!((&*back["withdraw"], &*back["provider"]), ("wait", "x"));
    assert!(!back.contains_key("pass"));
    assert_eq!(faucet.sign_in("x", 2).await["at"], at.to_string());
    assert_eq!(faucet.sign_in("x", YOUNG).await, outcome("young", "x"));

    // Turned away at X, and a callback used again.
    let (cookie, callback) = faucet.begin("x", 1).await;
    let state = callback.split("state=").nth(1).unwrap();
    assert!(state.starts_with("withdraw.x."), "{state}");
    let denied = format!(
        "{}/callback/x?error=access_denied&state={state}",
        faucet.browser.faucet
    );
    let answer = faucet.fragment(&denied, &cookie).await;
    assert_eq!(answer, outcome("denied", "x"));
    let answer = faucet.fragment(&denied, &cookie).await;
    assert_eq!(answer, outcome("expired", "x"));

    // What starts no login.
    let code = glass_node::gate::post_code(&POST_SECRET);
    for (path, site, status) in [
        (
            format!("x?code={code}"),
            "cross-site",
            StatusCode::FORBIDDEN,
        ),
        (
            "x?code=shielded-1".into(),
            "same-origin",
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("other?code={code}"),
            "same-origin",
            StatusCode::NOT_FOUND,
        ),
    ] {
        let url = format!("{}/withdraw/login/{path}", faucet.browser.faucet);
        let request = faucet.browser.http.get(url).header("sec-fetch-site", site);
        assert_eq!(request.send().await.unwrap().status(), status);
    }
    faucet.stop().await;

    // Seven days later, by its record: only the waiting account is on it.
    let seen = dir.join("faucet/withdrawals/first-seen.json");
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&seen).unwrap()).unwrap();
    let accounts = record["accounts"].as_object_mut().unwrap();
    assert_eq!(accounts.len(), 1);
    let (account, first) = accounts.iter_mut().next().unwrap();
    let account = account.clone();
    *first = (at - 14 * 86_400).into();
    std::fs::write(&seen, record.to_string()).unwrap();
    let faucet = Withdrawing::start(&nodes, section()).await;
    let waited = faucet.pass("x", 2).await;
    assert_eq!(waited.account, account);
    // The other account's key is the same after a restart too.
    assert_eq!(faucet.pass("x", 1).await.account, pass.account);
    faucet.stop().await;

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// GitHub is for accounts the earlier campaign enrolled, which must meet
/// the withdrawal's own minimums; a count GitHub will not give is no pass.
#[tokio::test]
async fn a_github_withdrawal_sign_in_needs_an_earlier_user_who_meets_the_minimums() {
    let dir = std::env::temp_dir().join(format!("glass-withdraw-gh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, None).await;
    let mock = Provider::default();
    let provider = spawn_router(provider_router(mock.clone())).await;
    let prior = dir.join("prior");
    prior_records(&prior, &[("github", 1), ("x", 2)]).await;
    let withdrawals = WithdrawalsSection {
        prior_records: Some(prior),
        github: WithdrawalsGithubSection {
            min_prior_contributions: Some(3),
            min_recent_contributions: Some(1),
            min_merged_elsewhere: Some(2),
            ..Default::default()
        },
        rules: unhurried(),
        ..Default::default()
    };
    let section = Withdrawing::section(dir.join("faucet"), &provider, withdrawals);
    let faucet = Withdrawing::start(&nodes, section).await;

    // The same number at X is another account; no count is asked for it.
    assert_eq!(
        faucet.sign_in("github", 2).await,
        outcome("unknown", "github")
    );
    assert!(mock.queries.lock().unwrap().is_empty());
    let answer = |answer| mock.contributions.lock().unwrap().insert(1, answer);
    let inactive = outcome("inactive", "github");
    assert_eq!(faucet.sign_in("github", 1).await, inactive);
    answer(Contributions::Dormant(5));
    assert_eq!(faucet.sign_in("github", 1).await, inactive);
    answer(Contributions::Errors);
    assert_eq!(
        faucet.sign_in("github", 1).await,
        outcome("failed", "github")
    );
    answer(Contributions::Counts {
        repositories: 3,
        issues: 0,
        pull_requests: 0,
        reviews: 0,
        commits: 0,
    });
    assert_eq!(faucet.sign_in("github", 1).await, inactive);
    mock.merged.lock().unwrap().insert(1, 2);
    let pass = faucet.pass("github", 1).await;
    assert_eq!(pass.handle, "someone");
    // The mock's GitHub accounts were all made on one day.
    assert_eq!(pass.hold, ["sorted-stock"]);
    let status = faucet.browser.status().await;
    let github = &status["sign_ins"]["providers"]["github"];
    assert_eq!(
        (&github["verified"], &github["failed"]),
        (&5.into(), &1.into())
    );

    faucet.stop().await;
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A sign-in the rules give `hold_at` points gets a pass naming them.
#[tokio::test]
async fn a_flagged_withdrawal_sign_in_gets_a_pass_that_is_held() {
    let dir = std::env::temp_dir().join(format!("glass-withdraw-held-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, None).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    let withdrawals = WithdrawalsSection {
        wait_days: Some(0),
        rules: WithdrawalRules {
            // However slow the test, a sign-in counts as too fast.
            fast_seconds: 3_600,
            ..Default::default()
        },
        ..Default::default()
    };
    let section = Withdrawing::section(dir.join("faucet"), &provider, withdrawals);
    let faucet = Withdrawing::start(&nodes, section).await;
    // Without prior records GitHub is not offered.
    let status = faucet.browser.status().await;
    assert_eq!(status["withdrawals"]["providers"], serde_json::json!(["x"]));

    // One point holds nothing; made on the day of the account before it,
    // or with an empty profile too, it does.
    assert!(faucet.pass("x", 1).await.hold.is_empty());
    assert_eq!(
        faucet.pass("x", 11).await.hold,
        ["sorted-stock", "too-fast"]
    );
    assert_eq!(
        faucet.pass("x", BLANK + 5).await.hold,
        ["too-fast", "empty-profile"]
    );

    faucet.stop().await;
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A flag stays with its account: over a wait, a restart and a cleaner
/// sign-in, and one that cannot be put on record lets no pass out.
#[tokio::test]
async fn a_flagged_account_stays_held_however_it_signs_in_later() {
    let dir = std::env::temp_dir().join(format!("glass-withdraw-flag-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, None).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    let section = |wait_days, fast_seconds| {
        let withdrawals = WithdrawalsSection {
            wait_days: Some(wait_days),
            rules: WithdrawalRules {
                fast_seconds,
                ..Default::default()
            },
            ..Default::default()
        };
        Withdrawing::section(dir.join("faucet"), &provider, withdrawals)
    };
    let both = ["too-fast", "empty-profile"];

    // Flagged at a sign-in that only starts the wait.
    let faucet = Withdrawing::start(&nodes, section(7, 3_600)).await;
    assert_eq!(faucet.sign_in("x", BLANK).await["withdraw"], "wait");
    // One whose flag cannot be written out fails, and so does its retry.
    let blocked = dir.join("faucet/withdrawals/flagged.json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    let failed = outcome("failed", "x");
    assert_eq!(faucet.sign_in("x", BLANK + 5).await, failed);
    assert_eq!(faucet.sign_in("x", BLANK + 5).await, failed);
    std::fs::remove_dir(&blocked).unwrap();
    assert_eq!(faucet.sign_in("x", BLANK + 5).await["withdraw"], "wait");
    faucet.stop().await;

    // With the wait over, and one point only: held for both rules all the
    // same, every time.
    let faucet = Withdrawing::start(&nodes, section(0, 0)).await;
    for user in [BLANK, BLANK + 5, BLANK] {
        assert_eq!(faucet.pass("x", user).await.hold, both);
    }
    // The same one point flags no account that was not flagged before.
    assert!(faucet.pass("x", BLANK + 9).await.hold.is_empty());
    faucet.stop().await;

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// The configuration is checked before the faucet makes anything.
#[tokio::test]
async fn a_withdrawal_sign_in_is_configured_whole_or_refused() {
    let dir = std::env::temp_dir().join(format!("glass-withdraw-config-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    type Change = fn(&mut WithdrawalsSection);
    for (change, says) in [
        ((|w| w.epoch = None) as Change, "both audience and epoch"),
        (|w| w.key = Some("05".into()), "not a private key"),
        (
            |w| w.prior_records = Some("/no/such/dir".into()),
            "tokens.key",
        ),
        (|w| w.created_before = Some("soon".into()), "is not a date"),
        (|w| w.rules.hold_at = 0, "hold_at"),
        (
            |w| w.providers = Some(vec![glass_node::pass::Provider::Github]),
            "needs prior_records",
        ),
    ] {
        let mut section =
            Withdrawing::section(dir.join("faucet"), "http://127.0.0.1:1", Default::default());
        section.url = Some("http://127.0.0.1:1".into());
        section.courier = Some("http://127.0.0.1:1".into());
        change(&mut section.withdrawals);
        let error = Faucet::open(offline_network(), PROVER, &section, None)
            .await
            .err()
            .unwrap();
        let error = format!("{error:#}");
        assert!(error.contains(says), "{error}");
        assert!(!error.contains("0505"), "{error}");
    }
    assert!(!dir.exists());
}

/// Past the current second, so that what is stamped next is later.
async fn next_second() {
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
}

/// A campaign for X alone beside the withdrawal sign-in: GitHub still signs
/// in for a withdrawal and nothing else, and an account that enrols waits
/// from then on, or from when it was first seen before that. One the
/// campaign had no place for starts no wait.
#[tokio::test]
async fn a_campaign_beside_withdrawals_takes_its_own_logins_and_starts_the_wait() {
    let dir = std::env::temp_dir().join(format!("glass-beside-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, None).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    let prior = dir.join("prior");
    prior_records(&prior, &[("github", 1), ("x", 1)]).await;
    let withdrawals = WithdrawalsSection {
        prior_records: Some(prior),
        rules: unhurried(),
        ..Default::default()
    };
    let section = campaign(FaucetSection {
        campaign_providers: Some(vec![glass_node::pass::Provider::X]),
        new_accounts_only: Some(true),
        enrolment_cap: Some(2),
        ..Withdrawing::section(dir.join("faucet"), &provider, withdrawals)
    });
    let faucet = Withdrawing::start(&nodes, section).await;
    let status = faucet.browser.status().await;
    assert_eq!(status["providers"], serde_json::json!(["x"]));
    assert_eq!(
        status["withdrawals"]["providers"],
        serde_json::json!(["github", "x"])
    );

    // As a login that is not configured, but still good for a withdrawal.
    for name in ["github", "other"] {
        let url = format!("{}/login/{name}?tokens=&first=0", faucet.browser.faucet);
        let response = faucet.browser.http.get(url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.text().await.unwrap(), "no such login");
    }
    faucet.pass("github", 1).await;

    let wait = async |user| {
        let back = faucet.sign_in("x", user).await;
        assert_eq!(back["withdraw"], "wait");
        back["at"].parse::<u64>().unwrap()
    };
    // Seen at a withdrawal sign-in before it enrols.
    let seen = wait(2).await;
    next_second().await;
    assert_eq!(faucet.enrol("x", 1).await, "enrolled_before");
    assert_eq!(faucet.enrol("x", 2).await, "issued");
    let before = unix_now();
    assert_eq!(faucet.enrol("x", 3).await, "issued");
    let after = unix_now();
    assert_eq!(faucet.enrol("x", 4).await, "full");
    let record = std::fs::read(dir.join("faucet/withdrawals/first-seen.json")).unwrap();
    let record: serde_json::Value = serde_json::from_slice(&record).unwrap();
    assert_eq!(record["accounts"].as_object().unwrap().len(), 2);
    next_second().await;
    assert_eq!(wait(2).await, seen);
    let enrolled = wait(3).await - 7 * 86_400;
    assert!((before..=after).contains(&enrolled));

    faucet.stop().await;
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// With `new_accounts_only` an account the earlier campaign enrolled is
/// turned away, before GitHub is asked for its contributions; without it
/// the account enrols as any other.
#[tokio::test]
async fn a_campaign_for_new_accounts_refuses_those_enrolled_before() {
    let dir = std::env::temp_dir().join(format!("glass-new-only-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, None).await;
    let mock = Provider::default();
    let provider = spawn_router(provider_router(mock.clone())).await;
    let prior = dir.join("prior");
    prior_records(&prior, &[("github", 1), ("x", 2)]).await;
    let section = |new_accounts_only| {
        let withdrawals = WithdrawalsSection {
            prior_records: Some(prior.clone()),
            ..Default::default()
        };
        let mut section = Withdrawing::section(dir.join("faucet"), &provider, withdrawals);
        section.github.min_prior_contributions = Some(1);
        campaign(FaucetSection {
            new_accounts_only,
            ..section
        })
    };
    let faucet = Withdrawing::start(&nodes, section(Some(true))).await;
    let status = faucet.browser.status().await;
    assert_eq!(status["providers"], serde_json::json!(["github", "x"]));
    assert_eq!(faucet.enrol("github", 1).await, "enrolled_before");
    assert!(mock.queries.lock().unwrap().is_empty());
    assert_eq!(faucet.enrol("x", 2).await, "enrolled_before");
    // The same numbers at the other provider are other accounts.
    assert_eq!(faucet.enrol("github", 2).await, "inactive");
    assert_eq!(mock.queries.lock().unwrap().len(), 1);
    assert_eq!(faucet.enrol("x", 1).await, "issued");
    let status = faucet.browser.status().await;
    assert_eq!(status["enrolled"], 1);
    // The provider gave the account: verified, and not inactive.
    let x = &status["sign_ins"]["providers"]["x"];
    assert_eq!((&x["verified"], &x["inactive"]), (&2.into(), &0.into()));
    faucet.stop().await;

    let faucet = Withdrawing::start(&nodes, section(None)).await;
    assert_eq!(faucet.enrol("x", 2).await, "issued");
    faucet.stop().await;
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// An enrolment whose wait cannot be put on record is none, and can be
/// tried again.
#[tokio::test]
async fn an_enrolment_that_cannot_start_the_wait_fails() {
    let dir = std::env::temp_dir().join(format!("glass-unmarked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, None).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    let section = campaign(Withdrawing::section(
        dir.join("faucet"),
        &provider,
        Default::default(),
    ));
    let faucet = Withdrawing::start(&nodes, section).await;
    let blocked = dir.join("faucet/withdrawals/first-seen.json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    assert_eq!(faucet.enrol("x", 1).await, "failed");
    assert_eq!(faucet.browser.status().await["enrolled"], 0);
    std::fs::remove_dir(&blocked).unwrap();
    assert_eq!(faucet.enrol("x", 1).await, "issued");
    assert_eq!(faucet.browser.status().await["enrolled"], 1);
    faucet.stop().await;
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A campaign's logins and its rule for new accounts are checked before the
/// faucet makes anything.
#[tokio::test]
async fn a_campaign_beside_withdrawals_is_configured_whole_or_refused() {
    let dir = std::env::temp_dir().join(format!("glass-beside-config-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let prior = dir.join("prior");
    prior_records(&prior, &[("x", 1)]).await;
    type Change = fn(&mut FaucetSection);
    for (change, says) in [
        (
            (|s| s.withdrawals.prior_records = None) as Change,
            "new_accounts_only needs",
        ),
        // The records are not read with the service off.
        (
            |s| (s.withdrawals.audience, s.withdrawals.epoch) = (None, None),
            "new_accounts_only needs",
        ),
        (
            |s| s.campaign_providers = Some(Vec::new()),
            "campaign_providers is empty",
        ),
        (
            |s| {
                s.github.client_id = None;
                s.github.client_secret = None;
                s.campaign_providers = Some(vec![glass_node::pass::Provider::Github]);
            },
            "campaign_providers names github",
        ),
    ] {
        let withdrawals = WithdrawalsSection {
            prior_records: Some(prior.clone()),
            ..Default::default()
        };
        let mut section = campaign(FaucetSection {
            url: Some("http://127.0.0.1:1".into()),
            courier: Some("http://127.0.0.1:1".into()),
            new_accounts_only: Some(true),
            ..Withdrawing::section(dir.join("faucet"), "http://127.0.0.1:1", withdrawals)
        });
        change(&mut section);
        let error = Faucet::open(offline_network(), PROVER, &section, None)
            .await
            .err()
            .unwrap();
        let error = format!("{error:#}");
        assert!(error.contains(says), "{error}");
    }
    assert!(!dir.join("faucet").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}
