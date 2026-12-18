//! Courier delivery and pulls driven through the wallet binary.

use shielded_csv_morps::network::NetworkProver;
use shielded_csv_node::validator::{self as validator_server, ValidatorLedger};
use shielded_csv_node::vrpc as vrpc_server;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use secp256k1::SecretKey;

use shielded_csv_core::claim::sigil::PublisherKey;
use shielded_csv_core::resource::value::Value;
use shielded_csv_core::vrpc::{FullVrpc, VrpcConfig};
use shielded_csv_node::courier::{CourierLimits, CourierStore};
use shielded_csv_node::da::memory::MemoryDa;
use shielded_csv_node::da::{NullifierDa, NullifierScanner};
use shielded_csv_node::publisher::{Publisher, PublisherConfig, server as publisher_server};
use shielded_csv_wallet::Wallet;
use tokio::sync::Mutex;

/// The consensus window the nodes run: the smallest window a
/// network may configure, the maximum anchor age `A`.
const WINDOW: u32 = shielded_csv_core::parameters::MAX_ANCHOR_AGE;
/// The prover the binary runs on these Mock networks.
const PROVER: NetworkProver = NetworkProver::Mock(shielded_csv_core::relations::Mock {
    uniqueness_window: WINDOW,
});

/// What tells the binary which network a wallet is on, with no service to
/// reach: the settings the network identity derives from. A keyfile is
/// opened only under the network it was made on, so even an offline command
/// is given these.
fn offline_flags() -> Vec<String> {
    vec![
        "--publisher-key".into(),
        hex::encode(
            PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap())
                .public()
                .to_bytes(),
        ),
        "--uniqueness-window".into(),
        WINDOW.to_string(),
    ]
}

/// A fresh wallet as the binary would make one offline: bound to the genesis
/// root of the binary's network and recorded as made on it, so the binary
/// opens its keyfile.
fn new_wallet(rng: &mut rand::rngs::StdRng) -> Wallet<NetworkProver> {
    let network =
        on_the_binarys_network(shielded_csv_core::ledger::LedgerConfig::new(WINDOW)).network();
    let genesis = shielded_csv_core::ledger::LedgerRef::genesis_of(&network);
    Wallet::generate_at_with_prover(rng, genesis, PROVER)
        .unwrap()
        .on_network(network)
}

/// Configure the binary's network with its pinned publisher, consensus
/// window and default DA marker.
fn on_the_binarys_network(
    config: shielded_csv_core::ledger::LedgerConfig,
) -> shielded_csv_core::ledger::LedgerConfig {
    shielded_csv_core::ledger::LedgerConfig {
        consensus: shielded_csv_core::parameters::Consensus::new(
            shielded_csv_core::parameters::MAX_ANCHOR_AGE,
            WINDOW,
        ),
        unbound_for_testing: false,
        publisher: Some(PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public()),
        ..config
    }
}

/// A publisher, a vRPC and a validator over one in-memory DA, each served on
/// an ephemeral port. The handles let the test flush and scan between CLI calls.
struct Nodes {
    da: MemoryDa,
    publisher: Arc<Mutex<Publisher<MemoryDa>>>,
    vrpc: Arc<Mutex<FullVrpc>>,
    publisher_url: String,
    courier: Arc<CourierStore>,
    courier_url: String,
    courier_dir: PathBuf,
    vrpc_url: String,
    validator: String,
    validator_url: String,
    scanned: u32,
}

