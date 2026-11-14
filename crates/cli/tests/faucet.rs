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

use glass_core::claim::sigil::PublisherKey;
use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE};
use glass_core::resource::value::Value;
use glass_core::validator::ValidatorKey;
use glass_core::vrpc::{FullVrpc, VrpcConfig};
use glass_node::config::{FaucetSection, ProviderSection};
use glass_node::courier::{CourierLimits, CourierStore};
use glass_node::da::memory::MemoryDa;
use glass_node::da::{NullifierDa, NullifierScanner};
use glass_node::publisher::{Publisher, PublisherConfig, server as publisher_server};
use glass_node::testing::spawn_router;
use glass_node::validator::{self as validator_server, ValidatorLedger};
use glass_wallet::request::Chain;
use glass_wallet::service::Origin;
use glass_wallet::storage::MemoryStorage;
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{Network, WalletService};

use glass_cli::faucet::{Faucet, MAX_WELCOMES, Unwelcome, WelcomeStatus};
use glass_wallet::faucet_tokens::{self, DayKey, DayToken};

const WINDOW: u32 = MAX_ANCHOR_AGE;
const AMOUNT: u64 = 100;

struct Nodes {
    da: MemoryDa,
    publisher: Arc<Mutex<Publisher<MemoryDa>>>,
    vrpc: Arc<Mutex<FullVrpc>>,
    network: Network,
    courier_dir: PathBuf,
    courier: Arc<CourierStore>,
    scanned: u32,
}

