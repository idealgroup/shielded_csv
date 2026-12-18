//! Validator sequencing end to end: two wallets paying each other against
//! one node that runs the publisher, vRPC, archive and validator over one
//! ledger and sequences blocks itself; a node that only scans the DA layer
//! rebuilding the ledger from the batches alone; a restart of the validator
//! with blocks sequenced but not yet posted; and a batch the DA layer loses
//! posted again. The sequencing loop, the flush and the scan are driven by
//! hand so the test is deterministic.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use secp256k1::SecretKey;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use shielded_csv_core::claim::sigil::PublisherKey;
use shielded_csv_core::ledger::{
    Archival, Ledger, LedgerConfig, Pruned, SharedLedger, StateRoot, share,
};
use shielded_csv_core::parameters::{Consensus, Sequencing};
use shielded_csv_core::resource::value::Value;
use shielded_csv_core::validator::ValidatorKey;
use shielded_csv_core::vrpc::{FullVrpc, VrpcConfig};
use shielded_csv_node::da::NullifierDa;
use shielded_csv_node::da::memory::MemoryDa;
use shielded_csv_node::publications::{PublicationIndex, PublishedBlock};
use shielded_csv_node::publisher::{Posting, Publisher, PublisherConfig};
use shielded_csv_node::validator::{Attestations, ValidatorLedger};
use shielded_csv_wallet::request::{Chain, PaymentRequest};
use shielded_csv_wallet::service::{Delivered, Destination, Recipient};
use shielded_csv_wallet::storage::FileStorage;
use shielded_csv_wallet::transport::ReqwestTransport;
use shielded_csv_wallet::{Direction, Network, Status, WalletService};

/// The consensus window every node runs: the smallest window a network may
/// configure, the maximum anchor age `A`.
const B: u32 = shielded_csv_core::parameters::MAX_ANCHOR_AGE;

/// The consensus every node and wallet runs: validator sequencing.
const CONSENSUS: Consensus = Consensus::new(shielded_csv_core::parameters::MAX_ANCHOR_AGE, B)
    .with_sequencing(Sequencing::Validator);

/// The network's validator key: one signer per test, shared by every
/// service of its node and across the node's restarts, as one machine's
/// durable stores are.
fn validator_key() -> Arc<ValidatorKey> {
    Arc::new(shielded_csv_core::testing::validator_key(5))
}

fn publisher_key() -> PublisherKey {
    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap())
}

