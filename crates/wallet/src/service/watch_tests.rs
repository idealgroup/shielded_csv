//! The pending sigil's watcher at the service ([`WalletService::watch`],
//! `docs/shielded-csv-sigil-mac.md` §7): two wallets against a publisher, a
//! vRPC, a validator and a courier on local ports. Blocks are ingested into
//! the vRPC by hand, so a test places spam where it wants it.

use super::*;
use crate::storage::MemoryStorage;
use crate::transport::ReqwestTransport;
use shielded_csv_core::parameters::MAX_ANCHOR_AGE;
use shielded_csv_core::testing::{bundle, test_publisher, validator_key};
use shielded_csv_core::vrpc::{FullVrpc, VrpcConfig};
use shielded_csv_node::courier::{CourierLimits, CourierStore};
use shielded_csv_node::publisher::{Publisher, PublisherConfig};
use shielded_csv_node::testing::{spawn_courier, spawn_router};
use shielded_csv_node::validator::{Attestations, ValidatorLedger};
use std::time::Duration;

/// The nodes, and the network that names them.
struct Nodes {
    vrpc: Arc<tokio::sync::Mutex<FullVrpc>>,
    courier: Arc<CourierStore>,
    dir: std::path::PathBuf,
    network: Network,
}

impl Nodes {
    async fn start(name: &str) -> Self {
        let consensus = Consensus::new(MAX_ANCHOR_AGE, MAX_ANCHOR_AGE);
        let vrpc = FullVrpc::new_for_testing(VrpcConfig {
            uniqueness_window: consensus.uniqueness_window,
            max_anchor_age: consensus.max_anchor_age,
            // Every block a test here ingests, past a sigil's deadline too.
            retention: 2 * consensus.uniqueness_window,
        });
        let ledger = ValidatorLedger::Full(vrpc.ledger().clone());
        let vrpc = Arc::new(tokio::sync::Mutex::new(vrpc));
        let publisher = Publisher::new(
            shielded_csv_node::da::memory::MemoryDa::default(),
            PublisherConfig {
                max_bundle_size: 4,
                max_queue: 16,
                uniqueness_window: consensus.uniqueness_window,
                max_anchor_age: consensus.max_anchor_age,
            },
            test_publisher(),
        );
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-watch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let courier = Arc::new(CourierStore::open(dir.clone(), CourierLimits::default()).unwrap());
        let key = Arc::new(validator_key(5));
        let network = Network {
            publisher: spawn_router(shielded_csv_node::publisher::server::router(Arc::new(
                tokio::sync::Mutex::new(publisher),
            )))
            .await,
            vrpc: Some(
                spawn_router(shielded_csv_node::vrpc::router(
                    vrpc.clone(),
                    Default::default(),
                    Attestations::local(key.clone(), ledger.clone()),
                ))
                .await,
            ),
            archive: None,
            courier: Some(spawn_courier(courier.clone()).await),
            backup: None,
            chain: Chain::Local,
            validator: Some(key.service_key()),
            publisher_key: Some(test_publisher().public().0),
            validator_url: Some(
                spawn_router(shielded_csv_node::validator::router(key, ledger)).await,
            ),
            consensus,
            marker: String::new(),
            unbound_for_testing: true,
            explorer: None,
            withdraw: None,
            names: None,
        };
        Self {
            vrpc,
            courier,
            dir,
            network,
        }
    }