impl Nodes {
    async fn spawn() -> Self {
        let da = MemoryDa::default();
        let validator = shielded_csv_core::testing::validator_key(5);
        let validator_hex = hex::encode(validator.service_key().to_bytes());
        let vrpc = Arc::new(Mutex::new({
            let config = VrpcConfig {
                uniqueness_window: WINDOW,
                max_anchor_age: shielded_csv_core::parameters::MAX_ANCHOR_AGE,
                retention: 2 * WINDOW,
            };
            FullVrpc::with_ledger(
                config,
                shielded_csv_core::ledger::share(shielded_csv_core::ledger::Ledger::new(
                    on_the_binarys_network(FullVrpc::ledger_config(config)),
                )),
            )
        }));
        let ledger = ValidatorLedger::Full(vrpc.lock().await.ledger().clone());
        let validator_url = serve(validator_server::router(validator, ledger)).await;
        let publisher = Arc::new(Mutex::new({
            let config = PublisherConfig {
                max_bundle_size: 4,
                max_queue: 10_000,
                uniqueness_window: WINDOW,
                max_anchor_age: shielded_csv_core::parameters::MAX_ANCHOR_AGE,
            };
            Publisher::with_ledger(
                da.clone(),
                config,
                PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()),
                shielded_csv_core::ledger::share(shielded_csv_core::ledger::Ledger::new(
                    on_the_binarys_network(
                        Publisher::<MemoryDa, shielded_csv_core::ledger::Pruned>::validator_config(
                            config,
                        ),
                    ),
                )),
            )
        }));
        let vrpc_url = serve(vrpc_server::router(
            vrpc.clone(),
            shielded_csv_node::publications::PublicationIndex::default(),
            Default::default(),
        ))
        .await;
        let publisher_url = serve(publisher_server::router(publisher.clone())).await;
        let courier_dir = scratch("courier-store");
        let courier =
            Arc::new(CourierStore::open(courier_dir.clone(), CourierLimits::default()).unwrap());
        let courier_url = shielded_csv_node::testing::spawn_courier(courier.clone()).await;
        Self {
            courier,
            courier_url,
            courier_dir,
            da,
            publisher,
            vrpc,
            publisher_url,
            vrpc_url,
            validator: validator_hex,
            validator_url,
            scanned: 0,
        }
    }

    /// Flush what the publisher holds to the DA and scan the resulting block
    /// into both nodes.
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

    /// The service flags every online command takes. The nodes run a
    /// window of A + 1, not the protocol default, so the wallet is told.
    fn flags(&self) -> Vec<String> {
        vec![
            "--courier".into(),
            self.courier_url.clone(),
            "--publisher".into(),
            self.publisher_url.clone(),
            "--vrpc".into(),
            self.vrpc_url.clone(),
            "--validator".into(),
            self.validator.clone(),
            "--validator-url".into(),
            self.validator_url.clone(),
            "--publisher-key".into(),
            hex::encode(
                PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap())
                    .public()
                    .to_bytes(),
            ),
            "--uniqueness-window".into(),
            WINDOW.to_string(),
        ]
    }
}

async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

fn scratch(name: &str) -> PathBuf {
    // Concurrent test cases share the PID and may request the same store tag.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "shielded-csv-cli-courier-{}-{id}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run `shielded_csv wallet --keyfile <keyfile> <flags…> <args…>`.
async fn shielded_csv(
    dir: &Path,
    keyfile: &Path,
    flags: &[String],
    args: &[&str],
) -> (bool, String, String) {
    let dir = dir.to_path_buf();
    let keyfile = keyfile.to_path_buf();
    let mut all: Vec<String> = flags.to_vec();
    all.extend(args.iter().map(|s| s.to_string()));
    tokio::task::spawn_blocking(move || {
        let output = Command::new(env!("CARGO_BIN_EXE_shielded_csv"))
            .current_dir(&dir)
            .arg("wallet")
            .arg("--keyfile")
            .arg(&keyfile)
            .args(&all)
            .output()
            .expect("the shielded_csv binary runs");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        )
    })
    .await
    .unwrap()
}

fn load(path: &Path) -> Wallet<NetworkProver> {
    Wallet::from_keyfile_with_prover(&std::fs::read(path).unwrap(), PROVER).unwrap()
}

/// A signed request for `wallet`'s first address naming no courier: what a
/// payer is given in place of a bare address.
fn request_to(wallet: &Wallet<NetworkProver>) -> String {
    wallet
        .signed_request(
            shielded_csv_wallet::request::Chain::Local,
            0,
            None,
            None,
            None,
        )
        .unwrap()
        .encode()
        .unwrap()
}

