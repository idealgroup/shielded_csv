//! The wallet service end to end over HTTP: two wallets against a publisher,
//! a vRPC, an archive and a validator served on local ports, sharing one in-memory DA.
//! The scan loop is driven by hand so the test is deterministic.

use std::sync::Arc;

use secp256k1::SecretKey;
use tokio::sync::Mutex;

use glass_core::archive::Archive;
use glass_core::claim::sigil::{Nullifier, PublisherKey};
use glass_core::ledger::StateRoot;
use glass_core::parameters::WindowTooSmall;
use glass_core::resource::value::Value;
use glass_core::validator::ValidatorKey;
use glass_core::vrpc::{Vrpc, VrpcConfig};
use glass_node::courier::{CourierLimits, CourierStore};
use glass_node::da::memory::MemoryDa;
use glass_node::da::{NullifierDa, NullifierScanner};
use glass_node::publications::{PublicationIndex, PublishedBlock};
use glass_node::publisher::{Publisher, PublisherConfig};
use glass_node::testing::spawn_router;
use glass_wallet::request::{Chain, PaymentRequest};
use glass_wallet::service::{
    Binding, Error, Event, Handoff, LedgerStateAdvance, RatchetOutcome, Source,
};
use glass_wallet::storage::{MemoryStorage, Storage};
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{Direction, Network, Status, WalletError, WalletService};

/// The consensus window every node runs: a configured window must exceed the
/// anchor window `A`.
const B: u32 = glass_core::parameters::A + 1;

struct Nodes {
    da: MemoryDa,
    publisher: Arc<Mutex<Publisher<MemoryDa>>>,
    vrpc: Arc<Mutex<Vrpc>>,
    archive: Arc<Mutex<Archive>>,
    /// Stands in for the scan loop's index: the memory DA has no
    /// transactions, so each block's one publication gets a made-up txid.
    index: PublicationIndex,
    network: Network,
    scanned: u32,
}

/// The txid the test index gives the publication at `height`.
fn fake_txid(height: u32) -> String {
    format!("{height:064x}")
}

impl Nodes {
    async fn start() -> Self {
        let da = MemoryDa::default();
        let validator = ValidatorKey::new(SecretKey::from_slice(&[5u8; 32]).unwrap());
        let vpub = validator.public();
        let publisher = Arc::new(Mutex::new(Publisher::new(
            da.clone(),
            PublisherConfig {
                max_bundle_size: 4,
                window_blocks: B,
            },
            PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()),
        )));
        let vrpc = Arc::new(Mutex::new(Vrpc::new(VrpcConfig {
            window_blocks: B,
            retention_blocks: B,
        })));
        let archive = Arc::new(Mutex::new(Archive::new(B)));
        let index = PublicationIndex::default();
        let network = Network {
            publisher: spawn_router(glass_node::publisher::server::router(publisher.clone())).await,
            vrpc: Some(spawn_router(glass_node::vrpc::router(vrpc.clone(), index.clone())).await),
            archive: Some(
                spawn_router(glass_node::archive::router(archive.clone(), index.clone())).await,
            ),
            courier: None,
            chain: Chain::Local,
            validator: Some(vpub),
            // The validator attests from the archive's ledger: the only key
            // holder, and the one node with every root.
            validator_url: Some(
                spawn_router(glass_node::validator::router(
                    validator,
                    glass_node::validator::ValidatorLedger::Archive(archive.clone()),
                ))
                .await,
            ),
            window_blocks: B,
            explorer: Some("https://explorer.test/".into()),
        };
        Self {
            da,
            publisher,
            vrpc,
            archive,
            index,
            network,
            scanned: 0,
        }
    }

    async fn courier_url(&self) -> (String, Arc<CourierStore>, std::path::PathBuf) {
        // One directory per call: tests in this file run in parallel.
        static COURIERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "glass-service-courier-{}-{}",
            std::process::id(),
            COURIERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Arc::new(CourierStore::open(dir.clone(), CourierLimits::default()).unwrap());
        let url = spawn_router(glass_node::courier::router(store.clone())).await;
        (url, store, dir)
    }

    /// Flush the publisher's queue to the DA and scan every new block into
    /// all three nodes.
    async fn flush_and_scan(&mut self) {
        let handles = self.publisher.lock().await.flush().await.unwrap();
        let mut scanner = self.da.scanner(self.scanned);
        for _ in handles {
            let block = scanner.next_block().await.unwrap();
            let payloads = block.payloads;
            self.publisher
                .lock()
                .await
                .commit_block(block.height, [0u8; 32], payloads.clone())
                .unwrap();
            self.vrpc
                .lock()
                .await
                .commit_block(block.height, [0u8; 32], payloads.clone())
                .unwrap();
            let outcome = self
                .archive
                .lock()
                .await
                .commit_block(block.height, [0u8; 32], payloads.clone())
                .unwrap();
            if outcome.accepted > 0 {
                let indexed = PublishedBlock::new(
                    block.height,
                    [0u8; 32],
                    outcome.root,
                    payloads
                        .iter()
                        .map(|p| (fake_txid(block.height), p.as_slice())),
                );
                self.index.record(indexed).unwrap();
            }
            self.scanned = block.height + 1;
        }
    }

    async fn wallet(&self) -> (WalletService, Binding) {
        let (service, created) = WalletService::create(
            self.network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap();
        (service, created.binding)
    }
}

