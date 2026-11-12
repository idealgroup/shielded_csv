//! Validator sequencing end to end: two wallets paying each other against
//! one node that runs the publisher, vRPC, archive and validator over one
//! ledger and sequences blocks itself; a node that only scans the DA layer
//! rebuilding the ledger from the batches alone; a restart of the validator
//! with blocks sequenced but not yet posted; and a batch the DA layer loses
//! posted again. The sequencing loop, the flush and the scan are driven by
//! hand so the test is deterministic.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use secp256k1::SecretKey;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use glass_core::claim::sigil::PublisherKey;
use glass_core::ledger::{Archival, Ledger, LedgerConfig, Pruned, SharedLedger, StateRoot, share};
use glass_core::parameters::{Consensus, Sequencing};
use glass_core::resource::value::Value;
use glass_core::validator::ValidatorKey;
use glass_core::vrpc::{FullVrpc, VrpcConfig};
use glass_node::da::NullifierDa;
use glass_node::da::memory::MemoryDa;
use glass_node::publications::{PublicationIndex, PublishedBlock};
use glass_node::publisher::{Posting, Publisher, PublisherConfig};
use glass_node::validator::{Attestations, ValidatorLedger};
use glass_wallet::request::{Chain, PaymentRequest};
use glass_wallet::service::{Delivered, Destination, Recipient};
use glass_wallet::storage::FileStorage;
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{Direction, Network, Status, WalletService};

/// The consensus window every node runs: the smallest window a network may
/// configure, the maximum anchor age `A`.
const B: u32 = glass_core::parameters::MAX_ANCHOR_AGE;

/// The consensus every node and wallet runs: validator sequencing.
const CONSENSUS: Consensus = Consensus::new(glass_core::parameters::MAX_ANCHOR_AGE, B)
    .with_sequencing(Sequencing::Validator);

fn validator_key() -> ValidatorKey {
    ValidatorKey::new(SecretKey::from_slice(&[5u8; 32]).unwrap())
}

fn publisher_key() -> PublisherKey {
    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap())
}

fn ledger_config() -> LedgerConfig {
    LedgerConfig {
        consensus: CONSENSUS,
        publisher: Some(publisher_key().public()),
        validator: Some(validator_key().public()),
        ..LedgerConfig::unbounded_retention(B)
    }
}

/// The txid the test index gives the publication at `height`: the memory DA
/// has no transactions.
fn fake_txid(height: u32) -> String {
    format!("{height:064x}")
}

/// Serve `router` on an ephemeral port, returning its URL and the task, so
/// the server can be stopped: a stopped node must let go of its ledger.
async fn serve(router: axum::Router) -> (String, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{addr}"), task)
}

/// The validator's node: publisher (sequencing), vRPC, archive and validator
/// over one persisted ledger, with the publication log and index persisted
/// beside it, so it can be stopped and started again over the same data.
struct ValidatorNode {
    publisher: Arc<Mutex<Publisher<MemoryDa, Archival>>>,
    ledger: SharedLedger<Archival>,
    index: PublicationIndex,
    network: Network,
    servers: Vec<JoinHandle<()>>,
    links_offline: Arc<AtomicBool>,
}