impl Nodes {
    async fn spawn(dir: &std::path::Path) -> Self {
        let da = MemoryDa::default();
        let validator = ValidatorKey::new(SecretKey::from_slice(&[5u8; 32]).unwrap());
        let vrpc = Arc::new(Mutex::new(FullVrpc::new(VrpcConfig {
            uniqueness_window: WINDOW,
            max_anchor_age: MAX_ANCHOR_AGE,
            retention: 2 * WINDOW,
        })));
        let ledger = ValidatorLedger::Full(vrpc.lock().await.ledger().clone());
        let pinned = validator.public();
        let validator_url = spawn_router(validator_server::router(validator, ledger)).await;
        let publisher_key = PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap());
        let publisher = Arc::new(Mutex::new(Publisher::new(
            da.clone(),
            PublisherConfig {
                max_bundle_size: 4,
                max_queue: 10_000,
                uniqueness_window: WINDOW,
                max_anchor_age: MAX_ANCHOR_AGE,
            },
            publisher_key.clone(),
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
            courier: Some(spawn_router(glass_node::courier::router(courier.clone())).await),
            chain: Chain::Local,
            validator: Some(pinned),
            publisher_key: Some(publisher_key.public().0),
            validator_url: Some(validator_url),
            consensus: Consensus::new(MAX_ANCHOR_AGE, WINDOW),
            explorer: None,
            bridge: None,
            bridge_key: None,
        };
        Self {
            da,
            publisher,
            vrpc,
            network,
            courier_dir,
            courier,
            scanned: 0,
        }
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

/// A mock OAuth provider: `/authorize` signs in whoever `user` names at
/// once, `/token` checks the PKCE verifier against the challenge, and
/// `/user` answers GitHub's way.
#[derive(Clone, Default)]
struct Provider {
    /// Code → (user, PKCE challenge).
    codes: Arc<StdMutex<HashMap<String, (String, String)>>>,
}

#[derive(Deserialize)]
struct Authorize {
    redirect_uri: String,
    state: String,
    code_challenge: String,
    code_challenge_method: String,
    user: String,
}

#[derive(Deserialize)]
struct TokenForm {
    code: String,
    code_verifier: String,
    client_secret: String,
}

fn provider_router(provider: Provider) -> Router {
    Router::new()
        .route(
            "/authorize",
            get(|State(p): State<Provider>, Query(q): Query<Authorize>| async move {
                assert_eq!(q.code_challenge_method, "S256");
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
                if f.client_secret != "shh"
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
                Json(serde_json::json!({"id": user.parse::<u64>().unwrap(), "sub": user, "login": "someone"}))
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

    /// The faucet's name as an issuer, the day, and the day keys of the
    /// period a sign-in today covers.
    async fn keys(&self) -> (String, u32, Vec<DayKey>) {
        let (issuer, today, published) = self.published().await;
        let period = published
            .into_iter()
            .filter(|key| key.day >= today)
            .collect();
        (issuer, today, period)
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
    async fn requests(&self, wallet: &WalletService) -> String {
        self.requests_for(wallet, "github").await
    }

    async fn requests_for(&self, wallet: &WalletService, slot: &str) -> String {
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
    async fn join(&self, wallet: &WalletService, user: u64) -> String {
        let (cookie, callback) = self.sign_in(&self.requests(wallet).await, user).await;
        self.finish(&callback, &cookie).await
    }

    /// `wallet`'s tokens, if its requests are on record, and today.
    async fn tokens(&self, wallet: &WalletService) -> Option<(Vec<DayToken>, u32)> {
        self.tokens_for(wallet, "github").await
    }

    async fn tokens_for(&self, wallet: &WalletService, slot: &str) -> Option<(Vec<DayToken>, u32)> {
        let (issuer, today, days) = self.keys().await;
        let response = self
            .http
            .post(format!("{}/tokens", self.faucet))
            .json(&serde_json::json!({ "tokens": self.requests_for(wallet, slot).await, "first": today }))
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
        let key = wallet.wallet().faucet_token_key();
        let tokens = faucet_tokens::tokens(&key, &issuer, slot, &days, &responses).unwrap();
        Some((tokens, today))
    }

    /// `wallet`'s token for `day`.
    async fn token(&self, wallet: &WalletService, day: u32) -> String {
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
    /// tokens and spend today's on `request`.
    async fn claim(&self, wallet: &WalletService, request: &str, user: u64) -> String {
        let back = self.join(wallet, user).await;
        assert_eq!(back, "https://app.test/?faucet=issued&provider=github");
        let (_, today) = self.tokens(wallet).await.unwrap();
        self.redeem(&self.token(wallet, today).await, request)
            .await
            .1
    }
}

/// How many tokens the faucet in `dir` has written out as spent.
fn spent(dir: &std::path::Path) -> usize {
    match std::fs::read(dir.join("faucet/wallet/spent.json")) {
        Ok(bytes) => {
            let spent: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            spent["nonces"].as_array().unwrap().len()
        }
        Err(_) => 0,
    }
}

async fn wallet(network: &Network) -> WalletService {
    WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap()
    .0
}

async fn request(wallet: &mut WalletService) -> String {
    wallet
        .new_request(None, None)
        .await
        .unwrap()
        .encode()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_gets_thirty_days_of_tokens_and_claims_once_a_day_until_the_faucet_runs_dry() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut nodes = Nodes::spawn(&dir).await;
    let provider = spawn_router(provider_router(Provider::default())).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let section = FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        // Two claims and a half.
        total: Some(AMOUNT * 5 / 2),
        github: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{provider}/authorize")),
            token_url: Some(format!("{provider}/token")),
            userinfo_url: Some(format!("{provider}/user")),
        },
        ..Default::default()
    };
    let faucet = Arc::new(Faucet::open(nodes.network.clone(), &section).await.unwrap());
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
    assert_eq!(issuer, url);
    let (_, _, published) = browser.published().await;
    // A period of thirty days from today, and the twenty-nine before it.
    assert_eq!(days.len(), 30);
    assert_eq!((days[0].day, days[29].day), (today, today + 29));
    assert_eq!(published.len(), 59);
    assert_eq!(published[0].day, today - 29);
    assert_eq!(
        status,
        serde_json::json!({"amount": AMOUNT, "balance": AMOUNT * 5 / 2, "providers": ["github"], "issuer": issuer, "today": today, "token_keys": published, "private_google": null, "welcome_amount": null, "welcome_available": false})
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

    // Alice signs in and claims with today's token, and the coins arrive
    // through her courier once the payout lands. The login pays nothing by
    // itself and never sees her payment request.
    assert_eq!(browser.claim(&alice, &to, 1).await, "paid");
    let alices = browser.token(&alice, today).await;
    assert_eq!(
        browser.redeem(&alices, &to).await,
        (StatusCode::CONFLICT, "spent".into())
    );
    // Another day's token is not today's, and is not used up by the try.
    if let Some(other) = days.iter().find(|key| key.day != today) {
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
    let bobs = browser.token(&bob, today).await;
    let waiting = tokio::spawn({
        let (browser, to, bobs) = (browser.clone(), to.clone(), bobs.clone());
        async move { browser.redeem(&bobs, &to).await }
    });
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(!waiting.is_finished());
    // While it is being paid it cannot be spent a second time.
    assert_eq!(
        browser.redeem(&bobs, &to).await,
        (StatusCode::CONFLICT, "spent".into())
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

    // The same login again, for another wallet: refused until thirty days
    // from its sign-in.
    let carol = wallet(&nodes.network).await;
    let back = browser.join(&carol, 1).await;
    let next: u64 = back
        .strip_prefix("https://app.test/?faucet=claimed&next=")
        .unwrap_or_else(|| panic!("{back}"))
        .parse()
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert_eq!(next, (today as u64 + 30) * 24 * 60 * 60);
    assert!(next > now);
    assert!(browser.tokens(&carol).await.is_none());
    // For the same wallet it is let through, to the same tokens: today's
    // stays spent.
    assert_eq!(
        browser.join(&alice, 1).await,
        "https://app.test/?faucet=issued&provider=github"
    );
    assert_eq!(browser.token(&alice, today).await, alices);
    // A wallet restored elsewhere does not know when its period started:
    // it asks with a request for every published day, and is answered
    // with the period it has.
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
        .json(&serde_json::json!({ "tokens": all, "first": published[0].day }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let restored: serde_json::Value = response.json().await.unwrap();
    assert_eq!(restored["start"], today);
    assert_eq!(restored["tokens"].as_str().unwrap().len(), 30 * 145 * 2);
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
    // Token requests that are not one for each day of a period starting
    // today start no login.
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
    let carols = browser.token(&carol, today).await;
    let mut elsewhere = bob.new_request(None, None).await.unwrap();
    elsewhere.courier = Some("http://127.0.0.1:1".into());
    let other_amount = bob.new_request(Some(Value(1)), None).await.unwrap();
    for request in [elsewhere, other_amount] {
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

/// The public values of a private sign-in's proof, as the circuit lays
/// them out: the key's modulus in 18 limbs of 120 bits, least significant
/// first, `aud` and `nonce` padded and followed by their lengths, and the
/// account's nullifier.
fn public_inputs(modulus: &[u8; 256], aud: &str, nonce: &str, account: u8) -> Vec<String> {
    let mut padded = [0u8; 270];
    padded[14..].copy_from_slice(modulus);
    let mut fields: Vec<String> = padded
        .rchunks(15)
        .map(|limb| format!("0x{}", hex::encode(limb)))
        .collect();
    for (text, max) in [(aud, 80), (nonce, 44)] {
        let mut bytes = text.as_bytes().to_vec();
        bytes.resize(max, 0);
        fields.extend(bytes.iter().map(|byte| format!("0x{byte:02x}")));
        fields.push(format!("0x{:x}", text.len()));
    }
    fields.push(format!("0x{}", hex::encode([account; 32])));
    fields
}

/// The private Google sign-in over the faucet's HTTP API, with stand-ins
/// for Google's key list and for the proof verifier, which takes the proof
/// "valid" and no other: what the faucet itself checks of a proof's public
/// values, and that a sign-in ends in the same tokens and claim as a login.
/// A real proof made and verified is `private-login/test`'s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_sign_in_gets_tokens_without_naming_the_account() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-private-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    const CLIENT: &str = "1234-faucet.apps.googleusercontent.com";
    let google_key = [0xc3u8; 256];
    let jwks = serde_json::json!({ "keys": [{
        "kty": "RSA", "e": "AQAB", "kid": "k",
        "n": base64_url(&google_key),
    }] });
    let services = spawn_router(
        Router::new()
            .route("/certs", get(move || async move { Json(jwks) }))
            // The circuit's nullifier of an account id, stood in for by the
            // id's number in every byte: account 1 is the same account
            // whether a proof or the Google login names it.
            .route(
                "/nullifier",
                post(|Json(body): Json<serde_json::Value>| async move {
                    let account: u8 = body["sub"].as_str().unwrap().parse().unwrap();
                    Json(serde_json::json!({ "nullifier": format!("0x{}", hex::encode([account; 32])) }))
                }),
            )
            .route(
                "/verify",
                post(|Json(body): Json<serde_json::Value>| async move {
                    Json(serde_json::json!({ "ok": body["proof"] == "valid" }))
                }),
            ),
    )
    .await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let section = FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        total: Some(AMOUNT * 3),
        // The ordinary Google login beside it, at a stand-in provider.
        google: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{provider}/authorize")),
            token_url: Some(format!("{provider}/token")),
            userinfo_url: Some(format!("{provider}/user")),
        },
        google_private: glass_node::config::PrivateGoogleSection {
            client_id: Some(CLIENT.into()),
            verifier: Some(services.clone()),
            keys_url: Some(format!("{services}/certs")),
            auth_url: None,
        },
        ..Default::default()
    };
    let faucet = Arc::new(Faucet::open(nodes.network.clone(), &section).await.unwrap());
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
    assert_eq!(status["providers"], serde_json::json!(["google"]));
    assert_eq!(status["private_google"]["client_id"], CLIENT);
    let (issuer, today, days) = browser.keys().await;

    let post = |path: &'static str, body: serde_json::Value| {
        let (http, url) = (browser.http.clone(), url.clone());
        async move {
            let response = http
                .post(format!("{url}{path}"))
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = response.status();
            (status, response.json::<serde_json::Value>().await.unwrap())
        }
    };
    // The wallet's token requests for this way to join, and its nonce.
    let asked = |wallet: &WalletService| {
        let key = wallet.wallet().faucet_token_key();
        hex::encode(faucet_tokens::requests(&key, &issuer, "google", &days).unwrap())
    };
    let nonce = |tokens: String| {
        let post = post(
            "/private/google/nonce",
            serde_json::json!({ "tokens": tokens, "first": today }),
        );
        async move {
            let (status, body) = post.await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let nonce = body["nonce"].as_str().unwrap().to_owned();
            assert!(nonce.len() <= 44);
            (nonce, body["expiry"].as_u64().unwrap())
        }
    };
    let join = |tokens: &str, expiry: u64, proof: &str, inputs: Vec<String>| {
        post(
            "/private/google/join",
            serde_json::json!({ "tokens": tokens, "first": today, "expiry": expiry, "proof": proof, "public_inputs": inputs }),
        )
    };
    let outcome =
        |code: StatusCode, outcome: &str| (code, serde_json::json!({ "outcome": outcome }));

    let mut alice = wallet(&nodes.network).await;
    let tokens = asked(&alice);
    assert_eq!(
        post(
            "/private/google/nonce",
            serde_json::json!({ "tokens": "00", "first": today })
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let (issued, expiry) = nonce(tokens.clone()).await;
    let proved = public_inputs(&google_key, CLIENT, &issued, 1);

    // A proof that does not verify, one for another client, one under a
    // key Google does not publish, and one carrying another nonce.
    assert_eq!(
        join(&tokens, expiry, "forged", proved.clone()).await,
        outcome(StatusCode::FORBIDDEN, "proof")
    );
    assert_eq!(
        join(
            &tokens,
            expiry,
            "valid",
            public_inputs(&google_key, "another-client", &issued, 1)
        )
        .await,
        outcome(StatusCode::FORBIDDEN, "client")
    );
    assert_eq!(
        join(
            &tokens,
            expiry,
            "valid",
            public_inputs(&[7; 256], CLIENT, &issued, 1)
        )
        .await,
        outcome(StatusCode::FORBIDDEN, "key")
    );
    assert_eq!(
        join(
            &tokens,
            expiry,
            "valid",
            public_inputs(&google_key, CLIENT, "guessed", 1)
        )
        .await,
        outcome(StatusCode::BAD_REQUEST, "expired")
    );
    // The nonce is good for these requests and this expiry only: a proof
    // cannot be moved to another wallet's requests or kept for later.
    let bob = wallet(&nodes.network).await;
    assert_eq!(
        join(&asked(&bob), expiry, "valid", proved.clone()).await,
        outcome(StatusCode::BAD_REQUEST, "expired")
    );
    assert_eq!(
        join(&tokens, expiry + 1, "valid", proved.clone()).await,
        outcome(StatusCode::BAD_REQUEST, "expired")
    );
    assert_eq!(
        join(&tokens, expiry, "valid", proved[1..].to_vec()).await,
        outcome(StatusCode::BAD_REQUEST, "request")
    );
    assert!(browser.tokens_for(&alice, "google").await.is_none());

    // The proof in order: the requests go on record, and the rest is as
    // after any login. Sending it again changes nothing.
    for _ in 0..2 {
        assert_eq!(
            join(&tokens, expiry, "valid", proved.clone()).await,
            outcome(StatusCode::OK, "issued")
        );
    }
    let (mine, _) = browser.tokens_for(&alice, "google").await.unwrap();
    let token = mine.into_iter().find(|t| t.day == today).unwrap().token;
    let to = request(&mut alice).await;
    assert_eq!(
        browser.redeem(&token, &to).await,
        (StatusCode::OK, "paid".into())
    );

    // The same account from another wallet is refused for thirty days;
    // another account is not.
    let theirs = asked(&bob);
    let (issued, expiry) = nonce(theirs.clone()).await;
    let (status, body) = join(
        &theirs,
        expiry,
        "valid",
        public_inputs(&google_key, CLIENT, &issued, 1),
    )
    .await;
    assert_eq!(
        (status, &body["outcome"]),
        (StatusCode::CONFLICT, &"claimed".into())
    );
    assert!(body["next"].as_u64().unwrap() > expiry);
    assert_eq!(
        join(
            &theirs,
            expiry,
            "valid",
            public_inputs(&google_key, CLIENT, &issued, 2)
        )
        .await,
        outcome(StatusCode::OK, "issued")
    );
    // The ordinary Google login names the same accounts: account 1 from
    // another wallet is still refused, and from its own wallet is let
    // through to the tokens it has, today's already spent. One Google
    // account has one period, whichever way it signs in.
    let carol = wallet(&nodes.network).await;
    let (cookie, callback) = browser
        .sign_in_with("google", &browser.requests_for(&carol, "google").await, 1)
        .await;
    assert!(
        browser
            .finish(&callback, &cookie)
            .await
            .starts_with("https://app.test/?faucet=claimed&next="),
    );
    let (cookie, callback) = browser.sign_in_with("google", &tokens, 1).await;
    assert_eq!(
        browser.finish(&callback, &cookie).await,
        "https://app.test/?faucet=issued&provider=google"
    );
    assert_eq!(
        browser.redeem(&token, &to).await,
        (StatusCode::CONFLICT, "spent".into())
    );
    // An account that has not signed in either way gets its own period.
    let (cookie, callback) = browser
        .sign_in_with("google", &browser.requests_for(&carol, "google").await, 3)
        .await;
    assert_eq!(
        browser.finish(&callback, &cookie).await,
        "https://app.test/?faucet=issued&provider=google"
    );

    // The record holds neither the client, the nullifiers nor a provider.
    let issued = std::fs::read_to_string(dir.join("faucet/wallet/issued.json")).unwrap();
    let record: serde_json::Value = serde_json::from_str(&issued).unwrap();
    assert_eq!(record["accounts"].as_object().unwrap().len(), 3, "{issued}");
    assert!(
        !issued.contains("google") && !issued.contains(&hex::encode([1u8; 32])),
        "{issued}"
    );

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

/// A faucet without the private sign-in configured has no such routes.
#[tokio::test]
async fn the_private_sign_in_is_absent_unless_configured() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-no-private-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir).await;
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        welcome_addr: Some("127.0.0.1:0".into()),
        ..Default::default()
    };
    let faucet = Arc::new(Faucet::open(nodes.network.clone(), &section).await.unwrap());
    let url = spawn_router(glass_cli::faucet::router(faucet)).await;
    let http = reqwest::Client::new();
    let status: serde_json::Value = http
        .get(format!("{url}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status["private_google"].is_null());
    for path in ["nonce", "join"] {
        let body = serde_json::json!({ "tokens": "", "first": 0, "expiry": 0, "proof": "", "public_inputs": [] });
        let response = http
            .post(format!("{url}/private/google/{path}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    // Half of the configuration is a mistake, not a faucet without it.
    let half = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("half")),
        google_private: glass_node::config::PrivateGoogleSection {
            client_id: Some("client".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(Faucet::open(nodes.network.clone(), &half).await.is_err());
    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}

fn base64_url(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

const WELCOME: u64 = 5;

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn welcomes_queue_on_loopback_and_go_out_together() {
    let dir = std::env::temp_dir().join(format!("glass-welcome-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut nodes = Nodes::spawn(&dir).await;
    let section = |welcome_addr: &str, data_dir: &str, total: u64| FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join(data_dir)),
        total: Some(total),
        welcome_addr: Some(welcome_addr.into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };

    // Anyone who reaches the welcome listener is paid, so it binds nothing
    // but a loopback address.
    for addr in ["0.0.0.0:8141", "[::]:8141", "192.0.2.1:8141"] {
        let refused = Faucet::open(nodes.network.clone(), &section(addr, "faucet", 0)).await;
        let error = format!("{:#}", refused.err().expect(addr));
        assert!(error.contains("loopback"), "{error}");
    }

    // Four welcomes and a half; no login is needed with welcomes on.
    let faucet = Arc::new(
        Faucet::open(
            nodes.network.clone(),
            &section("127.0.0.1:0", "faucet", WELCOME * 9 / 2),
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
            serde_json::json!({ "queued": queued, "payment_status": "pending" })
        );
        assert_eq!(parallel.1["payment_status"], "pending");
        assert_eq!(
            (status, body),
            (
                StatusCode::ACCEPTED,
                serde_json::json!({ "queued": queued, "payment_status": "new" })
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

    // The queue is bounded, however much the faucet holds.
    let full = Faucet::open(
        nodes.network.clone(),
        &section("127.0.0.1:0", "full", WELCOME * 2 * MAX_WELCOMES as u64),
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

/// A keyfile format bump leaves the faucet's wallet unreadable. One saved by
/// an older version is set aside, claims and all, and the faucet starts a
/// fresh minted wallet; one that is merely corrupt still stops it. All of it
/// happens inside `data_dir`, so the faucet needs no write access to the
/// directory above it (on the deploy host, a root-owned `/var/lib/glasscoins`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_keyfile_is_set_aside_and_the_faucet_starts_afresh() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-older-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir).await;
    let parent = dir.join("state");
    let data_dir = parent.join("faucet");
    let wallet_dir = data_dir.join("wallet");
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(data_dir.clone()),
        total: Some(AMOUNT * 3),
        welcome_addr: Some("127.0.0.1:0".into()),
        ..Default::default()
    };
    let faucet = Faucet::open(nodes.network.clone(), &section).await.unwrap();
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
        let refused = Faucet::open(nodes.network.clone(), &section).await;
        assert!(
            format!("{:#}", refused.err().expect("corrupt keyfile"))
                .contains("keyfile is not a valid wallet")
        );
        assert_eq!(std::fs::read(&keyfile).unwrap(), corrupt);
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
    let busy = Faucet::open(nodes.network.clone(), &section).await;
    assert!(format!("{:#}", busy.err().expect("locked")).contains("another faucet is starting"));
    drop(lock);

    // Older: `wallet/` moves to a `wallet.bak-` sibling inside `data_dir`
    // and a new wallet is created and minted in a fresh one.
    let mut older = saved.clone();
    older[0] -= 1;
    std::fs::write(&keyfile, &older).unwrap();
    let faucet = Arc::new(Faucet::open(nodes.network.clone(), &section).await.unwrap());
    let url = spawn_router(glass_cli::faucet::router(faucet.clone())).await;
    let status: serde_json::Value = reqwest::get(format!("{url}/status"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["balance"].as_u64(), Some(AMOUNT * 3));
    let fresh = std::fs::read(&keyfile).unwrap();
    assert_ne!(fresh, older);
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
    assert_eq!(std::fs::read(aside[0].join("wallet.bin")).unwrap(), older);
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
    let mut nodes = Nodes::spawn(&dir).await;
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        total: Some(WELCOME),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let mut recipient = wallet(&nodes.network).await;
    let to = request(&mut recipient).await;
    let faucet = Faucet::open(nodes.network.clone(), &section).await.unwrap();
    // Restarting before payout loses only the in-memory queue: retry is safe.
    faucet.queue_welcome(&to).unwrap();
    drop(faucet);
    let mut payout_network = nodes.network.clone();
    if failed_submit {
        payout_network.publisher = spawn_router(Router::new()).await;
    }
    let faucet = Faucet::open(payout_network, &section).await.unwrap();
    faucet.queue_welcome(&to).unwrap();
    faucet.pay_welcomes().await;
    // Paid but not yet delivered: the first delivery is still under way.
    assert_eq!(
        faucet.queue_welcome_status(&to),
        Ok((0, WelcomeStatus::Pending))
    );
    drop(faucet);
    let faucet = Faucet::open(nodes.network.clone(), &section).await.unwrap();
    let mut changed =
        glass_wallet::request::PaymentRequest::parse(&to, nodes.network.chain).unwrap();
    changed.memo = Some("retry with a different memo".into());
    // The undelivered state is rebuilt from persisted sent history.
    assert_eq!(
        faucet.queue_welcome_status(&changed.encode().unwrap()),
        Ok((0, WelcomeStatus::Pending))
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
    let mut nodes = Nodes::spawn(&dir).await;
    let provider = spawn_router(provider_router(Provider::default())).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let total = AMOUNT + 2 * WELCOME;
    let section = FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        total: Some(total),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        github: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{provider}/authorize")),
            token_url: Some(format!("{provider}/token")),
            userinfo_url: Some(format!("{provider}/user")),
        },
        ..Default::default()
    };
    let faucet = Arc::new(Faucet::open(nodes.network.clone(), &section).await.unwrap());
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
    assert_eq!(browser.claim(&recipient, &to, 1).await, "paid");
    // The claim's payee counts as paid at once, without the wallet.
    assert_eq!(faucet.queue_welcome(&to), Ok(0));
    nodes.flush_and_scan().await;
    faucet.settle().await;
    faucet.pay_welcomes().await;
    assert_eq!(balance().await, total - AMOUNT);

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
    let mut nodes = Nodes::spawn(&dir).await;
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        total: Some(2 * WELCOME),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let mut recipient = wallet(&nodes.network).await;
    let to = request(&mut recipient).await;
    let address = glass_wallet::request::PaymentRequest::parse(&to, nodes.network.chain)
        .unwrap()
        .address;
    let faucet = Faucet::open(nodes.network.clone(), &section).await.unwrap();
    faucet.queue_welcome(&to).unwrap();
    faucet.pay_welcomes().await;
    nodes.flush_and_scan().await;
    faucet.settle().await;
    let entries = nodes.courier.list(&address, 0).unwrap();
    // Keep the actual serialized proof, not the earlier announcement.
    let original: Vec<_> = entries
        .iter()
        .map(|entry| {
            nodes
                .courier
                .fetch(&address, &entry.id, 0)
                .unwrap()
                .unwrap()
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
    let faucet = Faucet::open(nodes.network.clone(), &section).await.unwrap();
    // There is no balance left for another payment. Admission still succeeds,
    // and repeated requests coalesce while waiting for settlement.
    assert_eq!(faucet.queue_welcome(&to), Ok(0));
    assert_eq!(faucet.queue_welcome(&to), Ok(0));
    faucet.settle().await;
    let entries = nodes.courier.list(&address, 0).unwrap();
    assert_eq!(entries.len(), 1);
    let recovered = nodes
        .courier
        .fetch(&address, &entries[0].id, 0)
        .unwrap()
        .unwrap();
    assert!(
        !original.contains(&recovered),
        "a later ratchet changes the account proof while preserving the coin"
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
    let payer = glass_wallet::Wallet::from_keyfile(&saved).unwrap();
    assert_eq!(payer.history().len(), 2);
    assert_eq!(payer.history()[0].coin, coin);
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
    let mut nodes = Nodes::spawn(&dir).await;
    let gate = Arc::new(AtomicBool::new(false));
    let posts = Arc::new(AtomicUsize::new(0));
    let observed = posts.clone();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (g, s, r) = (gate.clone(), started.clone(), release.clone());
    let router =
        glass_node::courier::router(nodes.courier.clone()).layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let (g, s, r) = (g.clone(), s.clone(), r.clone());
                let observed = observed.clone();
                async move {
                    let (parts, body) = req.into_parts();
                    let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                    if matches!(
                        glass_wallet::courier::Mail::decode(&bytes),
                        Some(glass_wallet::courier::Mail::Proof(_))
                    ) {
                        observed.fetch_add(1, Ordering::SeqCst);
                    }
                    if parts.method == axum::http::Method::POST
                        && matches!(
                            glass_wallet::courier::Mail::decode(&bytes),
                            Some(glass_wallet::courier::Mail::Proof(_))
                        )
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
        ));
    nodes.network.courier = Some(spawn_router(router).await);
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        total: Some(2 * WELCOME),
        welcome_addr: Some("127.0.0.1:0".into()),
        ..Default::default()
    };
    let faucet = Arc::new(Faucet::open(nodes.network.clone(), &section).await.unwrap());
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
    let mut nodes = Nodes::spawn(&dir).await;
    let reject = Arc::new(AtomicBool::new(false));
    let gate = reject.clone();
    let router = glass_node::courier::router(nodes.courier.clone()).layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let gate = gate.clone();
            async move {
                let (parts, body) = req.into_parts();
                let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                if gate.load(Ordering::SeqCst)
                    && matches!(glass_wallet::courier::Mail::decode(&bytes), Some(glass_wallet::courier::Mail::Proof(proof)) if proof.index == 0)
                {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                next.run(axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes))).await
            }
        }));
    nodes.network.courier = Some(spawn_router(router).await);
    let provider = spawn_router(provider_router(Provider::default())).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let section = FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        total: Some(AMOUNT + WELCOME),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        github: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{provider}/authorize")),
            token_url: Some(format!("{provider}/token")),
            userinfo_url: Some(format!("{provider}/user")),
        },
        ..Default::default()
    };
    let faucet = Arc::new(Faucet::open(nodes.network.clone(), &section).await.unwrap());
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
    let mut nodes = Nodes::spawn(&dir).await;
    let uploads = Arc::new(StdMutex::new(Vec::new()));
    let observed = uploads.clone();
    let router =
        glass_node::courier::router(nodes.courier.clone()).layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let observed = observed.clone();
                async move {
                    let (parts, body) = req.into_parts();
                    let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                    if let Some(glass_wallet::courier::Mail::Proof(proof)) =
                        glass_wallet::courier::Mail::decode(&bytes)
                    {
                        let delayed = {
                            let mut uploads = observed.lock().unwrap();
                            uploads.push(proof.index);
                            uploads.len() == 2 && proof.index == 0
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
        ));
    nodes.network.courier = Some(spawn_router(router).await);
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        total: Some(3 * WELCOME),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let faucet = Faucet::open(nodes.network.clone(), &section).await.unwrap();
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
        vec![1, 2],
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
    let mut nodes = Nodes::spawn(&dir).await;
    let slow_first = Arc::new(AtomicBool::new(true));
    let router =
        glass_node::courier::router(nodes.courier.clone()).layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let slow_first = slow_first.clone();
                async move {
                    let (parts, body) = req.into_parts();
                    let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                    if matches!(
                        glass_wallet::courier::Mail::decode(&bytes),
                        Some(glass_wallet::courier::Mail::Proof(_))
                    ) && slow_first.swap(false, Ordering::SeqCst)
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
        ));
    nodes.network.courier = Some(spawn_router(router).await);
    let section = FaucetSection {
        url: Some("http://127.0.0.1:1".into()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        total: Some(2 * WELCOME),
        welcome_addr: Some("127.0.0.1:0".into()),
        welcome_amount: Some(WELCOME),
        ..Default::default()
    };
    let faucet = Faucet::open(nodes.network.clone(), &section).await.unwrap();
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
