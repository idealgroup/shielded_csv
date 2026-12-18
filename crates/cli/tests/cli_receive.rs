//! The `shielded_csv wallet` receive path, driven through the binary against a real
//! vRPC HTTP server: the checks a receiving wallet makes on a coin proof, and
//! the witnesses the CLI has to fetch for them.
//!
//! The sender side is driven through the library, since what is under test
//! is the receiver's command line; its `deliver` runs through the binary
//! too, so the handoff is the real one.

use shielded_csv_morps::network::NetworkProver;
use shielded_csv_node::publications::{PublicationIndex, PublishedBlock};
use shielded_csv_node::validator::{self as validator_server, ValidatorLedger};
use shielded_csv_node::vrpc as server;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

mod common;

use secp256k1::SecretKey;

use shielded_csv_core::claim::sigil::PublisherKey;
use shielded_csv_core::claim::sigil::{AccountStateCommitment, Sigil, encode_bundle};
use shielded_csv_core::ledger::StateRoot;
use shielded_csv_core::resource::id::MailboxOpening;
use shielded_csv_core::resource::value::Value;
use shielded_csv_core::validator::{AttestedRoot, ValidatorKey};
use shielded_csv_core::vrpc::{FullVrpc, VrpcConfig};
use shielded_csv_wallet::{CoinCode, Wallet};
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

/// A filler sigil distinct per `i`, from a throwaway key.
fn filler(i: u8) -> Sigil {
    let mut bytes = [0u8; 32];
    bytes[0] = i;
    bytes[31] = 1;
    shielded_csv_core::resource::id::IDSeed(bytes)
        .genesis_privkey(&[0u8; 32])
        .sign_account_state(
            &AccountStateCommitment([i; 32]),
            &shielded_csv_core::ledger::LedgerRef::genesis_of(
                &on_the_binarys_network(shielded_csv_core::ledger::LedgerConfig::new(WINDOW))
                    .network(),
            ),
            [0; 16],
        )
}

fn bundle(sigils: Vec<Sigil>) -> Vec<u8> {
    encode_bundle(
        &PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap())
            .sign(sigils, &|n: u64| (n == 1).then(genesis)),
    )
}

fn validator_key() -> ValidatorKey {
    shielded_csv_core::testing::validator_key(5)
}

/// `root` as the validator attests it.
fn attest(root: StateRoot) -> AttestedRoot {
    shielded_csv_core::testing::attested(&validator_key(), root)
}

async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

/// A vRPC over an empty ledger and a validator attesting that ledger's
/// roots, each served on an ephemeral port; the handle keeps ingesting
/// blocks while the servers run. Returns the vRPC, its index and URL, the
/// validator's service key, and the validator's URL.
async fn spawn_vrpc() -> (
    Arc<Mutex<FullVrpc>>,
    PublicationIndex,
    String,
    String,
    String,
) {
    let validator = validator_key();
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
    let index = PublicationIndex::default();
    let url = serve(server::router(
        vrpc.clone(),
        index.clone(),
        Default::default(),
    ))
    .await;
    let ledger = ValidatorLedger::Full(vrpc.lock().await.ledger().clone());
    let validator_url = serve(validator_server::router(validator, ledger)).await;
    (vrpc, index, url, validator_hex, validator_url)
}

/// A scratch directory for keyfiles; also the working directory the binary
/// runs in, so no `shielded_csv.toml` from the checkout is picked up.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("shielded-csv-cli-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run `shielded_csv wallet --keyfile <keyfile> <args…>` and return
/// `(success, stdout, stderr)`.
async fn shielded_csv(dir: &Path, keyfile: &Path, args: &[&str]) -> (bool, String, String) {
    let dir = dir.to_path_buf();
    let keyfile = keyfile.to_path_buf();
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        let output = Command::new(env!("CARGO_BIN_EXE_shielded_csv"))
            .current_dir(&dir)
            .arg("wallet")
            .arg("--keyfile")
            .arg(&keyfile)
            .args(["--uniqueness-window", &WINDOW.to_string()])
            .args([
                "--publisher-key",
                &hex::encode(
                    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap())
                        .public()
                        .to_bytes(),
                ),
            ])
            .args(&args)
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

/// One payment on its own sigil: `send`, a catch-up over the range `vrpc`
/// serves for the wallet's key from its anchor to the ledger state it holds,
/// then `finalise`.
fn pay(
    w: &mut Wallet<NetworkProver>,
    vrpc: &FullVrpc,
    to: MailboxOpening,
    amount: Value,
) -> (
    shielded_csv_core::claim::coin::Coin,
    shielded_csv_core::transaction::Transaction,
) {
    let coin = w.send(to.address(), amount).unwrap();
    w.route_transfer(
        w.last_transfer().unwrap().id,
        None,
        None,
        to,
        None,
        false,
        None,
    );
    let (to, tiles, chain) = shielded_csv_core::testing::catch_up(
        vrpc,
        w.next_nullifier(),
        &w.anchor(),
        &w.ledger(),
        &w.ledger_state(),
    );
    w.exclude(to, &tiles, chain).unwrap();
    (coin, w.finalise().unwrap())
}