    async fn wallet(&self) -> WalletService {
        WalletService::create(
            self.network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap()
        .0
    }

    /// Block `height`, holding `sigils`.
    async fn block(&self, height: u32, sigils: &[Sigil]) {
        self.vrpc
            .lock()
            .await
            .ingest_block(height, [bundle(sigils)]);
    }

    /// Blocks `from..=to`, each holding one sigil of another key anchored
    /// at the root before it.
    async fn fill(&self, from: u32, to: u32) {
        let mut vrpc = self.vrpc.lock().await;
        for height in from..=to {
            let tip = vrpc.ledger().lock().unwrap().tip();
            let filler =
                shielded_csv_core::testing::sigil_anchored(u128::from(height) + 1_000, tip);
            assert_eq!(vrpc.ingest_block(height, [bundle(&[filler])]).accepted, 1);
        }
    }

    /// The handoffs posted to `request`'s mailbox.
    fn posted(&self, request: &PaymentRequest) -> usize {
        self.courier.list(&request.mailbox(), 0).unwrap().len()
    }
}

impl Drop for Nodes {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Alice, minted 10, pays Bob 3 by courier; Bob pulls the coin pending.
/// The nodes, Alice, Bob, Bob's request and Alice's sigil.
async fn paid(name: &str) -> (Nodes, WalletService, WalletService, PaymentRequest, Sigil) {
    let nodes = Nodes::start(name).await;
    let (mut alice, mut bob) = (nodes.wallet().await, nodes.wallet().await);
    alice.mint(Value(10)).await.unwrap();
    let request = bob.new_request(None, None).await.unwrap();
    let to = Recipient {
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
    };
    let paid = alice
        .pay(vec![to], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert!(matches!(paid.deliveries[..], [(0, Ok(Delivered::Courier))]));
    assert_eq!(nodes.posted(&request), 1);
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.pending, 1);
    let sigil = *alice.wallet().pending_sigil().unwrap();
    (nodes, alice, bob, request, sigil)
}

/// The owner's condition: with no spam the payee completes without the
/// sender. Alice's service makes one prepare proof, the one `pay` hands
/// over, and does nothing after signing; Bob's service completes the coin
/// from that proof and the chain alone. Alice's ratchet afterwards finds
/// her watcher idle: nothing prepared again, nothing posted again.
#[tokio::test]
async fn an_uncontested_payment_is_completed_by_the_payee_without_the_sender() {
    let (nodes, mut alice, mut bob, request, sigil) = paid("uncontested").await;
    let signed = alice.wallet().to_keyfile();
    assert_eq!(
        bob.wallet().incoming()[0].pending.coin.prepared,
        *alice.wallet().pending_prepared().unwrap(),
        "Bob holds the one prepare proof Alice made"
    );

    nodes.block(1, &[sigil]).await;
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(bob.balance(), Value(3));
    assert!(
        alice.wallet().to_keyfile() == signed,
        "Bob asked Alice for nothing"
    );

    let posted = nodes.posted(&request);
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    assert_eq!(nodes.posted(&request), posted, "nothing handed over again");
}

/// A payment sent by courier whose sigil lands behind spam under Alice's
/// key: Bob cannot complete from the first proof, so the payment fails, its
/// proof and sigil deleted and only the coin's code kept. The old handoff
/// handed over again fails again and leaves one record. Alice's watcher, run
/// by her ratchet, disproves the spam, excludes over it, prepares the same
/// sigil again and posts the coin again with the newer proof; Bob's service
/// takes it as a fresh arrival and completes it, and the record goes.
#[tokio::test]
async fn a_payment_behind_spam_fails_and_is_prepared_again_and_redelivered_by_courier() {
    let (nodes, mut alice, mut bob, request, sigil) = paid("contested").await;
    let old = bob.wallet().incoming()[0].pending.clone();
    let code = CoinCode::new(&old.coin.coin);
    nodes.block(1, &[alice.wallet().spam(1, 1)]).await;
    nodes.block(2, &[sigil]).await;
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert!(receipts.received.is_empty());
    assert_eq!(
        (receipts.rejected, receipts.deferred),
        (1, 0),
        "the first proof does not complete it, and the payment fails"
    );
    assert_eq!(bob.incoming().count(), 0);
    assert_eq!(bob.wallet().failed_incoming(), [code]);
    assert_eq!(bob.balance(), Value(0));

    let kept = bob.wallet().to_keyfile().len();
    let receipts = bob
        .receive(Origin::Handoff(Handoff::Pending(Box::new(old))))
        .await
        .unwrap();
    assert_eq!(receipts.rejected, 1, "the old handoff fails again");
    assert_eq!(bob.incoming().count(), 0);
    assert_eq!(bob.wallet().failed_incoming(), [code]);
    assert_eq!(bob.wallet().to_keyfile().len(), kept);

    let posted = nodes.posted(&request);
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    assert_eq!(
        nodes.posted(&request),
        posted + 1,
        "posted again with the newer proof"
    );
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(bob.incoming().count(), 0);
    assert!(bob.wallet().failed_incoming().is_empty());
}

/// A sigil that never lands, with spam under its nullifier in its
/// admissible blocks: Bob's service drops the pending coin on its expiry
/// evidence once the tip reaches the last admissible block `A`
/// (`docs/shielded-csv-sigil-mac.md` §10 item 12), and not before.
#[tokio::test]
async fn an_unlanded_sigil_with_spam_under_its_nullifier_expires_for_the_payee() {
    let (nodes, alice, mut bob, _, _) = paid("unlanded").await;
    nodes.block(1, &[alice.wallet().spam(1, 1)]).await;
    nodes.fill(2, MAX_ANCHOR_AGE - 1).await;
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.rejected, receipts.deferred), (0, 1));
    assert_eq!(bob.incoming().count(), 1, "pending before the deadline");

    nodes
        .block(MAX_ANCHOR_AGE, &[alice.wallet().spam(2, 2)])
        .await;
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 1, "dropped on the expiry evidence");
    assert_eq!(bob.incoming().count(), 0);
}

/// A sigil that landed behind spam does not expire: past its last
/// admissible block its payment fails at Bob's service, and the coin is
/// credited once Alice's watcher has prepared the same sigil again and
/// posted the coin with the newer proof.
#[tokio::test]
async fn a_landed_sigil_behind_spam_fails_and_completes_after_a_re_prepare() {
    let (nodes, mut alice, mut bob, request, sigil) = paid("landed").await;
    nodes.block(1, &[alice.wallet().spam(1, 1)]).await;
    nodes.block(2, &[sigil]).await;
    nodes.fill(3, MAX_ANCHOR_AGE + 1).await;
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.rejected, receipts.received.len()), (1, 0));
    assert_eq!(bob.incoming().count(), 0);
    assert_eq!(bob.wallet().failed_incoming().len(), 1);

    let posted = nodes.posted(&request);
    let ratchet = alice.ratchet().await;
    assert!(
        matches!(ratchet, Ok(RatchetOutcome::Landed(_))),
        "{ratchet:?}"
    );
    assert_eq!(nodes.posted(&request), posted + 1);
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(bob.incoming().count(), 0);
}
