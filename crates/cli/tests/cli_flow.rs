//! The whole payment flow driven through the `shielded_csv wallet` binary:
//! `create-coin`, `publish` (including a failed submission and its retry),
//! `ratchet`, `deliver`, `receive`, and `pay` with several recipients —
//! against an in-process publisher, DA layer, and vRPC, scanned between steps
//! as a node's loops would.

use shielded_csv_morps::network::NetworkProver;
use shielded_csv_node::validator::{self as validator_server, ValidatorLedger};
use shielded_csv_node::vrpc as vrpc_server;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use secp256k1::SecretKey;

use shielded_csv_core::claim::sigil::PublisherKey;
use shielded_csv_core::claim::sigil::{AccountStateCommitment, encode_bundle};
use shielded_csv_core::resource::value::Value;
use shielded_csv_core::vrpc::{FullVrpc, VrpcConfig};
use shielded_csv_node::da::memory::MemoryDa;
use shielded_csv_node::da::{NullifierDa, NullifierScanner};
use shielded_csv_node::publications::{PublicationIndex, PublishedBlock};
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

/// The genesis root of the network the `shielded_csv wallet` binary is on in these
/// tests: it is given the window and derives its identity with an empty DA marker. The
/// in-process nodes run the same network ([`on_the_binarys_network`]), and
/// wallets made here bind its genesis root.
fn genesis() -> shielded_csv_core::ledger::StateRoot {
    shielded_csv_core::ledger::StateRoot::genesis_of(
        &on_the_binarys_network(shielded_csv_core::ledger::LedgerConfig::new(WINDOW)).network(),
    )
}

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
    vrpc_url: String,
    validator: String,
    validator_url: String,
    /// Where each scanned block's publications sit, as the scan loop would
    /// record them: what a bridge reads a sigil's DA height from.
    index: PublicationIndex,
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
        let index = PublicationIndex::default();
        let vrpc_url = serve(vrpc_server::router(
            vrpc.clone(),
            index.clone(),
            Default::default(),
        ))
        .await;
        let publisher_url = serve(publisher_server::router(publisher.clone())).await;
        Self {
            da,
            publisher,
            vrpc,
            publisher_url,
            vrpc_url,
            validator: validator_hex,
            validator_url,
            index,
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
        let mut vrpc = self.vrpc.lock().await;
        vrpc.commit_block(block.height, [0u8; 32], block.payloads.clone())
            .unwrap();
        let indexed = PublishedBlock::scanned(
            block.height,
            [0u8; 32],
            block
                .payloads
                .iter()
                .map(|p| (format!("{:064x}", block.height), p.as_slice())),
            &*vrpc.ledger().lock().unwrap(),
        );
        for indexed in indexed {
            self.index.record(indexed).unwrap();
        }
        self.scanned = block.height + 1;
    }

    /// Put a block with one unrelated sigil on the DA and scan it in, so the
    /// ledger has history for a lifetime range to cover.
    async fn filler_block(&mut self, i: u8) {
        let mut bytes = [0u8; 32];
        bytes[0] = i;
        bytes[31] = 1;
        let sigil = shielded_csv_core::resource::id::IDSeed(bytes)
            .genesis_privkey(&[0u8; 32])
            .sign_account_state(
                &AccountStateCommitment([i; 32]),
                &shielded_csv_core::ledger::LedgerRef::genesis_of(
                    &on_the_binarys_network(shielded_csv_core::ledger::LedgerConfig::new(WINDOW))
                        .network(),
                ),
                [0; 16],
            );
        let bundle = encode_bundle(
            &PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap())
                .sign(vec![sigil], &|n: u64| (n == 1).then(genesis)),
        );
        self.da.publish(&bundle, 0).await.unwrap();
        self.flush_and_scan().await;
    }

    /// The service flags every online command takes. The nodes run a
    /// window of A + 1, not the protocol default, so the wallet is told.
    fn flags(&self) -> Vec<String> {
        vec![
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
    let dir = std::env::temp_dir().join(format!("shielded-csv-flow-{}-{name}", std::process::id()));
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

/// Alice sends twice offline, publishes once — first against a publisher
/// that is not there, then for real — ratchets once the block is scanned,
/// hands Bob two coin proofs, and Bob credits both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_goes_end_to_end_through_the_binary() {
    let mut nodes = Nodes::spawn().await;
    nodes.filler_block(1).await;
    let dir = scratch("end-to-end");
    let (alice_key, bob_key) = (dir.join("alice.bin"), dir.join("bob.bin"));
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let (mut alice, bob) = (new_wallet(&mut rng), new_wallet(&mut rng));
    alice.mint(Value(10)).unwrap();
    std::fs::write(&alice_key, alice.to_keyfile()).unwrap();
    std::fs::write(&bob_key, bob.to_keyfile()).unwrap();
    let bob_address = request_to(&bob);
    let flags = nodes.flags();

    // Two sends, offline: same upcoming nullifier on both codes, and the
    // coins are not yet transferable.
    let (ok, out, err) = shielded_csv(
        &dir,
        &alice_key,
        &offline_flags(),
        &["create-coin", "--to", &bob_address, "--amount", "3"],
    )
    .await;
    assert!(ok, "{err}");
    assert!(out.contains("nullifier (on next publish)"), "{out}");
    let code_a = code_from(&out);
    let (ok, out, err) = shielded_csv(
        &dir,
        &alice_key,
        &offline_flags(),
        &["create-coin", "--to", &bob_address, "--amount", "2"],
    )
    .await;
    assert!(ok, "{err}");
    let code_b = code_from(&out);
    assert_eq!(load(&alice_key).balance(), Value(5));
    let (ok, _, err) = shielded_csv(
        &dir,
        &alice_key,
        &offline_flags(),
        &["deliver", &code_a, "-"],
    )
    .await;
    assert!(!ok);
    assert!(err.contains("not yet ratcheted on"), "{err}");

    // A publish against a publisher that is not there fails before anything
    // is signed for it.
    let nullifier = load(&alice_key).next_nullifier();
    let mut unreachable = flags.clone();
    unreachable[1] = "http://127.0.0.1:1".into();
    let (ok, _, _) = shielded_csv(&dir, &alice_key, &unreachable, &["publish"]).await;
    assert!(!ok);
    assert!(!load(&alice_key).ratchet_pending());

    // A publisher on the wallet's consensus that then takes no sigil: the
    // publish fails, but the sigil was signed and stored first. The wallet
    // is pending on it, nothing rotated, and the nullifier the codes name
    // is unchanged. The lifetime-uniqueness check ran over real history,
    // under the nodes' window.
    let status: serde_json::Value = reqwest::get(format!("{}/status", flags[1]))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut refusing = flags.clone();
    refusing[1] = serve(
        axum::Router::new()
            .route(
                "/status",
                axum::routing::get(move || {
                    let status = status.clone();
                    async move { axum::Json(status) }
                }),
            )
            .route(
                "/tx",
                axum::routing::post(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
            ),
    )
    .await;
    let (ok, _, _) = shielded_csv(&dir, &alice_key, &refusing, &["publish"]).await;
    assert!(!ok);
    let after = load(&alice_key);
    assert!(after.ratchet_pending());
    assert_eq!(after.next_nullifier(), nullifier);
    let signed = *after.pending_sigil().unwrap();

    // The real publish resends that same sigil: one sigil for both coins,
    // signed exactly once.
    let (ok, out, err) = shielded_csv(&dir, &alice_key, &flags, &["publish"]).await;
    assert!(ok, "{err}");
    assert!(out.contains("resubmitted the pending sigil"), "{out}");
    assert!(out.contains("state published"), "{out}");
    assert!(out.contains(&nullifier.to_string()), "{out}");
    assert_eq!(load(&alice_key).pending_sigil().copied(), Some(signed));
    // Nothing more can be sent or published until it is ratcheted on.
    let (ok, _, err) = shielded_csv(
        &dir,
        &alice_key,
        &offline_flags(),
        &["create-coin", "--to", &bob_address, "--amount", "1"],
    )
    .await;
    assert!(!ok);
    assert!(err.contains("run `ratchet` first"), "{err}");
    // Publishing again resends the same sigil, which the publisher accepts
    // again, unchanged.
    let (ok, out, err) = shielded_csv(&dir, &alice_key, &flags, &["publish"]).await;
    assert!(ok, "{err}");
    assert!(out.contains("resubmitted the pending sigil"), "{out}");
    assert_eq!(load(&alice_key).pending_sigil().copied(), Some(signed));
    // Not on the ledger yet either: the ratchet says how long it can still
    // land.
    let (ok, out, err) = shielded_csv(&dir, &alice_key, &flags, &["ratchet"]).await;
    assert!(ok, "{err}");
    assert!(out.contains("not on the ledger yet"), "{out}");

    // The block lands; Alice ratchets on it.
    nodes.flush_and_scan().await;
    let (ok, out, err) = shielded_csv(&dir, &alice_key, &flags, &["ratchet"]).await;
    assert!(ok, "{err}");
    assert!(out.contains("ratcheted"), "{out}");
    let alice = load(&alice_key);
    assert!(!alice.ratchet_pending());
    assert_eq!(alice.ratcheted().last().copied(), Some(nullifier));
    // With the publication taken up, there is nothing left to ratchet on.
    let (ok, _, err) = shielded_csv(&dir, &alice_key, &flags, &["ratchet"]).await;
    assert!(!ok);
    assert!(err.contains("no finalisation is pending"), "{err}");

    // Both coins are finalised by the latest ratchet, so both proofs come
    // from the keyfile alone.
    let (ok, proof_a, err) = shielded_csv(
        &dir,
        &alice_key,
        &offline_flags(),
        &["deliver", &code_a, "-"],
    )
    .await;
    assert!(ok, "{err}");
    let (ok, proof_b, err) = shielded_csv(
        &dir,
        &alice_key,
        &offline_flags(),
        &["deliver", &code_b, "-"],
    )
    .await;
    assert!(ok, "{err}");

    // Bob credits both, and neither twice.
    for (proof, expected) in [(&proof_a, 3), (&proof_b, 5)] {
        let (ok, out, err) = shielded_csv(&dir, &bob_key, &flags, &["receive", proof]).await;
        assert!(ok, "{err}");
        assert!(out.contains(&format!("balance is now {expected}")), "{out}");
    }
    let (ok, _, err) = shielded_csv(&dir, &bob_key, &flags, &["receive", &proof_a]).await;
    assert!(!ok);
    assert!(err.contains("already received"), "{err}");
    assert_eq!(load(&bob_key).balance(), Value(5));
    assert_eq!(load(&alice_key).balance(), Value(5));

    let _ = std::fs::remove_dir_all(&dir);
}

/// `pay` takes one `--to` group per recipient, each value told apart by its
/// form, checks them all before making a coin, and publishes one sigil for
/// every recipient. With no wait, `ratchet` and `deliver` finish the
/// payments once the block lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pay_takes_a_group_per_recipient() {
    let mut nodes = Nodes::spawn().await;
    nodes.filler_block(1).await;
    let dir = scratch("pay");
    let (alice_key, bob_key, carol_key) = (
        dir.join("alice.bin"),
        dir.join("bob.bin"),
        dir.join("carol.bin"),
    );
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let (mut alice, bob) = (new_wallet(&mut rng), new_wallet(&mut rng));
    let carol = new_wallet(&mut rng);
    alice.mint(Value(10)).unwrap();
    std::fs::write(&alice_key, alice.to_keyfile()).unwrap();
    std::fs::write(&bob_key, bob.to_keyfile()).unwrap();
    std::fs::write(&carol_key, carol.to_keyfile()).unwrap();
    let bob_address = request_to(&bob);
    let carol_address = request_to(&carol);
    let flags = nodes.flags();
    let pay = |extra: &[&str]| {
        let mut args = vec!["pay", "--timeout", "0"];
        args.extend_from_slice(extra);
        args.into_iter().map(String::from).collect::<Vec<_>>()
    };
    let run = async |args: Vec<String>| {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        shielded_csv(&dir, &alice_key, &flags, &args).await
    };

    // A forgotten amount: the next payee is not taken for a file.
    let (ok, _, err) = run(pay(&["--to", &bob_address, &carol_address])).await;
    assert!(!ok);
    assert!(err.contains("did you mean another --to?"), "{err}");
    let (ok, _, err) = run(pay(&["--to", &bob_address, "2", "3"])).await;
    assert!(!ok);
    assert!(err.contains("two amounts"), "{err}");
    // No amount, and no courier or file for the proof: refused before any
    // coin is made.
    let (ok, _, err) = run(pay(&["--to", &bob_address, "bob.proof"])).await;
    assert!(!ok);
    assert!(err.contains("names no amount"), "{err}");
    let (ok, _, err) = run(pay(&["--to", &bob_address, "2"])).await;
    assert!(!ok);
    assert!(err.contains("names no courier"), "{err}");
    // One file for two proofs would keep only the last.
    let (ok, _, err) = run(pay(&[
        "--to",
        &bob_address,
        "2",
        "x.proof",
        "--to",
        &carol_address,
        "1",
        "x.proof",
    ]))
    .await;
    assert!(!ok);
    assert!(err.contains("write their proof to x.proof"), "{err}");
    let (ok, _, err) = run(pay(&[
        "--to",
        &bob_address,
        "2",
        "-",
        "--to",
        &carol_address,
        "1",
        "-",
    ]))
    .await;
    assert!(!ok);
    assert!(err.contains("write their proof to stdout"), "{err}");
    assert!(load(&alice_key).history().is_empty());

    let (ok, out, err) = run(pay(&[
        "--to",
        &bob_address,
        "2",
        "bob.proof",
        "--to",
        &carol_address,
        "-",
        "1",
    ]))
    .await;
    // The receipt is held, so both coins are handed over at once, pending
    // the sigil: Carol's to stdout, alone there, with the report on stderr;
    // Bob's to his file.
    assert!(ok, "{err}");
    assert!(err.contains("not on the ledger after 0s"), "{err}");
    let bobs = std::fs::read_to_string(dir.join("bob.proof")).unwrap();
    for sealed in [out.trim(), &bobs] {
        assert!(
            sealed
                .parse::<shielded_csv_wallet::message::DetachedHandoff>()
                .is_ok()
        );
        assert!(
            sealed
                .parse::<shielded_csv_wallet::service::Handoff>()
                .is_err()
        );
    }
    let alice = load(&alice_key);
    assert_eq!(alice.history().len(), 2);
    assert!(
        alice
            .history()
            .iter()
            .all(|t| t.status == shielded_csv_wallet::Status::Delivered)
    );
    assert_eq!(alice.balance(), Value(7));
    assert!(alice.ratchet_pending());

    nodes.flush_and_scan().await;
    let (ok, out, err) = shielded_csv(&dir, &alice_key, &flags, &["ratchet"]).await;
    assert!(ok, "{err}");
    assert!(out.contains("confirmed:   payment 0"), "{out}");
    assert!(out.contains("confirmed:   payment 1"), "{out}");
    let (ok, _, err) = shielded_csv(&dir, &alice_key, &flags, &["deliver", "0", "bob.proof"]).await;
    assert!(ok, "{err}");
    let file = dir.join("bob.proof");
    let receive = ["receive", file.to_str().unwrap()];
    let (ok, _, err) = shielded_csv(&dir, &carol_key, &flags, &receive).await;
    assert!(
        !ok && err.contains("cannot open the sealed coin handoff"),
        "{err}"
    );
    assert!(load(&carol_key).history().is_empty());

    let sealed = std::fs::read_to_string(&file).unwrap();
    let (prefix, envelope) = sealed.split_once(':').unwrap();
    for malformed in [
        format!("{prefix}:{}", envelope.to_ascii_uppercase()),
        format!("\u{feff}{sealed}"),
        format!(" {sealed}"),
    ] {
        std::fs::write(&file, malformed).unwrap();
        let (ok, _, err) = shielded_csv(&dir, &bob_key, &flags, &receive).await;
        assert!(!ok && err.contains("sealed coin handoff"), "{err}");
        assert!(load(&bob_key).history().is_empty());
    }

    // A redirected terminal export can have a trailing line ending.
    std::fs::write(&file, format!("{sealed}\r\n")).unwrap();
    let (ok, out, err) = shielded_csv(&dir, &bob_key, &flags, &receive).await;
    assert!(ok, "{err}");
    assert!(out.contains("received 2; balance is now 2"), "{out}");
    let (ok, out, err) = shielded_csv(&dir, &alice_key, &flags, &["update-ledger-state"]).await;
    assert!(ok, "{err}");
    assert!(out.contains("ledger state"), "{out}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A withdrawal through the binary: `withdraw` checks the bridge's policy,
/// pays a coin to a withdrawal commitment, publishes and hands the bridge
/// the claim pending the sigil. Once the block is scanned, the API and
/// `withdrawals` report the payout record even before any transaction exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawal_goes_through_the_binary() {
    use shielded_csv_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use shielded_csv_node::bridge::{self, Bridge, BridgeConfig};

    let mut nodes = Nodes::spawn().await;
    nodes.filler_block(1).await;
    let bridge_key = BridgeKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap());
    let bridge = Arc::new(
        Bridge::open_with_prover(
            BridgeConfig {
                lightning: "http://127.0.0.1:8160".into(),
                key: bridge_key.clone(),
                receipt_key: shielded_csv_core::claim::sigil::ReceiptKey::L1(
                    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
                ),
                depth: 1,
                policy: WithdrawalPolicy::default(),
            },
            PROVER,
            nodes.vrpc.clone(),
            nodes.index.clone(),
            None,
        )
        .await
        .unwrap(),
    );
    let bridge_url = serve(bridge::router(bridge.clone())).await;
    let mut flags = nodes.flags();
    flags.extend(["--withdraw".to_string(), bridge_url.clone()]);
    let dir = scratch("withdraw");
    let alice_key = dir.join("alice.bin");
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let mut alice = new_wallet(&mut rng);
    alice.mint(Value(10_000)).unwrap();
    std::fs::write(&alice_key, alice.to_keyfile()).unwrap();

    // A legacy address fails the bridge's policy before any coin is made;
    // so does an address of no network at all.
    let (ok, _, err) = shielded_csv(
        &dir,
        &alice_key,
        &flags,
        &[
            "withdraw",
            "--to",
            "1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2",
            "--amount",
            "5000",
        ],
    )
    .await;
    assert!(!ok);
    assert!(err.contains("would not pay this withdrawal"), "{err}");
    let (ok, _, err) = shielded_csv(
        &dir,
        &alice_key,
        &flags,
        &["withdraw", "--to", "nonsense", "--amount", "5000"],
    )
    .await;
    assert!(!ok);
    assert!(err.contains("not a Bitcoin address"), "{err}");
    assert_eq!(load(&alice_key).balance(), Value(10_000));
    assert!(load(&alice_key).withdrawals().is_empty());

    // A signet P2WPKH address: the ledger is local, so any network's address
    // is taken. Published and claimed pending the sigil, no wait.
    let (ok, out, err) = shielded_csv(
        &dir,
        &alice_key,
        &flags,
        &[
            "withdraw",
            "--to",
            "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx",
            "--amount",
            "5000",
            "--timeout",
            "0",
        ],
    )
    .await;
    assert!(ok, "{err}");
    assert!(out.contains("state published"), "{out}");
    assert!(out.contains("acknowledged by the bridge"), "{out}");
    assert!(out.contains("not on the ledger after 0s"), "{out}");
    let saved = load(&alice_key);
    assert_eq!(saved.balance(), Value(5_000));
    assert_eq!(saved.withdrawals().len(), 1);
    assert!(saved.withdrawals()[0].claimed());
    assert_eq!(bridge.records().len(), 1);

    // Before the block: claimed, awaiting depth.
    let (ok, out, err) = shielded_csv(&dir, &alice_key, &flags, &["withdrawals"]).await;
    assert!(ok, "{err}");
    assert!(out.contains("claimed, awaiting the sigil's depth"), "{out}");
    // Without the bridge named, the withdrawal the keyfile holds is still
    // listed, as last known: the endpoint only decides what is refreshed.
    let (ok, out, err) = shielded_csv(&dir, &alice_key, &nodes.flags(), &["withdrawals"]).await;
    assert!(ok, "{err}");
    assert!(out.contains("claimed, awaiting the sigil's depth"), "{out}");
    assert!(!out.contains("no withdrawals yet"), "{out}");

    // Model lost publisher queue state, then let authenticated history
    // prove the old candidate dead. One `withdrawals` command must learn
    // expiry, re-publish and re-claim, rather than skip the claimed coin.
    let old = *saved.pending_sigil().unwrap();
    {
        let mut publisher = nodes.publisher.lock().await;
        *publisher = Publisher::with_ledger(
            nodes.da.clone(),
            *publisher.config(),
            PublisherKey::new(SecretKey::from_slice(&[9; 32]).unwrap()),
            publisher.validator().clone(),
        );
    }
    for height in 0..=shielded_csv_core::parameters::MAX_ANCHOR_AGE {
        let root = nodes.vrpc.lock().await.ledger().lock().unwrap().tip();
        nodes
            .publisher
            .lock()
            .await
            .submit(shielded_csv_core::testing::sigil_anchored(
                85_000 + u128::from(height),
                root,
            ))
            .unwrap();
        nodes.flush_and_scan().await;
    }
    assert_eq!(bridge.settle().await.unwrap().expired.len(), 1);
    let (ok, out, err) = shielded_csv(&dir, &alice_key, &flags, &["withdrawals"]).await;
    assert!(ok, "{err}");
    assert!(err.contains("claim handed to the bridge"), "{err}");
    assert!(out.contains("claimed, awaiting the sigil's depth"), "{out}");
    let retry = load(&alice_key);
    assert_eq!(retry.withdrawals()[0].outcome, None);
    assert_ne!(retry.pending_sigil().unwrap().anchor, old.anchor);
    assert_eq!(retry.balance(), Value(5_000));
    assert_eq!(retry.history().len(), 1);

    // The block lands and is scanned; the bridge settles at depth 1.
    nodes.flush_and_scan().await;
    let settled = bridge.settle().await.unwrap();
    assert_eq!(settled.recorded.len(), 1);
    let key = hex::encode(settled.recorded[0]);
    let record: serde_json::Value = reqwest::get(format!("{bridge_url}/claims/{key}"))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(record["state"], "payout_recorded");
    assert!(record.get("txid").is_none());
    let recorded_at = record["payout"]["recorded_at"].as_u64().unwrap();

    let (ok, out, err) = shielded_csv(&dir, &alice_key, &flags, &["withdrawals"]).await;
    assert!(ok, "{err}");
    assert!(
        out.contains(&format!("payout recorded (Unix time {recorded_at})")),
        "{out}"
    );
    assert!(out.contains(&key), "{out}");
    let (ok, out, err) = shielded_csv(&dir, &alice_key, &flags, &["ratchet"]).await;
    assert!(ok, "{err}");
    assert!(out.contains("ratcheted"), "{out}");

    // The address was withdrawn to: a second withdrawal to it is refused
    // with nothing spent, until the reuse is asked for.
    let again = [
        "withdraw",
        "--to",
        "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx",
        "--amount",
        "2000",
        "--timeout",
        "0",
    ];
    let (ok, _, err) = shielded_csv(&dir, &alice_key, &flags, &again).await;
    assert!(!ok);
    assert!(err.contains("already withdrew to this script"), "{err}");
    assert!(err.contains("--reuse-script"), "{err}");
    let saved = load(&alice_key);
    assert_eq!(saved.balance(), Value(5_000));
    assert_eq!(saved.withdrawals().len(), 1);
    let (ok, out, err) = shielded_csv(
        &dir,
        &alice_key,
        &flags,
        &[&again[..], &["--reuse-script"]].concat(),
    )
    .await;
    assert!(ok, "{err}");
    assert!(out.contains("acknowledged by the bridge"), "{out}");
    let saved = load(&alice_key);
    assert_eq!(saved.balance(), Value(3_000));
    assert_eq!(saved.withdrawals().len(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

/// `withdrawals` lists the Lightning payments the keyfile holds when the
/// payout service cannot be reached, and fails: a listing that could not
/// be refreshed is not reported as a success.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn withdrawals_fails_when_the_lightning_refresh_does() {
    use shielded_csv_wallet::{LightningDestination, LightningPayment, LightningState};

    let mut nodes = Nodes::spawn().await;
    nodes.filler_block(1).await;
    let dir = scratch("lightning-refresh");
    let (alice_key, bob_key) = (dir.join("alice.bin"), dir.join("bob.bin"));
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let (mut alice, bob) = (new_wallet(&mut rng), new_wallet(&mut rng));
    alice.mint(Value(10)).unwrap();
    std::fs::write(&alice_key, alice.to_keyfile()).unwrap();
    std::fs::write(&bob_key, bob.to_keyfile()).unwrap();
    // A payment of the wallet's, for the Lightning payment to name.
    let flags = nodes.flags();
    let to = request_to(&bob);
    let (ok, _, err) = shielded_csv(
        &dir,
        &alice_key,
        &flags,
        &["pay", "--timeout", "0", "--to", &to, "2", "bob.proof"],
    )
    .await;
    assert!(ok, "{err}");
    // A Lightning payment made through a service nothing answers at.
    let mut alice = load(&alice_key);
    alice.add_lightning_payment(LightningPayment {
        fee_cap_sats: 0,
        payout: "0a1b2c3d4e5f60718293a4b5c6d7e8f9".into(),
        to: LightningDestination::Invoice {
            invoice: "lntbs1invoice".into(),
        },
        amount: Value(2),
        network: "signet".into(),
        service: "http://127.0.0.1:1".into(),
        request: String::new(),
        refund: String::new(),
        salt: String::new(),
        intent: None,
        payment: Some(0),
        state: LightningState::Sending,
        reason: None,
    });
    std::fs::write(&alice_key, alice.to_keyfile()).unwrap();

    let (ok, out, err) = shielded_csv(&dir, &alice_key, &flags, &["withdrawals"]).await;
    assert!(out.contains("to lntbs1invoice  sending"), "{out}\n{err}");
    assert!(!ok, "{out}\n{err}");
    assert!(
        err.contains("the Lightning payments were not refreshed"),
        "{err}"
    );
}