#[tokio::test]
async fn pays_and_receives_through_the_service() {
    let mut nodes = Nodes::start().await;

    let (mut alice, binding) = nodes.wallet().await;
    // An empty ledger's signed root is the genesis root.
    assert_eq!(
        binding,
        Binding::Root {
            root: StateRoot::genesis()
        }
    );
    let (mut bob, _) = nodes.wallet().await;
    assert_eq!(alice.mint(Value(10)).await.unwrap(), Value(10));
    let to = PaymentRequest::new(Chain::Local, bob.new_address().await.unwrap());

    // Send: offline, the coin pending its finalisation.
    let sent = alice.create_outgoing_coin(&to, Value(3)).await.unwrap();
    assert_eq!(sent.balance, Value(7));
    assert_eq!(alice.history()[0].status, Status::Pending);
    assert_eq!(alice.history()[0].nullifier, Some(sent.nullifier));

    // Finalise: ranged over the key's lifetime (the genesis leaf alone),
    // anchored at the vRPC's root, published.
    let finalised = alice.publish().await.unwrap();
    assert_eq!(finalised.nullifier, sent.nullifier);
    assert!(!finalised.already_published && !finalised.resubmitted && !finalised.resigned);
    let checks = finalised.checks.unwrap();
    assert_eq!(checks.ledger_state, LedgerStateAdvance::Unchanged);
    assert_eq!(checks.via, Source::Vrpc);
    assert_eq!(alice.history()[0].status, Status::Published);
    assert!(alice.ratchet_pending());
    assert!(matches!(
        alice.create_outgoing_coin(&to, Value(1)).await,
        Err(Error::Wallet(WalletError::PublicationPending))
    ));

    // Not on the ledger until the publisher flushes and the nodes scan.
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::NotLanded { blocks_until_stale }) if blocks_until_stale > 0
    ));
    nodes.flush_and_scan().await;
    let RatchetOutcome::Landed(ratcheted) = alice.ratchet().await.unwrap() else {
        panic!("the sigil landed");
    };
    assert_eq!(ratcheted.nullifier, sent.nullifier);
    assert_eq!(ratcheted.publication.via, Source::Vrpc);
    assert_eq!(ratcheted.confirmed.len(), 1);
    assert_eq!(ratcheted.confirmed[0].transfer.id, 0);
    assert_eq!(alice.history()[0].status, Status::Confirmed);
    assert!(matches!(alice.ratchet().await, Err(Error::NothingPending)));
    // The ratchet links the payment to the DA transaction carrying the
    // sigil (the first block on the memory DA is height 0).
    assert_eq!(alice.history()[0].txid, Some(fake_txid(0)));
    assert_eq!(ratcheted.confirmed[0].transfer.txid, Some(fake_txid(0)));
    assert_eq!(
        alice.explorer_url(&alice.history()[0]).unwrap(),
        format!("https://explorer.test/tx/{}", fake_txid(0))
    );

    // The sender proves the coin from the keyfile alone; the recipient
    // verifies it offline and moves onto the sender's anchor.
    let proven = alice.coin_proof(sent.code).await.unwrap();
    let handoff: Handoff = proven.proof.to_string().parse().unwrap();
    assert!(matches!(handoff, Handoff::Proof(_)));
    let received = bob.receive(handoff).await.unwrap();
    assert_eq!(received.amount, Value(3));
    assert_eq!(received.balance, Value(3));
    assert_eq!(
        received.ledger_state,
        LedgerStateAdvance::Advanced {
            to: ratcheted.anchored_at,
            via: Source::Vrpc
        }
    );
    // The receiver links the coin to the sender's sigil at the coin's time.
    assert_eq!(bob.history()[0].txid, Some(fake_txid(0)));

    // The same coin is refused a second time; a bare code never credits.
    let again: Handoff = proven.proof.to_string().parse().unwrap();
    assert!(matches!(
        bob.receive(again).await,
        Err(Error::Wallet(WalletError::Balance(_)))
    ));
    let code: Handoff = sent.code.to_string().parse().unwrap();
    assert!(matches!(code, Handoff::Code(_)));
    assert!(matches!(bob.receive(code).await, Err(Error::NeedsProof)));
    assert_eq!(bob.balance(), Value(3));

    // A second payment, sent and finalised in one go, ranges over real
    // history; `sync` ratchets on it once it lands.
    let payment = alice.pay(&to, Value(2)).await.unwrap();
    assert_eq!(payment.balance, Value(5));
    assert!(payment.checks.unwrap().tiles >= 1);
    nodes.flush_and_scan().await;
    let report = alice.sync().await.unwrap();
    assert_eq!(report.confirmed.len(), 1);
    assert_eq!(report.confirmed[0].transfer.id, 1);
    assert!(report.unconfirmed.is_empty());
    // The sync's proof is the one `coin_proof_for` builds.
    let proven = alice.coin_proof_for(1).await.unwrap();
    assert_eq!(proven.proof, report.confirmed[0].proof);
    let received = bob
        .receive(Handoff::Proof(Box::new(proven.proof)))
        .await
        .unwrap();
    assert_eq!(received.balance, Value(5));
    assert!(matches!(
        received.ledger_state,
        LedgerStateAdvance::Advanced { .. }
    ));
    assert_eq!(alice.balance(), Value(5));

    // The first coin, finalised by the earlier ratchet, is proven from the
    // keyfile alone, timed at the account's current anchor.
    let older = alice.coin_proof_for(0).await.unwrap();
    assert_eq!(older.proof.index, 0);
    assert_eq!(older.proof.account.finalised_index, 2);
    assert!(older.proof.verify());
}

