//! The faucet end to end: a login at a mock OAuth provider, the claim paid
//! into a wallet through its courier, and the once-a-day limit, over a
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

use glass_cli::faucet::{DAY, Faucet};

const WINDOW: u32 = MAX_ANCHOR_AGE;
const AMOUNT: u64 = 100;

struct Nodes {
    da: MemoryDa,
    publisher: Arc<Mutex<Publisher<MemoryDa>>>,
    vrpc: Arc<Mutex<FullVrpc>>,
    network: Network,
    courier_dir: PathBuf,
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
            courier: Some(spawn_router(glass_node::courier::router(courier)).await),
            chain: Chain::Local,
            validator: Some(pinned),
            publisher_key: Some(publisher_key.public().0),
            validator_url: Some(validator_url),
            consensus: Consensus::new(MAX_ANCHOR_AGE, WINDOW),
            explorer: None,
        };
        Self {
            da,
            publisher,
            vrpc,
            network,
            courier_dir,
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
                Json(serde_json::json!({"id": user.parse::<u64>().unwrap(), "login": "someone"}))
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
    /// Start a login for `request` as `user`, from the app on the faucet's
    /// own site; the faucet's cookie and the callback the provider sends the
    /// browser to.
    async fn sign_in(&self, request: &str, user: u64) -> (String, String) {
        let response = self
            .http
            .get(format!("{}/login/github", self.faucet))
            .query(&[("request", request)])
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

    async fn claim(&self, request: &str, user: u64) -> String {
        let (cookie, callback) = self.sign_in(request, user).await;
        self.finish(&callback, &cookie).await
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
async fn a_login_claims_once_a_day_until_the_faucet_runs_dry() {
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
    let status: serde_json::Value = browser
        .http
        .get(format!("{url}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        status,
        serde_json::json!({"amount": AMOUNT, "balance": AMOUNT * 5 / 2, "providers": ["github"]})
    );

    // A login started from another site, or typed in, is refused: it could
    // pay a request the user never made.
    let mut alice = wallet(&nodes.network).await;
    let to = request(&mut alice).await;
    for site in ["cross-site", "none"] {
        let response = browser
            .http
            .get(format!("{url}/login/github"))
            .query(&[("request", &to)])
            .header("sec-fetch-site", site)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    // Alice claims, and the coins arrive through her courier once the
    // payout lands.
    assert_eq!(browser.claim(&to, 1).await, "https://app.test/?faucet=paid");
    // Another login's claim waits for that payout to land, and is not
    // recorded until it is paid. Its browser gives up meanwhile, which does
    // not cancel the claim: it is paid and recorded all the same.
    let mut bob = wallet(&nodes.network).await;
    let to = request(&mut bob).await;
    let waiting = tokio::spawn({
        let (browser, to) = (browser.clone(), to.clone());
        async move { browser.claim(&to, 2).await }
    });
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(!waiting.is_finished());
    waiting.abort();
    let claims = std::fs::read_to_string(dir.join("faucet/claims.json")).unwrap();
    assert_eq!(claims.matches("github:").count(), 1, "{claims}");
    nodes.flush_and_scan().await;
    faucet.settle().await;
    let received = alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(received.received.len(), 1);
    assert_eq!(alice.balance(), Value(AMOUNT));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let claims = std::fs::read_to_string(dir.join("faucet/claims.json")).unwrap();
        if claims.matches("github:").count() == 2 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{claims}");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    nodes.flush_and_scan().await;
    faucet.settle().await;
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.balance(), Value(AMOUNT));
    let status: serde_json::Value = browser
        .http
        .get(format!("{url}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["balance"], AMOUNT / 2);

    // The same login again, for another wallet, the same day: refused.
    let back = browser.claim(&to, 1).await;
    let next: u64 = back
        .strip_prefix("https://app.test/?faucet=claimed&next=")
        .unwrap_or_else(|| panic!("{back}"))
        .parse()
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(next > now && next <= now + DAY, "{next}");
    let claims = std::fs::read_to_string(dir.join("faucet/claims.json")).unwrap();
    assert!(
        !claims.contains("someone") && claims.matches("github:").count() == 2,
        "{claims}"
    );

    // A login finished in another browser than the one that started it,
    // with another login's cookie or none, is refused.
    let (_, callback) = browser.sign_in(&to, 3).await;
    let (cookie, other) = browser.sign_in(&to, 3).await;
    for cookie in [cookie.as_str(), ""] {
        assert_eq!(
            browser.finish(&callback, cookie).await,
            "https://app.test/?faucet=expired"
        );
    }
    // Half a claim left: the faucet says it is empty, and the claim does
    // not count against the login.
    assert_eq!(
        browser.finish(&other, &cookie).await,
        "https://app.test/?faucet=empty"
    );
    let claims = std::fs::read_to_string(dir.join("faucet/claims.json")).unwrap();
    assert_eq!(claims.matches("github:").count(), 2, "{claims}");
    // A login is finished once.
    assert_eq!(
        browser.finish(&other, &cookie).await,
        "https://app.test/?faucet=expired"
    );
    // The provider turned the user away.
    let (cookie, callback) = browser.sign_in(&to, 3).await;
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
    // A request naming another courier, or another amount, is not paid.
    let mut elsewhere = bob.new_request(None, None).await.unwrap();
    elsewhere.courier = Some("http://127.0.0.1:1".into());
    let other_amount = bob.new_request(Some(Value(1)), None).await.unwrap();
    for request in [elsewhere, other_amount] {
        let response = browser
            .http
            .get(format!("{url}/login/github"))
            .query(&[("request", request.encode().unwrap())])
            .send()
            .await
            .unwrap();
        assert_eq!(location(&response), "https://app.test/?faucet=request");
    }

    std::fs::remove_dir_all(&dir).unwrap();
    let _ = std::fs::remove_dir_all(nodes.courier_dir);
}