impl ValidatorNode {
    async fn start(da: &MemoryDa, dir: &Path) -> Self {
        let ledger = share(Ledger::<Archival>::open(ledger_config(), dir.join("ledger")).unwrap());
        let mut publisher = Publisher::with_ledger(
            da.clone(),
            PublisherConfig {
                max_bundle_size: 4,
                uniqueness_window: B,
                max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
                max_queue: 10_000,
            },
            publisher_key(),
            ledger.clone(),
        )
        .sequencing_with(validator_key());
        publisher.persist(&dir.join("publisher")).unwrap();
        let publisher = Arc::new(Mutex::new(publisher));
        let node = Arc::new(Mutex::new(FullVrpc::with_ledger(
            VrpcConfig {
                uniqueness_window: B,
                max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
                retention: B,
            },
            ledger.clone(),
        )));
        let index = PublicationIndex::open(&dir.join("index")).unwrap();
        let validators_ledger = ValidatorLedger::Full(ledger.clone());
        let attestations = || Attestations::local(validator_key(), validators_ledger.clone());
        let links_offline = Arc::new(AtomicBool::new(false));
        let link_availability = |router: axum::Router| {
            let offline = links_offline.clone();
            router.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let offline = offline.clone();
                    async move {
                        if request.uri().path().starts_with("/publication")
                            && offline.load(Ordering::SeqCst)
                        {
                            return axum::response::IntoResponse::into_response(
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            );
                        }
                        next.run(request).await
                    }
                },
            ))
        };
        let mut servers = Vec::new();
        let mut spawn = async |router| {
            let (url, task) = serve(router).await;
            servers.push(task);
            url
        };
        let network = Network {
            publisher: spawn(glass_node::publisher::server::router(publisher.clone())).await,
            vrpc: Some(
                spawn(link_availability(glass_node::vrpc::router(
                    node.clone(),
                    index.clone(),
                    attestations(),
                )))
                .await,
            ),
            archive: Some(
                spawn(link_availability(glass_node::archive::router(
                    node.clone(),
                    index.clone(),
                    attestations(),
                )))
                .await,
            ),
            courier: None,
            backup: None,
            chain: Chain::Local,
            validator: Some(validator_key().public()),
            // Nothing the publisher signs is needed under validator sequencing.
            publisher_key: None,
            validator_url: Some(
                spawn(glass_node::validator::router(
                    validator_key(),
                    validators_ledger.clone(),
                ))
                .await,
            ),
            consensus: CONSENSUS,
            explorer: Some("https://explorer.test/".into()),
        };
        Self {
            publisher,
            ledger,
            index,
            network,
            servers,
            links_offline,
        }
    }

    /// Stop the node: its servers end and every handle on its ledger, log
    /// and index is dropped, as a process exit would.
    async fn stop(self) {
        for server in self.servers {
            server.abort();
            let _ = server.await;
        }
    }

    fn root(&self) -> StateRoot {
        self.ledger.lock().unwrap().root()
    }

    /// Post whatever the publisher has to post, returning how many
    /// transactions it sent.
    async fn flush(&self) -> usize {
        self.publisher.lock().await.flush().await.unwrap().len()
    }

    /// Scan the DA blocks from `from` to the tip into this node (which
    /// records their publications in the index, as the node's scan loop
    /// does) and into `followers`, returning the next height to scan.
    async fn scan(&self, da: &MemoryDa, from: u32, followers: &mut [&mut Ledger<Pruned>]) -> u32 {
        let tip = da.tip_height().await.unwrap().expect("a chain");
        for height in from..=tip {
            let payloads = da.payloads(height).unwrap();
            let hash = da.block_hash(height).await.unwrap().unwrap();
            self.publisher
                .lock()
                .await
                .commit_block(height, hash, payloads.clone())
                .unwrap();
            for follower in followers.iter_mut() {
                follower.ingest_block(height, payloads.clone());
            }
            let ledger = self.ledger.lock().unwrap();
            for indexed in PublishedBlock::scanned(
                height,
                hash,
                payloads.iter().map(|p| (fake_txid(height), p.as_slice())),
                &*ledger,
            ) {
                self.index.record(indexed).unwrap();
            }
        }
        tip + 1
    }

    /// Where each sequenced block stands, newest first.
    async fn postings(&self) -> Vec<(u64, Posting<glass_node::da::memory::MemoryHandle>)> {
        self.publisher
            .lock()
            .await
            .sequenced_blocks(None, 100)
            .into_iter()
            .map(|s| (s.block.ordinal, s.posting))
            .collect()
    }
}

/// A node that only scans: it pins the validator and rebuilds the ledger
/// from the batches it finds on the DA layer.
fn scanning_node() -> Ledger<Pruned> {
    Ledger::new(LedgerConfig {
        retention: B,
        ..ledger_config()
    })
}

async fn create_wallet(network: &Network, keyfile: &PathBuf) -> WalletService {
    WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(FileStorage::open(keyfile).unwrap()),
    )
    .await
    .unwrap()
    .0
}

async fn open_wallet(network: &Network, keyfile: &PathBuf) -> WalletService {
    WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(FileStorage::open(keyfile).unwrap()),
    )
    .await
    .unwrap()
}