#[tokio::test]
async fn pay_and_prove_runs_the_whole_sender_side() {
    let nodes = Arc::new(Mutex::new(Nodes::start().await));
    let (mut alice, _) = nodes.lock().await.wallet().await;
    let (mut bob, _) = nodes.lock().await.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = PaymentRequest::new(Chain::Local, bob.address());

    // The wait lands the block: the second ask finds the sigil.
    let flush = nodes.clone();
    let paid = alice
        .pay_and_prove(&to, Value(3), 5, || {
            let nodes = flush.clone();
            async move { nodes.lock().await.flush_and_scan().await }
        })
        .await
        .unwrap();
    assert_eq!(paid.polls, 2);
    assert_eq!(paid.id, 0);
    assert_eq!(paid.payment.balance, Value(7));
    assert_eq!(paid.ratcheted.confirmed.len(), 1);
    assert_eq!(alice.history()[0].status, Status::Confirmed);
    let handoff: Handoff = paid.proof.to_string().parse().unwrap();
    assert_eq!(bob.receive(handoff).await.unwrap().balance, Value(3));

    // A sigil that never lands within the budget leaves the payment
    // published and pending; the next payment ratchets on it first.
    let err = alice
        .pay_and_prove(&to, Value(2), 2, || async {})
        .await
        .unwrap_err();
    assert!(matches!(err, Error::StillPending(2)));
    assert!(alice.ratchet_pending());
    assert_eq!(alice.history()[1].status, Status::Published);
    let flush = nodes.clone();
    let paid = alice
        .pay_and_prove(&to, Value(1), 5, || {
            let nodes = flush.clone();
            async move { nodes.lock().await.flush_and_scan().await }
        })
        .await
        .unwrap();
    assert_eq!(paid.id, 2);
    assert_eq!(alice.history()[1].status, Status::Confirmed);
    assert_eq!(alice.balance(), Value(4));
    let earlier = alice.coin_proof_for(1).await.unwrap();
    assert_eq!(
        bob.receive(Handoff::Proof(Box::new(earlier.proof)))
            .await
            .unwrap()
            .balance,
        Value(5)
    );
    assert_eq!(
        bob.receive(Handoff::Proof(Box::new(paid.proof)))
            .await
            .unwrap()
            .balance,
        Value(6)
    );
}