/// The coin code a `create-coin` printed: the one all-hex line of its output.
fn code_from(send_output: &str) -> String {
    send_output
        .lines()
        .map(str::trim)
        .rfind(|l| l.len() > 64 && l.chars().all(|c| c.is_ascii_hexdigit()))
        .unwrap()
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn courier_delivery_and_receive_through_the_binary() {
    let mut nodes = Nodes::spawn().await;
    let dir = scratch("flow");
    let (alice_key, bob_key, carol_key) = (
        dir.join("alice.bin"),
        dir.join("bob.bin"),
        dir.join("carol.bin"),
    );
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let (mut alice, bob, carol) = (
        new_wallet(&mut rng),
        new_wallet(&mut rng),
        new_wallet(&mut rng),
    );
    alice.mint(Value(10)).unwrap();
    for (path, wallet) in [(&alice_key, &alice), (&bob_key, &bob), (&carol_key, &carol)] {
        std::fs::write(path, wallet.to_keyfile()).unwrap();
    }
    let flags = nodes.flags();
    // Bob's request names his courier; Alice delivers there.
    let (ok, to, err) = shielded_csv(&dir, &bob_key, &flags, &["address"]).await;
    assert!(ok, "{err}");
    let to = to.trim().to_owned();
    assert!(to.starts_with("rscsv1"), "{to}");
    let (ok, out, err) = shielded_csv(
        &dir,
        &alice_key,
        &flags,
        &["create-coin", "--to", &to, "--amount", "3"],
    )
    .await;
    assert!(ok, "{err}");
    let code = code_from(&out);
    let (ok, _, err) = shielded_csv(&dir, &alice_key, &flags, &["publish"]).await;
    assert!(ok, "{err}");
    nodes.flush_and_scan().await;
    let (ok, _, err) = shielded_csv(&dir, &alice_key, &flags, &["ratchet"]).await;
    assert!(ok, "{err}");
    let (ok, _, err) = shielded_csv(&dir, &alice_key, &flags, &["deliver", &code]).await;
    assert!(ok, "{err}");
    assert!(err.contains("handed over to the courier"), "{err}");
    assert_eq!(
        load(&alice_key).history()[0].status,
        shielded_csv_wallet::Status::Delivered
    );
    let (ok, proof, err) = shielded_csv(&dir, &alice_key, &flags, &["deliver", &code, "-"]).await;
    assert!(ok, "{err}");
    assert!(
        proof
            .parse::<shielded_csv_wallet::message::DetachedHandoff>()
            .is_ok()
    );
    let mut forged = load(&alice_key).coin_proof(&code.parse().unwrap()).unwrap();
    if let shielded_csv_core::relations::prepare::PrepareStatement::Finalised(finalisation) =
        &mut forged.prepared.statement
    {
        finalisation.published.root = [0xab; 32];
    }
    // The courier lists entries in the order they were posted: the payment's
    // are taken out and posted again after the forged proof, so that it is
    // tried before the coin is received.
    let held = nodes.courier.list(&bob.opening().mailbox(), 0).unwrap();
    let first = held[0].posted_at;
    let bodies: Vec<_> = held
        .iter()
        .map(|e| {
            let body = nodes
                .courier
                .fetch(&bob.opening().mailbox(), &e.id, first)
                .unwrap()
                .unwrap();
            nodes
                .courier
                .delete(&bob.opening().mailbox(), &e.id, first)
                .unwrap();
            body
        })
        .collect();
    nodes
        .courier
        .post(
            &bob.opening().mailbox(),
            &shielded_csv_wallet::message::seal_message_for(
                "rscsv",
                &bob.opening_at(0),
                None,
                &shielded_csv_wallet::message::CourierMessage::Handoff {
                    handoff: shielded_csv_core::claim::coin::CoinHandoff::Coin(Box::new(forged)),
                },
            )
            .unwrap(),
            first,
        )
        .unwrap();
    for body in &bodies {
        nodes
            .courier
            .post(&bob.opening().mailbox(), body, first)
            .unwrap();
    }
    let (ok, out, err) = shielded_csv(&dir, &bob_key, &flags, &["receive"]).await;
    assert!(ok, "{err}");
    assert!(err.contains("deferred 1"), "{err}");
    assert!(out.contains("received 3; balance is now 3"), "{out}");
    let (ok, out, err) = shielded_csv(&dir, &bob_key, &flags, &["receive"]).await;
    assert!(ok, "{err}");
    assert!(out.contains("nothing new at the courier"), "{out}");
    let (ok, _, err) = shielded_csv(&dir, &alice_key, &flags, &["deliver", &code]).await;
    assert!(ok, "{err}");
    assert!(err.contains("handed over to the courier"), "{err}");
    // A request without a courier uses a detached handoff.
    let carol_hex = request_to(&carol);
    let (ok, out, err) = shielded_csv(
        &dir,
        &alice_key,
        &flags,
        &["create-coin", "--to", &carol_hex, "--amount", "1"],
    )
    .await;
    assert!(ok, "{err}");
    let carol_code = code_from(&out);
    let (ok, _, err) = shielded_csv(&dir, &alice_key, &flags, &["publish"]).await;
    assert!(ok, "{err}");
    nodes.flush_and_scan().await;
    let (ok, out, err) = shielded_csv(&dir, &alice_key, &flags, &["ratchet"]).await;
    assert!(ok, "{err}");
    assert!(out.contains("for a manual handoff"), "{out}");
    let (ok, _, err) = shielded_csv(&dir, &alice_key, &flags, &["deliver", &carol_code]).await;
    assert!(!ok);
    assert!(err.contains("names no courier"), "{err}");
    for key in [&bob_key, &carol_key] {
        let (ok, out, err) = shielded_csv(&dir, key, &flags, &["receive"]).await;
        assert!(ok, "{err}");
        assert!(out.contains("nothing new at the courier"), "{out}");
    }
    let (ok, _, err) = shielded_csv(&dir, &bob_key, &offline_flags(), &["receive"]).await;
    assert!(!ok);
    assert!(err.contains("courier is required"), "{err}");
    assert_eq!(load(&bob_key).balance(), Value(3));
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(nodes.courier_dir).unwrap();
}

/// A `429`, the courier's answer to an address past its budget.
fn rate_limited(refused: bool) -> Option<axum::http::StatusCode> {
    refused.then_some(axum::http::StatusCode::TOO_MANY_REQUESTS)
}

/// Bob, with 41 addresses (more than one listing request names, 32), paid by
/// Alice through the binary on the addresses and amounts of `payments`, at
/// a courier over the nodes' store that answers the `/list` requests
/// `refuse` picks by their number (from 0) with the status it gives (a
/// `429`, say). Returns Bob's
/// keyfile, the flags that pull from that courier, and its `/list` count.
async fn bob_paid_behind_a_limit(
    nodes: &mut Nodes,
    dir: &Path,
    payments: &[(u32, u64)],
    refuse: impl Fn(usize) -> Option<axum::http::StatusCode> + Clone + Send + Sync + 'static,
) -> (PathBuf, Vec<String>, Arc<AtomicUsize>) {
    let (alice_key, bob_key) = (dir.join("alice.bin"), dir.join("bob.bin"));
    let lists = Arc::new(AtomicUsize::new(0));
    let counted = lists.clone();
    let limited = shielded_csv_node::testing::spawn_courier_with(nodes.courier.clone(), |router| {
        router.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let refused = (req.method() == axum::http::Method::POST
                    && req.uri().path() == "/list")
                    .then(|| refuse(counted.fetch_add(1, Ordering::SeqCst)))
                    .flatten();
                async move {
                    if let Some(status) = refused {
                        return axum::response::IntoResponse::into_response((
                            status,
                            "refused listing",
                        ));
                    }
                    next.run(req).await
                }
            },
        ))
    })
    .await;
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let (mut alice, mut bob) = (new_wallet(&mut rng), new_wallet(&mut rng));
    alice.mint(Value(10)).unwrap();
    while bob.addresses_issued() < 41 {
        bob.new_address();
    }
    for (path, wallet) in [(&alice_key, &alice), (&bob_key, &bob)] {
        std::fs::write(path, wallet.to_keyfile()).unwrap();
    }
    let flags = nodes.flags();
    let mut codes = Vec::new();
    for &(index, amount) in payments {
        let to = bob
            .signed_request(
                shielded_csv_wallet::request::Chain::Local,
                index,
                Some(limited.clone()),
                None,
                None,
            )
            .unwrap()
            .encode()
            .unwrap();
        let (ok, out, err) = shielded_csv(
            dir,
            &alice_key,
            &flags,
            &["create-coin", "--to", &to, "--amount", &amount.to_string()],
        )
        .await;
        assert!(ok, "{err}");
        codes.push(code_from(&out));
    }
    if !codes.is_empty() {
        let (ok, _, err) = shielded_csv(dir, &alice_key, &flags, &["publish"]).await;
        assert!(ok, "{err}");
        nodes.flush_and_scan().await;
        let (ok, _, err) = shielded_csv(dir, &alice_key, &flags, &["ratchet"]).await;
        assert!(ok, "{err}");
    }
    for code in &codes {
        let (ok, _, err) = shielded_csv(dir, &alice_key, &flags, &["deliver", code]).await;
        assert!(ok, "{err}");
        assert!(err.contains("handed over to the courier"), "{err}");
    }
    let mut bob_flags = flags;
    bob_flags[1] = limited;
    (bob_key, bob_flags, lists)
}