/// `payer` pays `payee` `amount`, the validator sequencing a block on each
/// wait, and hands the coin proof over; the payee credits it. Confirmed on
/// L2 with nothing posted to the DA layer.
async fn pay(
    payer: &mut WalletService,
    payee: &mut WalletService,
    amount: u64,
    node: &ValidatorNode,
) -> u64 {
    let to = PaymentRequest::new(Chain::Local, payee.new_address().await.unwrap());
    let sequencer = node.publisher.clone();
    let paid = payer
        .pay(
            vec![Recipient {
                to,
                amount: Some(Value(amount)),
                destination: Some(Destination::FileDownload),
            }],
            Duration::from_secs(60),
            |_| {
                let publisher = sequencer.clone();
                async move {
                    publisher.lock().await.sequence();
                }
            },
        )
        .await
        .unwrap();
    let ratcheted = paid.ratcheted.expect("ratcheted on the sequenced block");
    assert_eq!(ratcheted.confirmed.len(), 1);
    let id = paid.ids[0];
    let Some((_, Ok(Delivered::Download(proof)))) = paid.deliveries.into_iter().next() else {
        panic!("the payment's proof is handed back");
    };
    payee
        .receive(glass_wallet::service::Origin::Handoff(
            glass_wallet::service::Handoff::Proof(proof),
        ))
        .await
        .unwrap();
    id
}

/// The newest coin `wallet` received.
fn received_row(wallet: &WalletService) -> &glass_wallet::history::Transfer {
    wallet
        .history()
        .iter()
        .rev()
        .find(|t| t.direction == Direction::Received)
        .expect("a coin was received")
}

