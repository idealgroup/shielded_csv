//! Tipping X handles end to end: the names service inside `glass faucet`,
//! an X sign-in at a mock OAuth provider, and wallets tipping, claiming and
//! taking tips back over a publisher, a vRPC, a validator and a courier on
//! local ports sharing one in-memory DA. The test drives the scan loop and
//! the service's background poll by hand.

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
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use glass_core::claim::sigil::PublisherKey;
use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE};
use glass_core::resource::value::Value;
use glass_core::validator::ValidatorKey;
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
    ConfirmedRoute, Error, Origin, Payout, PayoutState, Resolved, TipChange, TipRecipient,
    TipRoute, TipStatus,
};
use glass_wallet::storage::{FileStorage, MemoryStorage};
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{EscrowState, Network, WalletService};

use glass_cli::faucet::Faucet;
use glass_cli::names::Names;

const WINDOW: u32 = MAX_ANCHOR_AGE;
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
}

impl Nodes {
    /// The nodes, with a courier keeping entries `ttl_secs`.
    async fn spawn(dir: &std::path::Path, ttl_secs: u64) -> Self {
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
            courier: Some(spawn_router(glass_node::courier::router(courier)).await),
            chain: Chain::Local,
            validator: Some(pinned),
            publisher_key: Some(publisher_key.public().0),
            validator_url: Some(validator_url),
            consensus: Consensus::new(MAX_ANCHOR_AGE, WINDOW),
            explorer: None,
            bridge: None,
            bridge_key: None,
            names: None,
        };
        Self {
            da,
            publisher,
            vrpc,
            network,
            scanned: 0,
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
            get(|headers: HeaderMap| async move {
                let auth = headers[header::AUTHORIZATION].to_str().unwrap();
                let user = auth.strip_prefix("Bearer token-").unwrap();
                let (id, handle) = user.split_once(':').unwrap();
                Json(serde_json::json!({"data": {
                    "id": id,
                    "username": handle,
                    "name": format!("{handle} (id {id})"),
                    "created_at": "2020-01-01T00:00:00Z"
                }}))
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
        self.sign_in_at("/names/login/x", site, id, handle).await
    }

    async fn sign_in_at(&self, path: &str, site: &str, id: u64, handle: &str) -> String {
        let response = self
            .http
            .get(format!("{}{path}", self.faucet))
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

    async fn sign_in(&self, id: u64, handle: &str) -> String {
        self.sign_in_from("same-site", id, handle).await
    }

    /// Sign in as `id`, now `handle`, and register the code with `wallet`.
    async fn join(&self, wallet: &WalletService, id: u64, handle: &str) -> Registration {
        let back = self.sign_in(id, handle).await;
        wallet.register_name(&code_of(&back), false).await.unwrap()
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

async fn wallet(network: &Network, clock: &Clock) -> WalletService {
    let mut wallet = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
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
    let dir = std::env::temp_dir().join(format!("glass-names-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let nodes = Nodes::spawn(&dir, ttl_secs).await;
    let x = spawn_router(x_router(X::default())).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // No faucet campaign: the names service runs on its own.
    let section = FaucetSection {
        url: Some(url.clone()),
        app: Some("https://app.test/".into()),
        data_dir: Some(dir.join("faucet")),
        total: Some(1_000_000),
        x: ProviderSection {
            client_id: Some("faucet".into()),
            client_secret: Some("shh".into()),
            auth_url: Some(format!("{x}/authorize")),
            token_url: Some(format!("{x}/token")),
            userinfo_url: Some(format!("{x}/user")),
        },
        ..Default::default()
    };
    let names_section = NamesSection {
        enable: Some(true),
        data_dir: Some(dir.join("names")),
        max_bundles: Some(2),
        app: app.map(str::to_owned),
        ..Default::default()
    };
    let faucet = Arc::new(
        Faucet::open_with_names(nodes.network.clone(), &section, Some(&names_section), &[])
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
    // A keyfile of format 1, older than any this version reads.
    std::fs::write(wallet_dir.join("wallet.bin"), [1u8]).unwrap();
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
        explorer: None,
        bridge: None,
        bridge_key: None,
        names: None,
    };
    let refused = Faucet::open_with_names(network, &section, Some(&names_section), &[])
        .await
        .err()
        .expect("refused");
    assert!(format!("{refused:#}").contains("inside"), "{refused:#}");
    assert_eq!(
        std::fs::read(names_dir.join("names.json")).unwrap(),
        b"kept"
    );
    assert_eq!(std::fs::read(wallet_dir.join("wallet.bin")).unwrap(), [1u8]);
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
async fn land(nodes: &mut Nodes, sender: &mut WalletService) -> Vec<TipChange> {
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
        .filter(|p| matches!(p.state, PayoutState::Credited { acknowledged: true }))
        .map(|p| p.amount.0)
        .collect();
    amounts.sort();
    amounts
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
    let TipRoute::Escrow {
        address,
        uploaded: false,
        ..
    } = tipped.route
    else {
        panic!(
            "not escrowed, or handed over before it is final: {:?}",
            tipped.route
        );
    };
    // Not final: only the sender can move it, and it says so.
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
    assert!(back.ends_with("&handle=newuser"), "{back}");
    // The callback alone binds nothing: a tip now would still be escrowed.
    assert_eq!(
        recipient.lookup_handle("newuser").await.unwrap(),
        Lookup::NotRegistered
    );
    let registration = recipient
        .register_name(&code_of(&back), false)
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
    let account = recipient.top_up_bundles("newuser", 2).await.unwrap();
    assert_eq!((account.unused, account.last_resort), (2, true));
    let waiting = recipient.waiting_tips("newuser").await.unwrap();
    assert_eq!(listed(&waiting, TipState::Waiting), [40, 100]);
    // Another wallet's key cannot list or claim them.
    let stranger = wallet(&network, &clock).await;
    assert!(matches!(
        stranger.waiting_tips("newuser").await,
        Err(Error::Names(glass_wallet::names::ClientError::Refused {
            status: 403,
            ..
        }))
    ));
    let claims = recipient.claim_tips("newuser").await.unwrap();
    assert!(claims.payouts.is_empty());
    let keyfiles: Vec<PathBuf> = claims
        .attempts
        .iter()
        .map(|claim| dir.join(format!("names/escrow/{}.bin", claim.escrow)))
        .collect();
    let mut swept: Vec<u64> = claims
        .attempts
        .iter()
        .map(|claim| claim.result.as_ref().unwrap().amount)
        .collect();
    swept.sort();
    assert_eq!(swept, [40, 100]);
    // Claimed, each is listed with its payout to this wallet's key.
    let waiting = recipient.waiting_tips("newuser").await.unwrap();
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
    let payouts = recipient.collect_payouts("newuser").await.unwrap();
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
    assert!(recipient.waiting_tips("newuser").await.unwrap().is_empty());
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
    let claims = recipient.claim_tips("newuser").await.unwrap();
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
    let waiting = late.waiting_tips("other").await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].state, TipState::Waiting);
    let claims = late.claim_tips("other").await.unwrap();
    assert_eq!(claims.attempts.len(), 1);
    assert!(matches!(
        &claims.attempts[0].result,
        Err(Error::Names(glass_wallet::names::ClientError::Refused { status: 410, error })) if error == "taken_back"
    ));
    let waiting = late.waiting_tips("other").await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].state, TipState::TakenBack);
    assert!(late.claim_tips("other").await.unwrap().attempts.is_empty());
    let request = late
        .new_request(None, None)
        .await
        .unwrap()
        .encode()
        .unwrap();
    let client = NamesClient::with_transport(format!("{url}/names"), ReqwestTransport::shared());
    let signed = Signed::new(
        &late.wallet().name_key(),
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
    assert!(late.waiting_tips("other").await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// A registered handle is paid straight to one of its bundles: two senders
/// get different addresses, no escrow is made, and once the bundles are
/// used up lookups get the last-resort one. An escrowed tip past its expiry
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
            .register_name(&code_of(&back), false)
            .await
            .unwrap()
            .account
            .handle,
        "carol"
    );
    // A second wallet's key cannot take the name without asking to.
    let back = browser.sign_in(9, "Carol").await;
    assert!(matches!(
        bob.register_name(&code_of(&back), false).await,
        Err(Error::Names(glass_wallet::names::ClientError::Refused { status: 409, error })) if error == "bound"
    ));
    carol.top_up_bundles("carol", 2).await.unwrap();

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
    assert!(carol.waiting_tips("carol").await.unwrap().is_empty());
    // The two bundles are used: lookups now get the last-resort one.
    let lookups = [
        alice.lookup_handle("carol").await.unwrap(),
        bob.lookup_handle("carol").await.unwrap(),
    ];
    for lookup in &lookups {
        let Lookup::Registered(registered) = lookup else {
            panic!("carol is registered");
        };
        assert!(registered.last_resort);
    }
    assert_eq!(lookups[0], lookups[1]);
    // Topping up brings fresh bundles back.
    let account = carol.top_up_bundles("carol", 1).await.unwrap();
    assert_eq!(account.unused, 2);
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
    let waiting = dave.waiting_tips("dave").await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].state, TipState::Expired);
    assert!(dave.claim_tips("dave").await.unwrap().attempts.is_empty());
    let request = dave
        .new_request(None, None)
        .await
        .unwrap()
        .encode()
        .unwrap();
    let client = NamesClient::with_transport(format!("{url}/names"), ReqwestTransport::shared());
    let signed = Signed::new(
        &dave.wallet().name_key(),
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
        dave.waiting_tips("dave").await.unwrap()[0].state,
        TipState::Expired
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invite_freezes_verified_signups_until_the_host_explicitly_pays() {
    let Setup {
        mut nodes,
        network,
        browser,
        url,
        clock,
        dir,
        ..
    } = setup("invite", COURIER_TTL).await;
    let keyfile = dir.join("host-wallet");
    let mut host_wallet = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(FileStorage::open(&keyfile).unwrap()),
    )
    .await
    .unwrap()
    .0;
    host_wallet.set_clock(clock.boxed());
    host_wallet.mint(Value(100)).await.unwrap();
    let secret = hex::encode([17; 32]);
    let batch: [u8; 16] = Sha256::digest(secret.as_bytes())[..16].try_into().unwrap();
    let id = hex::encode(batch);
    let host = |action: &str, secret: &str| {
        browser
            .http
            .post(format!("{url}/names/invites/host"))
            .json(&serde_json::json!({ "id": id, "secret": secret, "action": action }))
            .send()
    };
    let join = |id: &str, code: &str| {
        browser
            .http
            .post(format!("{url}/names/invites/join"))
            .json(&serde_json::json!({ "id": id, "code": code }))
            .send()
    };
    let login_path = format!("/names/invites/{id}/login");
    let code = |back: String| {
        let back = reqwest::Url::parse(&back).unwrap();
        assert_eq!(back.query(), None);
        let fragment: HashMap<_, _> =
            oauth2::url::form_urlencoded::parse(back.fragment().unwrap().as_bytes())
                .into_owned()
                .collect();
        assert_eq!(fragment["invite"], id);
        assert_eq!(fragment["signup"], "verified");
        fragment["join_code"].clone()
    };

    assert_eq!(
        host("create", &secret).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        host("close", &id).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let bea = code(browser.sign_in_at(&login_path, "same-site", 7, "Bea").await);
    let before = host("review", &secret)
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(before["count"], 0, "OAuth alone does not join");
    assert_eq!(
        join(&id, "forged").await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let other_secret = hex::encode([18; 32]);
    let other_id = hex::encode(&Sha256::digest(other_secret.as_bytes())[..16]);
    assert_eq!(
        browser
            .http
            .post(format!("{url}/names/invites/host"))
            .json(
                &serde_json::json!({ "id": other_id, "secret": other_secret, "action": "create" })
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        join(&other_id, &bea).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(join(&id, &bea).await.unwrap().status(), StatusCode::OK);
    let renamed = code(
        browser
            .sign_in_at(&login_path, "same-site", 7, "Renamed")
            .await,
    );
    assert_eq!(join(&id, &renamed).await.unwrap().status(), StatusCode::OK);
    let late = code(
        browser
            .sign_in_at(&login_path, "same-site", 9, "Late")
            .await,
    );

    let closed = host("close", &secret)
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(closed["closed"], true);
    assert_eq!(closed["count"], 1);
    assert_eq!(closed["signups"][0]["user_id"], "7");
    assert_eq!(closed["signups"][0]["handle"], "bea");
    assert_eq!(
        join(&id, &late).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        host("review", &secret)
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap(),
        closed
    );
    assert_eq!(host_wallet.balance(), Value(100));
    assert!(host_wallet.history().is_empty());

    // The original handle now names a different account. Neither its
    // registered wallet nor its claimant can receive the signed-up account's tip.
    let mut new_holder = wallet(&network, &clock).await;
    browser.join(&new_holder, 22, "bea").await;
    new_holder.top_up_bundles("bea", 2).await.unwrap();
    let Resolved::Registered { request, .. } = host_wallet.resolve_handle("bea").await.unwrap()
    else {
        panic!("new holder has a wallet");
    };
    let rows = |route, user: &str| {
        vec![TipRecipient {
            handle: "bea".into(),
            user_id: Some(user.into()),
            route,
        }]
    };
    assert!(matches!(
        host_wallet
            .tip_many_with_accounts(
                batch,
                rows(
                    ConfirmedRoute::Registered {
                        address: request.address
                    },
                    "7"
                ),
                Value(10)
            )
            .await,
        Err(Error::TipRouteChanged { .. })
    ));
    let ids = host_wallet
        .tip_many_with_accounts(batch, rows(ConfirmedRoute::Escrow, "7"), Value(10))
        .await
        .unwrap();
    assert_eq!(host_wallet.balance(), Value(90));
    drop(host_wallet);
    let mut host_wallet = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(FileStorage::open(&keyfile).unwrap()),
    )
    .await
    .unwrap();
    host_wallet.set_clock(clock.boxed());
    assert_eq!(
        host_wallet
            .tip_many_with_accounts(batch, rows(ConfirmedRoute::Escrow, "7"), Value(10))
            .await
            .unwrap(),
        ids
    );
    assert!(matches!(
        host_wallet
            .tip_many_with_accounts(batch, rows(ConfirmedRoute::Escrow, "8"), Value(10))
            .await,
        Err(Error::BadTipBatch(_))
    ));
    assert_eq!(
        uploaded(&land(&mut nodes, &mut host_wallet).await, "bea"),
        1
    );
    assert!(new_holder.waiting_tips("bea").await.unwrap().is_empty());

    let mut recipient = wallet(&network, &clock).await;
    browser.join(&recipient, 7, "renamed").await;
    assert_eq!(
        listed(
            &recipient.waiting_tips("renamed").await.unwrap(),
            TipState::Waiting
        ),
        [10]
    );
    let claims = recipient.claim_tips("renamed").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 10);
    nodes.flush_and_scan().await;
    assert_eq!(
        credited(&recipient.collect_payouts("renamed").await.unwrap()),
        [10]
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

/// A sender keeps the bundle its first lookup of a handle gave it, and tips
/// it again without taking another; once the handle names another key, the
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
    assert_eq!(carol.top_up_bundles("carol", 2).await.unwrap().unused, 2);

    // Resolving for display takes one bundle and keeps it; resolving again
    // and tipping use the kept one.
    let Resolved::Registered {
        payee,
        request,
        kept: false,
        ..
    } = alice.resolve_handle("@Carol").await.unwrap()
    else {
        panic!("carol is registered and nothing was kept");
    };
    assert_eq!(
        (payee.handle.as_str(), payee.user_id.as_str()),
        ("carol", "9")
    );
    assert_eq!(carol.name_account("carol").await.unwrap().unused, 1);
    let Resolved::Registered {
        payee: again,
        kept: true,
        ..
    } = alice.resolve_handle("carol").await.unwrap()
    else {
        panic!("the bundle was kept");
    };
    assert_eq!(again, payee);
    for amount in [10, 20] {
        let tipped = alice
            .tip(
                "carol",
                Value(amount),
                None,
                Duration::ZERO,
                tokio::time::sleep,
            )
            .await
            .unwrap();
        let TipRoute::Registered { address, .. } = tipped.route else {
            panic!("carol is registered: {:?}", tipped.route);
        };
        assert_eq!(address, request.address);
        nodes.flush_and_scan().await;
        alice.ratchet().await.unwrap();
    }
    assert_eq!(carol.name_account("carol").await.unwrap().unused, 1);
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(carol.balance(), Value(30));
    // The kept bundle is in the keyfile.
    let reopened = glass_wallet::Wallet::from_keyfile(&alice.wallet().to_keyfile()).unwrap();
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
            .register_name(&code_of(&back), true)
            .await
            .unwrap()
            .outcome,
        "rekeyed"
    );
    carol2.top_up_bundles("carol", 2).await.unwrap();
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
    assert_eq!(carol2.name_account("carol").await.unwrap().unused, 2);
    // Forgetting it takes the new wallet's bundle.
    assert!(alice.forget_handle("@carol").await.unwrap());
    assert!(!alice.forget_handle("carol").await.unwrap());
    let Resolved::Registered {
        key, kept: false, ..
    } = alice.resolve_handle("carol").await.unwrap()
    else {
        panic!("carol is registered");
    };
    assert_eq!(key, carol2.wallet().name_key().derive_pubkey());
    assert_eq!(carol2.name_account("carol").await.unwrap().unused, 1);
    // The earlier tips still name the handle they tipped: it is each
    // payment's own, not the forgotten bundle's. So does one to the new
    // wallet, and a reopened wallet keeps them all.
    alice
        .tip("carol", Value(5), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    let tips = |wallet: &glass_wallet::Wallet| {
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
    let reopened = glass_wallet::Wallet::from_keyfile(&alice.wallet().to_keyfile()).unwrap();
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
    carol.top_up_bundles("carol", 2).await.unwrap();
    let storage = Durable::default();
    let mut first = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap()
    .0;
    first.set_clock(clock.boxed());
    let words = first.wallet().mnemonic().unwrap().to_string();
    let copy = storage.0.lock().unwrap().clone();
    let mut second = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(copy)))),
    )
    .await
    .unwrap();
    second.set_clock(clock.boxed());
    let Resolved::Registered { payee, .. } = first.resolve_handle("carol").await.unwrap() else {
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
    carol2.register_name(&code_of(&back), true).await.unwrap();
    let mut carol2 = carol2;
    carol2.top_up_bundles("carol", 2).await.unwrap();
    let mut restored = WalletService::restore(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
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
    assert!(matches!(&resolved, Resolved::Registered { payee: kept, .. } if kept.key != payee.key));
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
            hex::encode(network.validator.unwrap().serialize())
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
    // `glass wallet <args>`: whether it succeeded, and what it printed.
    let run = |args: Vec<String>| {
        let dir = dir.clone();
        let keyfile = keyfile.clone();
        let flags = flags.clone();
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
    let glass = |args: Vec<String>| async move {
        let (success, stdout, stderr) = run(args.clone()).await;
        assert!(success, "{args:?}: {stdout}\n{stderr}");
        stdout
    };
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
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
        })
    }
}

impl glass_wallet::transport::Transport for Flaky {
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
        if self.fail_inclusion.load(Ordering::SeqCst)
            && url.starts_with(&format!("{}/inclusion/", self.vrpc))
        {
            return Box::pin(async { Err("the proof service is out of reach".into()) });
        }
        if url.ends_with("/names/escrow") && self.fail_escrow.load(Ordering::SeqCst) {
            return Box::pin(async { Err("the names service is out of reach".into()) });
        }
        if url == format!("{}/tx", self.publisher) {
            self.submitted.lock().unwrap().push(body.clone());
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Box::pin(async { Err("cut short before submitting".into()) });
            }
        }
        self.inner.post(url, content_type, body, max_body)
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
    let mut sender =
        WalletService::create(network.clone(), flaky.clone(), Box::new(storage.clone()))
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
    let mut sender = WalletService::open(network.clone(), flaky.clone(), Box::new(storage))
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
    let mut sender =
        WalletService::create(network.clone(), flaky.clone(), Box::new(Durable::default()))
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
    let mut sender = WalletService::create(
        network.clone(),
        flaky.clone(),
        Box::new(MemoryStorage::new()),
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
        std::fs::read_dir(dir.join("lagging/escrow"))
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
    let waiting = jo.waiting_tips("jo").await.unwrap();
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
    kim.top_up_bundles("kim", 2).await.unwrap();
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
                address: request.address,
            }),
            Duration::ZERO,
            tokio::time::sleep,
        )
        .await
        .unwrap();
    assert!(
        matches!(tipped.route, TipRoute::Registered { address, .. } if address == request.address)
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
    let mut sender = WalletService::create(
        network.clone(),
        gate.clone(),
        Box::new(FileStorage::open(&path).unwrap()),
    )
    .await
    .unwrap()
    .0;
    sender.set_clock(clock.boxed());
    sender.mint(Value(500)).await.unwrap();

    let batch = [19; 16];
    let mut routes = vec![
        ("bea".into(), ConfirmedRoute::Escrow),
        ("@KIM".into(), ConfirmedRoute::Escrow),
        ("eli".into(), ConfirmedRoute::Escrow),
    ];
    assert!(matches!(
        sender.tip_many(batch, routes.clone(), Value(200)).await,
        Err(Error::Balance(_))
    ));
    assert!(matches!(
        sender
            .tip_many(
                batch,
                vec![routes[0].clone(), ("@BEA".into(), ConfirmedRoute::Escrow)],
                Value(1)
            )
            .await,
        Err(Error::BadTipBatch(_))
    ));
    assert!(matches!(
        sender
            .tip_many(
                batch,
                (0..26)
                    .map(|i| (format!("user{i}"), ConfirmedRoute::Escrow))
                    .collect(),
                Value(1)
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
    kim.top_up_bundles("kim", 2).await.unwrap();
    assert!(matches!(
        sender.tip_many(batch, routes.clone(), Value(10)).await,
        Err(Error::TipRouteChanged { handle }) if handle == "kim"
    ));
    assert!(sender.history().is_empty());
    assert!(sender.wallet().escrows().is_empty());
    assert_eq!(sender.balance(), Value(500));

    let Resolved::Registered { request, .. } = sender.resolve_handle("kim").await.unwrap() else {
        panic!("kim is registered");
    };
    routes[1].1 = ConfirmedRoute::Registered {
        address: request.address,
    };

    // The publisher accepted the signed batch but its response was lost.
    let publisher = network.publisher.clone();
    gate.lose(move |method, url| method == "POST" && url == format!("{publisher}/tx"));
    let Err(Error::PaymentAfterSpend { ids, .. }) =
        sender.tip_many(batch, routes.clone(), Value(10)).await
    else {
        panic!("the response was lost after the coins were saved");
    };
    let nullifier = sender.pending_nullifier().unwrap();
    assert_eq!(ids.len(), 3);
    drop(sender);

    let offline_names = Gate::new();
    let names_url = network.names.clone().unwrap();
    offline_names.block(move |_, url| url.starts_with(&names_url));
    let mut sender = WalletService::open(
        network,
        offline_names.clone(),
        Box::new(FileStorage::open(&path).unwrap()),
    )
    .await
    .unwrap();
    sender.set_clock(clock.boxed());
    assert_eq!(sender.tip_batch_ids(batch), ids);
    assert_eq!(
        sender
            .tip_many(batch, routes.clone(), Value(10))
            .await
            .unwrap(),
        ids
    );
    assert!(matches!(
        sender.tip_many(batch, routes.clone(), Value(11)).await,
        Err(Error::BadTipBatch(_))
    ));
    // The same handles and amount, but a destination changed: an escrowed
    // recipient now paid at an address, or two rows swapped. Neither is
    // the list the token was paid for, and no payment ids come back.
    let mut redirected = routes.clone();
    let escrowed = redirected
        .iter()
        .position(|(_, route)| *route == ConfirmedRoute::Escrow)
        .unwrap();
    redirected[escrowed].1 = ConfirmedRoute::Registered {
        address: request.address,
    };
    assert!(matches!(
        sender.tip_many(batch, redirected, Value(10)).await,
        Err(Error::BadTipBatch(_))
    ));
    let mut swapped = routes.clone();
    swapped.swap(0, 2);
    assert!(matches!(
        sender.tip_many(batch, swapped, Value(10)).await,
        Err(Error::BadTipBatch(_))
    ));
    assert_eq!(sender.balance(), Value(470));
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
    assert!(
        sender
            .history()
            .iter()
            .all(|t| t.nullifier == Some(nullifier))
    );
    assert_eq!(sender.history()[1].counterparty, request.address);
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
    assert_eq!(kim.balance(), Value(10));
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
    let claims = lee.claim_tips("lee").await.unwrap();
    assert_eq!(claims.attempts.len(), 3);
    assert!(claims.attempts.iter().all(|a| a.result.is_ok()));
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(
        credited(&lee.collect_payouts("lee").await.unwrap()),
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
    let mut sender = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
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
        let wallet = glass_wallet::Wallet::from_keyfile(keyfile).unwrap();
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
    let mut sender = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(interrupted))))),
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
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Gate {
            inner: ReqwestTransport::shared(),
            rule: StdMutex::new(None),
            lose: StdMutex::new(None),
        })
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

impl glass_wallet::transport::Transport for Gate {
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
        if self.blocked("POST", url) {
            return out_of_reach();
        }
        if self.lost("POST", url) {
            let sent = self.inner.post(url, content_type, body, max_body);
            return Box::pin(async move {
                let _ = sent.await;
                Err("the answer was lost".into())
            });
        }
        self.inner.post(url, content_type, body, max_body)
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
        self.inner.put(url, content_type, body, max_body)
    }
}

async fn gated_wallet(network: &Network, gate: &Arc<Gate>, clock: &Clock) -> WalletService {
    let mut wallet = WalletService::create(
        network.clone(),
        gate.clone(),
        Box::new(MemoryStorage::new()),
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
    assert!(matches!(
        tipped.route,
        TipRoute::Escrow {
            uploaded: false,
            ..
        }
    ));
    // Before it is final there is nothing to hand over.
    let changes = sender
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    assert!(changes.is_empty(), "{changes:?}");
    assert_eq!(sender.tips()[0].status, TipStatus::Landing);
    let sue = wallet(&network, &clock).await;
    browser.join(&sue, 16, "sue").await;
    assert!(sue.waiting_tips("sue").await.unwrap().is_empty());

    // Final, with its courier still out of reach: handed over all the same.
    assert_eq!(uploaded(&land(&mut nodes, &mut sender).await, "sue"), 1);
    assert_eq!(sender.tips()[0].status, TipStatus::Waiting);
    names.poll().await;
    let waiting = sue.waiting_tips("sue").await.unwrap();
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
    let mut sender = WalletService::create(
        network.clone(),
        flaky.clone(),
        Box::new(MemoryStorage::new()),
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
    let claims = mo.claim_tips("mo").await.unwrap();
    assert_eq!(claims.attempts.len(), 1);
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 100);
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(credited(&mo.collect_payouts("mo").await.unwrap()), [100]);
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
    let claims = mo.claim_tips("mo").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 50);
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(credited(&mo.collect_payouts("mo").await.unwrap()), [50]);
    assert_eq!(mo.balance(), Value(150));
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
    let mut sender = WalletService::create(
        network.clone(),
        flaky.clone(),
        Box::new(MemoryStorage::new()),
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
    nia.claim_tips("nia").await.unwrap();
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(credited(&nia.collect_payouts("nia").await.unwrap()), [100]);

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
    assert!(nia.waiting_tips("nia").await.unwrap().is_empty());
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
    let other = spawn_router(glass_node::courier::router(Arc::new(
        CourierStore::open(dir.join("other-courier"), CourierLimits::default()).unwrap(),
    )))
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
    let claims = pia.claim_tips("pia").await.unwrap();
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
    let waiting = pia.waiting_tips("pia").await.unwrap();
    let payout = waiting[0].payout.as_ref().unwrap();
    assert_eq!(
        (waiting[0].state, payout.to.clone(), payout.amount),
        (TipState::Claimed, hex::encode(address.to_bytes()), 60)
    );
    let payouts = pia.collect_payouts("pia").await.unwrap();
    assert_eq!(credited(&payouts), [60]);
    assert_eq!(payouts[0].address, Some(address));
    assert_eq!(pia.balance(), Value(60));
    assert!(pia.waiting_tips("pia").await.unwrap().is_empty());
    assert_eq!(
        std::fs::read_dir(dir.join("names/escrow")).unwrap().count(),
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
    let claims = quin.claim_tips("quin").await.unwrap();
    assert!(claims.attempts[0].result.is_ok());
    nodes.flush_and_scan().await;
    names.poll().await;
    gate.block(|method, url| method == "POST" && url.ends_with("/names/received"));
    let payouts = quin.collect_owed().await.unwrap();
    assert_eq!(quin.balance(), Value(25));
    assert!(
        matches!(
            payouts[0].state,
            PayoutState::Credited {
                acknowledged: false
            }
        ),
        "{:?}",
        payouts[0].state
    );
    assert_eq!(credited(&payouts), [] as [u64; 0]);
    assert_eq!(quin.waiting_tips("quin").await.unwrap().len(), 1);
    gate.open();
    let payouts = quin.collect_payouts("quin").await.unwrap();
    assert_eq!(credited(&payouts), [25]);
    assert!(quin.waiting_tips("quin").await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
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
        let claims = ugo.claim_tips("ugo").await.unwrap();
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
    let waiting = ugo.waiting_tips("ugo").await.unwrap();
    assert_eq!(waiting[0].state, TipState::Waiting);
    gate.open();
    let claims = ugo.claim_tips("ugo").await.unwrap();
    assert_eq!(claims.attempts.len(), 1);
    assert!(matches!(
        &claims.attempts[0].result,
        Err(Error::Names(glass_wallet::names::ClientError::Refused { status: 410, error })) if error == "taken_back"
    ));
    let waiting = ugo.waiting_tips("ugo").await.unwrap();
    assert_eq!(waiting[0].state, TipState::TakenBack);
    clock.advance(8 * DAY);
    names.poll().await;
    assert!(ugo.waiting_tips("ugo").await.unwrap().is_empty());
    // Another tip, handed over now, is claimed at once.
    second
        .refresh_tips(Duration::ZERO, tokio::time::sleep)
        .await;
    gate.open();
    let claims = ugo.claim_tips("ugo").await.unwrap();
    assert_eq!(claims.attempts.len(), 1);
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 30);
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(credited(&ugo.collect_payouts("ugo").await.unwrap()), [30]);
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
    let other = spawn_router(glass_node::courier::router(Arc::new(
        CourierStore::open(dir.join("other-courier"), CourierLimits::default()).unwrap(),
    )))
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
    let mut recipient = WalletService::create(
        own.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap()
    .0;
    recipient.set_clock(clock.boxed());
    browser.join(&recipient, 23, "yan").await;
    storage.fail.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        assert!(recipient.claim_tips("yan").await.is_err());
    }
    let waiting = recipient.waiting_tips("yan").await.unwrap();
    assert_eq!(waiting[0].state, TipState::Waiting, "nothing was claimed");

    storage.fail.store(false, Ordering::SeqCst);
    let claims = recipient.claim_tips("yan").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 60);
    drop(recipient);
    let mut recipient =
        WalletService::open(own.clone(), ReqwestTransport::shared(), Box::new(storage))
            .await
            .unwrap();
    recipient.set_clock(clock.boxed());
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(
        credited(&recipient.collect_payouts("yan").await.unwrap()),
        [60]
    );
    assert_eq!(recipient.balance(), Value(60));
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
    let mut sender = WalletService::create(
        network.clone(),
        flaky.clone(),
        Box::new(MemoryStorage::new()),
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
    assert!(matches!(
        tipped.route,
        TipRoute::Escrow {
            uploaded: false,
            ..
        }
    ));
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
    let waiting = recipient.waiting_tips("zed").await.unwrap();
    assert_eq!(
        waiting
            .iter()
            .map(|t| (t.amount, t.state))
            .collect::<Vec<_>>(),
        [(70, TipState::Waiting)]
    );
    let claims = recipient.claim_tips("zed").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 70);
    nodes.flush_and_scan().await;
    names.poll().await;
    assert_eq!(
        credited(&recipient.collect_payouts("zed").await.unwrap()),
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
    let mut vic = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap()
    .0;
    vic.set_clock(clock.boxed());
    browser.join(&vic, 17, "vic").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    let claims = vic.claim_tips("vic").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 45);
    nodes.flush_and_scan().await;
    names.poll().await;
    drop(vic);
    let mut vic = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(before))))),
    )
    .await
    .unwrap();
    vic.set_clock(clock.boxed());
    assert_eq!(credited(&vic.collect_payouts("vic").await.unwrap()), [45]);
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
    let mut sender = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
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
    let mut sender = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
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
    let tip = |sender: &WalletService, amount: u64| {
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
    let claims = first.claim_tips("max").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 35);
    // Arriving, then the handle moves to another wallet.
    let payouts = first.collect_payouts("max").await.unwrap();
    assert!(
        matches!(payouts[0].state, PayoutState::Arriving),
        "{payouts:?}"
    );
    let second = wallet(&network, &clock).await;
    let back = browser.sign_in(31, "max").await;
    second.register_name(&code_of(&back), true).await.unwrap();
    assert!(matches!(
        first.top_up_bundles("max", 1).await,
        Err(Error::Names(glass_wallet::names::ClientError::Refused {
            status: 403,
            ..
        }))
    ));
    assert!(second.waiting_tips("max").await.unwrap().is_empty());
    nodes.flush_and_scan().await;
    names.poll().await;
    let claims = first.claim_tips("max").await.unwrap();
    assert_eq!(credited(&claims.payouts), [35]);
    assert_eq!(first.balance(), Value(35));
    // Acknowledged: nothing is owed to the first wallet's key any more, and
    // the service says so.
    assert!(matches!(
        first.collect_payouts("max").await,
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
        listed(&pat.waiting_tips("pat").await.unwrap(), TipState::Waiting),
        [11, 12, 13]
    );
    let claims = pat.claim_tips("pat").await.unwrap();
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
        credited(&pat.collect_payouts("pat").await.unwrap()),
        [11, 12, 13]
    );
    assert_eq!(pat.balance(), Value(36));
    // Every page's payouts were acknowledged: the service holds none.
    assert!(pat.waiting_tips("pat").await.unwrap().is_empty());
    assert_eq!(
        std::fs::read_dir(dir.join("names/escrow")).unwrap().count(),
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
    let mut ned = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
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
    let claims = ned.claim_tips("ned").await.unwrap();
    assert_eq!(claims.attempts[0].result.as_ref().unwrap().amount, 45);
    let address = claims.attempts[0].address;
    let issued = ned.wallet().addresses_issued();
    nodes.flush_and_scan().await;
    names.poll().await;
    drop(ned);
    let mut ned = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(before))))),
    )
    .await
    .unwrap();
    ned.set_clock(clock.boxed());
    assert!(ned.wallet().addresses_issued() + 300 < issued);
    let payouts = ned.collect_payouts("ned").await.unwrap();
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
    let mut carol = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap()
    .0;
    carol.set_clock(clock.boxed());
    browser.join(&carol, 9, "Carol").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    carol.top_up_bundles("carol", 2).await.unwrap();
    let Resolved::Registered { name, .. } = alice.resolve_handle("carol").await.unwrap() else {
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
    let mut carol = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(before))))),
    )
    .await
    .unwrap();
    carol.set_clock(clock.boxed());
    // The restored keyfile has not issued the bundle's address.
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(carol.balance(), Value(0));
    // Its top-up takes the addresses up again and uploads only new ones.
    let account = carol.top_up_bundles("carol", 2).await.unwrap();
    assert_eq!((account.unused, account.last_resort), (2, true));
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
    let own = spawn_router(glass_node::courier::router(Arc::new(
        CourierStore::open(dir.join("own-courier"), CourierLimits::default()).unwrap(),
    )))
    .await;
    let mut alice = wallet(&network, &clock).await;
    alice.mint(Value(1_000)).await.unwrap();
    let storage = Recorded::default();
    let mut carol = WalletService::create(
        Network {
            courier: Some(own.clone()),
            ..network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap()
    .0;
    carol.set_clock(clock.boxed());
    browser.join(&carol, 9, "carol").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    carol.top_up_bundles("carol", 2).await.unwrap();
    alice
        .tip("carol", Value(10), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    drop(carol);
    // Restored from before its upload, with the network's courier.
    let mut carol = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(before))))),
    )
    .await
    .unwrap();
    carol.set_clock(clock.boxed());
    let recovered = carol.recover_issued().await.unwrap();
    assert!(recovered.moved);
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        carol.balance(),
        Value(0),
        "nothing at the network's courier"
    );
    assert_eq!(recovered.couriers, std::slice::from_ref(&own));
    for courier in &recovered.couriers {
        carol.set_courier(Some(courier.clone()));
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
    let mut carol = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap()
    .0;
    carol.set_clock(clock.boxed());
    browser.join(&carol, 9, "carol").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    carol.top_up_bundles("carol", 2).await.unwrap();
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
            hex::encode(network.validator.unwrap().serialize())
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
            .args(["name", "recover"])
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
        out.contains("took up the addresses this wallet's uploads named"),
        "{out}"
    );
    assert!(
        out.lines()
            .any(|line| line.split_whitespace().eq(["balance:", "10"])),
        "{out}"
    );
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
    let mut first = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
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
    let mut second = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(copy)))),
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
    let mut carol = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap()
    .0;
    carol.set_clock(clock.boxed());
    browser.join(&carol, 9, "carol").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    carol.top_up_bundles("carol", 2).await.unwrap();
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
    let registration = dave.register_name(&code_of(&back), true).await.unwrap();
    assert_eq!(registration.outcome, "rekeyed");
    dave.top_up_bundles("carol", 2).await.unwrap();
    // The first wallet, restored from before its upload.
    let mut carol = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(before))))),
    )
    .await
    .unwrap();
    carol.set_clock(clock.boxed());
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(carol.balance(), Value(0));
    // Its top-up is refused, the handle bound elsewhere, once it has taken
    // up its own uploads' addresses.
    assert!(carol.top_up_bundles("carol", 2).await.is_err());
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
    let mut carol = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap()
    .0;
    carol.set_clock(clock.boxed());
    browser.join(&carol, 9, "carol").await;
    let before = storage.0.lock().unwrap().last().cloned().unwrap();
    carol.top_up_bundles("carol", 2).await.unwrap();
    alice
        .tip("carol", Value(10), None, Duration::ZERO, tokio::time::sleep)
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    drop(carol);
    // Another account signs in as the handle, with another wallet.
    let mut dave = wallet(&network, &clock).await;
    browser.join(&dave, 77, "carol").await;
    dave.top_up_bundles("carol", 2).await.unwrap();
    let mut carol = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(before))))),
    )
    .await
    .unwrap();
    carol.set_clock(clock.boxed());
    assert!(carol.top_up_bundles("carol", 2).await.is_err());
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(carol.balance(), Value(10));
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
    let mut sender =
        WalletService::create(network.clone(), flaky.clone(), Box::new(storage.clone()))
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
    let claims = gina.claim_tips("gina").await.unwrap();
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
    let mut other = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(Durable(Arc::new(StdMutex::new(Some(
            unsigned.to_keyfile(),
        ))))),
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
    let claims = carol.claim_tips("carol").await.unwrap();
    assert_eq!(claims.attempts.len(), 1);
    assert!(claims.attempts[0].result.is_ok());
    nodes.flush_and_scan().await;
    names.poll().await;
    // Restored elsewhere from the keyfile saved before all that.
    let storage = MemoryStorage::new();
    storage.save(&before).await.unwrap();
    let mut restored = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    restored.set_clock(clock.boxed());
    let payouts = restored.collect_owed().await.unwrap();
    assert_eq!(credited(&payouts), [45]);
    assert_eq!(payouts[0].handle, "carol");
    assert_eq!(restored.balance(), Value(45));
    // Acknowledged: nothing is owed any more, by key or under the handle.
    assert!(restored.collect_owed().await.unwrap().is_empty());
    assert!(carol.waiting_tips("carol").await.unwrap().is_empty());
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
    sender.set_courier(None);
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