fn save(path: &Path, wallet: &Wallet<NetworkProver>) {
    std::fs::write(path, wallet.to_keyfile()).unwrap();
}

fn load(path: &Path) -> Wallet<NetworkProver> {
    Wallet::from_keyfile_with_prover(&std::fs::read(path).unwrap(), PROVER).unwrap()
}

/// Alice pays Bob, confirms, then pays again and confirms again: the coin
/// Bob is given was finalised at root 1 by an account now anchored at root
/// 2, and is timed at root 2. Receiving it through the CLI has to attest
/// Alice's anchor against the vRPC's tip, move Bob to that tip, and then
/// place the coin's time in Bob's history with a second consistency proof —
/// the witness the incoming-coin relation needs — or `receive_proof` refuses
/// the coin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receiving_an_older_coin_places_its_time_in_the_receivers_history() {
    let (vrpc, index, url, validator, validator_url) = spawn_vrpc().await;
    let dir = scratch("older-coin");
    let (alice_key, bob_key) = (dir.join("alice.bin"), dir.join("bob.bin"));
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let (mut alice, bob) = (new_wallet(&mut rng), new_wallet(&mut rng));
    alice.mint(Value(10)).unwrap();

    // Payment 1, confirmed at root 1.
    let (coin, tx1) = pay(&mut alice, &*vrpc.lock().await, bob.opening(), Value(3));
    let code = CoinCode::new(&coin).to_string();
    let root1 = {
        let mut v = vrpc.lock().await;
        let payload = bundle(vec![tx1.sigil]);
        v.ingest_block(1, [payload.clone()]);
        // What the node's scan loop would record for the block: its one
        // publication under a made-up txid.
        let indexed = PublishedBlock::scanned(
            1,
            [1u8; 32],
            [("ab".repeat(32), payload.as_slice())],
            &*v.ledger().lock().unwrap(),
        );
        for indexed in indexed {
            index.record(indexed).unwrap();
        }
        let landing = common::landing(&v.ledger().lock().unwrap(), &alice);
        let root = StateRoot::of(&landing.published_at);
        alice.ratchet(&landing, &attest(root)).unwrap();
        root
    };
    // Payment 2, confirmed at root 2: Alice's anchor moves past the coin's.
    let (_, tx2) = pay(&mut alice, &*vrpc.lock().await, bob.opening(), Value(1));
    let root2 = {
        let mut v = vrpc.lock().await;
        v.ingest_block(2, [bundle(vec![tx2.sigil])]);
        let landing = common::landing(&v.ledger().lock().unwrap(), &alice);
        let root = StateRoot::of(&landing.published_at);
        alice.ratchet(&landing, &attest(root)).unwrap();
        root
    };
    // And the ledger moves past both.
    let root3 = {
        let mut v = vrpc.lock().await;
        v.ingest_block(3, [bundle(vec![filler(3)])]);
        v.ledger().lock().unwrap().root()
    };
    assert!(root1 != root2 && root2 != root3);
    save(&alice_key, &alice);
    save(&bob_key, &bob);

    // Alice's handoff of the older coin needs no service: it is a prepare
    // proof of her first finalisation, and the coin is timed there, root 1.
    let (ok, proof, err) = shielded_csv(&dir, &alice_key, &["deliver", &code, "-"]).await;
    assert!(ok, "deliver failed: {err}");

    // Bob receives it cold. Without a vRPC nothing can be attested or placed.
    let (ok, _, err) = shielded_csv(
        &dir,
        &bob_key,
        &["--validator", &validator, "receive", &proof],
    )
    .await;
    assert!(!ok);
    assert!(err.contains("vrpc and validator_url are required"), "{err}");
    assert_eq!(load(&bob_key).balance(), Value(0));

    let (ok, out, err) = shielded_csv(
        &dir,
        &bob_key,
        &[
            "--vrpc",
            &url,
            "--validator",
            &validator,
            "--validator-url",
            &validator_url,
            "--explorer",
            "https://explorer.test",
            "receive",
            &proof,
        ],
    )
    .await;
    assert!(ok, "receive failed: {err}");
    // The coin's time attested by the tip, and Bob moved onto it.
    assert!(
        out.contains(&format!(
            "ledger state: advanced to root {}",
            hex::encode(root1.digest())
        )),
        "{out}"
    );
    assert!(out.contains("received 3; balance is now 3"), "{out}");
    // The coin's time is root 1, whose block the index locates: the coin
    // links to the sender's publication there.
    let txid = "ab".repeat(32);
    assert!(
        out.contains(&format!(
            "sender's publication: https://explorer.test/tx/{txid}"
        )),
        "{out}"
    );
    let bob = load(&bob_key);
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(bob.ledger_state(), root1);
    assert_eq!(bob.history()[0].txid, Some(txid.clone()));
    let (ok, out, _) = shielded_csv(&dir, &bob_key, &["history"]).await;
    assert!(ok && out.contains(&txid), "{out}");

    // Received once: the same proof again is refused, balance unchanged.
    let (ok, _, err) = shielded_csv(
        &dir,
        &bob_key,
        &[
            "--vrpc",
            &url,
            "--validator",
            &validator,
            "--validator-url",
            &validator_url,
            "receive",
            &proof,
        ],
    )
    .await;
    assert!(!ok);
    assert!(err.contains("already received"), "{err}");
    assert_eq!(load(&bob_key).balance(), Value(3));

    let _ = std::fs::remove_dir_all(&dir);
}