/// `receive` finishes a listing its courier limits within one run: a first
/// listing refused for the rate limit is waited out, and so is one refused
/// partway, the next pull of the same run listing the mailboxes left, so a
/// payment past the refusal is credited, and printed once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receive_waits_out_a_courier_limiting_its_listing() {
    let mut nodes = Nodes::spawn().await;
    let dir = scratch("limited");
    // The first `/list` request is refused, and the third: the first pull
    // lists nothing, the second the first 32 mailboxes only. The payment is
    // to the last address, past the first request.
    let (bob_key, flags, lists) = bob_paid_behind_a_limit(&mut nodes, &dir, &[(40, 2)], |n| {
        rate_limited(matches!(n, 0 | 2))
    })
    .await;
    let (ok, out, err) = shielded_csv(&dir, &bob_key, &flags, &["receive"]).await;
    assert!(ok, "{err}");
    assert_eq!(
        out.matches("received 2; balance is now 2").count(),
        1,
        "{out}"
    );
    assert_eq!(err.matches("waiting 4 s").count(), 2, "{err}");
    assert!(!err.contains("warning"), "{err}");
    assert_eq!(lists.load(Ordering::SeqCst), 4);
    assert_eq!(load(&bob_key).balance(), Value(2));
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(nodes.courier_dir).unwrap();
}