#[tokio::test]
async fn sync_confirms_pending_payments_and_emits_events() {
    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = events.clone();
    alice.subscribe(Box::new(move |e| sink.lock().unwrap().push(e.clone())));
    let bob_events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = bob_events.clone();
    bob.subscribe(Box::new(move |e| sink.lock().unwrap().push(e.clone())));
    alice.set_clock(Box::new(|| 42));

    alice.mint(Value(10)).await.unwrap();
    let to = PaymentRequest::new(Chain::Local, bob.address());
    let sent = alice.create_outgoing_coin(&to, Value(4)).await.unwrap();
    let record = &alice.history()[0];
    assert_eq!(record.direction, Direction::Sent);
    assert_eq!(record.status, Status::Pending);
    assert_eq!(record.timestamp, Some(42));
    assert_eq!(record.coin_code(), sent.code);

    // Nothing finalised yet: the sync has nothing to ratchet on.
    let report = alice.sync().await.unwrap();
    assert_eq!(report.ratcheted, None);
    assert_eq!(report.unconfirmed.len(), 1);

    // Finalised but not landed: still pending, and the sync says so.
    alice.publish().await.unwrap();
    let report = alice.sync().await.unwrap();
    assert_eq!(report.ratcheted, None);
    assert_eq!(report.confirmed, vec![]);
    assert_eq!(report.unconfirmed[0].status, Status::Published);

    nodes.flush_and_scan().await;
    let report = alice.sync().await.unwrap();
    assert!(report.ratcheted.is_some());
    assert_eq!(report.confirmed.len(), 1);
    assert_eq!(report.confirmed[0].transfer.status, Status::Confirmed);
    assert_eq!(alice.history()[0].status, Status::Confirmed);
    assert!(report.unconfirmed.is_empty());
    // The ratchet put the wallet on the root after the block, the tip.
    assert_eq!(report.ledger_state, LedgerStateAdvance::Unchanged);

    // The sync hands over the proof, addressed by the record's counterparty.
    let confirmed = &report.confirmed[0];
    assert_eq!(confirmed.transfer.counterparty, to.address);
    let received = bob
        .receive(Handoff::Proof(Box::new(confirmed.proof.clone())))
        .await
        .unwrap();
    assert_eq!(received.amount, Value(4));
    assert_eq!(bob.history()[0].direction, Direction::Received);
    assert_eq!(bob.history()[0].status, Status::Confirmed);
    assert!(matches!(
        alice.coin_proof_for(7).await,
        Err(Error::NoSuchPayment(7))
    ));

    let events = events.lock().unwrap();
    assert!(matches!(events[0], Event::BalanceUpdate(Value(10))));
    assert!(matches!(events[1], Event::BalanceUpdate(Value(6))));
    assert!(events.iter().any(
        |e| matches!(e, Event::PaymentConfirmed(c) if c.transfer.id == 0 && c.proof == confirmed.proof)
    ));
    let bob_events = bob_events.lock().unwrap();
    assert!(bob_events.iter().any(|e| matches!(
        e,
        Event::LedgerStateUpdated(LedgerStateAdvance::Advanced { .. })
    )));
    assert!(
        bob_events
            .iter()
            .any(|e| matches!(e, Event::CoinReceived(t) if t.amount == Value(4)))
    );
    assert!(matches!(
        bob_events.last(),
        Some(Event::BalanceUpdate(Value(4)))
    ));
}