fn ledger_config() -> LedgerConfig {
    LedgerConfig {
        consensus: CONSENSUS,
        publisher: Some(publisher_key().public()),
        validator: Some(shielded_csv_core::testing::test_service_key(5).public_key()),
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
    key: Arc<ValidatorKey>,
    publisher: Arc<Mutex<Publisher<MemoryDa, Archival>>>,
    ledger: SharedLedger<Archival>,
    index: PublicationIndex,
    network: Network,
    servers: Vec<JoinHandle<()>>,
    links_offline: Arc<AtomicBool>,
    link_queries: Arc<std::sync::atomic::AtomicUsize>,
}

impl ValidatorNode {
    async fn start(da: &MemoryDa, dir: &Path) -> Self {
        Self::start_with(da, dir, validator_key()).await
    }

    /// [`Self::start`] signing with `key`: a restarted node's.
    async fn start_with(da: &MemoryDa, dir: &Path, key: Arc<ValidatorKey>) -> Self {
        let ledger = share(Ledger::<Archival>::open(ledger_config(), dir.join("ledger")).unwrap());
        let mut publisher = Publisher::with_ledger(
            da.clone(),
            PublisherConfig {
                max_bundle_size: 4,
                uniqueness_window: B,
                max_anchor_age: shielded_csv_core::parameters::MAX_ANCHOR_AGE,
                max_queue: 10_000,
            },
            None,
            ledger.clone(),
        )
        .sequencing_with(key.clone());
        publisher.persist(&dir.join("publisher")).unwrap();
        let publisher = Arc::new(Mutex::new(publisher));
        let node = Arc::new(Mutex::new(FullVrpc::with_ledger(
            VrpcConfig {
                uniqueness_window: B,
                max_anchor_age: shielded_csv_core::parameters::MAX_ANCHOR_AGE,
                retention: B,
            },
            ledger.clone(),
        )));
        let index = PublicationIndex::open(&dir.join("index")).unwrap();
        let validators_ledger = ValidatorLedger::Full(ledger.clone());
        let attestations = || Attestations::local(key.clone(), validators_ledger.clone());
        let links_offline = Arc::new(AtomicBool::new(false));
        let link_queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let link_availability = |router: axum::Router| {
            let queries = link_queries.clone();
            let offline = links_offline.clone();
            router.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let offline = offline.clone();
                    let queries = queries.clone();
                    async move {
                        if request.uri().path().starts_with("/publication") {
                            queries.fetch_add(1, Ordering::SeqCst);
                        }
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
            publisher: spawn(shielded_csv_node::publisher::server::router(
                publisher.clone(),
            ))
            .await,
            vrpc: Some(
                spawn(link_availability(shielded_csv_node::vrpc::router(
                    node.clone(),
                    index.clone(),
                    attestations(),
                )))
                .await,
            ),
            archive: Some(
                spawn(link_availability(shielded_csv_node::archive::router(
                    node.clone(),
                    index.clone(),
                    attestations(),
                )))
                .await,
            ),
            courier: None,
            backup: None,
            chain: Chain::Local,
            validator: Some(key.service_key()),
            // Nothing the publisher signs is needed under validator sequencing.
            publisher_key: None,
            validator_url: Some(
                spawn(shielded_csv_node::validator::router(
                    key.clone(),
                    validators_ledger.clone(),
                ))
                .await,
            ),
            consensus: CONSENSUS,
            marker: String::new(),
            unbound_for_testing: true,
            explorer: Some("https://explorer.test/".into()),
            withdraw: None,
            names: None,
        };
        Self {
            key,
            publisher,
            ledger,
            index,
            network,
            servers,
            links_offline,
            link_queries,
        }
    }

    /// Stop the node: its servers end and every handle on its ledger, log
    /// and index is dropped, as a process exit would.
    /// The key outlives the node, for a restart ([`Self::start_with`]).
    async fn stop(self) -> Arc<ValidatorKey> {
        for server in self.servers {
            server.abort();
            let _ = server.await;
        }
        self.key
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
    async fn postings(&self) -> Vec<(u64, Posting<shielded_csv_node::da::memory::MemoryHandle>)> {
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
    let to = payee.new_request(None, None).await.unwrap();
    let sequencer = node.publisher.clone();
    let paid = payer
        .pay(
            vec![Recipient {
                to,
                amount: Some(Value(amount)),
                destination: Some(Destination::FileDownload),
                tell_sender: false,
                intent: None,
                attach_card: None,
                expect: None,
                require_unpaid: false,
                listed: None,
                note: None,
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
    // The receipt was held, so the coin was handed back pending the
    // sequenced block; the payee completes it from the block, now signed.
    let Some((_, Ok(Delivered::Download(handoff)))) = paid.deliveries.into_iter().next() else {
        panic!("the payment's coin is handed back");
    };
    let receipts = payee
        .receive(shielded_csv_wallet::service::Origin::Direct(handoff))
        .await
        .unwrap();
    assert_eq!(receipts.received.len(), 1);
    id
}

/// The newest coin `wallet` received.
fn received_row(wallet: &WalletService) -> &shielded_csv_wallet::history::Transfer {
    wallet
        .history()
        .iter()
        .rev()
        .find(|t| t.direction == Direction::Received)
        .expect("a coin was received")
}

#[tokio::test]
async fn validator_sequencing_end_to_end() {
    let dir =
        std::env::temp_dir().join(format!("shielded-csv-validator-e2e-{}", std::process::id()));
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
    // Assemble Alice's handoff without recording a successful delivery, so
    // the failed courier attempt below genuinely starts from Confirmed.
    let to = bob.new_request(None, None).await.unwrap();
    let sent = alice.create_outgoing_coin(&to, Value(3)).await.unwrap();
    let alice_paid = alice.history().last().unwrap().id;
    alice.publish().await.unwrap();
    node.publisher.lock().await.sequence();
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        shielded_csv_wallet::service::RatchetOutcome::Landed(_)
    ));
    let proof = alice.coin_proof(sent.code).await.unwrap().proof;
    bob.receive(shielded_csv_wallet::service::Origin::Handoff(
        shielded_csv_wallet::service::Handoff::Proof(Box::new(proof)),
    ))
    .await
    .unwrap();
    let bob_paid = pay(&mut bob, &mut alice, 2, &node).await;
    assert_eq!((alice.balance(), bob.balance()), (Value(9), Value(11)));
    for (wallet, id, status) in [
        (&alice, alice_paid, Status::Confirmed),
        (&bob, bob_paid, Status::Delivered),
    ] {
        let sent = &wallet.history()[id as usize];
        assert_eq!((sent.direction, sent.status), (Direction::Sent, status));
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
    let key = node.stop().await;
    let node = ValidatorNode::start_with(&da, &dir, key).await;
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
    assert_eq!(node.flush().await, 0, "both blocks already posted");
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
        assert_eq!(
            wallet.history()[id as usize].txid,
            Some(fake_txid(batch_height))
        );
        assert_eq!(received_row(wallet).txid, Some(fake_txid(batch_height)));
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

    // Saved display links survive index misses and reopen. They are not finality evidence.
    for (wallet, id) in [(&mut alice, alice_paid), (&mut bob, bob_paid)] {
        wallet.update_ledger_state().await.unwrap();
        assert_eq!(
            wallet.history()[id as usize].txid,
            Some(fake_txid(batch_height))
        );
        assert_eq!(received_row(wallet).txid, Some(fake_txid(batch_height)));
    }
    drop(alice);
    alice = open_wallet(&node.network, &alice_key).await;
    assert_eq!(
        alice.history()[alice_paid as usize].txid,
        Some(fake_txid(batch_height))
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
    use shielded_csv_node::publications::PublishedTx;
    let dir =
        std::env::temp_dir().join(format!("shielded-csv-link-fairness-{}", std::process::id()));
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
    let txid = "ab".repeat(32);
    for i in [0, 5] {
        let transfer = &alice.history()[i];
        // One DA transaction can carry several L2 blocks. Index each
        // resolvable occurrence with the block root the wallet verified.
        node.index
            .record(PublishedBlock {
                height: 0,
                block_hash: "00".repeat(32),
                root: hex::encode(transfer.anchor.unwrap().digest()),
                complete: true,
                ordinal: Some((i + 1) as u64),
                txs: vec![PublishedTx {
                    txid: txid.clone(),
                    nullifiers: vec![transfer.nullifier.unwrap().to_string()],
                }],
                median_time: None,
            })
            .unwrap();
    }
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
async fn unlinked_refresh_finishes_across_reopen_then_stops_saving() {
    let dir = std::env::temp_dir().join(format!(
        "shielded-csv-reopen-link-fairness-{}",
        std::process::id()
    ));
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
    // Once linked, repeated idle updates do not save metadata or bump revisions.
    let mut wallet = open_wallet(&node.network, &alice_key).await;
    let revision = wallet.wallet().revision();
    let saved = std::fs::read(&alice_key).unwrap();
    let queries = node.link_queries.load(Ordering::SeqCst);
    for _ in 0..8 {
        wallet.update_ledger_state().await.unwrap();
    }
    assert_eq!(wallet.wallet().revision(), revision);
    assert_eq!(node.link_queries.load(Ordering::SeqCst), queries);
    assert!(
        std::fs::read(&alice_key).unwrap() == saved,
        "idle update rewrote the keyfile"
    );
    drop(wallet);
    node.stop().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn primary_index_miss_uses_archive_and_preserves_saved_links() {
    let dir = std::env::temp_dir().join(format!(
        "shielded-csv-archive-link-fallback-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let da = MemoryDa::default();
    da.mine(vec![]);
    let mut node = ValidatorNode::start(&da, &dir).await;
    // The independent vRPC supplies valid proofs and an empty location index.
    // Its 404 cannot distinguish old history from orphaning; the archive supplies links.
    let primary_offline = Arc::new(AtomicBool::new(false));
    let primary_availability = primary_offline.clone();
    let ledger = node.ledger.clone();
    let vrpc = Arc::new(Mutex::new(FullVrpc::with_ledger(
        VrpcConfig {
            uniqueness_window: B,
            max_anchor_age: shielded_csv_core::parameters::MAX_ANCHOR_AGE,
            retention: B,
        },
        ledger.clone(),
    )));
    let (vrpc_url, task) = serve(
        shielded_csv_node::vrpc::router(
            vrpc,
            PublicationIndex::default(),
            Attestations::local(node.key.clone(), ValidatorLedger::Full(ledger)),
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
    // miss must preserve both sender and receiver display links.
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
        assert_eq!(wallet.history()[0].txid, Some(fake_txid(1)));
    }
    assert!(
        node.index.publication(&nullifier.0).is_some(),
        "archive still lags"
    );
    drop((alice, bob));
    let mut alice = open_wallet(&node.network, &alice_key).await;
    let mut bob = open_wallet(&node.network, &bob_key).await;
    for (wallet, (balance, status, anchor)) in [&mut alice, &mut bob].into_iter().zip(states) {
        assert_eq!(wallet.history()[0].txid, Some(fake_txid(1)));
        wallet.update_ledger_state().await.unwrap();
        assert!(
            wallet.history()[0].txid.is_some(),
            "index misses preserve saved links"
        );
        assert_eq!(wallet.history()[0].status, status);
        assert_eq!(wallet.balance(), balance);
        assert_eq!(wallet.wallet().anchor(), anchor);
    }

    // Initial ratchet/receive lookups also use a positive archive location
    // when the primary index has no entry.
    let to = bob.new_request(None, None).await.unwrap();
    alice.create_outgoing_coin(&to, Value(1)).await.unwrap();
    alice.publish().await.unwrap();
    node.publisher.lock().await.sequence();
    node.flush().await;
    node.scan(&da, 1, &mut []).await;
    let nullifier = alice.wallet().pending_sigil().unwrap().nullifier();
    assert!(node.index.publication(&nullifier.0).is_some());
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        shielded_csv_wallet::service::RatchetOutcome::Landed(_)
    ));
    let sent = alice.history().last().unwrap();
    assert!(sent.txid.is_some());
    let id = sent.id;
    let Delivered::Download(proof) = alice.deliver(id, Destination::FileDownload).await.unwrap()
    else {
        panic!("the payment's proof is handed back");
    };
    bob.receive(shielded_csv_wallet::service::Origin::Direct(proof))
        .await
        .unwrap();
    assert!(bob.history().last().unwrap().txid.is_some());
    drop((alice, bob));
    node.stop().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn link_retry_metadata_saves_do_not_upload_backups_but_found_links_do() {
    use shielded_csv_node::courier::{CourierLimits, CourierStore};
    use shielded_csv_wallet::courier::CourierClient;
    let dir = std::env::temp_dir().join(format!(
        "shielded-csv-cursor-backup-order-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let da = MemoryDa::default();
    let mut node = ValidatorNode::start(&da, &dir).await;
    let store =
        Arc::new(CourierStore::open(dir.join("courier"), CourierLimits::default()).unwrap());
    let (listener, router, url) = shielded_csv_node::testing::courier_router(store).await;
    node.servers.push(tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap()
    }));
    node.network.backup = Some(url.clone());
    let keyfile = dir.join("alice.bin");
    let mut alice = create_wallet(&node.network, &keyfile).await;
    let mut bob = create_wallet(&node.network, &dir.join("bob.bin")).await;
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = now.clone();
    alice.set_clock(Box::new(move || clock.load(Ordering::SeqCst)));
    alice.mint(Value(100)).await.unwrap();
    for _ in 0..6 {
        pay(&mut alice, &mut bob, 1, &node).await;
    }
    alice.back_up().await.unwrap();
    let client = CourierClient::with_transport(&url, ReqwestTransport::shared(), "rscsv").unwrap();
    let backup_key = alice.wallet().backup_signing_key();
    let before = client.backup(&backup_key).await.unwrap().unwrap();
    let revision = alice.wallet().revision();
    // Six unlinked keys take two batches. Both batches save their deadlines
    // locally without making the next browser-cycle backup upload anything.
    for _ in 0..2 {
        alice.update_ledger_state().await.unwrap();
        alice.back_up().await.unwrap();
        assert!(
            client.backup(&backup_key).await.unwrap().unwrap() == before,
            "retry metadata uploaded a replacement backup"
        );
    }
    assert!(alice.wallet().revision() > revision);
    let revision = alice.wallet().revision();
    let saved = std::fs::read(&keyfile).unwrap();
    alice.update_ledger_state().await.unwrap();
    assert_eq!(alice.wallet().revision(), revision);
    assert!(
        std::fs::read(&keyfile).unwrap() == saved,
        "cooldown rewrote the keyfile"
    );
    // Later misses advance the durable schedule, still without an upload.
    now.store(1_005, Ordering::SeqCst);
    for _ in 0..2 {
        alice.update_ledger_state().await.unwrap();
        alice.back_up().await.unwrap();
        assert!(
            client.backup(&backup_key).await.unwrap().unwrap() == before,
            "another failed lookup uploaded a replacement backup"
        );
    }
    // These local revisions still order backups after reopen. An actual link
    // also makes the encrypted backup due, even without a new ledger root.
    let earlier = alice.wallet().open_backup(&before).unwrap();
    assert!(earlier.precedes(alice.wallet()));
    node.flush().await;
    node.scan(&da, 0, &mut []).await;
    now.store(100_000, Ordering::SeqCst);
    for _ in 0..2 {
        alice.update_ledger_state().await.unwrap();
    }
    assert!(
        alice
            .history()
            .iter()
            .all(|transfer| transfer.txid.is_some())
    );
    alice.back_up().await.unwrap();
    let linked_backup = client.backup(&backup_key).await.unwrap().unwrap();
    assert!(
        linked_backup != before,
        "found links did not make the backup due"
    );
    drop(alice);
    let mut reopened = open_wallet(&node.network, &keyfile).await;
    reopened.back_up().await.unwrap();
    drop((reopened, bob));
    node.stop().await;
    std::fs::remove_dir_all(dir).unwrap();
}

/// Browser tabs replace their service when a different tab saves a newer
/// keyfile. Local retry revisions must not become session-start uploads.
#[tokio::test]
async fn automatic_reopen_preserves_backup_state_across_retry_only_saves() {
    use axum::response::IntoResponse;
    use shielded_csv_node::courier::{CourierLimits, CourierStore};
    use shielded_csv_wallet::courier::CourierClient;
    use shielded_csv_wallet::storage::{MemoryStorage, Storage};

    async fn snapshot(wallet: &WalletService) -> Box<dyn Storage> {
        let storage = MemoryStorage::new();
        storage.save(&wallet.wallet().to_keyfile()).await.unwrap();
        Box::new(storage)
    }

    let dir = std::env::temp_dir().join(format!(
        "shielded-csv-tab-backup-reload-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let da = MemoryDa::default();
    let mut node = ValidatorNode::start(&da, &dir).await;
    let store =
        Arc::new(CourierStore::open(dir.join("courier"), CourierLimits::default()).unwrap());
    let fail_upload = Arc::new(AtomicBool::new(false));
    let fail = fail_upload.clone();
    let (listener, router, url) = shielded_csv_node::testing::courier_router(store).await;
    let router = router.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let fail = fail.clone();
            async move {
                if request.method() == axum::http::Method::PUT
                    && request.uri().path().starts_with("/backup/")
                    && fail.load(Ordering::SeqCst)
                {
                    return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                next.run(request).await
            }
        },
    ));
    node.servers.push(tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap()
    }));
    node.network.backup = Some(url.clone());
    let mut alice = create_wallet(&node.network, &dir.join("alice.bin")).await;
    let mut bob = create_wallet(&node.network, &dir.join("bob.bin")).await;
    alice.mint(Value(10)).await.unwrap();
    pay(&mut alice, &mut bob, 1, &node).await;
    alice.back_up().await.unwrap();
    let client = CourierClient::with_transport(&url, ReqwestTransport::shared(), "rscsv").unwrap();
    let backup_key = alice.wallet().backup_signing_key();
    let first_session_backup = client.backup(&backup_key).await.unwrap().unwrap();

    // A genuinely new tab still performs its once-per-session keepalive.
    let mut second_tab = WalletService::open(
        node.network.clone(),
        ReqwestTransport::shared(),
        snapshot(&alice).await,
    )
    .await
    .unwrap();
    second_tab.back_up().await.unwrap();
    let held = client.backup(&backup_key).await.unwrap().unwrap();
    assert!(
        held != first_session_backup,
        "fresh open skipped its session backup"
    );

    // Exchange saved keyfiles just as two tabs do under their browser lock.
    // Every miss changes the serialized wallet, but not its backup contents.
    for now in [1_000, 1_005, 1_015] {
        alice.set_clock(Box::new(move || now));
        let revision = alice.wallet().revision();
        alice.update_ledger_state().await.unwrap();
        assert!(alice.wallet().revision() > revision);
        second_tab = second_tab.reopen(snapshot(&alice).await).await.unwrap();
        second_tab.back_up().await.unwrap();
        assert!(
            client.backup(&backup_key).await.unwrap().unwrap() == held,
            "automatic metadata-only reopen uploaded another backup"
        );
        alice = alice.reopen(snapshot(&second_tab).await).await.unwrap();
    }

    // A link written in another tab is a real backup change, even though
    // the L2 ledger root does not advance when its DA carrier lands.
    node.flush().await;
    node.scan(&da, 0, &mut []).await;
    alice.set_clock(Box::new(|| 100_000));
    alice.update_ledger_state().await.unwrap();
    assert!(alice.history()[0].txid.is_some());
    second_tab = second_tab.reopen(snapshot(&alice).await).await.unwrap();
    second_tab.back_up().await.unwrap();
    let linked = client.backup(&backup_key).await.unwrap().unwrap();
    assert!(linked != held, "automatic reopen hid a newly written link");

    // A failed real backup remains due through later metadata-only reloads.
    // The failure must not be mistaken for an acknowledged session backup.
    alice = alice.reopen(snapshot(&second_tab).await).await.unwrap();
    pay(&mut alice, &mut bob, 1, &node).await;
    second_tab = second_tab.reopen(snapshot(&alice).await).await.unwrap();
    fail_upload.store(true, Ordering::SeqCst);
    assert!(second_tab.back_up().await.is_err());
    alice.set_clock(Box::new(|| 200_000));
    alice.update_ledger_state().await.unwrap();
    second_tab = second_tab.reopen(snapshot(&alice).await).await.unwrap();
    fail_upload.store(false, Ordering::SeqCst);
    second_tab.back_up().await.unwrap();
    assert!(
        client.backup(&backup_key).await.unwrap().unwrap() != linked,
        "metadata-only reopen discarded an outstanding failed backup"
    );

    drop((alice, second_tab, bob));
    node.stop().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn l2_confirmation_waits_for_authenticated_consistency_even_after_reopen() {
    let dir = std::env::temp_dir().join(format!("shielded-csv-l2-retry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let da = MemoryDa::default();
    let mut node = ValidatorNode::start(&da, &dir).await;
    let keyfile = dir.join("alice.bin");
    let mut alice = create_wallet(&node.network, &keyfile).await;
    alice.mint(Value(10)).await.unwrap();
    let to = alice.new_request(None, None).await.unwrap();
    alice.create_outgoing_coin(&to, Value(1)).await.unwrap();
    alice.publish().await.unwrap();
    let pending = *alice.wallet().pending_sigil().unwrap();
    node.publisher.lock().await.sequence();
    drop(alice);
    let vrpc = Arc::new(Mutex::new(FullVrpc::with_ledger(
        VrpcConfig {
            uniqueness_window: B,
            max_anchor_age: shielded_csv_core::parameters::MAX_ANCHOR_AGE,
            retention: B,
        },
        node.ledger.clone(),
    )));
    let router = shielded_csv_node::vrpc::router(
        vrpc,
        node.index.clone(),
        Attestations::local(node.key.clone(), ValidatorLedger::Full(node.ledger.clone())),
    )
    .layer(axum::middleware::from_fn(
        |request: axum::extract::Request, next: axum::middleware::Next| async move {
            if request.uri().path().starts_with("/consistency-roots/") {
                return axum::response::IntoResponse::into_response(
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                );
            }
            next.run(request).await
        },
    ));
    let (url, task) = serve(router).await;
    node.servers.push(task);
    let mut network = node.network.clone();
    network.vrpc = Some(url);
    // An archive would supply the proof the vRPC cannot: here no service
    // does, and nothing short of the proof confirms the payment.
    network.archive = None;
    let mut alice = open_wallet(&network, &keyfile).await;
    assert!(alice.ratchet().await.is_err());
    assert_eq!(alice.history()[0].status, Status::Published);
    assert_eq!(alice.wallet().pending_sigil(), Some(&pending));
    drop(alice);
    let mut alice = open_wallet(&node.network, &keyfile).await;
    assert_eq!(alice.history()[0].status, Status::Published);
    alice.ratchet().await.unwrap();
    assert_eq!(alice.history()[0].status, Status::Confirmed);
    drop(alice);
    node.stop().await;
    std::fs::remove_dir_all(dir).unwrap();
}

/// Neither an absent sigil index nor a received block split across carriers
/// can produce a link. Slow retries survive another tab's reopen and newer
/// ledger roots without delaying fresh linkable payments or giving up forever.
#[tokio::test]
async fn unresolvable_links_retry_slowly_across_reopen_and_recover_after_long_outages() {
    use shielded_csv_node::publications::PublishedTx;

    let dir = std::env::temp_dir().join(format!("shielded-csv-link-budget-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let da = MemoryDa::default();
    let node = ValidatorNode::start(&da, &dir).await;
    let alice_key = dir.join("alice.bin");
    let bob_key = dir.join("bob.bin");
    let mut alice = create_wallet(&node.network, &alice_key).await;
    let mut bob = create_wallet(&node.network, &bob_key).await;
    let mut carol = create_wallet(&node.network, &dir.join("carol.bin")).await;
    let mut dave = create_wallet(&node.network, &dir.join("dave.bin")).await;
    alice.mint(Value(100)).await.unwrap();
    carol.mint(Value(100)).await.unwrap();
    let id = pay(&mut alice, &mut bob, 1, &node).await;
    let sent_key = alice.history()[id as usize].nullifier.unwrap();
    let received_anchor = received_row(&bob).anchor.unwrap();
    // This fixture models an index whose old sigil carrier is unavailable,
    // while the complete received block is known to have multiple carriers.
    node.index
        .record(PublishedBlock {
            height: 0,
            block_hash: "00".repeat(32),
            root: hex::encode(received_anchor.digest()),
            complete: true,
            ordinal: Some(1),
            txs: vec![
                PublishedTx {
                    txid: "aa".repeat(32),
                    nullifiers: vec!["11".repeat(32)],
                },
                PublishedTx {
                    txid: "bb".repeat(32),
                    nullifiers: vec!["22".repeat(32)],
                },
            ],
            median_time: None,
        })
        .unwrap();
    assert!(node.index.publication(&sent_key.0).is_none());
    assert_eq!(
        node.index
            .publications_at(&received_anchor)
            .unwrap()
            .txids
            .len(),
        2
    );
    let now = Arc::new(AtomicU64::new(1_000_000));
    drop((alice, bob));
    // Keep trying beyond the old twelve-attempt limit, each in a fresh
    // service and under a newer root. Thirty thousand seconds exceeds even
    // the six-hour maximum cooldown, while retries within it stay quiet.
    for attempt in 0..14 {
        now.store(1_000_000 + attempt * 30_000, Ordering::SeqCst);
        pay(&mut carol, &mut dave, 1, &node).await;
        let before = node.link_queries.load(Ordering::SeqCst);
        for keyfile in [&alice_key, &bob_key] {
            let mut wallet = open_wallet(&node.network, keyfile).await;
            let clock = now.clone();
            wallet.set_clock(Box::new(move || clock.load(Ordering::SeqCst)));
            wallet.update_ledger_state().await.unwrap();
            assert!(wallet.history()[0].txid.is_none());
        }
        assert_eq!(
            node.link_queries.load(Ordering::SeqCst) - before,
            4,
            "one vRPC and archive lookup per unresolved key, attempt {attempt}"
        );
    }
    now.store(1_390_001, Ordering::SeqCst);
    pay(&mut carol, &mut dave, 1, &node).await;
    let before = node.link_queries.load(Ordering::SeqCst);
    let mut alice = open_wallet(&node.network, &alice_key).await;
    let mut bob = open_wallet(&node.network, &bob_key).await;
    for wallet in [&mut alice, &mut bob] {
        let clock = now.clone();
        wallet.set_clock(Box::new(move || clock.load(Ordering::SeqCst)));
        wallet.update_ledger_state().await.unwrap();
    }
    assert_eq!(
        node.link_queries.load(Ordering::SeqCst),
        before,
        "neither reopen nor a new root resets a saturated retry cooldown"
    );
    for (wallet, keyfile) in [(&mut alice, &alice_key), (&mut bob, &bob_key)] {
        let revision = wallet.wallet().revision();
        let saved = std::fs::read(keyfile).unwrap();
        for _ in 0..5 {
            wallet.update_ledger_state().await.unwrap();
        }
        assert_eq!(wallet.wallet().revision(), revision);
        assert!(
            std::fs::read(keyfile).unwrap() == saved,
            "a cooling retry rewrote the keyfile"
        );
    }
    assert_eq!(node.link_queries.load(Ordering::SeqCst), before);

    // Older keys in slow cooldown consume no slots when a newer one resolves.
    let newer_id = pay(&mut alice, &mut bob, 1, &node).await;
    let newer_key = alice.history()[newer_id as usize].nullifier.unwrap();
    let newer_anchor = received_row(&bob).anchor.unwrap();
    let txid = "cc".repeat(32);
    node.index
        .record(PublishedBlock {
            height: 1,
            block_hash: "01".repeat(32),
            root: hex::encode(newer_anchor.digest()),
            complete: true,
            ordinal: Some(17),
            txs: vec![PublishedTx {
                txid: txid.clone(),
                nullifiers: vec![newer_key.to_string()],
            }],
            median_time: None,
        })
        .unwrap();
    let before = node.link_queries.load(Ordering::SeqCst);
    alice.update_ledger_state().await.unwrap();
    bob.update_ledger_state().await.unwrap();
    assert_eq!(
        alice.history()[newer_id as usize].txid.as_deref(),
        Some(txid.as_str())
    );
    assert_eq!(received_row(&bob).txid.as_deref(), Some(txid.as_str()));
    assert_eq!(node.link_queries.load(Ordering::SeqCst) - before, 2);
    assert!(alice.history()[id as usize].txid.is_none());
    assert!(bob.history()[0].txid.is_none());

    // After a long poster outage the split location is orphaned and the
    // block lands again whole in one carrier, with no subsequent ledger
    // advance. A later copy alone would not move the root's location: the
    // index keeps the earliest one still on the chain. A saturated schedule
    // must still recover.
    let root = node.root();
    let old_txid = "dd".repeat(32);
    node.index.rewind_to(None).unwrap();
    node.index
        .record(PublishedBlock {
            height: 2,
            block_hash: "02".repeat(32),
            root: hex::encode(received_anchor.digest()),
            complete: true,
            ordinal: Some(1),
            txs: vec![PublishedTx {
                txid: old_txid.clone(),
                nullifiers: vec![sent_key.to_string()],
            }],
            median_time: None,
        })
        .unwrap();
    // The saturated retry is due six hours after the last failed lookup.
    now.store(1_411_599, Ordering::SeqCst);
    let before = node.link_queries.load(Ordering::SeqCst);
    alice.update_ledger_state().await.unwrap();
    bob.update_ledger_state().await.unwrap();
    assert_eq!(node.link_queries.load(Ordering::SeqCst), before);
    now.store(1_411_600, Ordering::SeqCst);
    alice.update_ledger_state().await.unwrap();
    bob.update_ledger_state().await.unwrap();
    assert_eq!(node.link_queries.load(Ordering::SeqCst) - before, 2);
    assert_eq!(node.root(), root);
    assert_eq!(
        alice.history()[id as usize].txid.as_deref(),
        Some(old_txid.as_str())
    );
    assert_eq!(bob.history()[0].txid.as_deref(), Some(old_txid.as_str()));
    drop((alice, bob, carol, dave));
    node.stop().await;
    std::fs::remove_dir_all(dir).unwrap();
}

/// DA publication can arrive without any new L2 payment. Cooldown must not
/// depend on a changed ledger root, and reopening must preserve its deadline.
#[tokio::test]
async fn late_da_link_is_retried_after_cooldown_at_an_unchanged_ledger_root() {
    let dir = std::env::temp_dir().join(format!("shielded-csv-late-link-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let da = MemoryDa::default();
    let node = ValidatorNode::start(&da, &dir).await;
    let alice_key = dir.join("alice.bin");
    let bob_key = dir.join("bob.bin");
    let mut alice = create_wallet(&node.network, &alice_key).await;
    let mut bob = create_wallet(&node.network, &bob_key).await;
    alice.mint(Value(10)).await.unwrap();
    pay(&mut alice, &mut bob, 1, &node).await;
    let now = Arc::new(AtomicU64::new(1_000));
    for wallet in [&mut alice, &mut bob] {
        let clock = now.clone();
        wallet.set_clock(Box::new(move || clock.load(Ordering::SeqCst)));
        wallet.update_ledger_state().await.unwrap();
        assert!(wallet.history()[0].txid.is_none());
    }
    let root = node.root();
    let before = node.link_queries.load(Ordering::SeqCst);
    let saved = std::fs::read(&alice_key).unwrap();
    drop((alice, bob));
    let mut alice = open_wallet(&node.network, &alice_key).await;
    let mut bob = open_wallet(&node.network, &bob_key).await;
    for wallet in [&mut alice, &mut bob] {
        let clock = now.clone();
        wallet.set_clock(Box::new(move || clock.load(Ordering::SeqCst)));
    }
    now.store(1_004, Ordering::SeqCst);
    node.flush().await;
    node.scan(&da, 0, &mut []).await;
    assert_eq!(
        node.root(),
        root,
        "posting does not sequence a new L2 block"
    );
    alice.update_ledger_state().await.unwrap();
    bob.update_ledger_state().await.unwrap();
    assert_eq!(
        node.link_queries.load(Ordering::SeqCst),
        before,
        "reopen respects the cooldown"
    );
    assert!(
        std::fs::read(&alice_key).unwrap() == saved,
        "cooldown rewrote the keyfile"
    );
    now.store(1_005, Ordering::SeqCst);
    alice.refresh_publications().await.unwrap();
    bob.refresh_publications().await.unwrap();
    assert_eq!(node.link_queries.load(Ordering::SeqCst) - before, 2);
    assert!(alice.history()[0].txid.is_some());
    assert!(bob.history()[0].txid.is_some());
    drop((alice, bob));
    node.stop().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[path = "validator_sequencing/pending_payments.rs"]
mod pending_payments;