/// A receiver whose ledger state is a root the vRPC never had cannot chain
/// from it to that node's tip, and is told so rather than crediting the coin
/// on a root it cannot place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_receiver_on_a_root_the_vrpc_never_had_is_told_so() {
    let (vrpc, _, url, validator, validator_url) = spawn_vrpc().await;
    let dir = scratch("ahead");
    let (alice_key, bob_key) = (dir.join("alice.bin"), dir.join("bob.bin"));
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let (mut alice, mut bob) = (new_wallet(&mut rng), new_wallet(&mut rng));
    alice.mint(Value(10)).unwrap();
    let (coin, tx) = pay(&mut alice, &*vrpc.lock().await, bob.opening(), Value(3));
    let code = CoinCode::new(&coin).to_string();
    {
        let mut v = vrpc.lock().await;
        v.ingest_block(1, [bundle(vec![tx.sigil])]);
        let landing = common::landing(&v.ledger().lock().unwrap(), &alice);
        alice
            .ratchet(&landing, &attest(StateRoot::of(&landing.published_at)))
            .unwrap();
    }
    save(&alice_key, &alice);
    // Bob synced against another ledger: his root is real history there,
    // chained from the genesis root like any other, but not this vRPC's.
    let (elsewhere, _, _, _, _) = spawn_vrpc().await;
    {
        let mut e = elsewhere.lock().await;
        e.ingest_block(1, [bundle(vec![filler(7)])]);
        let root = e.ledger().lock().unwrap().root();
        let (to, tiles, chain) = shielded_csv_core::testing::catch_up(
            &*e,
            bob.next_nullifier(),
            &bob.anchor(),
            &bob.ledger(),
            &root,
        );
        bob.exclude(to, &tiles, chain).unwrap();
    }
    save(&bob_key, &bob);

    let (ok, proof, err) = shielded_csv(&dir, &alice_key, &["deliver", &code, "-"]).await;
    assert!(ok, "{err}");
    let (ok, _, err) = shielded_csv(
        &dir,
        &bob_key,
        &[
            "--vrpc",
            &url,
            "--validator",
            &validator,
            "--validator-url",
            &validator_url,
            "receive",
            &proof,
        ],
    )
    .await;
    assert!(!ok);
    assert!(err.contains("has both roots in its history"), "{err}");
    assert_eq!(load(&bob_key).balance(), Value(0));

    let _ = std::fs::remove_dir_all(&dir);
}