#[tokio::test]
async fn a_failed_submit_leaves_the_finalisation_pending() {
    let nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = PaymentRequest::new(Chain::Local, alice.address());
    alice.create_outgoing_coin(&to, Value(1)).await.unwrap();
    let before = alice.wallet().clone();

    // Reopen the same wallet against a publisher that is not there: the
    // finalisation is signed and persisted, then fails to submit, and stays
    // pending — the state is signed once.
    let reopen = async |network: Network, keyfile: Vec<u8>| {
        let storage = MemoryStorage::new();
        storage.save(&keyfile).await.unwrap();
        WalletService::open(network, ReqwestTransport::shared(), Box::new(storage))
            .await
            .unwrap()
    };
    let mut alice = reopen(
        Network {
            publisher: "http://127.0.0.1:1".into(),
            ..nodes.network.clone()
        },
        before.to_keyfile(),
    )
    .await;
    assert!(matches!(alice.publish().await, Err(Error::Publisher(_))));
    assert!(alice.ratchet_pending());
    assert_ne!(alice.wallet(), &before);
    assert!(matches!(
        alice.create_outgoing_coin(&to, Value(1)).await,
        Err(Error::Wallet(WalletError::PublicationPending))
    ));

    // With the publisher back, exactly that sigil goes out.
    let pending = alice.wallet().clone();
    let mut alice = reopen(nodes.network.clone(), pending.to_keyfile()).await;
    let finalised = alice.publish().await.unwrap();
    assert!(finalised.resubmitted);
    assert!(!finalised.already_published);
    assert_eq!(finalised.checks, None);
    assert_eq!(finalised.nullifier, before.next_nullifier());
    assert_eq!(alice.history()[0].status, Status::Published);

    // Submitting it once more is answered as already held.
    let again = reopen(nodes.network.clone(), pending.to_keyfile())
        .await
        .publish()
        .await
        .unwrap();
    assert!(again.resubmitted && again.already_published);
}

/// A sigil that never reached the publisher goes stale once its anchor
/// falls out of the ledger's last `A` roots. `publish` is then told so,
/// proves the sigil dead from a fresh exclusion range, and signs the same
/// state once more under the same key; the ratchet relation accepts the
/// replacement and the exclusion range it was signed on.
#[tokio::test]
async fn a_stale_pending_sigil_is_proven_dead_and_signed_again() {
    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = PaymentRequest::new(Chain::Local, alice.address());
    alice.create_outgoing_coin(&to, Value(1)).await.unwrap();

    let reopen = async |network: Network, keyfile: Vec<u8>| {
        let storage = MemoryStorage::new();
        storage.save(&keyfile).await.unwrap();
        WalletService::open(network, ReqwestTransport::shared(), Box::new(storage))
            .await
            .unwrap()
    };
    // Signed and persisted, but the publisher is not there to take it.
    let mut alice = reopen(
        Network {
            publisher: "http://127.0.0.1:1".into(),
            ..nodes.network.clone()
        },
        alice.wallet().to_keyfile(),
    )
    .await;
    assert!(matches!(alice.publish().await, Err(Error::Publisher(_))));
    let stale = *alice.wallet().pending_sigil().unwrap();

    // The ledger moves `A` blocks past the sigil's anchor.
    for i in 0..=glass_core::parameters::A {
        let root = nodes
            .vrpc
            .lock()
            .await
            .non_inclusion(Nullifier::RESERVED)
            .root;
        nodes
            .publisher
            .lock()
            .await
            .submit(glass_core::testing::sigil_anchored(
                10_000 + u128::from(i),
                root,
            ))
            .unwrap();
        nodes.flush_and_scan().await;
    }

    let mut alice = reopen(nodes.network.clone(), alice.wallet().to_keyfile()).await;
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::NotLanded {
            blocks_until_stale: 0
        })
    ));
    let finalised = alice.publish().await.unwrap();
    assert!(finalised.resigned);
    assert!(finalised.checks.is_some());
    assert_eq!(finalised.nullifier, stale.nullifier());
    let resigned = *alice.wallet().pending_sigil().unwrap();
    assert_ne!(resigned.anchor, stale.anchor);

    nodes.flush_and_scan().await;
    let RatchetOutcome::Landed(ratcheted) = alice.ratchet().await.unwrap() else {
        panic!("the replacement landed");
    };
    assert_eq!(ratcheted.nullifier, stale.nullifier());
    assert_eq!(ratcheted.confirmed.len(), 1);
}

#[tokio::test]
async fn an_empty_store_has_no_wallet() {
    let nodes = Nodes::start().await;
    let opened = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
    )
    .await;
    assert!(matches!(opened, Err(Error::NoWallet(_))));
}