#[tokio::test]
async fn validator_sequencing_end_to_end() {
    let dir = std::env::temp_dir().join(format!("glass-validator-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (alice_key, bob_key) = (dir.join("alice.bin"), dir.join("bob.bin"));
    let da = MemoryDa::default();
    // A DA block before anything is posted, so a reorganisation can later
    // drop what is posted without emptying the chain.
    da.mine(vec![]);

    // --- Two wallets paying each other, confirmed on L2 alone -------------
    let node = ValidatorNode::start(&da, &dir).await;
    let mut alice = create_wallet(&node.network, &alice_key).await;
    let mut bob = create_wallet(&node.network, &bob_key).await;
    alice.mint(Value(10)).await.unwrap();
    bob.mint(Value(10)).await.unwrap();
    let alice_paid = pay(&mut alice, &mut bob, 3, &node).await;
    let bob_paid = pay(&mut bob, &mut alice, 2, &node).await;
    assert_eq!((alice.balance(), bob.balance()), (Value(9), Value(11)));
    for (wallet, id) in [(&alice, alice_paid), (&bob, bob_paid)] {
        let sent = &wallet.history()[id as usize];
        assert_eq!(
            (sent.direction, sent.status),
            (Direction::Sent, Status::Delivered)
        );
        // No DA transaction carries the sigil yet: the ratchet ran first.
        assert_eq!(sent.txid, None);
        // Nor the coin the wallet received: its proof arrived before the
        // sender's block was posted. Its time is kept for a later lookup.
        let received = received_row(wallet);
        assert_eq!(received.txid, None);
        assert!(received.anchor.is_some());
    }
    // A failed courier handoff is still a settled payment requiring a DA link.
    let (failed_url, failed_server) = serve(
        axum::Router::new().fallback(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }),
    )
    .await;
    assert!(
        alice
            .deliver(alice_paid, Destination::Courier(failed_url))
            .await
            .is_err()
    );
    failed_server.abort();
    assert_eq!(
        alice.history()[alice_paid as usize].status,
        Status::DeliveryFailed
    );
    assert_eq!(da.tip_height().await.unwrap(), Some(0), "nothing posted");
    assert_eq!(
        node.postings().await,
        vec![(2, Posting::Sequenced), (1, Posting::Sequenced)]
    );
    let root_after_two = node.root();

    // --- A restart with both blocks sequenced and unposted ---------------
    drop((alice, bob));
    node.stop().await;
    let node = ValidatorNode::start(&da, &dir).await;
    assert_eq!(node.root(), root_after_two, "the ledger resumes");
    assert_eq!(
        node.postings().await,
        vec![(2, Posting::Sequenced), (1, Posting::Sequenced)],
        "the log remembers what is still to post"
    );
    let mut alice = open_wallet(&node.network, &alice_key).await;
    let mut bob = open_wallet(&node.network, &bob_key).await;
    assert_eq!((alice.balance(), bob.balance()), (Value(9), Value(11)));

    // --- Posted in one batch; a scanning node rebuilds the ledger from it --
    assert_eq!(node.flush().await, 1, "one batch holds both blocks");
    assert_eq!(node.flush().await, 0, "one batch in flight at a time");
    let batch_height = da.tip_height().await.unwrap().unwrap();
    assert_eq!(batch_height, 1);
    let batch = da.payloads(batch_height).unwrap();
    let mut follower = scanning_node();
    let mut scanned = node.scan(&da, 0, &mut [&mut follower]).await;
    assert_eq!(follower.root(), root_after_two);
    // The batch landed at height 1: every block it carries is L1-confirmed,
    // under the one transaction that carried it.
    let postings = node.postings().await;
    assert_eq!(
        postings
            .iter()
            .map(|(ordinal, _)| *ordinal)
            .collect::<Vec<_>>(),
        vec![2, 1]
    );
    for (ordinal, posting) in &postings {
        assert!(
            matches!(posting, Posting::Landed { handles, height } if *height == batch_height && handles.len() == 1),
            "block {ordinal} landed: {posting:?}"
        );
    }
    assert_eq!(
        node.index
            .publications_at(&root_after_two)
            .map(|landed| (landed.height, landed.txids)),
        Some((batch_height, vec![fake_txid(batch_height)]))
    );

    // --- The wallets link their transfers to the transaction once it lands --
    // Both the payment each sent and the coin each received: the two blocks
    // went out in the one batch.
    for (wallet, id) in [(&mut alice, alice_paid), (&mut bob, bob_paid)] {
        wallet.update_ledger_state().await.unwrap();
        assert_eq!(
            wallet.history()[id as usize].txid,
            Some(fake_txid(batch_height))
        );
        assert_eq!(
            wallet.explorer_url(&wallet.history()[id as usize]).unwrap(),
            format!("https://explorer.test/tx/{}", fake_txid(batch_height))
        );
        assert_eq!(received_row(wallet).txid, Some(fake_txid(batch_height)));
    }

    // A transport/service outage is not evidence that a carrier was orphaned.
    node.links_offline.store(true, Ordering::SeqCst);
    alice.update_ledger_state().await.unwrap();
    assert_eq!(
        alice.history()[alice_paid as usize].txid,
        Some(fake_txid(batch_height))
    );
    assert_eq!(received_row(&alice).txid, Some(fake_txid(batch_height)));
    node.links_offline.store(false, Ordering::SeqCst);

    // --- A lost batch is posted again, byte for byte ----------------------
    da.reorg(0);
    da.mine(vec![]);
    node.publisher.lock().await.reorganised(0);
    node.index.rewind_after(0).unwrap();
    for (wallet, id) in [(&mut alice, alice_paid), (&mut bob, bob_paid)] {
        wallet.update_ledger_state().await.unwrap();
        assert_eq!(wallet.history()[id as usize].txid, None);
        assert_eq!(received_row(wallet).txid, None);
    }

    assert_eq!(node.flush().await, 1, "the lost batch goes out again");
    let reposted_height = da.tip_height().await.unwrap().unwrap();
    assert_eq!(reposted_height, 2);
    assert_eq!(da.payloads(reposted_height).unwrap(), batch);
    // A node that starts scanning only now sees the reposted copy and
    // reaches the same ledger; the one that had the blocks changes nothing.
    let mut late = scanning_node();
    node.scan(&da, 0, &mut [&mut late]).await;
    scanned = node.scan(&da, scanned, &mut [&mut follower]).await;
    assert_eq!(late.root(), root_after_two);
    assert_eq!(follower.root(), root_after_two);
    for (_, posting) in node.postings().await {
        assert!(matches!(posting, Posting::Landed { height, .. } if height == reposted_height));
    }

    // Previously linked transfers (including failed handoffs) follow the repost,
    // and the replacement survives wallet reopen.
    for (wallet, id) in [(&mut alice, alice_paid), (&mut bob, bob_paid)] {
        wallet.update_ledger_state().await.unwrap();
        assert_eq!(
            wallet.history()[id as usize].txid,
            Some(fake_txid(reposted_height))
        );
        assert_eq!(received_row(wallet).txid, Some(fake_txid(reposted_height)));
    }
    drop(alice);
    alice = open_wallet(&node.network, &alice_key).await;
    assert_eq!(
        alice.history()[alice_paid as usize].txid,
        Some(fake_txid(reposted_height))
    );

    // --- Life goes on: a third payment, sequenced, posted and scanned -----
    let third = pay(&mut alice, &mut bob, 1, &node).await;
    assert_eq!(node.postings().await[0], (3, Posting::Sequenced));
    assert_eq!(node.flush().await, 1);
    node.scan(&da, scanned, &mut [&mut follower, &mut late])
        .await;
    assert_eq!(follower.root(), node.root());
    assert_eq!(late.root(), node.root());
    alice.update_ledger_state().await.unwrap();
    assert_eq!(alice.history()[third as usize].txid, Some(fake_txid(3)));
    assert_eq!(received_row(&bob).txid, None, "received before the batch");
    bob.update_ledger_state().await.unwrap();
    assert_eq!(received_row(&bob).txid, Some(fake_txid(3)));
    assert_eq!((alice.balance(), bob.balance()), (Value(8), Value(12)));

    drop((alice, bob));
    node.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unresolved_links_cannot_starve_another_transfer() {
    use glass_node::publications::PublishedTx;
    let dir = std::env::temp_dir().join(format!("glass-link-fairness-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let da = MemoryDa::default();
    let node = ValidatorNode::start(&da, &dir).await;
    let mut alice = create_wallet(&node.network, &dir.join("alice.bin")).await;
    let mut bob = create_wallet(&node.network, &dir.join("bob.bin")).await;
    alice.mint(Value(10)).await.unwrap();
    for _ in 0..6 {
        pay(&mut alice, &mut bob, 1, &node).await;
    }
    // Four unresolved older keys cannot starve a newer key; nor can four
    // unresolved newest keys starve the oldest. Only these two resolve.
    let oldest = alice.history()[0].nullifier.unwrap();
    let newest = alice.history()[5].nullifier.unwrap();
    let txid = "ab".repeat(32);
    node.index
        .record(PublishedBlock {
            height: 0,
            block_hash: "00".repeat(32),
            root: hex::encode(node.root().digest()),
            complete: false,
            ordinal: None,
            txs: vec![PublishedTx {
                txid: txid.clone(),
                nullifiers: vec![oldest.to_string(), newest.to_string()],
            }],
        })
        .unwrap();
    for _ in 0..3 {
        alice.update_ledger_state().await.unwrap();
    }
    assert_eq!(alice.history()[0].txid.as_deref(), Some(txid.as_str()));
    assert_eq!(alice.history()[5].txid.as_deref(), Some(txid.as_str()));
    drop((alice, bob));
    node.stop().await;
    let _ = std::fs::remove_dir_all(dir);
}

async fn update_across_sessions(
    network: &Network,
    keyfile: &PathBuf,
    count: usize,
) -> WalletService {
    for _ in 0..count {
        let mut wallet = open_wallet(network, keyfile).await;
        wallet.update_ledger_state().await.unwrap();
    }
    open_wallet(network, keyfile).await
}

#[tokio::test]
async fn link_refresh_remains_fair_across_reopen_and_reorganisation() {
    let dir =
        std::env::temp_dir().join(format!("glass-reopen-link-fairness-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let da = MemoryDa::default();
    da.mine(vec![]);
    let node = ValidatorNode::start(&da, &dir).await;
    let alice_key = dir.join("alice.bin");
    let bob_key = dir.join("bob.bin");
    let mut alice = create_wallet(&node.network, &alice_key).await;
    let mut bob = create_wallet(&node.network, &bob_key).await;
    alice.mint(Value(100)).await.unwrap();
    let mut ids = Vec::new();
    for _ in 0..6 {
        ids.push(pay(&mut alice, &mut bob, 1, &node).await);
    }
    node.flush().await;
    node.scan(&da, 0, &mut []).await;
    drop((alice, bob));
    for (keyfile, direction) in [
        (&alice_key, Direction::Sent),
        (&bob_key, Direction::Received),
    ] {
        let wallet = update_across_sessions(&node.network, keyfile, 8).await;
        let transfers: Vec<_> = wallet
            .history()
            .iter()
            .filter(|t| t.direction == direction)
            .collect();
        assert_eq!(transfers.len(), 6);
        assert!(transfers.iter().all(|t| t.txid == Some(fake_txid(1))));
    }
    // Previously linked keys must also rotate across sessions. Prioritizing
    // only missing links would leave later orphaned locations unchanged.
    da.reorg(0);
    da.mine(vec![]);
    node.index.rewind_after(0).unwrap();
    node.publisher.lock().await.reorganised(0);
    for keyfile in [&alice_key, &bob_key] {
        let wallet = update_across_sessions(&node.network, keyfile, 8).await;
        assert!(wallet.history().iter().all(|t| t.txid.is_none()));
    }
    assert_eq!(node.flush().await, 1);
    node.scan(&da, 0, &mut []).await;
    for keyfile in [&alice_key, &bob_key] {
        let wallet = update_across_sessions(&node.network, keyfile, 8).await;
        assert!(
            wallet
                .history()
                .iter()
                .all(|t| t.txid == Some(fake_txid(2)))
        );
    }
    node.stop().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn primary_index_absence_clears_lagging_archive_links_and_survives_reopen() {
    let dir = std::env::temp_dir().join(format!(
        "glass-archive-link-fallback-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let da = MemoryDa::default();
    da.mine(vec![]);
    let mut node = ValidatorNode::start(&da, &dir).await;
    // The independent vRPC supplies valid proofs and an empty location index.
    // While its link endpoints are unavailable, the archive supplies links.
    let primary_offline = Arc::new(AtomicBool::new(true));
    let primary_availability = primary_offline.clone();
    let ledger = node.ledger.clone();
    let vrpc = Arc::new(Mutex::new(FullVrpc::with_ledger(
        VrpcConfig {
            uniqueness_window: B,
            max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
            retention: B,
        },
        ledger.clone(),
    )));
    let (vrpc_url, task) = serve(
        glass_node::vrpc::router(
            vrpc,
            PublicationIndex::default(),
            Attestations::local(validator_key(), ValidatorLedger::Full(ledger)),
        )
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let primary_availability = primary_availability.clone();
                async move {
                    if request.uri().path().starts_with("/publication")
                        && primary_availability.load(Ordering::SeqCst)
                    {
                        return axum::response::IntoResponse::into_response(
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        );
                    }
                    next.run(request).await
                }
            },
        )),
    )
    .await;
    node.network.vrpc = Some(vrpc_url);
    node.servers.push(task);
    let alice_key = dir.join("alice.bin");
    let bob_key = dir.join("bob.bin");
    let mut alice = create_wallet(&node.network, &alice_key).await;
    let mut bob = create_wallet(&node.network, &bob_key).await;
    alice.mint(Value(10)).await.unwrap();
    let id = pay(&mut alice, &mut bob, 3, &node).await;
    node.flush().await;
    node.scan(&da, 0, &mut []).await;
    let nullifier = alice.history()[id as usize].nullifier.unwrap();
    assert!(node.index.publication(&nullifier.0).is_some());
    for wallet in [&mut alice, &mut bob] {
        wallet.update_ledger_state().await.unwrap();
        assert_eq!(wallet.history()[0].txid, Some(fake_txid(1)));
    }
    // Neither endpoint answering says nothing about the saved link.
    node.links_offline.store(true, Ordering::SeqCst);
    for wallet in [&mut alice, &mut bob] {
        wallet.update_ledger_state().await.unwrap();
        assert_eq!(wallet.history()[0].txid, Some(fake_txid(1)));
    }
    node.links_offline.store(false, Ordering::SeqCst);
    // The DA carrier is orphaned. The vRPC now answers absence, while the
    // lagging archive still has its old positive location. The primary's
    // explicit answer must clear both the sender and receiver display links.
    da.reorg(0);
    node.publisher.lock().await.reorganised(0);
    primary_offline.store(false, Ordering::SeqCst);
    let states: Vec<_> = [&alice, &bob]
        .into_iter()
        .map(|wallet| {
            (
                wallet.balance(),
                wallet.history()[0].status,
                wallet.wallet().anchor(),
            )
        })
        .collect();
    for wallet in [&mut alice, &mut bob] {
        wallet.update_ledger_state().await.unwrap();
        assert!(wallet.history()[0].txid.is_none());
    }
    assert!(
        node.index.publication(&nullifier.0).is_some(),
        "archive still lags"
    );
    drop((alice, bob));
    let mut alice = open_wallet(&node.network, &alice_key).await;
    let mut bob = open_wallet(&node.network, &bob_key).await;
    for (wallet, (balance, status, anchor)) in [&mut alice, &mut bob].into_iter().zip(states) {
        assert!(wallet.history()[0].txid.is_none(), "clear was persisted");
        wallet.update_ledger_state().await.unwrap();
        assert!(
            wallet.history()[0].txid.is_none(),
            "archive cannot reintroduce it"
        );
        assert_eq!(wallet.history()[0].status, status);
        assert_eq!(wallet.balance(), balance);
        assert_eq!(wallet.wallet().anchor(), anchor);
    }

    // Initial ratchet/receive lookups use the same authority rule. Even a
    // positive archive location must not override a successful primary 404.
    let to = PaymentRequest::new(Chain::Local, bob.new_address().await.unwrap());
    alice.create_outgoing_coin(&to, Value(1)).await.unwrap();
    alice.publish().await.unwrap();
    node.publisher.lock().await.sequence();
    node.flush().await;
    node.scan(&da, 1, &mut []).await;
    let nullifier = alice.wallet().pending_sigil().unwrap().nullifier();
    assert!(node.index.publication(&nullifier.0).is_some());
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        glass_wallet::service::RatchetOutcome::Landed(_)
    ));
    let sent = alice.history().last().unwrap();
    assert!(sent.txid.is_none());
    let id = sent.id;
    let Delivered::Download(proof) = alice.deliver(id, Destination::FileDownload).await.unwrap()
    else {
        panic!("the payment's proof is handed back");
    };
    bob.receive(glass_wallet::service::Origin::Handoff(
        glass_wallet::service::Handoff::Proof(proof),
    ))
    .await
    .unwrap();
    assert!(bob.history().last().unwrap().txid.is_none());
    drop((alice, bob));
    node.stop().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn refreshing_only_the_cursor_saves_local_progress_without_uploading_an_idle_backup() {
    use glass_node::courier::{CourierLimits, CourierStore};
    use glass_wallet::courier::CourierClient;
    let dir =
        std::env::temp_dir().join(format!("glass-cursor-backup-order-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let da = MemoryDa::default();
    let mut node = ValidatorNode::start(&da, &dir).await;
    let store =
        Arc::new(CourierStore::open(dir.join("courier"), CourierLimits::default()).unwrap());
    let (url, task) = serve(glass_node::courier::router(store)).await;
    node.servers.push(task);
    node.network.backup = Some(url.clone());
    let keyfile = dir.join("alice.bin");
    let mut alice = create_wallet(&node.network, &keyfile).await;
    let mut bob = create_wallet(&node.network, &dir.join("bob.bin")).await;
    alice.mint(Value(100)).await.unwrap();
    for _ in 0..6 {
        pay(&mut alice, &mut bob, 1, &node).await;
    }
    alice.back_up().await.unwrap();
    let client = CourierClient::with_transport(&url, ReqwestTransport::shared());
    let backup_key = alice.wallet().backup_key();
    let before = client.backup(&backup_key).await.unwrap().unwrap();
    let revision = alice.wallet().revision();
    alice.update_ledger_state().await.unwrap();
    assert!(alice.wallet().revision() > revision);
    alice.back_up().await.unwrap();
    assert_eq!(client.backup(&backup_key).await.unwrap().unwrap(), before);
    // The older backup remains compatible after a metadata-only revision;
    // a new session can replace it rather than reporting BackupConflict.
    let earlier = alice.wallet().open_backup(&before).unwrap();
    assert!(earlier.precedes(alice.wallet()));
    drop(alice);
    let mut reopened = open_wallet(&node.network, &keyfile).await;
    reopened.back_up().await.unwrap();
    assert_ne!(client.backup(&backup_key).await.unwrap().unwrap(), before);
    drop((reopened, bob));
    node.stop().await;
    std::fs::remove_dir_all(dir).unwrap();
}