/// A bare coin code credits nothing: it carries no time and no proof, and
/// only the sender's account can produce the proof. The receiver is told to
/// ask for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bare_coin_code_is_refused() {
    let (vrpc, _, url, validator, validator_url) = spawn_vrpc().await;
    let dir = scratch("bare-code");
    let (alice_key, bob_key) = (dir.join("alice.bin"), dir.join("bob.bin"));
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let (mut alice, bob) = (new_wallet(&mut rng), new_wallet(&mut rng));
    alice.mint(Value(10)).unwrap();
    let (coin, tx) = pay(&mut alice, &*vrpc.lock().await, bob.opening(), Value(3));
    {
        let mut v = vrpc.lock().await;
        v.ingest_block(1, [bundle(vec![tx.sigil])]);
        let landing = common::landing(&v.ledger().lock().unwrap(), &alice);
        alice
            .ratchet(&landing, &attest(StateRoot::of(&landing.published_at)))
            .unwrap();
    }
    save(&alice_key, &alice);
    save(&bob_key, &bob);

    let code = CoinCode::new(&coin).to_string();
    let (ok, _, err) = shielded_csv(
        &dir,
        &bob_key,
        &[
            "--vrpc",
            &url,
            "--validator",
            &validator,
            "--validator-url",
            &validator_url,
            "receive",
            &code,
        ],
    )
    .await;
    assert!(!ok);
    assert!(err.contains("not enough to credit"), "{err}");
    assert_eq!(load(&bob_key).balance(), Value(0));

    let plaintext = alice.coin_proof(&CoinCode::new(&coin)).unwrap().to_string();
    let plaintext_file = dir.join("plaintext.proof");
    std::fs::write(&plaintext_file, &plaintext).unwrap();
    for legacy in [&plaintext, plaintext_file.to_str().unwrap()] {
        let (ok, _, err) = shielded_csv(&dir, &bob_key, &["receive", legacy]).await;
        assert!(!ok && err.contains("sealed coin handoff"), "{err}");
        assert_eq!(load(&bob_key).balance(), Value(0));
    }

    // The proof it names, on the other hand, is credited.
    let (ok, proof, err) = shielded_csv(&dir, &alice_key, &["deliver", &code, "-"]).await;
    assert!(ok, "{err}");
    let (ok, out, err) = shielded_csv(
        &dir,
        &bob_key,
        &[
            "--vrpc",
            &url,
            "--validator",
            &validator,
            "--validator-url",
            &validator_url,
            "receive",
            &proof,
        ],
    )
    .await;
    assert!(ok, "{err}");
    assert!(out.contains("received 3; balance is now 3"), "{out}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deferred_pull_explains_the_receivers_pending_ratchet() {
    use shielded_csv_core::claim::coin::CoinHandoff;
    use shielded_csv_node::courier::{CourierLimits, CourierStore};
    let (vrpc, _, url, validator, validator_url) = spawn_vrpc().await;
    let dir = scratch("receive-pending-ratchet");
    let bob_key = dir.join("bob.bin");
    let mut rng: rand::rngs::StdRng = rand::make_rng();
    let (mut alice, mut bob) = (new_wallet(&mut rng), new_wallet(&mut rng));
    bob.mint(Value(1)).unwrap();
    let (_, own_tx) = pay(&mut bob, &*vrpc.lock().await, alice.opening(), Value(1));
    alice.mint(Value(3)).unwrap();
    let (coin, tx) = pay(&mut alice, &*vrpc.lock().await, bob.opening(), Value(3));
    {
        let mut v = vrpc.lock().await;
        v.ingest_block(1, [bundle(vec![tx.sigil])]);
        let landing = common::landing(&v.ledger().lock().unwrap(), &alice);
        alice
            .ratchet(&landing, &attest(StateRoot::of(&landing.published_at)))
            .unwrap();
    }
    let proof = alice.coin_proof(&CoinCode::new(&coin)).unwrap();
    let courier =
        Arc::new(CourierStore::open(dir.join("courier"), CourierLimits::default()).unwrap());
    courier
        .post(
            &bob.opening().mailbox(),
            &shielded_csv_wallet::message::seal_message_for(
                "rscsv",
                &bob.opening_at(0),
                None,
                &shielded_csv_wallet::message::CourierMessage::Handoff {
                    handoff: CoinHandoff::Coin(Box::new(proof)),
                },
            )
            .unwrap(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
    let courier_url = shielded_csv_node::testing::spawn_courier(courier).await;
    save(&bob_key, &bob);
    let args = [
        "--courier",
        &courier_url,
        "--vrpc",
        &url,
        "--validator",
        &validator,
        "--validator-url",
        &validator_url,
        "receive",
    ];
    let (ok, out, err) = shielded_csv(&dir, &bob_key, &args).await;
    assert!(ok, "{err}");
    assert!(err.contains("this wallet's pending sigil"), "{err}");
    assert!(err.contains("shielded_csv wallet ratchet"), "{err}");
    assert!(err.contains("deferred 1 entries for a later pull"), "{err}");
    assert!(!err.contains("no proof service"), "{err}");
    assert!(!out.contains("nothing new at the courier"), "{out}");
    bob = load(&bob_key);
    assert_eq!(bob.balance(), Value(0));
    assert_eq!(bob.pending_transaction(), Some(own_tx.clone()));
    {
        let mut v = vrpc.lock().await;
        v.ingest_block(2, [bundle(vec![own_tx.sigil])]);
        let landing = common::landing(&v.ledger().lock().unwrap(), &bob);
        bob.ratchet(&landing, &attest(StateRoot::of(&landing.published_at)))
            .unwrap();
    }
    save(&bob_key, &bob);
    let (ok, out, err) = shielded_csv(&dir, &bob_key, &args).await;
    assert!(ok, "{err}");
    assert!(out.contains("received 3; balance is now 3"), "{out}");
    assert!(!err.contains("this wallet's pending sigil"), "{err}");
    std::fs::remove_dir_all(dir).unwrap();
}