/// `receive` stops pulling a courier that refuses every listing after
/// three waits that move nothing on, warns that it is unfinished, and says
/// the pull was incomplete rather than that nothing is new.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receive_stops_waiting_for_a_courier_that_never_lists() {
    let mut nodes = Nodes::spawn().await;
    let dir = scratch("stalled");
    let (bob_key, flags, lists) =
        bob_paid_behind_a_limit(&mut nodes, &dir, &[], |_| rate_limited(true)).await;
    let (ok, out, err) = shielded_csv(&dir, &bob_key, &flags, &["receive"]).await;
    assert!(ok, "{err}");
    // No mailbox was checked: nothing received is not nothing new.
    assert!(!out.contains("nothing new at the courier"), "{out}");
    assert!(out.contains("pull incomplete"), "{out}");
    assert_eq!(err.matches("waiting 4 s").count(), 3, "{err}");
    assert!(err.contains("kept stopping this wallet's pulls"), "{err}");
    assert_eq!(lists.load(Ordering::SeqCst), 4);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(nodes.courier_dir).unwrap();
}

/// A command that pulls before listing introductions or requests says when
/// the pull did not check every mailbox: here the courier refuses the first
/// listing for the rate limit and is down when the run pulls it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn introductions_and_requests_report_an_incomplete_pull() {
    let mut nodes = Nodes::spawn().await;
    let dir = scratch("incomplete");
    let (bob_key, flags, _) = bob_paid_behind_a_limit(&mut nodes, &dir, &[], |n| {
        Some(match n % 2 {
            0 => axum::http::StatusCode::TOO_MANY_REQUESTS,
            _ => axum::http::StatusCode::SERVICE_UNAVAILABLE,
        })
    })
    .await;
    let (ok, out, err) = shielded_csv(&dir, &bob_key, &flags, &["contact", "introductions"]).await;
    assert!(ok, "{err}");
    assert!(!out.contains("no introductions waiting"), "{out}");
    assert!(out.contains("pull incomplete"), "{out}");
    assert!(err.contains("could not reach courier"), "{err}");
    let (ok, out, err) = shielded_csv(&dir, &bob_key, &flags, &["request", "list"]).await;
    assert!(ok, "{err}");
    assert_eq!(out, "no requests waiting");
    assert!(err.contains("could not reach courier"), "{err}");
    assert!(err.contains("mailboxes checked only"), "{err}");
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(nodes.courier_dir).unwrap();
}