#[tokio::test]
async fn exchange_moves_proofs_through_the_courier() {
    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let (alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let reopen = async |wallet: WalletService| {
        let storage = MemoryStorage::new();
        storage.save(&wallet.wallet().to_keyfile()).await.unwrap();
        WalletService::open(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage),
        )
        .await
        .unwrap()
    };
    let mut alice = reopen(alice).await;
    let mut bob = reopen(bob).await;
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = events.clone();
    alice.subscribe(Box::new(move |e| sink.lock().unwrap().push(e.clone())));
    alice.mint(Value(10)).await.unwrap();
    let request = bob.new_request(None, None).await.unwrap();
    let to = request.address;
    let payment = alice.pay(&request, Value(3)).await.unwrap();
    nodes.flush_and_scan().await;
    alice.sync().await.unwrap();
    let report = alice.exchange().await.unwrap();
    assert_eq!(report.delivered, vec![0]);
    assert!(report.failed.is_empty());
    assert_eq!(alice.history()[0].status, Status::Delivered);
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, Event::PaymentDelivered(t) if t.id == 0))
    );
    let mut unknown = alice.coin_proof(payment.code).await.unwrap().proof;
    unknown.account.anchor = StateRoot([0xab; 32]);
    let first = courier.list(&to, 0).unwrap()[0].posted_at;
    courier
        .post(&to, &glass_core::wire::encode(&unknown), first - 1)
        .unwrap();
    courier.post(&to, b"not a coin proof", first).unwrap();
    let report = bob.exchange().await.unwrap();
    assert_eq!(report.received.len(), 1);
    assert_eq!(report.deferred, 1);
    assert_eq!(report.rejected, 1);
    assert_eq!(bob.balance(), Value(3));
    let again = bob.exchange().await.unwrap();
    assert!(again.received.is_empty());
    assert_eq!(again.rejected, 0);
    assert!(alice.exchange().await.unwrap().delivered.is_empty());

    // A failure of the wallet's own services, here an unreachable vRPC, fails
    // the exchange rather than deferring the entry.
    alice.pay(&request, Value(2)).await.unwrap();
    nodes.flush_and_scan().await;
    alice.sync().await.unwrap();
    assert_eq!(alice.exchange().await.unwrap().delivered, vec![1]);
    let storage = MemoryStorage::new();
    storage.save(&bob.wallet().to_keyfile()).await.unwrap();
    let mut offline = WalletService::open(
        Network {
            vrpc: Some("http://127.0.0.1:1".into()),
            ..network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    assert!(matches!(offline.exchange().await, Err(Error::Rpc(_))));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A sigil may land up to `A - 1` blocks after its anchor, and the ratchet
/// refuses a gap of `B` or more, so a window not above `A` would leave a
/// late-landing sigil on the ledger that its wallet can never ratchet.
#[tokio::test]
async fn a_network_window_not_above_the_anchor_window_is_refused() {
    let nodes = Nodes::start().await;
    let window_blocks = glass_core::parameters::A;
    let network = Network {
        window_blocks,
        ..nodes.network.clone()
    };
    assert!(matches!(
        WalletService::create(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new())
        )
        .await,
        Err(Error::Window(WindowTooSmall(w))) if w == window_blocks
    ));
    let (wallet, _) = nodes.wallet().await;
    let storage = MemoryStorage::new();
    storage.save(&wallet.wallet().to_keyfile()).await.unwrap();
    assert!(matches!(
        WalletService::open(network, ReqwestTransport::shared(), Box::new(storage)).await,
        Err(Error::Window(_))
    ));
}

/// Anyone can run a vRPC, so one may serve proofs under a history the
/// ledger never had. Its proofs verify under its own root, but the pinned
/// validator has not had that root and does not sign it, so the wallet
/// relies on nothing it served.
#[tokio::test]
async fn a_vrpc_on_a_history_the_validator_never_had_is_refused() {
    let nodes = Nodes::start().await;
    let (wallet, _) = nodes.wallet().await;

    let mut stranger = Vrpc::new(VrpcConfig {
        window_blocks: B,
        retention_blocks: B,
    });
    let mut seed = [0u8; 32];
    (seed[0], seed[31]) = (7, 1);
    let sigil = glass_core::resource::id::IDSeed(seed)
        .genesis_privkey(&[0u8; 32])
        .sign_account_state(
            &glass_core::claim::sigil::AccountStateCommitment([7; 32]),
            StateRoot::genesis().digest(),
        );
    let payload = glass_core::claim::sigil::encode_bundle(
        &PublisherKey::new(SecretKey::from_slice(&[0x33; 32]).unwrap()).sign(vec![sigil]),
    );
    assert_eq!(stranger.ingest_block(1, [payload]).accepted, 1);
    let url = spawn_router(glass_node::vrpc::router(
        Arc::new(Mutex::new(stranger)),
        PublicationIndex::default(),
    ))
    .await;

    let storage = MemoryStorage::new();
    storage.save(&wallet.wallet().to_keyfile()).await.unwrap();
    let mut wallet = WalletService::open(
        Network {
            vrpc: Some(url),
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    assert!(matches!(wallet.sync().await, Err(Error::Unattested)));
    assert_eq!(wallet.wallet().ledger_state(), StateRoot::genesis());
}

/// The validator may be a block behind the vRPC that serves a publication.
/// `pay_and_prove` keeps asking through that, as it does while the sigil
/// has not landed at all.
#[tokio::test]
async fn pay_and_prove_waits_for_a_validator_that_is_behind() {
    let nodes = Arc::new(Mutex::new(Nodes::start().await));
    let (mut alice, _) = nodes.lock().await.wallet().await;
    let (bob, _) = nodes.lock().await.wallet().await;
    alice.mint(Value(10)).await.unwrap();

    // The first wait lands the block on the publisher and the vRPC only; the
    // second brings the archive, which the validator attests from, up to it.
    let held = Arc::new(Mutex::new(None::<(u32, Vec<Vec<u8>>)>));
    let (flush, stash) = (nodes.clone(), held.clone());
    let paid = alice
        .pay_and_prove(
            &PaymentRequest::new(Chain::Local, bob.address()),
            Value(3),
            5,
            || {
                let (nodes, held) = (flush.clone(), stash.clone());
                async move {
                    let nodes = nodes.lock().await;
                    if let Some((height, payloads)) = held.lock().await.take() {
                        let mut archive = nodes.archive.lock().await;
                        archive.commit_block(height, [0u8; 32], payloads).unwrap();
                        return;
                    }
                    nodes.publisher.lock().await.flush().await.unwrap();
                    let block = nodes.da.scanner(nodes.scanned).next_block().await.unwrap();
                    let payloads = block.payloads;
                    let mut publisher = nodes.publisher.lock().await;
                    publisher
                        .commit_block(block.height, [0u8; 32], payloads.clone())
                        .unwrap();
                    let mut vrpc = nodes.vrpc.lock().await;
                    vrpc.commit_block(block.height, [0u8; 32], payloads.clone())
                        .unwrap();
                    *held.lock().await = Some((block.height, payloads));
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(paid.polls, 3);
    assert_eq!(alice.history()[0].status, Status::Confirmed);
}

#[tokio::test]
async fn a_failing_courier_backs_off_and_does_not_hold_up_other_deliveries() {
    let mut nodes = Nodes::start().await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    let storage = MemoryStorage::new();
    storage.save(&bob.wallet().to_keyfile()).await.unwrap();
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let mut bob = WalletService::open(network, ReqwestTransport::shared(), Box::new(storage))
        .await
        .unwrap();
    alice.mint(Value(10)).await.unwrap();
    let request = bob.new_request(None, None).await.unwrap();
    let mut unreachable = request.clone();
    unreachable.courier = Some("http://127.0.0.1:1".into());
    alice.pay(&unreachable, Value(3)).await.unwrap();
    nodes.flush_and_scan().await;
    alice.sync().await.unwrap();

    // Failed, retried on the next exchange, then left alone for one.
    assert_eq!(alice.exchange().await.unwrap().failed, vec![0]);
    assert_eq!(alice.exchange().await.unwrap().failed, vec![0]);
    assert!(alice.exchange().await.unwrap().failed.is_empty());

    alice.pay(&request, Value(2)).await.unwrap();
    nodes.flush_and_scan().await;
    alice.sync().await.unwrap();
    let report = alice.exchange().await.unwrap();
    assert_eq!(report.delivered, vec![1]);
    assert_eq!(report.failed, vec![0]);
    std::fs::remove_dir_all(dir).unwrap();
}