/// A pull after a wait that fails (here the keyfile cannot be saved) fails
/// `receive`, after the credits of the pulls before it were printed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receive_fails_on_a_later_pull_after_printing_the_earlier_credits() {
    let mut nodes = Nodes::spawn().await;
    let dir = scratch("later-failure");
    // A directory where a save writes its temporary file: the third `/list`
    // request, the second pull's, makes every save after it fail.
    let blocker = dir.join("bob.bin.tmp");
    let block = blocker.clone();
    let (bob_key, flags, lists) =
        bob_paid_behind_a_limit(&mut nodes, &dir, &[(2, 1), (40, 2)], move |n| {
            if n == 2 {
                std::fs::create_dir(&block).unwrap();
            }
            rate_limited(n == 1)
        })
        .await;
    let (ok, out, err) = shielded_csv(&dir, &bob_key, &flags, &["receive"]).await;
    assert!(!ok, "{out}");
    assert!(err.contains("Error: keyfile storage"), "{err}");
    assert_eq!(
        out.matches("received 1; balance is now 1").count(),
        1,
        "{out}"
    );
    assert!(!out.contains("received 2"), "{out}");
    assert_eq!(err.matches("waiting 4 s").count(), 1, "{err}");
    assert_eq!(lists.load(Ordering::SeqCst), 3);
    std::fs::remove_dir(&blocker).unwrap();
    assert_eq!(load(&bob_key).balance(), Value(1));
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(nodes.courier_dir).unwrap();
}

/// Each command that changes the wallet backs it up at the courier, and
/// `restore` brings it back from the words on stdin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_is_restored_from_its_words_through_the_binary() {
    let nodes = Nodes::spawn().await;
    let dir = scratch("restore");
    let (keyfile, restored) = (dir.join("wallet.bin"), dir.join("restored.bin"));
    let flags = nodes.flags();
    let (ok, _, err) = shielded_csv(&dir, &keyfile, &flags, &["init"]).await;
    assert!(ok, "{err}");
    let (ok, _, err) = shielded_csv(&dir, &keyfile, &flags, &["mint", "--amount", "4"]).await;
    assert!(ok, "{err}");
    assert!(!err.contains("backup"), "{err}");
    let words = load(&keyfile).mnemonic().unwrap().to_string();

    let (cwd, into) = (dir.clone(), restored.clone());
    let output = tokio::task::spawn_blocking(move || {
        let mut child = Command::new(env!("CARGO_BIN_EXE_shielded_csv"))
            .current_dir(cwd)
            .arg("wallet")
            .arg("--keyfile")
            .arg(into)
            .args(&flags)
            .arg("restore")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("the shielded_csv binary runs");
        use std::io::Write;
        writeln!(child.stdin.take().unwrap(), "{words}").unwrap();
        child.wait_with_output().unwrap()
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("balance:  4"), "{stdout}");
    // The same account, collecting two addresses beyond the backup's count.
    let (restored, original) = (load(&restored), load(&keyfile));
    assert_eq!(restored.addresses_issued(), original.addresses_issued() + 2);
    assert_eq!(restored.history(), original.history());
    assert_eq!(restored.balance(), original.balance());
    assert_eq!(restored.mnemonic(), original.mnemonic());
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(&nodes.courier_dir).unwrap();
}

/// Contacts through the binary: a contact added, a request to it in an
/// introduction, acceptance, the request listed with the sender's name, then
/// cancelled, and another dismissed; then the contact removed, which
/// cancels the request still open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn contacts_and_requests_through_the_binary() {
    let nodes = Nodes::spawn().await;
    let dir = scratch("contacts");
    let (alice_key, bob_key) = (dir.join("alice.bin"), dir.join("bob.bin"));
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    for path in [&alice_key, &bob_key] {
        std::fs::write(path, new_wallet(&mut rng).to_keyfile()).unwrap();
    }
    let flags = nodes.flags();
    let run = async |keyfile: &Path, args: &[&str]| {
        let (ok, out, err) = shielded_csv(&dir, keyfile, &flags, args).await;
        assert!(ok, "{args:?}: {err}");
        out
    };

    let card = run(&bob_key, &["contact", "card"]).await;
    run(&alice_key, &["contact", "add", "bob", &card]).await;
    assert!(
        run(&alice_key, &["contact", "list"])
            .await
            .contains("pending")
    );
    // Adding sends nothing: asking does, in an introduction that carries the request.
    assert_eq!(
        run(&bob_key, &["contact", "introductions"]).await,
        "no introductions waiting"
    );
    let hash = run(
        &alice_key,
        &["request", "send", "0", "--amount", "5", "--memo", "lunch"],
    )
    .await;
    let introductions = run(&bob_key, &["contact", "introductions"]).await;
    assert!(introductions.contains("1 request(s)"), "{introductions}");
    let address = introductions.split_whitespace().next().unwrap().to_owned();
    assert_eq!(
        run(&bob_key, &["request", "list"]).await,
        "no requests waiting"
    );
    // Accepting makes it a request from the new contact.
    run(&bob_key, &["contact", "accept", &address, "alice"]).await;
    run(&alice_key, &["receive"]).await;
    let list = run(&alice_key, &["contact", "list"]).await;
    assert!(list.contains("bob") && !list.contains("pending"), "{list}");
    let listed = run(&bob_key, &["request", "list"]).await;
    assert!(
        listed.starts_with(&hash) && listed.contains("from alice") && listed.contains("lunch"),
        "{listed}"
    );
    run(&alice_key, &["request", "cancel", "0", &hash]).await;
    assert_eq!(
        run(&bob_key, &["request", "list"]).await,
        "no requests waiting"
    );
    // A request sent and dismissed is not listed again.
    let dismissed = run(&alice_key, &["request", "send", "0"]).await;
    run(&bob_key, &["request", "dismiss", &dismissed]).await;
    assert_eq!(
        run(&bob_key, &["request", "list"]).await,
        "no requests waiting"
    );
    // A payment to the contact's card names the contact it went to.
    run(&alice_key, &["mint", "--amount", "4"]).await;
    run(&alice_key, &["pay", "--timeout", "0", "--to", &card, "1"]).await;
    let history = run(&alice_key, &["history"]).await;
    assert!(history.contains("to contact bob (0)"), "{history}");
    // Removing the contact cancels the requests open in this wallet (it has
    // not pulled Bob's decline of the first), and says so.
    let hash = run(&alice_key, &["request", "send", "0", "--amount", "7"]).await;
    assert!(run(&bob_key, &["request", "list"]).await.starts_with(&hash));
    assert_eq!(
        run(&alice_key, &["contact", "remove", "0"]).await,
        format!("cancelled request {dismissed}\ncancelled request {hash}")
    );
    assert_eq!(
        run(&bob_key, &["request", "list"]).await,
        "no requests waiting"
    );
    // A removed contact is gone, and removing it again is refused.
    assert_eq!(
        run(&alice_key, &["contact", "list"]).await,
        "no contacts yet"
    );
    let (ok, _, err) = shielded_csv(&dir, &alice_key, &flags, &["contact", "remove", "0"]).await;
    assert!(!ok && err.contains("no contact 0"), "{err}");
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(&nodes.courier_dir).unwrap();
}

/// `request list` and `request dismiss` go on from the keyfile when the
/// courier is down: an accepted request is listed and dismissed, the
/// outage reported on stderr, and the decline is sent by a later pull.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_are_listed_and_dismissed_through_a_courier_outage() {
    use axum::response::IntoResponse;
    use std::sync::atomic::AtomicBool;

    let nodes = Nodes::spawn().await;
    let dir = scratch("outage");
    let store_dir = scratch("outage-store");
    let store = Arc::new(CourierStore::open(store_dir.clone(), CourierLimits::default()).unwrap());
    let down = Arc::new(AtomicBool::new(false));
    let flag = down.clone();
    let url = shielded_csv_node::testing::spawn_courier_with(store, move |router| {
        router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let down = flag.load(Ordering::SeqCst);
                async move {
                    if down {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        next.run(request).await
                    }
                }
            },
        ))
    })
    .await;
    let (alice_key, bob_key) = (dir.join("alice.bin"), dir.join("bob.bin"));
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    for path in [&alice_key, &bob_key] {
        std::fs::write(path, new_wallet(&mut rng).to_keyfile()).unwrap();
    }
    let mut flags = nodes.flags();
    assert_eq!(flags[0], "--courier");
    flags[1] = url;
    let run = async |keyfile: &Path, args: &[&str]| {
        let (ok, out, err) = shielded_csv(&dir, keyfile, &flags, args).await;
        assert!(ok, "{args:?}: {err}");
        (out, err)
    };

    let (card, _) = run(&bob_key, &["contact", "card"]).await;
    run(&alice_key, &["contact", "add", "bob", &card]).await;
    let (hash, _) = run(&alice_key, &["request", "send", "0", "--amount", "5"]).await;
    let (introductions, _) = run(&bob_key, &["contact", "introductions"]).await;
    let address = introductions.split_whitespace().next().unwrap().to_owned();
    run(&bob_key, &["contact", "accept", &address, "alice"]).await;
    run(&alice_key, &["receive"]).await;

    down.store(true, Ordering::SeqCst);
    let (listed, err) = run(&bob_key, &["request", "list"]).await;
    assert!(
        listed.starts_with(&hash) && listed.contains("from alice"),
        "{listed}"
    );
    assert!(err.contains("could not refresh requests"), "{err}");
    let (_, err) = run(&bob_key, &["request", "dismiss", &hash]).await;
    assert!(err.contains("could not refresh requests"), "{err}");
    assert!(err.contains("sent by a later pull"), "{err}");
    let (listed, _) = run(&bob_key, &["request", "list"]).await;
    assert_eq!(listed, "no requests waiting");

    // The courier is back: Bob's next pull sends the decline.
    down.store(false, Ordering::SeqCst);
    run(&bob_key, &["receive"]).await;
    run(&alice_key, &["receive"]).await;
    let (sent, _) = run(&alice_key, &["request", "list", "--all"]).await;
    assert!(
        sent.lines()
            .any(|l| l.starts_with(&hash) && l.contains("to bob") && l.ends_with("declined")),
        "{sent}"
    );
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(store_dir).unwrap();
    std::fs::remove_dir_all(&nodes.courier_dir).unwrap();
}
