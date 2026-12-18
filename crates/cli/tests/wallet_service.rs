//! The wallet service end to end over HTTP: two wallets against a publisher,
//! a vRPC, an archive and a validator served on local ports, sharing one in-memory DA.
//! The scan loop is driven by hand so the test is deterministic.

use std::sync::Arc;
use std::time::Duration;

use secp256k1::SecretKey;
use tokio::sync::Mutex;

use glass_core::archive::Archive;
use glass_core::claim::coin::CoinHandoff;
use glass_core::claim::sigil::{Nullifier, PublisherKey};
use glass_core::ledger::{LedgerConfig, LedgerRef, StateRoot};
use glass_core::parameters::{
    CONSENSUS_VERSION, Consensus, ConsensusMismatch, InvalidWindowBounds, MAX_MONEY,
};
use glass_core::relations::{AccountProver, Mock};
use glass_core::resource::id::MailboxOpening;
use glass_core::resource::value::Value;
use glass_core::vrpc::{Vrpc, VrpcConfig};
use glass_core::wire;
use glass_node::courier::{CourierLimits, CourierStore};
use glass_node::da::memory::MemoryDa;
use glass_node::da::{NullifierDa, NullifierScanner};
use glass_node::publications::{PublicationIndex, PublishedBlock};
use glass_node::publisher::{Publisher, PublisherConfig};
use glass_node::testing::spawn_router;
use glass_node::validator::{Attestations, ValidatorLedger};
use glass_wallet::contacts::RequestState;
use glass_wallet::message::CourierMessage;
use glass_wallet::publisher::PublisherStatus;
use glass_wallet::request::{Chain, PaymentRequest};
use glass_wallet::service::{
    Binding, Delivered, Destination, Disclosure, Error, Event, Gift, GiftStatus, Handoff,
    LedgerStateAdvance, Listed, Origin, PartialPull, PaymentOutcome, RatchetOutcome, Receipts,
    Recipient, RequestPaid, Source,
};
use glass_wallet::storage::{MemoryStorage, Storage};
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{Direction, Network, Status, WalletError, WalletService};

/// The consensus window every node runs: the smallest window a
/// network may configure, the maximum anchor age `A`.
/// The Lightning payout service the test bridges name; nothing listens.
const LIGHTNING_URL: &str = "http://127.0.0.1:8160";
const B: u32 = glass_core::parameters::MAX_ANCHOR_AGE;
const MOCK: Mock = Mock {
    uniqueness_window: B,
};

/// The consensus every node and wallet runs.
const CONSENSUS: Consensus = Consensus::new(glass_core::parameters::MAX_ANCHOR_AGE, B);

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

/// The vRPC's ledger as it stands: where a filler sigil is anchored.
async fn vrpc_tip(nodes: &Nodes) -> LedgerRef {
    nodes.vrpc.lock().await.ledger().lock().unwrap().tip()
}

/// The archive's root at leaf count `n`: the root a sigil anchored at `n`
/// names.
async fn root_at(nodes: &Nodes, n: u64) -> StateRoot {
    StateRoot::of(
        &nodes
            .archive
            .lock()
            .await
            .ledger()
            .ledger_ref_at(n)
            .expect("a count of the archive"),
    )
}

impl Nodes {
    async fn start() -> Self {
        Self::with_consensus(CONSENSUS).await
    }

    async fn with_consensus(consensus: Consensus) -> Self {
        let Consensus {
            uniqueness_window,
            max_anchor_age,
            ..
        } = consensus;
        let da = MemoryDa::default();
        let validator = Arc::new(glass_core::testing::validator_key(5));
        let service_key = validator.service_key();
        let publisher = Arc::new(Mutex::new(Publisher::new(
            da.clone(),
            PublisherConfig {
                max_bundle_size: 4,
                max_queue: 10_000,
                uniqueness_window,
                max_anchor_age,
            },
            PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()),
        )));
        let vrpc = Arc::new(Mutex::new(Vrpc::new(VrpcConfig {
            uniqueness_window,
            max_anchor_age,
            retention: uniqueness_window,
        })));
        let archive = Arc::new(Mutex::new(Archive::with_config(LedgerConfig {
            consensus,
            ..LedgerConfig::unbounded_retention(uniqueness_window)
        })));
        let index = PublicationIndex::default();
        // The validator attests from the archive's ledger: the only key
        // holder, and the one node with every root. The archive signs the
        // roots of its own proofs in-process; the keyless vRPC relays the
        // validator's signatures.
        let validators_ledger = ValidatorLedger::Archive(archive.clone());
        let validator_url = spawn_router(glass_node::validator::router(
            validator.clone(),
            validators_ledger.clone(),
        ))
        .await;
        let network = Network {
            publisher: spawn_router(glass_node::publisher::server::router(publisher.clone())).await,
            vrpc: Some(
                spawn_router(glass_node::vrpc::router(
                    vrpc.clone(),
                    index.clone(),
                    Attestations::remote(
                        &validator_url,
                        service_key,
                        consensus,
                        "",
                        glass_core::parameters::NetworkId::unbound(),
                    ),
                ))
                .await,
            ),
            archive: Some(
                spawn_router(glass_node::archive::router(
                    archive.clone(),
                    index.clone(),
                    Attestations::local(validator, validators_ledger),
                ))
                .await,
            ),
            courier: None,
            backup: None,
            chain: Chain::Local,
            validator: Some(service_key),
            publisher_key: Some(
                PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap())
                    .public()
                    .0,
            ),
            validator_url: Some(validator_url),
            consensus,
            marker: String::new(),
            unbound_for_testing: true,
            explorer: Some("https://explorer.test/".into()),
            withdraw: None,
            names: None,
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
        let url = glass_node::testing::spawn_courier(store.clone()).await;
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
            let mut archive = self.archive.lock().await;
            archive
                .commit_block(block.height, [0u8; 32], payloads.clone())
                .unwrap();
            let indexed = PublishedBlock::scanned(
                block.height,
                [0u8; 32],
                payloads
                    .iter()
                    .map(|p| (fake_txid(block.height), p.as_slice())),
                archive.ledger(),
            );
            for indexed in indexed {
                self.index.record(indexed).unwrap();
            }
            self.scanned = block.height + 1;
        }
    }

    /// Serve the vRPC and the archive again, counting the requests for a
    /// ledger block's publications (`GET /publications/{root}`), where a
    /// wallet looks up the transaction that carried a sigil.
    async fn count_publication_lookups(&mut self) -> Arc<std::sync::atomic::AtomicUsize> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let count = Arc::new(AtomicUsize::new(0));
        let counted = |router: axum::Router| {
            let count = count.clone();
            router.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let count = count.clone();
                    async move {
                        if request.uri().path().starts_with("/publications/") {
                            count.fetch_add(1, Ordering::SeqCst);
                        }
                        next.run(request).await
                    }
                },
            ))
        };
        let validator = glass_core::testing::validator_key(5);
        let consensus = self.network.consensus;
        let validator_url = self.network.validator_url.clone().unwrap();
        self.network.vrpc = Some(
            spawn_router(counted(glass_node::vrpc::router(
                self.vrpc.clone(),
                self.index.clone(),
                Attestations::remote(
                    &validator_url,
                    validator.service_key(),
                    consensus,
                    "",
                    glass_core::parameters::NetworkId::unbound(),
                ),
            )))
            .await,
        );
        self.network.archive = Some(
            spawn_router(counted(glass_node::archive::router(
                self.archive.clone(),
                self.index.clone(),
                Attestations::local(validator, ValidatorLedger::Archive(self.archive.clone())),
            )))
            .await,
        );
        count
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

/// A receipt hook is told of a coin once its proof is verified, before
/// the wallet asks a service for the transaction that carried the sender's
/// sigil: a lookup that can take long, and whose wait the time the hook
/// records must not include.
#[tokio::test]
async fn the_receipt_hook_runs_before_the_transaction_lookup() {
    use std::sync::atomic::Ordering;
    let mut nodes = Nodes::start().await;
    let lookups = nodes.count_publication_lookups().await;
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = bob.new_request(None, None).await.unwrap();
    let sent = alice.create_outgoing_coin(&to, Value(3)).await.unwrap();
    alice.publish().await.unwrap();
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        RatchetOutcome::Landed(_)
    ));
    let proven = alice.coin_proof(sent.code).await.unwrap();

    let told = Arc::new(Mutex::new(Vec::new()));
    let (seen, at) = (told.clone(), lookups.clone());
    bob.before_receipt_saved(Box::new(move |coin| {
        seen.try_lock()
            .unwrap()
            .push((*coin, at.load(Ordering::SeqCst)));
        Ok(())
    }));
    let before = lookups.load(Ordering::SeqCst);
    let handoff: Handoff = proven.proof.to_string().parse().unwrap();
    bob.receive(Origin::Handoff(handoff)).await.unwrap();
    assert_eq!(bob.history()[0].txid, Some(fake_txid(0)), "looked up");
    assert!(lookups.load(Ordering::SeqCst) > before);
    let told = told.lock().await;
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].1, before, "told before the lookup");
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
    let to = bob.new_request(None, None).await.unwrap();
    // The same address asked for an amount, as a request issued there again
    // asks: its payments are the address's.
    let five = PaymentRequest {
        amount: Some(Value(5)),
        ..to.clone()
    };
    let status = |bob: &WalletService, request| {
        let status = bob.request_status(request);
        (
            status.received,
            status.payments,
            status.pending,
            status.state,
        )
    };
    assert_eq!(
        status(&bob, &five),
        (Value(0), vec![], Value(0), RequestPaid::Open)
    );
    // Nothing received is open, a request for zero included.
    let zero = PaymentRequest {
        amount: Some(Value(0)),
        ..to.clone()
    };
    assert_eq!(status(&bob, &zero).3, RequestPaid::Open);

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
    assert_eq!(ratcheted.confirmed[0].id, 0);
    assert_eq!(alice.history()[0].status, Status::Confirmed);
    assert!(matches!(alice.ratchet().await, Err(Error::NothingPending)));
    // The ratchet links the payment to the DA transaction carrying the
    // sigil (the first block on the memory DA is height 0).
    assert_eq!(alice.history()[0].txid, Some(fake_txid(0)));
    assert_eq!(ratcheted.confirmed[0].txid, Some(fake_txid(0)));
    assert_eq!(
        alice.explorer_url(&alice.history()[0]).unwrap(),
        format!("https://explorer.test/tx/{}", fake_txid(0))
    );

    // The sender proves the coin from the keyfile alone; the recipient
    // verifies it offline and moves onto the sender's anchor.
    let proven = alice.coin_proof(sent.code).await.unwrap();
    let handoff: Handoff = proven.proof.to_string().parse().unwrap();
    assert!(matches!(handoff, Handoff::Proof(_)));
    let receipts = bob.receive(Origin::Handoff(handoff)).await.unwrap();
    let received = &receipts.received[0];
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
    // Received, by a verified proof: part of five, and all an any-amount
    // request asks.
    assert_eq!(
        status(&bob, &five),
        (
            Value(3),
            vec![(0, Value(3))],
            Value(0),
            RequestPaid::PartlyPaid
        )
    );
    assert_eq!(status(&bob, &to).3, RequestPaid::Paid);

    // The same coin is refused a second time; a bare code never credits.
    let again: Handoff = proven.proof.to_string().parse().unwrap();
    assert!(matches!(
        bob.receive(Origin::Handoff(again)).await,
        Err(Error::Wallet(WalletError::Balance(_)))
    ));
    let code: Handoff = sent.code.to_string().parse().unwrap();
    assert!(matches!(code, Handoff::Code(_)));
    assert!(matches!(
        bob.receive(Origin::Handoff(code)).await,
        Err(Error::NeedsProof)
    ));
    assert_eq!(bob.balance(), Value(3));

    // A second payment, through `pay` with no wait, ranges over real
    // history. The receipt is held, so the coin is handed back at once,
    // pending the sigil: Bob keeps it and completes its proof himself once
    // the sigil lands, before Alice ratchets.
    let paid = alice
        .pay(
            vec![recipient(&to, Some(2), Some(Destination::FileDownload))],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert_eq!(paid.ids, vec![1]);
    assert!(paid.ratcheted.is_none());
    assert!(paid.published.checks.unwrap().tiles >= 1);
    assert_eq!(alice.balance(), Value(5));
    let [(1, Ok(Delivered::Download(pending)))] = &paid.deliveries[..] else {
        panic!("the pending coin is handed back");
    };
    assert_eq!(alice.history()[1].status, Status::Delivered);
    let text = pending.to_string();
    assert!(text.starts_with("glass-handoff-v1:"));
    assert!(text.parse::<CoinHandoff>().is_err());
    let (mut other, _) = nodes.wallet().await;
    assert!(matches!(
        other.receive(Origin::Direct(text.parse().unwrap())).await,
        Err(Error::BadHandoff)
    ));
    assert_eq!(other.incoming().count(), 0);
    let receipts = bob
        .receive(Origin::Direct(text.parse().unwrap()))
        .await
        .unwrap();
    assert!(receipts.received.is_empty());
    assert_eq!(receipts.pending, 1);
    assert_eq!(bob.incoming().count(), 1);
    assert_eq!(bob.balance(), Value(3));
    // Handed over pending its sigil: announced, not received.
    assert_eq!(
        status(&bob, &five),
        (
            Value(3),
            vec![(0, Value(3))],
            Value(2),
            RequestPaid::PartlyPaid
        )
    );

    // The sigil lands; Bob's next publication refresh completes the coin
    // without running Exclude over his own next nullifier.
    nodes.flush_and_scan().await;
    let anchor = bob.wallet().anchor();
    bob.refresh_publications().await.unwrap();
    assert_eq!(bob.wallet().anchor(), anchor);
    assert_eq!(bob.balance(), Value(5));
    assert_eq!(bob.incoming().count(), 0);
    assert_eq!(
        status(&bob, &five),
        (
            Value(5),
            vec![(0, Value(3)), (1, Value(2))],
            Value(0),
            RequestPaid::Paid
        )
    );
    assert!(alice.ratchet_pending());

    // Alice's own ratchet follows; the payment stays delivered, and the
    // whole proof she can hand over now is the coin Bob already holds.
    let RatchetOutcome::Landed(ratcheted) = alice.ratchet().await.unwrap() else {
        panic!("the payment landed");
    };
    assert_eq!(ratcheted.confirmed.len(), 1);
    assert_eq!(ratcheted.confirmed[0].id, 1);
    assert_eq!(alice.history()[1].status, Status::Delivered);
    let Delivered::Download(proof) = alice.deliver(1, Destination::FileDownload).await.unwrap()
    else {
        panic!("a download hands the proof back");
    };
    let completed = alice.coin_proof_for(1).await.unwrap().proof;
    let time = StateRoot::of(&completed.time().unwrap());
    assert_eq!(
        completed.coin.anchored(time),
        *bob.wallet().received_coins()[1].coin()
    );
    assert!(matches!(
        bob.receive(Origin::Direct(proof)).await,
        Err(Error::Wallet(WalletError::Balance(_)))
    ));

    // The first coin, finalised by the earlier ratchet, is handed over from
    // the keyfile alone, under a prepare proof of its own finalisation and
    // at its own time, not the later one's.
    let older = alice.coin_proof_for(0).await.unwrap();
    assert_eq!(older.proof.opening.path.index, 0);
    assert_eq!(
        older.proof.prepared.statement.pending().n,
        glass_core::parameters::SEND_SLOTS as u64
    );
    let time = older.proof.check(&MOCK).unwrap();
    assert_ne!(StateRoot::of(&time), ratcheted.anchored_at);
}

#[tokio::test]
async fn manual_payment_waits_for_the_platform_to_share_its_sealed_handoff() {
    let mut nodes = Nodes::start().await;
    let (mut sender, _) = nodes.wallet().await;
    let (mut recipient_wallet, _) = nodes.wallet().await;
    sender.mint(Value(10)).await.unwrap();
    let request = recipient_wallet.new_request(None, None).await.unwrap();

    let paid = sender
        .pay(
            vec![recipient(&request, Some(3), Some(Destination::Manual))],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let id = paid.ids[0];
    assert!(paid.deliveries.is_empty());
    assert!(!sender.history()[0].handoff_delivered);
    // No file is prepared from the pending coin: sharing is acknowledged by
    // payment, so a ratchet before the acknowledgement would record a
    // pending artifact as the completed proof's delivery.
    assert!(matches!(
        sender.detached_handoff_for(id),
        Err(Error::Wallet(WalletError::NotFinalised))
    ));
    nodes.flush_and_scan().await;
    assert!(matches!(
        sender.ratchet().await.unwrap(),
        RatchetOutcome::Landed(_)
    ));

    let sealed = sender.detached_handoff_for(id).unwrap();
    assert_eq!(sender.history()[0].status, Status::Confirmed);
    assert!(!sender.history()[0].handoff_delivered);
    assert_eq!(recipient_wallet.balance(), Value(0));
    sender.record_detached_share(id).await.unwrap();
    assert!(sender.history()[0].handoff_delivered && sender.history()[0].proof_delivered);

    let receipts = recipient_wallet
        .receive(Origin::Direct(sealed))
        .await
        .unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(recipient_wallet.balance(), Value(3));
}

/// `handoff` sealed to the address `to` opens, anonymously, as a courier
/// holds what is posted to it.
fn sealed(to: &MailboxOpening, handoff: CoinHandoff) -> Vec<u8> {
    sealed_message(to, &CourierMessage::Handoff { handoff })
}

fn sealed_message(to: &MailboxOpening, message: &CourierMessage) -> Vec<u8> {
    glass_wallet::message::seal_message(Chain::Local.hrp(), to, None, message).unwrap()
}

/// `from`'s contact card on its address `index`: a request for any amount,
/// marked as a card.
fn card_at(from: &WalletService, index: u32) -> PaymentRequest {
    PaymentRequest {
        card: true,
        ..from.request_at(index, None, None).unwrap()
    }
    .signed(&from.wallet().mailbox_key(index))
    .unwrap()
}

/// A plain introduction of `from`'s address `index`, carrying its card and no
/// request, sealed to the public card `to` and authenticated under the card's
/// key.
fn sealed_introduction(from: &WalletService, index: u32, to: &MailboxOpening) -> Vec<u8> {
    glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        to,
        Some(&from.wallet().mailbox_key(index)),
        &CourierMessage::Introduction {
            card: card_at(from, index),
            request: None,
            attribution: Vec::new(),
        },
    )
    .unwrap()
}

/// Introduce `alice` to contact `id`, still pending: a plain introduction
/// with her card for it, as one carrying a request would be.
async fn introduce(alice: &WalletService, id: u32) {
    let contact = alice.contact(id).unwrap();
    let public = &contact.card.0;
    glass_wallet::courier::CourierClient::with_transport(
        public.courier.as_ref().unwrap(),
        ReqwestTransport::shared(),
        Chain::Local.hrp(),
    )
    .unwrap()
    .post(
        &public.opening,
        &sealed_introduction(alice, contact.my_card(), &public.opening),
    )
    .await
    .unwrap();
}

/// The handoff a courier post (opening, then envelope) carries to `owner`'s
/// mailbox, which only its address's mailbox key opens.
fn posted_handoff(owner: &WalletService, body: &[u8]) -> Option<CoinHandoff> {
    let account = owner.wallet();
    let (opening, envelope) = body.split_first_chunk::<64>()?;
    let opening = MailboxOpening::from_bytes(opening).ok()?;
    let index = (0..account.addresses_issued()).find(|&i| account.opening_at(i) == opening)?;
    match glass_wallet::message::open_message(
        Chain::Local.hrp(),
        &opening,
        &account.mailbox_key(index),
        None,
        envelope,
    )? {
        CourierMessage::Handoff { handoff } => Some(handoff),
        _ => None,
    }
}

fn signed_request(
    payee: &WalletService,
    courier: Option<String>,
    amount: Option<Value>,
) -> PaymentRequest {
    payee
        .wallet()
        .signed_request(Chain::Local, 0, courier, amount, None)
        .unwrap()
}

/// A recipient of `request`.
fn recipient(
    request: &PaymentRequest,
    amount: Option<u64>,
    destination: Option<Destination>,
) -> Recipient {
    Recipient {
        to: request.clone(),
        amount: amount.map(Value),
        destination,
        tell_sender: false,
        intent: None,
        attach_card: None,
        expect: None,
        require_unpaid: false,
        listed: None,
        note: None,
    }
}

#[tokio::test]
async fn pay_runs_the_whole_sender_side_for_every_recipient() {
    let nodes = Arc::new(Mutex::new(Nodes::start().await));
    let (mut alice, _) = nodes.lock().await.wallet().await;
    let (mut bob, _) = nodes.lock().await.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&bob, None, None);
    let download = Some(Destination::FileDownload);

    // Checked whole before any coin is made.
    let refused = [
        (vec![recipient(&to, None, download.clone())], "no amount"),
        (vec![recipient(&to, Some(3), None)], "no destination"),
        (
            vec![
                recipient(&to, Some(6), download.clone()),
                recipient(&to, Some(6), download.clone()),
            ],
            "more than the balance",
        ),
    ];
    for (recipients, why) in refused {
        assert!(
            alice
                .pay(recipients, Duration::ZERO, |_| async {})
                .await
                .is_err(),
            "{why}"
        );
        assert!(alice.history().is_empty(), "{why}");
        assert_eq!(alice.balance(), Value(10), "{why}");
    }
    let couriered = signed_request(&bob, Some("https://courier.test".into()), None);
    assert!(matches!(
        alice
            .pay(
                vec![recipient(
                    &couriered,
                    Some(1),
                    Some(Destination::Courier("http://elsewhere.test".into()))
                )],
                Duration::ZERO,
                |_| async {},
            )
            .await,
        Err(Error::CourierMismatch { .. })
    ));

    // Two recipients, one sigil; each sleep lands the next block.
    let flush = nodes.clone();
    let paid = alice
        .pay(
            vec![
                recipient(&to, Some(3), download.clone()),
                recipient(&to, Some(1), download.clone()),
            ],
            Duration::from_secs(60),
            |_| {
                let nodes = flush.clone();
                async move { nodes.lock().await.flush_and_scan().await }
            },
        )
        .await
        .unwrap();
    assert_eq!(paid.ids, vec![0, 1]);
    assert_eq!(paid.ratcheted.as_ref().unwrap().confirmed.len(), 2);
    assert_eq!(alice.balance(), Value(6));
    // Handed back pending as soon as the receipt was held; the sigil has
    // landed by now, so Bob completes each coin's proof on receipt.
    for (id, delivered) in paid.deliveries {
        let Ok(Delivered::Download(handoff)) = delivered else {
            panic!("payment {id} was handed back");
        };
        let receipts = bob.receive(Origin::Direct(handoff)).await.unwrap();
        assert_eq!(receipts.received.len(), 1);
    }
    assert_eq!(bob.balance(), Value(4));
    assert_eq!(alice.history()[0].status, Status::Delivered);

    // A sigil that has not landed by the timeout leaves the payment
    // published; the next payment ratchets on it first.
    let paid = alice
        .pay(
            vec![recipient(&to, Some(2), download.clone())],
            Duration::from_secs(10),
            |_| async {},
        )
        .await
        .unwrap();
    assert!(paid.ratcheted.is_none());
    assert!(alice.ratchet_pending());
    // Handed back pending the sigil, with the receipt, before the timeout.
    assert!(matches!(
        paid.deliveries[..],
        [(2, Ok(Delivered::Download(_)))]
    ));
    assert_eq!(alice.history()[2].status, Status::Delivered);
    let flush = nodes.clone();
    let paid = alice
        .pay(
            vec![recipient(&to, Some(1), download)],
            Duration::from_secs(60),
            |_| {
                let nodes = flush.clone();
                async move { nodes.lock().await.flush_and_scan().await }
            },
        )
        .await
        .unwrap();
    assert_eq!(paid.ids, vec![3]);
    // Ratcheted on first; the earlier payment, handed over pending, stays
    // delivered: its payee completes the proof itself.
    assert_eq!(alice.history()[2].status, Status::Delivered);
    assert_eq!(alice.history()[3].status, Status::Delivered);
    assert_eq!(alice.balance(), Value(3));
}

#[tokio::test]
async fn ratchet_confirms_pending_payments_and_emits_events() {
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
    let to = signed_request(&bob, None, None);
    let sent = alice.create_outgoing_coin(&to, Value(4)).await.unwrap();
    let record = &alice.history()[0];
    assert_eq!(record.direction, Direction::Sent);
    assert_eq!(record.status, Status::Pending);
    assert_eq!(record.timestamp, Some(42));
    assert_eq!(record.coin_code(), sent.code);

    // Nothing published yet: nothing to ratchet on.
    assert!(matches!(alice.ratchet().await, Err(Error::NothingPending)));

    // Published but not landed: still pending, and the ratchet says so.
    alice.publish().await.unwrap();
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::NotLanded { .. })
    ));
    assert_eq!(alice.history()[0].status, Status::Published);
    assert!(matches!(
        alice.update_ledger_state().await,
        Err(Error::Wallet(WalletError::PublicationPending))
    ));

    nodes.flush_and_scan().await;
    let RatchetOutcome::Landed(ratcheted) = alice.ratchet().await.unwrap() else {
        panic!("the sigil landed");
    };
    assert_eq!(ratcheted.confirmed.len(), 1);
    assert_eq!(ratcheted.confirmed[0].status, Status::Confirmed);
    assert_eq!(alice.history()[0].status, Status::Confirmed);
    // The ratchet put the wallet on the root after the block, the tip.
    assert_eq!(
        alice.update_ledger_state().await.unwrap(),
        LedgerStateAdvance::Unchanged
    );

    // The proof is handed over by `deliver`, addressed by the record's
    // counterparty.
    assert_eq!(ratcheted.confirmed[0].counterparty, to.opening.address());
    let Delivered::Download(proof) = alice.deliver(0, Destination::FileDownload).await.unwrap()
    else {
        panic!("a download hands the proof back");
    };
    let receipts = bob.receive(Origin::Direct(proof)).await.unwrap();
    assert_eq!(receipts.received[0].amount, Value(4));
    assert_eq!(bob.history()[0].direction, Direction::Received);
    assert_eq!(bob.history()[0].status, Status::Confirmed);
    assert!(matches!(
        alice.coin_proof_for(7).await,
        Err(Error::NoSuchPayment(7))
    ));

    let events = events.lock().unwrap();
    assert!(matches!(events[0], Event::BalanceUpdate(Value(10))));
    assert!(matches!(events[1], Event::BalanceUpdate(Value(6))));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::PaymentConfirmed(t) if t.id == 0))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::PaymentDelivered(t) if t.id == 0))
    );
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
    let to = signed_request(&alice, None, None);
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
            publisher: deaf_publisher().await,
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
    // The publisher's receipt was checked against its pinned key and kept.
    assert!(alice.wallet().pending_receipt().is_some());
    assert_eq!(finalised.checks, None);
    assert_eq!(finalised.nullifier, before.next_nullifier());
    assert_eq!(alice.history()[0].status, Status::Published);

    // A receipt that does not verify under the pinned key is refused.
    let wrong = Network {
        publisher_key: Some(
            PublisherKey::new(SecretKey::from_slice(&[8u8; 32]).unwrap())
                .public()
                .0,
        ),
        ..nodes.network.clone()
    };
    assert!(matches!(
        reopen(wrong, pending.to_keyfile()).await.publish().await,
        Err(Error::InvalidProof(_))
    ));

    // Submitting it once more is accepted again, unchanged.
    let again = reopen(nodes.network.clone(), pending.to_keyfile())
        .await
        .publish()
        .await
        .unwrap();
    assert!(again.resubmitted && !again.already_published);
}

/// A failed save leaves a signed sigil in memory, but a retry must still
/// establish its durability before the publisher can receive it.
#[tokio::test]
async fn a_pending_sigil_is_saved_before_every_submission_attempt() {
    use glass_wallet::storage::StorageError;
    use glass_wallet::transport::BoxFuture;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Clone)]
    struct ControlledStorage {
        bytes: Arc<std::sync::Mutex<Option<Vec<u8>>>>,
        fail: Arc<AtomicBool>,
    }

    impl Storage for ControlledStorage {
        fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
            Box::pin(async move { Ok(self.bytes.lock().unwrap().clone()) })
        }

        fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
            Box::pin(async move {
                if self.fail.load(Ordering::SeqCst) {
                    return Err(std::io::Error::other("controlled save failure").into());
                }
                *self.bytes.lock().unwrap() = Some(bytes.to_vec());
                Ok(())
            })
        }

        fn describe(&self) -> String {
            "controlled test storage".into()
        }
    }

    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&alice, None, None);
    alice.create_outgoing_coin(&to, Value(3)).await.unwrap();
    let stored = ControlledStorage {
        bytes: Arc::new(std::sync::Mutex::new(Some(alice.wallet().to_keyfile()))),
        fail: Arc::new(AtomicBool::new(false)),
    };
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(stored.clone()),
    )
    .await
    .unwrap();
    stored.fail.store(true, Ordering::SeqCst);
    assert!(matches!(alice.publish().await, Err(Error::Storage(_))));
    let signed = *alice.wallet().pending_sigil().unwrap();
    assert_eq!(nodes.publisher.lock().await.pending(), 0);

    // The previous save failed, so this retry must not reach the publisher
    // while storage still cannot preserve the frozen signed state.
    assert!(matches!(alice.publish().await, Err(Error::Storage(_))));
    assert_eq!(nodes.publisher.lock().await.pending(), 0);
    assert_eq!(alice.wallet().pending_sigil(), Some(&signed));
    let from_disk =
        glass_wallet::Wallet::from_keyfile(&stored.load().await.unwrap().unwrap()).unwrap();
    assert!(!from_disk.ratchet_pending());

    // Once storage recovers, the same signed bytes are saved and submitted;
    // recovery resumes that exact pending state and can complete its ratchet.
    stored.fail.store(false, Ordering::SeqCst);
    let sent = alice.publish().await.unwrap();
    assert!(sent.resubmitted);
    assert_eq!(alice.wallet().pending_sigil(), Some(&signed));
    assert_eq!(nodes.publisher.lock().await.pending(), 1);
    drop(alice);
    let mut recovered = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(stored),
    )
    .await
    .unwrap();
    assert_eq!(recovered.wallet().pending_sigil(), Some(&signed));
    nodes.flush_and_scan().await;
    assert!(matches!(
        recovered.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    assert!(!recovered.ratchet_pending());
    assert_eq!(recovered.history()[0].status, Status::Confirmed);
}

/// A `409 in-ledger` completes `publish` only when the landing shows the
/// pending sigil first among the account's: a copy whose sigil landed while
/// the answer was lost is published. Another copy's sigil under the same
/// nullifier is admitted too, and lands behind; that copy learns it lost
/// only from the landing under a root the pinned validator attests, by an
/// entry ahead of its own whose tag verifies under its MAC key. It is told
/// so, by `ratchet` and by `publish` sending it again, and nothing is
/// confirmed or disproved.
#[tokio::test]
async fn an_in_ledger_answer_is_checked_against_the_sigil_that_landed() {
    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&alice, None, None);
    let unsigned = alice.wallet().clone();
    let reopen = async |network: Network, keyfile: Vec<u8>| {
        let storage = MemoryStorage::new();
        storage.save(&keyfile).await.unwrap();
        WalletService::open(network, ReqwestTransport::shared(), Box::new(storage))
            .await
            .unwrap()
    };
    // Another copy pays someone else and signs, but its sigil never reaches
    // the publisher.
    let mut other = reopen(
        Network {
            publisher: deaf_publisher().await,
            ..nodes.network.clone()
        },
        unsigned.to_keyfile(),
    )
    .await;
    other.create_outgoing_coin(&to, Value(2)).await.unwrap();
    assert!(matches!(other.publish().await, Err(Error::Publisher(_))));
    let other = other.wallet().clone();

    alice.create_outgoing_coin(&to, Value(1)).await.unwrap();
    alice.publish().await.unwrap();
    let published = alice.wallet().clone();
    nodes.flush_and_scan().await;

    let mut landed = reopen(nodes.network.clone(), published.to_keyfile()).await;
    let finalised = landed.publish().await.unwrap();
    assert!(finalised.resubmitted && finalised.already_published);
    assert_eq!(landed.history()[0].status, Status::Published);

    // The other copy's sigil is a second entry under the nullifier: the
    // publisher admits it, and it lands behind Alice's.
    let mut spent = reopen(nodes.network.clone(), other.to_keyfile()).await;
    spent.publish().await.unwrap();
    let signed = *spent.wallet().pending_sigil().unwrap();
    nodes.flush_and_scan().await;

    // The landing's root must be one the pinned validator attests: a vRPC's
    // word alone that another sigil landed first does not condemn this one.
    let mut doubted = reopen(
        Network {
            validator: Some(glass_core::testing::validator_key(6).service_key()),
            ..nodes.network.clone()
        },
        spent.wallet().to_keyfile(),
    )
    .await;
    let refused = doubted.ratchet().await;
    assert!(matches!(refused, Err(Error::UntrustedRoot)), "{refused:?}");
    assert_eq!(doubted.wallet().pending_sigil(), Some(&signed));

    // The same publication cannot confirm this copy's different payment
    // through ratchet. Its status, revision and signed state stay put.
    let before = spent.wallet().clone();
    assert!(matches!(
        spent.ratchet().await,
        Err(Error::Wallet(WalletError::NotOurPublication))
    ));
    assert_eq!(spent.wallet(), &before);
    assert!(spent.ratchet_pending());
    assert_eq!(spent.history()[0].status, Status::Published);
    // Sent again, its sigil is in the ledger, behind the other copy's.
    assert!(matches!(
        spent.publish().await,
        Err(Error::SpentByAnotherCopy)
    ));
    assert_eq!(spent.wallet().pending_sigil(), Some(&signed));
    let restored = glass_wallet::Wallet::from_keyfile(&spent.wallet().to_keyfile()).unwrap();
    assert_eq!(restored.history()[0].status, Status::Published);
    assert_eq!(restored.pending_sigil(), before.pending_sigil());
}

/// An L1 publication stays published after a retryable
/// consistency fetch, while the signed pending state remains available for
/// a manual republish and the next ratchet, including after the keyfile is reopened.
#[tokio::test]
async fn l1_payment_stays_published_after_failed_consistency_fetch_and_reopen() {
    use axum::response::IntoResponse;
    use glass_wallet::storage::FileStorage;
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&alice, None, None);
    alice.create_outgoing_coin(&to, Value(3)).await.unwrap();
    alice.publish().await.unwrap();
    let pending = *alice.wallet().pending_sigil().unwrap();
    let anchor = alice.wallet().anchor();

    let dir = std::env::temp_dir().join(format!("glass-l2-confirmed-retry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("wallet");
    let storage = FileStorage::open(path.clone()).unwrap();
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    drop(alice);
    nodes.flush_and_scan().await;

    let fail_consistency = Arc::new(AtomicBool::new(true));
    let fail_once = fail_consistency.clone();
    let vrpc = glass_node::vrpc::router(
        nodes.vrpc.clone(),
        nodes.index.clone(),
        Attestations::remote(
            nodes.network.validator_url.as_deref().unwrap(),
            nodes.network.validator.unwrap(),
            CONSENSUS,
            "",
            nodes.network.id(),
        ),
    )
    .layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let fail_once = fail_once.clone();
            async move {
                if request.uri().path().starts_with("/consistency-roots/")
                    && fail_once.swap(false, Ordering::SeqCst)
                {
                    return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                next.run(request).await
            }
        },
    ));
    let network = Network {
        vrpc: Some(spawn_router(vrpc).await),
        ..nodes.network.clone()
    };
    // An archive would supply the proof the vRPC fails to: this wallet has
    // none, so the fetch fails outright.
    let mut alice = WalletService::open(
        Network {
            archive: None,
            ..network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    assert!(matches!(alice.ratchet().await, Err(Error::Rpc(_))));
    assert!(!fail_consistency.load(Ordering::SeqCst));
    assert_eq!(alice.history()[0].status, Status::Published);
    assert_eq!(alice.wallet().pending_sigil(), Some(&pending));
    assert_eq!(alice.wallet().anchor(), anchor);
    drop(alice);

    let mut reopened = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(FileStorage::open(path.clone()).unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(reopened.history()[0].status, Status::Published);
    assert_eq!(reopened.wallet().pending_sigil(), Some(&pending));
    assert_eq!(reopened.wallet().anchor(), anchor);
    let published = reopened.publish().await.unwrap();
    assert!(published.already_published);
    assert!(published.resubmitted);
    assert_eq!(reopened.history()[0].status, Status::Published);
    assert_eq!(reopened.wallet().pending_sigil(), Some(&pending));
    assert_eq!(reopened.wallet().anchor(), anchor);
    drop(reopened);
    let mut reopened = WalletService::open(
        network,
        ReqwestTransport::shared(),
        Box::new(FileStorage::open(path).unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(reopened.history()[0].status, Status::Published);
    assert_eq!(reopened.wallet().pending_sigil(), Some(&pending));
    assert_eq!(reopened.wallet().anchor(), anchor);
    assert!(matches!(
        reopened.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    assert_eq!(reopened.history()[0].status, Status::Confirmed);
    assert!(!reopened.ratchet_pending());
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Under L1 sequencing too, a payment is L2-confirmed once the publication
/// proof for its sigil verifies under an attested root, whether or not the
/// ratchet then completes: here the ratcheted state cannot be saved, and the
/// reloaded wallet still shows the payment L2-confirmed, with its signed
/// pending sigil, until the next ratchet finishes. Before the sigil is in
/// the ledger there is no proof and the payment stays published.
#[tokio::test]
async fn l1_payment_is_l2_confirmed_once_its_publication_verifies() {
    use glass_wallet::Wallet;
    use glass_wallet::history::Confirmation;
    use std::sync::atomic::{AtomicBool, Ordering};

    // Refuses, while armed, to save a wallet with nothing pending: the
    // state after the ratchet. Everything before it is saved, except, once
    // per `fail_checkpoint`, the save that records the L2 confirmation.
    #[derive(Clone, Default)]
    struct RefuseRatcheted {
        inner: Arc<MemoryStorage>,
        armed: Arc<AtomicBool>,
        fail_checkpoint: Arc<AtomicBool>,
    }
    impl Storage for RefuseRatcheted {
        fn load(
            &self,
        ) -> glass_wallet::transport::BoxFuture<
            '_,
            Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
        > {
            self.inner.load()
        }
        fn save<'a>(
            &'a self,
            bytes: &'a [u8],
        ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
        {
            Box::pin(async move {
                let wallet = Wallet::from_keyfile(bytes).unwrap();
                let ratcheted = wallet.pending_sigil().is_none();
                let checkpoint = !ratcheted
                    && wallet
                        .history()
                        .iter()
                        .any(|t| t.confirmation == Confirmation::L2Confirmed);
                if (self.armed.load(Ordering::SeqCst) && ratcheted)
                    || (checkpoint && self.fail_checkpoint.swap(false, Ordering::SeqCst))
                {
                    return Err(std::io::Error::other("controlled save failure").into());
                }
                self.inner.save(bytes).await
            })
        }
        fn describe(&self) -> String {
            "controlled storage".into()
        }
    }

    let mut nodes = Nodes::start().await;
    assert_eq!(
        nodes.network.consensus.sequencing,
        glass_core::parameters::Sequencing::L1
    );
    let storage = RefuseRatcheted::default();
    let (mut alice, _) = WalletService::create(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&alice, None, None);
    alice.create_outgoing_coin(&to, Value(3)).await.unwrap();
    alice.publish().await.unwrap();
    let pending = *alice.wallet().pending_sigil().unwrap();

    // Published and receipted, but not in the ledger: no publication
    // proof, so not L2-confirmed.
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::NotLanded { .. })
    ));
    assert_eq!(alice.history()[0].confirmation, Confirmation::Published);
    assert_eq!(alice.history()[0].status, Status::Published);

    // The save that records the confirmation fails: the mark is taken
    // back, so the next ratchet records and saves it again instead of
    // taking it for saved.
    nodes.flush_and_scan().await;
    storage.fail_checkpoint.store(true, Ordering::SeqCst);
    assert!(matches!(alice.ratchet().await, Err(Error::Storage(_))));
    assert!(!storage.fail_checkpoint.load(Ordering::SeqCst));
    assert_eq!(alice.history()[0].confirmation, Confirmation::Published);
    assert_eq!(alice.wallet().pending_sigil(), Some(&pending));

    storage.armed.store(true, Ordering::SeqCst);
    assert!(matches!(alice.ratchet().await, Err(Error::Storage(_))));
    drop(alice);

    let mut reopened = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    assert_eq!(
        reopened.history()[0].confirmation,
        Confirmation::L2Confirmed
    );
    assert_eq!(reopened.history()[0].status, Status::L2Confirmed);
    assert_eq!(reopened.wallet().pending_sigil(), Some(&pending));
    assert!(reopened.ratchet_pending());

    storage.armed.store(false, Ordering::SeqCst);
    assert!(matches!(
        reopened.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    assert_eq!(reopened.history()[0].confirmation, Confirmation::Confirmed);
    assert_eq!(reopened.history()[0].status, Status::Confirmed);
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
    let to = signed_request(&alice, None, None);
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
            publisher: deaf_publisher().await,
            ..nodes.network.clone()
        },
        alice.wallet().to_keyfile(),
    )
    .await;
    assert!(matches!(alice.publish().await, Err(Error::Publisher(_))));
    let stale = *alice.wallet().pending_sigil().unwrap();

    // The ledger moves `A` blocks past the sigil's anchor.
    for i in 0..=glass_core::parameters::MAX_ANCHOR_AGE {
        let root = vrpc_tip(&nodes).await;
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

    // Sent again, the publisher refuses it as stale, and `publish` replaces
    // it. (`ratchet` would too, unasked, once it saw the anchor too old.)
    let mut alice = reopen(nodes.network.clone(), alice.wallet().to_keyfile()).await;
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

/// A wallet holding a sigil the publisher refuses as stale, its keyfile,
/// and the archive's tip: every node has `shared` blocks past the sigil's
/// anchor, and the publisher and the archive `ahead` more that the vRPC
/// does not. The vRPC retains more than the consensus window, as a node
/// may, so that how far behind it is decides what it can prove and not what
/// it has pruned.
async fn stale_sigil_past_a_lagging_vrpc(
    shared: u32,
    ahead: u32,
) -> (Nodes, Vec<u8>, glass_core::claim::sigil::Sigil, LedgerRef) {
    stale_sigil(shared, ahead, false).await
}

/// [`stale_sigil_past_a_lagging_vrpc`]; if `aged`, the account's anchor is
/// a block older than the sigil's, so that replacing the sigil needs a
/// lifetime range of its own from the account's anchor.
async fn stale_sigil(
    shared: u32,
    ahead: u32,
    aged: bool,
) -> (Nodes, Vec<u8>, glass_core::claim::sigil::Sigil, LedgerRef) {
    let mut nodes = Nodes::start().await;
    *nodes.vrpc.lock().await = Vrpc::new(VrpcConfig {
        uniqueness_window: B,
        max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
        retention: 4 * B,
    });
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    if aged {
        let root = vrpc_tip(&nodes).await;
        nodes
            .publisher
            .lock()
            .await
            .submit(glass_core::testing::sigil_anchored(19_000, root))
            .unwrap();
        nodes.flush_and_scan().await;
    }
    let to = signed_request(&alice, None, None);
    alice.create_outgoing_coin(&to, Value(1)).await.unwrap();
    let mut alice = open_saved_wallet(
        Network {
            publisher: deaf_publisher().await,
            ..nodes.network.clone()
        },
        &alice.wallet().to_keyfile(),
    )
    .await;
    assert!(matches!(alice.publish().await, Err(Error::Publisher(_))));
    let stale = *alice.wallet().pending_sigil().unwrap();

    for i in 0..shared {
        let root = vrpc_tip(&nodes).await;
        nodes
            .publisher
            .lock()
            .await
            .submit(glass_core::testing::sigil_anchored(
                20_000 + u128::from(i),
                root,
            ))
            .unwrap();
        nodes.flush_and_scan().await;
    }
    let mut tip = vrpc_tip(&nodes).await;
    for i in 0..ahead {
        let payload = glass_core::testing::bundle(&[glass_core::testing::sigil_anchored(
            21_000 + u128::from(i),
            tip,
        )]);
        let height = nodes.scanned + i;
        nodes
            .publisher
            .lock()
            .await
            .commit_block(height, [0; 32], [payload.clone()])
            .unwrap();
        let mut archive = nodes.archive.lock().await;
        archive.commit_block(height, [0; 32], [payload]).unwrap();
        tip = archive.ledger().tip();
    }
    (nodes, alice.wallet().to_keyfile(), stale, tip)
}

/// A sigil the publisher refuses as stale is proven dead and signed again
/// at the freshest root a service has, not the first that will do. A vRPC
/// behind the publisher may fall short of the `A` blocks that prove the
/// sigil dead; or reach them exactly and itself be more than `A` blocks
/// behind the publisher, which would refuse a sigil anchored at its root as
/// stale in turn. The archive, which is caught up, serves both.
#[tokio::test]
async fn a_stale_sigil_is_replaced_past_a_vrpc_behind_the_publisher() {
    let a = glass_core::parameters::MAX_ANCHOR_AGE;
    for (shared, ahead) in [(a - 1, 2), (a, a + 1)] {
        let (nodes, keyfile, stale, tip) = stale_sigil_past_a_lagging_vrpc(shared, ahead).await;
        let mut alice = open_saved_wallet(nodes.network.clone(), &keyfile).await;
        let finalised = alice.publish().await.unwrap();
        assert!(finalised.resigned);
        assert_eq!(finalised.checks.unwrap().via, Source::Archive);
        let resigned = *alice.wallet().pending_sigil().unwrap();
        assert_eq!(resigned.nullifier(), stale.nullifier());
        assert_eq!(resigned.anchor, tip.n);
        assert!(alice.wallet().pending_receipt().is_some());
    }
}

#[tokio::test]
async fn ratchet_detects_expiry_when_only_the_archive_is_current() {
    let a = glass_core::parameters::MAX_ANCHOR_AGE;
    let (nodes, keyfile, _, tip) = stale_sigil_past_a_lagging_vrpc(a - 1, 2).await;
    let mut wallet = open_saved_wallet(nodes.network.clone(), &keyfile).await;
    assert!(matches!(
        wallet.ratchet().await.unwrap(),
        RatchetOutcome::Replaced { .. }
    ));
    assert_eq!(wallet.wallet().pending_sigil().unwrap().anchor, tip.n);
}

/// The replacement for a stale sigil is anchored where the publisher will
/// take it. Here the vRPC and the publisher share a root that proves the
/// sigil dead and the archive is a block ahead of both: signed at the
/// archive's root the replacement would be refused until the publisher
/// reached it, so it is signed at the root the publisher reports, which the
/// vRPC's range ends at.
#[tokio::test]
async fn a_stale_sigil_is_replaced_at_a_root_the_publisher_has() {
    let a = glass_core::parameters::MAX_ANCHOR_AGE;
    let (nodes, keyfile, stale, shared) = stale_sigil_past_a_lagging_vrpc(a + 1, 0).await;
    let payload =
        glass_core::testing::bundle(&[glass_core::testing::sigil_anchored(22_000, shared)]);
    let ahead = {
        let mut archive = nodes.archive.lock().await;
        archive
            .commit_block(nodes.scanned, [0; 32], [payload])
            .unwrap();
        archive.ledger().tip()
    };
    assert_ne!(ahead, shared);
    let mut alice = open_saved_wallet(nodes.network.clone(), &keyfile).await;
    let finalised = alice.publish().await.unwrap();
    assert!(finalised.resigned);
    let resigned = *alice.wallet().pending_sigil().unwrap();
    assert_eq!(resigned.nullifier(), stale.nullifier());
    assert_eq!(resigned.anchor, shared.n);
    assert!(alice.wallet().pending_receipt().is_some());
}

/// A stale sigil, with both proof services a block ahead of the publisher
/// that refuses it: neither tip is a root the publisher has. The nodes, the
/// wallet's keyfile, the sigil and the publisher's root.
async fn stale_sigil_with_the_proof_services_ahead()
-> (Nodes, Vec<u8>, glass_core::claim::sigil::Sigil, LedgerRef) {
    let a = glass_core::parameters::MAX_ANCHOR_AGE;
    let (nodes, keyfile, stale, admitting) = stale_sigil_past_a_lagging_vrpc(a + 1, 0).await;
    let payload =
        glass_core::testing::bundle(&[glass_core::testing::sigil_anchored(24_000, admitting)]);
    nodes
        .vrpc
        .lock()
        .await
        .commit_block(nodes.scanned, [0; 32], [payload.clone()])
        .unwrap();
    nodes
        .archive
        .lock()
        .await
        .commit_block(nodes.scanned, [0; 32], [payload])
        .unwrap();
    (nodes, keyfile, stale, admitting)
}

/// The replacement is signed at the root chosen for the publisher, with
/// either proof service ahead of it. Here both are a block ahead: neither
/// tip is a root the publisher has, so the range ends at the root the
/// publisher reports, and the state is signed over that range and not one
/// asked for again, which would end at a service's newer tip. The range
/// comes with the validator's signature for that root, relayed, which is
/// enough: the second time the validator does not answer for it. And the
/// archive's range is enough: the third time the vRPC's do not decode.
#[tokio::test]
async fn a_stale_sigil_is_replaced_with_the_proof_services_ahead_of_the_publisher() {
    for fault in ["none", "validator", "vrpc"] {
        let (nodes, keyfile, stale, admitting) = stale_sigil_with_the_proof_services_ahead().await;
        let storage = MemoryStorage::new();
        storage.save(&keyfile).await.unwrap();
        let fault = Arc::new(PendingProofFault {
            inner: ReqwestTransport::new(),
            mode: if fault == "vrpc" {
                format!("garble-ranges:{}", nodes.network.vrpc.as_deref().unwrap())
            } else {
                format!(
                    "no-paths:/root/{}",
                    hex::encode(StateRoot::of(&admitting).digest())
                )
            },
            active: std::sync::atomic::AtomicBool::new(fault != "none"),
            seen: Default::default(),
        });
        let mut alice = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
            .await
            .unwrap();
        let finalised = alice.publish().await.unwrap();
        assert!(finalised.resigned);
        let resigned = *alice.wallet().pending_sigil().unwrap();
        assert_eq!(resigned.nullifier(), stale.nullifier());
        assert_eq!(resigned.anchor, admitting.n);
        assert!(alice.wallet().pending_receipt().is_some());
    }
}

/// Storage that keeps every keyfile saved to it, and reports one save, by
/// its place in that list, as failed once it is written.
#[derive(Clone, Default)]
struct EverySave(
    Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    Arc<std::sync::Mutex<Option<usize>>>,
);

impl Storage for EverySave {
    fn load(
        &self,
    ) -> glass_wallet::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
    > {
        Box::pin(async move { Ok(self.0.lock().unwrap().last().cloned()) })
    }

    fn save<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
    {
        Box::pin(async move {
            let mut saves = self.0.lock().unwrap();
            saves.push(bytes.to_vec());
            if *self.1.lock().unwrap() == Some(saves.len()) {
                return Err("written, and not made durable".into());
            }
            Ok(())
        })
    }

    fn describe(&self) -> String {
        "every save".into()
    }
}

/// A save can fail after the keyfile is written. The replacement saved
/// that way is the one the wallet goes on with: put back on the stale
/// sigil, a retry would overwrite the replacement in the keyfile and have
/// to prove the sigil dead again, which it cannot with the proof services
/// out. Holding the replacement, the retry only sends it.
#[tokio::test]
async fn a_replacement_written_by_a_failed_save_is_kept() {
    let (nodes, keyfile, _, admitting) = stale_sigil_with_the_proof_services_ahead().await;
    let storage = EverySave::default();
    storage.save(&keyfile).await.unwrap();
    // The stale sigil is saved before it is sent again; the next save is
    // its replacement's.
    *storage.1.lock().unwrap() = Some(3);
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: format!(
            "down:{}|{}",
            nodes.network.vrpc.as_deref().unwrap(),
            nodes.network.archive.as_deref().unwrap()
        ),
        active: std::sync::atomic::AtomicBool::new(false),
        seen: Default::default(),
    });
    let mut alice = WalletService::open(
        nodes.network.clone(),
        fault.clone(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    assert!(alice.publish().await.is_err());
    let replacement = *alice.wallet().pending_sigil().unwrap();
    assert_eq!(replacement.anchor, admitting.n);

    fault
        .active
        .store(true, std::sync::atomic::Ordering::SeqCst);
    alice.publish().await.unwrap();
    assert_eq!(alice.wallet().pending_sigil(), Some(&replacement));
    assert!(alice.wallet().pending_receipt().is_some());
}

/// The keyfile goes from the stale sigil to its replacement with no
/// unsigned state saved between: a wallet reopened from any save holds a
/// signed sigil, either the one being replaced or the one chosen for the
/// publisher, and never has to choose a root again from nothing.
#[tokio::test]
async fn a_stale_sigil_is_replaced_without_saving_the_state_unsigned() {
    let (nodes, keyfile, stale, admitting) = stale_sigil_with_the_proof_services_ahead().await;
    let storage = EverySave::default();
    storage.save(&keyfile).await.unwrap();
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    assert!(alice.publish().await.unwrap().resigned);
    let saves = storage.0.lock().unwrap().clone();
    assert!(saves.len() > 1);
    for save in saves {
        let reopened = open_saved_wallet(nodes.network.clone(), &save).await;
        let sigil = *reopened.wallet().pending_sigil().expect("a signed state");
        assert!(sigil == stale || sigil.anchor == admitting.n);
    }
}

/// A proof is reported as from the service that gave it. Here only the
/// archive has the range and only the vRPC the consistency proofs, so the
/// range is the archive's and the move onto its root the vRPC's.
#[tokio::test]
async fn a_replacement_reports_each_proof_from_its_own_service() {
    let a = glass_core::parameters::MAX_ANCHOR_AGE;
    let (nodes, keyfile, _, tip) = stale_sigil_past_a_lagging_vrpc(a + 1, 0).await;
    let storage = MemoryStorage::new();
    storage.save(&keyfile).await.unwrap();
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: format!(
            "no-ranges:{};no-consistency:{}",
            nodes.network.vrpc.as_deref().unwrap(),
            nodes.network.archive.as_deref().unwrap()
        ),
        active: std::sync::atomic::AtomicBool::new(true),
        seen: Default::default(),
    });
    let mut alice = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
        .await
        .unwrap();
    let finalised = alice.publish().await.unwrap();
    assert!(finalised.resigned);
    let checks = finalised.checks.unwrap();
    assert_eq!(checks.via, Source::Archive);
    assert_eq!(
        checks.ledger_state,
        LedgerStateAdvance::Advanced {
            to: StateRoot::of(&tip),
            via: Source::Vrpc
        }
    );
}

/// The publisher takes its last `A` roots, its tip among them: a root it
/// extends by `A` blocks has left them. Here the vRPC is exactly that far
/// behind and the archive a block ahead of the publisher, so neither tip
/// will do and the replacement is signed at the publisher's own root.
#[tokio::test]
async fn a_stale_sigil_is_not_replaced_at_a_root_one_block_too_old() {
    let a = glass_core::parameters::MAX_ANCHOR_AGE;
    let (nodes, keyfile, stale, admitting) = stale_sigil_past_a_lagging_vrpc(a, a).await;
    let payload =
        glass_core::testing::bundle(&[glass_core::testing::sigil_anchored(25_000, admitting)]);
    nodes
        .archive
        .lock()
        .await
        .commit_block(nodes.scanned + a, [0; 32], [payload])
        .unwrap();
    let mut alice = open_saved_wallet(nodes.network.clone(), &keyfile).await;
    let finalised = alice.publish().await.unwrap();
    assert!(finalised.resigned);
    let resigned = *alice.wallet().pending_sigil().unwrap();
    assert_eq!(resigned.nullifier(), stale.nullifier());
    assert_eq!(resigned.anchor, admitting.n);
    assert!(alice.wallet().pending_receipt().is_some());
}

/// A range is verified before it is weighed against another. The archive
/// is a block ahead of the vRPC and answers with a range for another
/// nullifier, longer than the vRPC's and proof of nothing asked: the
/// vRPC's, which verifies, is the one the sigil is replaced by.
#[tokio::test]
async fn a_stale_sigil_is_replaced_past_an_archive_range_that_does_not_verify() {
    let a = glass_core::parameters::MAX_ANCHOR_AGE;
    let (nodes, keyfile, stale, _) = stale_sigil_past_a_lagging_vrpc(a + 1, 1).await;
    let lagging = vrpc_tip(&nodes).await;
    let storage = MemoryStorage::new();
    storage.save(&keyfile).await.unwrap();
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: format!(
            "other-nullifier-ranges:{}|{}",
            nodes.network.archive.as_deref().unwrap(),
            hex::encode(stale.nullifier().0)
        ),
        active: std::sync::atomic::AtomicBool::new(true),
        seen: Default::default(),
    });
    let mut alice = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
        .await
        .unwrap();
    let finalised = alice.publish().await.unwrap();
    assert!(finalised.resigned);
    let resigned = *alice.wallet().pending_sigil().unwrap();
    assert_eq!(resigned.nullifier(), stale.nullifier());
    assert_eq!(resigned.anchor, lagging.n);
    assert!(alice.wallet().pending_receipt().is_some());
}

/// A range between two given roots is taken from the service that has a
/// good one. With the vRPC's range responses not decoding, the archive's
/// serve both the sender, whose stale sigil's anchor is its account's, and
/// the recipient, who opens a pending coin's anchor.
#[tokio::test]
async fn ranges_between_roots_are_served_past_a_malformed_vrpc_range() {
    let a = glass_core::parameters::MAX_ANCHOR_AGE;
    let (nodes, keyfile, stale, tip) = stale_sigil(a + 1, 0, true).await;
    let garbled = |nodes: &Nodes| {
        Arc::new(PendingProofFault {
            inner: ReqwestTransport::new(),
            mode: format!("garble-ranges:{}", nodes.network.vrpc.as_deref().unwrap()),
            active: std::sync::atomic::AtomicBool::new(true),
            seen: Default::default(),
        })
    };
    let storage = MemoryStorage::new();
    storage.save(&keyfile).await.unwrap();
    let mut alice = WalletService::open(nodes.network.clone(), garbled(&nodes), Box::new(storage))
        .await
        .unwrap();
    assert_eq!(alice.wallet().anchor(), root_at(&nodes, stale.anchor).await);
    let finalised = alice.publish().await.unwrap();
    assert!(finalised.resigned);
    let resigned = *alice.wallet().pending_sigil().unwrap();
    assert_eq!(resigned.anchor, tip.n);

    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    // Publish once so the payment is anchored at a non-genesis root.
    alice.publish().await.unwrap();
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        RatchetOutcome::Landed(_)
    ));
    let request = signed_request(&bob, None, None);
    alice
        .create_outgoing_coin(&request, Value(3))
        .await
        .unwrap();
    alice.publish().await.unwrap();
    let CoinHandoff::Pending(pending) = alice.handoff_for(0).await.unwrap() else {
        panic!("the payment is pending");
    };
    assert_ne!(pending.sigil.anchor, nodes.network.genesis().n);
    let storage = MemoryStorage::new();
    storage.save(&bob.wallet().to_keyfile()).await.unwrap();
    let mut bob = WalletService::open(nodes.network.clone(), garbled(&nodes), Box::new(storage))
        .await
        .unwrap();
    let receipts = bob
        .receive(Origin::Handoff(Handoff::Pending(pending)))
        .await
        .unwrap();
    assert_eq!(receipts.pending, 1);
}

/// A first publication takes the range of the service whose range proves
/// what was asked. The vRPC answers with a range for another nullifier,
/// under its attested tip and proof of nothing here: the archive's, which
/// verifies, is the one the state is signed over.
#[tokio::test]
async fn a_first_publication_is_signed_past_a_vrpc_range_for_another_nullifier() {
    let nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let request = signed_request(&bob, None, None);
    alice
        .create_outgoing_coin(&request, Value(3))
        .await
        .unwrap();
    let storage = MemoryStorage::new();
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: format!(
            "other-nullifier-ranges:{}|{}",
            nodes.network.vrpc.as_deref().unwrap(),
            hex::encode(alice.wallet().next_nullifier().0)
        ),
        active: std::sync::atomic::AtomicBool::new(true),
        seen: Default::default(),
    });
    let mut alice = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
        .await
        .unwrap();
    alice.publish().await.unwrap();
    assert!(alice.wallet().pending_sigil().is_some());
}

/// A consistency proof is verified before its service is the one chosen.
/// The vRPC answers with a proof that does not connect the roots asked
/// for: the archive's, which does, moves the wallet onto the new root.
#[tokio::test]
async fn the_ledger_state_advances_past_a_vrpc_consistency_proof_that_does_not_verify() {
    let mut nodes = Nodes::start().await;
    let (alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    let held = alice.wallet().ledger_state();
    // Another wallet's publication moves the ledger on.
    bob.mint(Value(10)).await.unwrap();
    bob.publish().await.unwrap();
    nodes.flush_and_scan().await;
    let storage = MemoryStorage::new();
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: format!(
            "wrong-consistency:{}",
            nodes.network.vrpc.as_deref().unwrap()
        ),
        active: std::sync::atomic::AtomicBool::new(true),
        seen: Default::default(),
    });
    let mut alice = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
        .await
        .unwrap();
    alice.update_ledger_state().await.unwrap();
    assert_ne!(alice.wallet().ledger_state(), held);
}

/// A pending coin's exclusion root is attested by the signature a proof
/// service relays with the root's opening, as any other root is. With the
/// validator's own route out, the coin is kept before its sigil lands, and
/// taken once it has.
#[tokio::test]
async fn a_pending_coin_is_taken_with_the_validator_route_out() {
    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    // Publish once so the payment is anchored at a non-genesis root.
    alice.publish().await.unwrap();
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        RatchetOutcome::Landed(_)
    ));
    let request = signed_request(&bob, None, None);
    alice
        .create_outgoing_coin(&request, Value(3))
        .await
        .unwrap();
    alice.publish().await.unwrap();
    let CoinHandoff::Pending(pending) = alice.handoff_for(0).await.unwrap() else {
        panic!("the payment is pending");
    };
    assert_ne!(pending.sigil.anchor, nodes.network.genesis().n);
    for landed in [false, true] {
        if landed {
            nodes.flush_and_scan().await;
        }
        let storage = MemoryStorage::new();
        storage.save(&bob.wallet().to_keyfile()).await.unwrap();
        let fault = Arc::new(PendingProofFault {
            inner: ReqwestTransport::new(),
            mode: "no-paths:/root/".into(),
            active: std::sync::atomic::AtomicBool::new(true),
            seen: Default::default(),
        });
        let mut bob = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
            .await
            .unwrap();
        let receipts = bob
            .receive(Origin::Handoff(Handoff::Pending(pending.clone())))
            .await
            .unwrap();
        assert_eq!(receipts.pending + receipts.received.len(), 1, "{landed}");
        if landed {
            bob.complete_incoming().await.unwrap();
            assert_eq!(bob.balance(), Value(3));
        }
    }
}

/// The genesis root is attested as any other exclusion root is. With the
/// validator's own route out, a coin whose sigil ends there is kept, before
/// its sigil lands, on the signature relayed with the root's opening; one
/// claiming another ordinal is refused.
#[tokio::test]
async fn a_pending_coin_at_genesis_is_kept_with_the_validator_route_out() {
    let nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let request = signed_request(&bob, None, None);
    alice
        .create_outgoing_coin(&request, Value(3))
        .await
        .unwrap();
    alice.publish().await.unwrap();
    let CoinHandoff::Pending(pending) = alice.handoff_for(0).await.unwrap() else {
        panic!("the payment is pending");
    };
    assert_eq!(pending.sigil.anchor, nodes.network.genesis().n);
    let storage = MemoryStorage::new();
    storage.save(&bob.wallet().to_keyfile()).await.unwrap();
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: "no-paths:/root/".into(),
        active: std::sync::atomic::AtomicBool::new(true),
        seen: Default::default(),
    });
    let mut bob = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
        .await
        .unwrap();
    let mut changed = pending.clone();
    changed.coin.prepared.proof = glass_core::relations::prepare::PrepareProof([1; 32]);
    assert!(matches!(
        bob.receive(Origin::Handoff(Handoff::Pending(changed)))
            .await,
        Err(Error::Wallet(WalletError::CoinProofRejected))
    ));
    assert_eq!(bob.incoming().count(), 0);
    let receipts = bob
        .receive(Origin::Handoff(Handoff::Pending(pending)))
        .await
        .unwrap();
    assert!(receipts.received.is_empty());
    assert_eq!(receipts.pending, 1);
    assert_eq!(bob.incoming().count(), 1);
}

/// A preparation already checked is attested the way it first was. With a
/// validator that does not have the exclusion root, the first of two coins
/// from one finalisation is kept on the signature relayed with the root's
/// opening, and so is the second, which shares that preparation; an
/// altered preparation is still refused.
#[tokio::test]
async fn pending_coins_from_one_finalisation_are_kept_past_a_validator_without_the_root() {
    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    // Publish once so the two payments are anchored at a non-genesis root.
    alice.publish().await.unwrap();
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        RatchetOutcome::Landed(_)
    ));
    let request = signed_request(&bob, None, None);
    alice
        .create_outgoing_coin(&request, Value(3))
        .await
        .unwrap();
    alice
        .create_outgoing_coin(&request, Value(2))
        .await
        .unwrap();
    alice.publish().await.unwrap();
    let CoinHandoff::Pending(first) = alice.handoff_for(0).await.unwrap() else {
        panic!("first payment is pending");
    };
    let CoinHandoff::Pending(second) = alice.handoff_for(1).await.unwrap() else {
        panic!("second payment is pending");
    };
    assert_eq!(first.coin.prepared, second.coin.prepared);
    assert_ne!(first.coin.coin.seed, second.coin.coin.seed);
    assert_ne!(first.sigil.anchor, nodes.network.genesis().n);
    let storage = MemoryStorage::new();
    storage.save(&bob.wallet().to_keyfile()).await.unwrap();
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: "unknown-paths:/root/".into(),
        active: std::sync::atomic::AtomicBool::new(true),
        seen: Default::default(),
    });
    let mut bob = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
        .await
        .unwrap();
    let receipts = bob
        .receive(Origin::Handoff(Handoff::Pending(first)))
        .await
        .unwrap();
    assert_eq!(receipts.pending, 1);
    let mut changed = second.clone();
    changed.coin.prepared.proof = glass_core::relations::prepare::PrepareProof([1; 32]);
    assert!(matches!(
        bob.receive(Origin::Handoff(Handoff::Pending(changed)))
            .await,
        Err(Error::Wallet(WalletError::CoinProofRejected))
    ));
    assert_eq!(bob.incoming().count(), 1);
    let receipts = bob
        .receive(Origin::Handoff(Handoff::Pending(second)))
        .await
        .unwrap();
    assert!(receipts.received.is_empty());
    assert_eq!(receipts.pending, 2);
    assert_eq!(bob.incoming().count(), 2);
}

/// A range in hand is not lost to a later service's bad answer: with the
/// vRPC's range proving the sigil dead, an archive whose range responses do
/// not decode leaves the sigil replaced by the vRPC's.
#[tokio::test]
async fn a_stale_sigil_is_replaced_past_a_malformed_archive_range() {
    let a = glass_core::parameters::MAX_ANCHOR_AGE;
    let (nodes, keyfile, stale, tip) = stale_sigil_past_a_lagging_vrpc(a + 1, 0).await;
    let storage = MemoryStorage::new();
    storage.save(&keyfile).await.unwrap();
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: format!(
            "garble-ranges:{}",
            nodes.network.archive.as_deref().unwrap()
        ),
        active: std::sync::atomic::AtomicBool::new(true),
        seen: Default::default(),
    });
    let mut alice = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
        .await
        .unwrap();
    let finalised = alice.publish().await.unwrap();
    assert!(finalised.resigned);
    let resigned = *alice.wallet().pending_sigil().unwrap();
    assert_eq!(resigned.nullifier(), stale.nullifier());
    assert_eq!(resigned.anchor, tip.n);
}

/// Replacing a stale sigil asks for each proof once, and changes the wallet
/// only when every answer is in. Here a consistency request made a second
/// time is never answered: a caller that stopped waiting on one would
/// leave the wallet without the sigil its keyfile still holds, had the
/// wallet dropped the sigil first.
#[tokio::test]
async fn replacing_a_stale_sigil_changes_the_wallet_after_every_request() {
    let a = glass_core::parameters::MAX_ANCHOR_AGE;
    let (nodes, keyfile, stale, tip) = stale_sigil_past_a_lagging_vrpc(a - 1, 2).await;
    let storage = MemoryStorage::new();
    storage.save(&keyfile).await.unwrap();
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: "stall-repeat:/consistency-roots/".into(),
        active: std::sync::atomic::AtomicBool::new(true),
        seen: Default::default(),
    });
    let mut alice = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
        .await
        .unwrap();
    let published = tokio::time::timeout(std::time::Duration::from_secs(20), alice.publish()).await;
    match published {
        Ok(finalised) => {
            assert!(finalised.unwrap().resigned);
            let resigned = *alice.wallet().pending_sigil().unwrap();
            assert_eq!(resigned.anchor, tip.n);
        }
        Err(_) => assert_eq!(alice.wallet().pending_sigil(), Some(&stale)),
    }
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

/// A payee is handed its coin pending the sigil as soon as the payer holds
/// the receipt, keeps it, and completes the proof itself once the sigil
/// lands: the payer need not ratchet, nor be online.
#[tokio::test]
async fn a_pending_coin_is_handed_over_and_completed_by_the_payee() {
    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let open = async || {
        WalletService::create(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap()
        .0
    };
    let mut alice = open().await;
    let mut bob = open().await;
    alice.mint(Value(10)).await.unwrap();
    let request = bob.new_request(None, None).await.unwrap();
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };

    // Accepted by the publisher: with the receipt held, `pay` hands Bob his
    // coin pending at once, however often it is asked for afterwards.
    let paid = alice
        .pay(
            vec![recipient(&request, Some(3), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(alice.holds_receipt());
    assert!(matches!(paid.deliveries[..], [(0, Ok(Delivered::Courier))]));
    assert_eq!(alice.history()[0].status, Status::Delivered);
    assert_eq!(courier.list(&request.mailbox(), 0).unwrap().len(), 1);
    alice.deliver_pending().await;
    assert_eq!(courier.list(&request.mailbox(), 0).unwrap().len(), 1);
    let CoinHandoff::Pending(pending) = alice.handoff_for(0).await.unwrap() else {
        panic!("pending until the ratchet");
    };

    // A pending coin whose receipt is not the pinned publisher's is refused,
    // and so is one whose coin is not in the sigil's state.
    let mut forged = pending.clone();
    forged.receipt = glass_core::claim::sigil::Receipt::L1(
        PublisherKey::new(SecretKey::from_slice(&[0x44; 32]).unwrap()).receipt(&pending.sigil),
    );
    courier
        .post(
            &request.mailbox(),
            &sealed(&request.opening, CoinHandoff::Pending(forged)),
            now(),
        )
        .unwrap();
    let mut inflated = pending.clone();
    inflated.coin.coin.amount = Value(99);
    courier
        .post(
            &request.mailbox(),
            &sealed(&request.opening, CoinHandoff::Pending(inflated)),
            now(),
        )
        .unwrap();

    // Bob's pull keeps the genuine coin: preconfirmed, not credited.
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert!(receipts.received.is_empty());
    assert_eq!(receipts.pending, 1);
    assert_eq!(receipts.rejected, 2);
    let incoming: Vec<_> = bob.incoming().collect();
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0].nullifier, pending.nullifier());
    assert_eq!(incoming[0].code.amount, 3);
    assert_eq!(bob.balance(), Value(0));
    // Pulled again, nothing changes: the entries are known.
    let again = bob.receive(Origin::Courier).await.unwrap();
    assert!(again.received.is_empty() && again.rejected == 0);
    assert_eq!(again.pending, 1);

    // Once the sigil lands Bob completes the proof himself — Alice has not
    // ratcheted — and the coin is credited.
    nodes.flush_and_scan().await;
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(receipts.received[0].amount, Value(3));
    assert_eq!(receipts.pending, 0);
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(bob.incoming().count(), 0);
    assert!(alice.ratchet_pending());

    // Alice's own ratchet follows later; the payment stays delivered, and
    // the proof she can make now is the coin Bob holds.
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    assert_eq!(alice.history()[0].status, Status::Delivered);
    let proven = alice.coin_proof_for(0).await.unwrap().proof;
    let time = StateRoot::of(&proven.time().unwrap());
    assert_eq!(
        proven.coin.anchored(time),
        *bob.wallet().received_coins()[0].coin()
    );
    assert!(matches!(
        bob.receive(Origin::Handoff(Handoff::Proof(Box::new(proven))))
            .await,
        Err(Error::Wallet(WalletError::Balance(_)))
    ));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A note from the payer travels sealed with its coin in every handoff of
/// it, pending and completed, and is kept with the coin on both sides; a
/// coin that is not taken leaves no note behind.
#[tokio::test]
async fn a_note_goes_with_its_coin_in_every_handoff() {
    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let open = async || {
        WalletService::create(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap()
        .0
    };
    let mut alice = open().await;
    let mut bob = open().await;
    alice.mint(Value(10)).await.unwrap();
    let request = bob.new_request(None, None).await.unwrap();
    let noted = |note: Vec<u8>| Recipient {
        note: Some(note),
        ..recipient(&request, Some(3), None)
    };

    // Too long, with the sender told, or handed over as a file, which
    // carries no note: refused, nothing paid.
    for (recipient, tell) in [
        (
            noted(vec![0; glass_wallet::message::MAX_NOTE_BYTES + 1]),
            false,
        ),
        (noted(b"x".to_vec()), true),
        (
            Recipient {
                destination: Some(Destination::FileDownload),
                ..noted(b"x".to_vec())
            },
            false,
        ),
    ] {
        let refused = alice
            .pay(
                vec![Recipient {
                    tell_sender: tell,
                    ..recipient
                }],
                Duration::ZERO,
                |_| async {},
            )
            .await
            .unwrap_err();
        assert!(matches!(refused, Error::InvalidNote), "{refused}");
    }
    assert_eq!(alice.balance(), Value(10));

    alice
        .pay(
            vec![noted(b"for bob".to_vec())],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let coin = alice.history()[0].coin;
    assert_eq!(alice.wallet().note(&coin), Some(&b"for bob"[..]));
    // Nor is the noted coin handed over as a file afterwards.
    assert!(matches!(
        alice.deliver(0, Destination::FileDownload).await,
        Err(Error::InvalidNote)
    ));
    let CoinHandoff::Pending(pending) = alice.handoff_for(0).await.unwrap() else {
        panic!("pending until the ratchet");
    };

    // A noted handoff whose coin is refused leaves no note.
    let mut forged = pending.clone();
    forged.coin.coin.seed = [9; 32];
    courier
        .post(
            &request.mailbox(),
            &sealed_message(
                &request.opening,
                &CourierMessage::NotedHandoff {
                    handoff: CoinHandoff::Pending(forged),
                    note: b"forged".to_vec(),
                },
            ),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (1, 1));
    assert_eq!(bob.wallet().note(&coin), Some(&b"for bob"[..]));
    assert_eq!(bob.wallet().note(&[9; 32]), None);

    // Landed and handed over again as its proof: the note goes with it, and
    // the credited coin keeps it.
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    for (_, delivered) in alice.deliver_completed().await {
        delivered.unwrap();
    }
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(bob.wallet().note(&coin), Some(&b"for bob"[..]));
    std::fs::remove_dir_all(dir).unwrap();
}

/// Two wallets on a courier, the first with 10 to pay.
async fn noted_pair(
    nodes: &Nodes,
) -> (
    WalletService,
    WalletService,
    Network,
    Arc<CourierStore>,
    std::path::PathBuf,
) {
    let (url, courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let open = async || {
        WalletService::create(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap()
        .0
    };
    let mut alice = open().await;
    let bob = open().await;
    alice.mint(Value(10)).await.unwrap();
    (alice, bob, network, courier, dir)
}

/// A noted payment of 3 to `request`.
fn noted_to(request: &PaymentRequest, note: &[u8]) -> Recipient {
    Recipient {
        note: Some(note.to_vec()),
        ..recipient(request, Some(3), None)
    }
}

/// A coin paid with a note to a request that carries its payee's identity
/// pays the address the note derives, not the request's; its handoff goes
/// to the request's mailbox, which takes it, pending and then landed, also
/// across a reopen of the payee's keyfile in between; both sides keep the
/// note, and the payment counts as the request's for the payer but not
/// toward the standing request's status for the payee.
#[tokio::test]
async fn a_noted_coin_to_an_opted_in_request_pays_the_address_its_note_derives() {
    let mut nodes = Nodes::start().await;
    let (mut alice, mut bob, network, _courier, dir) = noted_pair(&nodes).await;
    let request = bob.new_noted_request(None, None).await.unwrap();
    let index = bob.wallet().addresses_issued() - 1;
    assert_eq!(request.identity, Some(bob.wallet().identity()));
    assert!(bob.wallet().accepts_noted_at(index));
    let note = b"for the service at bob".to_vec();
    let derived = glass_core::resource::id::Address::of_note(&bob.wallet().identity(), &note);
    assert_ne!(derived, request.opening.address());

    alice
        .pay(vec![noted_to(&request, &note)], Duration::ZERO, |_| async {
        })
        .await
        .unwrap();
    let coin = alice.history()[0].coin;
    assert_eq!(alice.history()[0].counterparty, derived);
    assert!(alice.has_paid(&request.opening));
    assert_eq!(alice.wallet().note(&coin), Some(note.as_slice()));

    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (1, 0));
    assert_eq!(
        bob.wallet().incoming()[0].noted(),
        Some((index, note.as_slice()))
    );
    assert_eq!(bob.wallet().note(&coin), Some(note.as_slice()));
    assert_eq!(bob.request_status(&request).pending, Value(0));

    // Reopened from its keyfile before the sigil lands.
    let keyfile = bob.wallet().to_keyfile();
    drop(bob);
    let storage = MemoryStorage::new();
    storage.save(&keyfile).await.unwrap();
    let mut bob = WalletService::open(network, ReqwestTransport::shared(), Box::new(storage))
        .await
        .unwrap();
    assert_eq!(bob.wallet().incoming().len(), 1);

    // Landed: credited from the kept handoff, under its note.
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.balance(), Value(3));
    assert!(bob.wallet().incoming().is_empty());
    let received = bob.history().last().unwrap().clone();
    assert_eq!(
        (received.direction, received.counterparty),
        (Direction::Received, derived)
    );
    assert_eq!(bob.wallet().note(&coin), Some(note.as_slice()));
    let status = bob.request_status(&request);
    assert_eq!(
        (status.received, status.pending, status.state),
        (Value(0), Value(0), RequestPaid::Open)
    );
    // The proof the payer hands over after is a copy.
    for (_, delivered) in alice.deliver_completed().await {
        delivered.unwrap();
    }
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.rejected, receipts.deferred), (0, 0));
    assert_eq!(bob.balance(), Value(3));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A request without the identity is paid at its own address, note or not.
#[tokio::test]
async fn a_noted_coin_to_a_request_without_the_identity_pays_its_address() {
    let nodes = Nodes::start().await;
    let (mut alice, mut bob, _network, _courier, dir) = noted_pair(&nodes).await;
    let request = bob.new_request(None, None).await.unwrap();
    assert_eq!(request.identity, None);
    alice
        .pay(vec![noted_to(&request, b"n")], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert_eq!(alice.history()[0].counterparty, request.opening.address());
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.wallet().incoming()[0].noted(), None);
    assert_eq!(bob.request_status(&request).pending, Value(3));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A note-derived coin is taken only under the exact note that opens it,
/// and only at a mailbox that takes such coins: with one byte of its note
/// changed it is refused, as it is at another mailbox of the same wallet
/// that does not take them, and at another that does it is taken.
#[tokio::test]
async fn a_note_derived_coin_is_taken_only_under_its_note_at_an_opted_in_mailbox() {
    let nodes = Nodes::start().await;
    let (mut alice, mut bob, _network, courier, dir) = noted_pair(&nodes).await;
    let plain = bob.new_request(None, None).await.unwrap();
    let request = bob.new_noted_request(None, None).await.unwrap();
    let other = bob.new_noted_request(None, None).await.unwrap();
    let note = b"exactly these bytes".to_vec();
    // Made and published, but handed over by hand below.
    alice
        .pay_deferred(vec![noted_to(&request, &note)])
        .await
        .unwrap();
    let CoinHandoff::Pending(pending) = alice.handoff_for(0).await.unwrap() else {
        panic!("pending until the ratchet");
    };
    let post = |to: &PaymentRequest, note: &[u8]| {
        courier
            .post(
                &to.mailbox(),
                &sealed_message(
                    &to.opening,
                    &CourierMessage::NotedHandoff {
                        handoff: CoinHandoff::Pending(pending.clone()),
                        note: note.to_vec(),
                    },
                ),
                unix_now(),
            )
            .unwrap();
    };
    let mut changed = note.clone();
    *changed.last_mut().unwrap() ^= 1;
    post(&request, &changed);
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (0, 1));
    // At a mailbox that does not take them it is left on the courier, as
    // one whose opt-in the wallet may have lost: not taken, not deleted.
    post(&plain, &note);
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (0, 0));
    assert_eq!(courier.list(&plain.mailbox(), unix_now()).unwrap().len(), 1);
    assert_eq!(bob.wallet().note(&pending.coin.coin.seed), None);
    post(&other, &note);
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (1, 0));
    assert_eq!(
        bob.wallet().incoming()[0].noted(),
        Some((bob.wallet().addresses_issued() - 1, note.as_slice()))
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A wallet restored from a backup written before it issued a noted request
/// holds that request's mailbox in its lookahead without the opt-in: the
/// noted payment that comes there is left on the courier, not refused and
/// deleted, and is taken once the address is opted in again.
#[tokio::test]
async fn a_noted_payment_to_an_opt_in_the_restored_wallet_lost_is_left_for_it() {
    let nodes = Nodes::start().await;
    let (mut alice, mut bob, network, courier, dir) = backed_up_pair(&nodes).await;
    bob.back_up().await.unwrap();
    // Issued, and saved, after the backup was written; the device is then
    // lost before the next upload.
    let request = bob.new_noted_request(None, None).await.unwrap();
    let index = bob.wallet().addresses_issued() - 1;
    let words = bob.wallet().mnemonic().unwrap().to_string();
    drop(bob);
    let restore = WalletService::restore(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
    );
    let mut restored = restore.await.unwrap();
    assert!(index < restored.wallet().addresses_issued());
    assert!(!restored.wallet().accepts_noted_at(index));

    let note = b"to the lost opt-in".to_vec();
    alice
        .pay(vec![noted_to(&request, &note)], Duration::ZERO, |_| async {
        })
        .await
        .unwrap();
    let receipts = restored.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (0, 0));
    assert_eq!(
        courier.list(&request.mailbox(), unix_now()).unwrap().len(),
        1
    );

    // Opted in again, the next session takes it under its note.
    restored.accept_noted_at(index).await.unwrap();
    let keyfile = restored.wallet().to_keyfile();
    drop(restored);
    let storage = MemoryStorage::new();
    storage.save(&keyfile).await.unwrap();
    let mut reopened = WalletService::open(network, ReqwestTransport::shared(), Box::new(storage))
        .await
        .unwrap();
    let receipts = reopened.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (1, 0));
    assert_eq!(
        reopened.wallet().incoming()[0].noted(),
        Some((index, note.as_slice()))
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A coin to one issued address of a wallet, posted with a note to another
/// of its mailboxes that takes note-derived coins, is refused there,
/// pending and proven: an issued address's coin is taken at its own
/// mailbox only, so its request's status is not moved through another.
/// Posted to its own mailbox it is taken as ever.
#[tokio::test]
async fn a_coin_to_an_issued_address_is_refused_at_another_opted_in_mailbox() {
    let mut nodes = Nodes::start().await;
    let (mut alice, mut bob, _network, courier, dir) = noted_pair(&nodes).await;
    let plain = bob.new_request(None, None).await.unwrap();
    let standing = bob.new_noted_request(None, None).await.unwrap();
    let note = b"a note".to_vec();
    alice
        .pay_deferred(vec![noted_to(&plain, &note)])
        .await
        .unwrap();
    assert_eq!(alice.history()[0].counterparty, plain.opening.address());
    let CoinHandoff::Pending(pending) = alice.handoff_for(0).await.unwrap() else {
        panic!("pending until the ratchet");
    };
    let post = |to: &PaymentRequest, handoff: CoinHandoff| {
        courier
            .post(
                &to.mailbox(),
                &sealed_message(
                    &to.opening,
                    &CourierMessage::NotedHandoff {
                        handoff,
                        note: note.clone(),
                    },
                ),
                unix_now(),
            )
            .unwrap();
    };
    let refused = |receipts: glass_wallet::service::Receipts| {
        assert_eq!(
            (receipts.received.len(), receipts.pending, receipts.rejected),
            (0, 0, 1)
        );
    };
    post(&standing, CoinHandoff::Pending(pending.clone()));
    refused(bob.receive(Origin::Courier).await.unwrap());
    assert!(bob.wallet().incoming().is_empty());
    assert_eq!(bob.wallet().note(&pending.coin.coin.seed), None);
    assert_eq!(bob.request_status(&plain).pending, Value(0));
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let CoinHandoff::Coin(proof) = alice.handoff_for(0).await.unwrap() else {
        panic!("proven once ratcheted on");
    };
    post(&standing, CoinHandoff::Coin(proof.clone()));
    refused(bob.receive(Origin::Courier).await.unwrap());
    assert_eq!(bob.balance(), Value(0));
    assert_eq!(bob.request_status(&plain).received, Value(0));
    // At its own mailbox it is taken.
    post(&plain, CoinHandoff::Coin(proof));
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(bob.request_status(&plain).received, Value(3));
    std::fs::remove_dir_all(dir).unwrap();
}

/// Post `message` to `to`'s mailbox on `courier`.
fn post_to(courier: &CourierStore, to: &PaymentRequest, message: &CourierMessage) {
    courier
        .post(
            &to.mailbox(),
            &sealed_message(&to.opening, message),
            unix_now(),
        )
        .unwrap();
}

/// A noted handoff of `handoff` with `note`.
fn noted_handoff(handoff: CoinHandoff, note: &[u8]) -> CourierMessage {
    CourierMessage::NotedHandoff {
        handoff,
        note: note.to_vec(),
    }
}

/// A final proof of a note-derived coin that comes to its opted-in mailbox
/// with no note, and no pending handoff of it kept, is refused and deleted:
/// its payer sends the note with every handoff of the coin, so nothing is
/// lost. The noted handoff of the proof credits the coin once, whether it
/// comes after the bare proof (`noted_first` false) or before it.
async fn a_bare_proof_and_its_noted_handoff(noted_first: bool) {
    let mut nodes = Nodes::start().await;
    let (mut alice, mut bob, _network, courier, dir) = noted_pair(&nodes).await;
    let request = bob.new_noted_request(None, None).await.unwrap();
    let note = b"the note".to_vec();
    alice
        .pay_deferred(vec![noted_to(&request, &note)])
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let CoinHandoff::Coin(proof) = alice.handoff_for(0).await.unwrap() else {
        panic!("proven once ratcheted on");
    };
    let mailbox = request.mailbox();
    let bare = CourierMessage::Handoff {
        handoff: CoinHandoff::Coin(proof.clone()),
    };
    let noted = noted_handoff(CoinHandoff::Coin(proof), &note);
    if noted_first {
        post_to(&courier, &request, &noted);
        let receipts = bob.receive(Origin::Courier).await.unwrap();
        assert_eq!(receipts.received.len(), 1);
        post_to(&courier, &request, &bare);
        // A copy now, and deleted.
        let receipts = bob.receive(Origin::Courier).await.unwrap();
        assert_eq!(
            (
                receipts.received.len(),
                receipts.rejected,
                receipts.deferred
            ),
            (0, 0, 0)
        );
    } else {
        post_to(&courier, &request, &bare);
        let receipts = bob.receive(Origin::Courier).await.unwrap();
        assert_eq!(
            (
                receipts.received.len(),
                receipts.rejected,
                receipts.deferred
            ),
            (0, 1, 0)
        );
        assert_eq!(bob.balance(), Value(0));
        assert!(courier.list(&mailbox, unix_now()).unwrap().is_empty());
        post_to(&courier, &request, &noted);
        let receipts = bob.receive(Origin::Courier).await.unwrap();
        assert_eq!(receipts.received.len(), 1);
    }
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(
        bob.wallet().note(&alice.history()[0].coin),
        Some(note.as_slice())
    );
    assert!(courier.list(&mailbox, unix_now()).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_bare_proof_of_a_note_derived_coin_is_refused_and_its_noted_handoff_credits_it() {
    a_bare_proof_and_its_noted_handoff(false).await;
}

#[tokio::test]
async fn a_bare_proof_after_the_noted_handoff_of_its_coin_is_a_copy() {
    a_bare_proof_and_its_noted_handoff(true).await;
}

/// A completed proof of a note-derived coin whose pending noted handoff
/// that mailbox already took inherits its note: bare, it is credited.
#[tokio::test]
async fn a_bare_proof_of_a_coin_whose_noted_handoff_was_kept_is_credited() {
    let mut nodes = Nodes::start().await;
    let (mut alice, mut bob, _network, courier, dir) = noted_pair(&nodes).await;
    let request = bob.new_noted_request(None, None).await.unwrap();
    let note = b"kept with the candidate".to_vec();
    alice
        .pay_deferred(vec![noted_to(&request, &note)])
        .await
        .unwrap();
    let pending = alice.handoff_for(0).await.unwrap();
    assert!(matches!(pending, CoinHandoff::Pending(_)));
    post_to(&courier, &request, &noted_handoff(pending, &note));
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (1, 0));
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let proof = alice.handoff_for(0).await.unwrap();
    assert!(matches!(proof, CoinHandoff::Coin(_)));
    // A pull takes the mailboxes' entries before it completes the kept
    // candidates: the bare proof is credited by the kept note, not refused.
    post_to(
        &courier,
        &request,
        &CourierMessage::Handoff { handoff: proof },
    );
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.rejected, receipts.deferred), (0, 0));
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(
        bob.wallet().note(&alice.history()[0].coin),
        Some(note.as_slice())
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// At a mailbox that takes note-derived coins, every coin that is not that
/// mailbox's is refused and its entry deleted alike: one to another issued
/// address of the wallet, one to an address unknown here (with a note or
/// bare), and a note-derived one whose note does not open it. A courier
/// cannot tell from what is kept which recipients are the wallet's.
#[tokio::test]
async fn every_coin_not_an_opted_in_mailboxs_is_refused_and_deleted_alike() {
    let mut nodes = Nodes::start().await;
    let (mut alice, mut bob, network, courier, dir) = noted_pair(&nodes).await;
    let mut carol = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap()
    .0;
    let plain = bob.new_request(None, None).await.unwrap();
    let standing = bob.new_noted_request(None, None).await.unwrap();
    let elsewhere = carol.new_request(None, None).await.unwrap();
    let note = b"a note".to_vec();
    alice
        .pay_deferred(vec![
            noted_to(&plain, &note),
            noted_to(&elsewhere, &note),
            noted_to(&standing, &note),
        ])
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let mut proofs = Vec::new();
    for id in 0..3 {
        let proof = alice.handoff_for(id).await.unwrap();
        assert!(matches!(proof, CoinHandoff::Coin(_)));
        proofs.push(proof);
    }
    let mut changed = note.clone();
    changed[0] ^= 1;
    let cases = [
        (
            "another issued address",
            noted_handoff(proofs[0].clone(), &note),
        ),
        (
            "an unknown address, bare",
            CourierMessage::Handoff {
                handoff: proofs[1].clone(),
            },
        ),
        (
            "an unknown address, with a note",
            noted_handoff(proofs[1].clone(), &note),
        ),
        (
            "a note that does not open it",
            noted_handoff(proofs[2].clone(), &changed),
        ),
    ];
    let mailbox = standing.mailbox();
    for (case, message) in cases {
        post_to(&courier, &standing, &message);
        let receipts = bob.receive(Origin::Courier).await.unwrap();
        assert_eq!(
            (
                receipts.received.len(),
                receipts.pending,
                receipts.rejected,
                receipts.deferred
            ),
            (0, 0, 1, 0),
            "{case}"
        );
        assert!(
            courier.list(&mailbox, unix_now()).unwrap().is_empty(),
            "{case}: deleted"
        );
        assert_eq!(bob.balance(), Value(0), "{case}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// `nodes`' proof services over a transport that fails as `mode` says
/// ([`PendingProofFault`]), from when `active` is set.
fn faulty(mode: String, active: bool) -> Arc<PendingProofFault> {
    Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode,
        active: std::sync::atomic::AtomicBool::new(active),
        seen: Default::default(),
    })
}

/// `wallet`, opened again from its keyfile over `transport`, on a storage
/// the test keeps.
async fn reopened_over(
    wallet: &WalletService,
    network: &Network,
    transport: Arc<PendingProofFault>,
) -> (WalletService, Arc<MemoryStorage>) {
    let storage = Arc::new(MemoryStorage::new());
    storage.save(&wallet.wallet().to_keyfile()).await.unwrap();
    let opened = WalletService::open(
        network.clone(),
        transport,
        Box::new(SharedStorage(storage.clone())),
    )
    .await
    .unwrap();
    (opened, storage)
}

/// A completed proof of a note-derived coin that comes bare to its
/// opted-in mailbox before the pending handoff that brings its note is
/// refused and its entry deleted, as ever, but the wallet keeps the proof,
/// saved: so when the pending handoff comes with the note, the coin is
/// credited from the kept proof, once, though no proof service can find
/// its publication any more.
#[tokio::test]
async fn a_bare_proof_before_its_noted_pending_handoff_is_credited_from_the_kept_proof() {
    let mut nodes = Nodes::start().await;
    let (mut alice, bob, network, courier, dir) = noted_pair(&nodes).await;
    let mut bob = bob;
    let request = bob.new_noted_request(None, None).await.unwrap();
    // No publication is found from here on: its history is out of reach.
    let hidden = || {
        faulty(
            "unknown-paths:/landing/|/inclusion/|/publication".into(),
            true,
        )
    };
    let (opened, storage) = reopened_over(&bob, &network, hidden()).await;
    bob = opened;
    let note = b"the note comes second".to_vec();
    alice
        .pay_deferred(vec![noted_to(&request, &note)])
        .await
        .unwrap();
    let pending = alice.handoff_for(0).await.unwrap();
    assert!(matches!(pending, CoinHandoff::Pending(_)));
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let proof = alice.handoff_for(0).await.unwrap();
    let CoinHandoff::Coin(completed) = &proof else {
        panic!("proven once ratcheted on");
    };
    let mailbox = request.mailbox();

    post_to(
        &courier,
        &request,
        &CourierMessage::Handoff {
            handoff: proof.clone(),
        },
    );
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        (
            receipts.received.len(),
            receipts.pending,
            receipts.rejected,
            receipts.deferred
        ),
        (0, 0, 1, 0)
    );
    assert!(courier.list(&mailbox, unix_now()).unwrap().is_empty());
    assert_eq!(bob.balance(), Value(0));
    assert_eq!(bob.wallet().kept_proofs(), &[(**completed).clone()]);
    // Saved, and kept across a reopen.
    let stored =
        glass_wallet::Wallet::from_keyfile(&storage.load().await.unwrap().unwrap()).unwrap();
    assert_eq!(stored.kept_proofs(), bob.wallet().kept_proofs());
    let (opened, _) = reopened_over(&bob, &network, hidden()).await;
    bob = opened;
    assert_eq!(bob.wallet().kept_proofs().len(), 1);

    post_to(&courier, &request, &noted_handoff(pending, &note));
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        (
            receipts.received.len(),
            receipts.pending,
            receipts.rejected,
            receipts.deferred
        ),
        (1, 0, 0, 0)
    );
    assert_eq!(bob.balance(), Value(3));
    assert!(bob.wallet().kept_proofs().is_empty());
    assert!(bob.wallet().incoming().is_empty());
    assert_eq!(
        bob.wallet().note(&alice.history()[0].coin),
        Some(note.as_slice())
    );
    // Once: nothing more is credited, from the courier or otherwise.
    post_to(
        &courier,
        &request,
        &CourierMessage::Handoff { handoff: proof },
    );
    bob.receive(Origin::Courier).await.unwrap();
    bob.complete_incoming().await.unwrap();
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(
        bob.history()
            .iter()
            .filter(|t| t.direction == Direction::Received)
            .count(),
        1
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A bare coin handed over after its sender paid again is still under the
/// finalisation that took it in, the pending tree its noted pending handoff
/// came under: it is kept, and credits the coin when the pending handoff
/// brings its note, with no publication to be found.
#[tokio::test]
async fn a_kept_coin_handed_over_after_a_later_payment_credits_its_noted_pending_coin() {
    let mut nodes = Nodes::start().await;
    let (mut alice, mut bob, network, courier, dir) = noted_pair(&nodes).await;
    let request = bob.new_noted_request(None, None).await.unwrap();
    let plain = bob.new_request(None, None).await.unwrap();
    let (opened, _) = reopened_over(
        &bob,
        &network,
        faulty(
            "unknown-paths:/landing/|/inclusion/|/publication".into(),
            true,
        ),
    )
    .await;
    bob = opened;
    let note = b"proven later".to_vec();
    alice
        .pay_deferred(vec![noted_to(&request, &note)])
        .await
        .unwrap();
    let pending = alice.handoff_for(0).await.unwrap();
    let CoinHandoff::Pending(first) = &pending else {
        panic!("pending until the ratchet");
    };
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    // Another payment, finalised: the first coin stays under its own.
    alice
        .pay_deferred(vec![recipient(&plain, Some(1), None)])
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let CoinHandoff::Coin(later) = alice.handoff_for(0).await.unwrap() else {
        panic!("proven once ratcheted on");
    };
    assert_eq!(
        (later.coin, later.opening.path.index),
        (first.coin.coin, first.coin.opening.path.index)
    );
    assert_eq!(
        later.prepared.statement.pending(),
        first.coin.prepared.statement.pending()
    );

    post_to(
        &courier,
        &request,
        &CourierMessage::Handoff {
            handoff: CoinHandoff::Coin(later.clone()),
        },
    );
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().rejected, 1);
    assert_eq!(bob.wallet().kept_proofs(), &[(*later).clone()]);
    post_to(&courier, &request, &noted_handoff(pending, &note));
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.received.len(), receipts.pending), (1, 0));
    assert_eq!(bob.balance(), Value(3));
    assert!(bob.wallet().kept_proofs().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A kept proof is forgotten only for what is wrong with it or its coin,
/// not for evidence a proof service supplied: with every consistency proof
/// served invalid while the noted pending handoff is taken, nothing is
/// credited and the proof is still kept; with the services answering
/// again, the coin is credited from it.
#[tokio::test]
async fn a_kept_proof_survives_invalid_evidence_from_a_proof_service() {
    let mut nodes = Nodes::start().await;
    let (mut alice, mut bob, network, courier, dir) = noted_pair(&nodes).await;
    let request = bob.new_noted_request(None, None).await.unwrap();
    let hidden = "unknown-paths:/landing/|/inclusion/|/publication";
    let (opened, _) = reopened_over(&bob, &network, faulty(hidden.into(), true)).await;
    bob = opened;
    let note = b"evidence".to_vec();
    alice
        .pay_deferred(vec![noted_to(&request, &note)])
        .await
        .unwrap();
    let pending = alice.handoff_for(0).await.unwrap();
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let proof = alice.handoff_for(0).await.unwrap();
    post_to(
        &courier,
        &request,
        &CourierMessage::Handoff { handoff: proof },
    );
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().rejected, 1);
    assert_eq!(bob.wallet().kept_proofs().len(), 1);

    let (opened, _) = reopened_over(
        &bob,
        &network,
        faulty(format!("{hidden};wrong-consistency:http://"), true),
    )
    .await;
    bob = opened;
    post_to(&courier, &request, &noted_handoff(pending, &note));
    let _ = bob.receive(Origin::Courier).await;
    let _ = bob.complete_incoming().await;
    assert_eq!(bob.balance(), Value(0));
    assert_eq!(bob.wallet().kept_proofs().len(), 1);
    assert_eq!(bob.wallet().incoming().len(), 1);

    let (opened, _) = reopened_over(&bob, &network, faulty(hidden.into(), true)).await;
    bob = opened;
    let receipts = bob.complete_incoming().await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(bob.balance(), Value(3));
    assert!(bob.wallet().kept_proofs().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A proof that would be kept but whose save fails leaves its entry on the
/// courier, the pull reporting the storage error; once storage saves again,
/// the next pull keeps it and deletes the entry. Whether storage reads back
/// the keyfile before the failed save or nothing at all.
#[tokio::test]
async fn a_kept_proof_whose_save_fails_leaves_its_entry_for_a_later_pull() {
    for unreadable in [false, true] {
        let mut nodes = Nodes::start().await;
        let (mut alice, bob, network, courier, dir) = noted_pair(&nodes).await;
        let mut bob = bob;
        let request = bob.new_noted_request(None, None).await.unwrap();
        let storage = FailNextSaveStorage::default();
        bob = storage.open(&network, &bob.wallet().to_keyfile()).await;
        alice
            .pay_deferred(vec![noted_to(&request, b"saved or not")])
            .await
            .unwrap();
        nodes.flush_and_scan().await;
        alice.ratchet().await.unwrap();
        let proof = alice.handoff_for(0).await.unwrap();
        post_to(
            &courier,
            &request,
            &CourierMessage::Handoff { handoff: proof },
        );
        let mailbox = request.mailbox();
        storage.fail_next(unreadable);
        assert!(
            matches!(bob.receive(Origin::Courier).await, Err(Error::Storage(_))),
            "{unreadable}"
        );
        assert_eq!(
            courier.list(&mailbox, unix_now()).unwrap().len(),
            1,
            "{unreadable}: left on the courier"
        );
        let receipts = bob.receive(Origin::Courier).await.unwrap();
        assert_eq!(receipts.rejected, 1, "{unreadable}");
        assert!(courier.list(&mailbox, unix_now()).unwrap().is_empty());
        assert_eq!(bob.wallet().kept_proofs().len(), 1);
        let stored =
            glass_wallet::Wallet::from_keyfile(&storage.stored.load().await.unwrap().unwrap())
                .unwrap();
        assert_eq!(stored.kept_proofs().len(), 1, "{unreadable}: saved");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// The bare proof of a replacement sigil, kept, and then the noted pending
/// handoff of the original its sender signed again at a newer anchor: a completion
/// pass in which crediting from the kept proof fails for a reason that
/// passes (here a save that fails), and that finds the original sigil can
/// no longer land, holds the candidate, which is the only copy of the
/// note; the next pass credits the coin with it.
#[tokio::test]
async fn a_candidate_is_held_while_a_kept_proof_of_its_coin_may_still_credit_it() {
    let mut nodes = Nodes::start().await;
    let (alice, bob, network, courier, dir) = noted_pair(&nodes).await;
    let mut bob = bob;
    let request = bob.new_noted_request(None, None).await.unwrap();
    let storage = FailNextSaveStorage::default();
    bob = storage.open(&network, &bob.wallet().to_keyfile()).await;
    let note = b"signed twice".to_vec();
    // Signed, and a receipt held, but the sigil never reaches the ledger.
    let mut alice = open_saved_wallet(
        Network {
            publisher: deaf_publisher().await,
            ..network.clone()
        },
        &alice.wallet().to_keyfile(),
    )
    .await;
    let _ = alice.pay_deferred(vec![noted_to(&request, &note)]).await;
    let old = *alice.wallet().pending_sigil().unwrap();
    let mut saved = glass_wallet::Wallet::from_keyfile(&alice.wallet().to_keyfile()).unwrap();
    saved.mark_published(&old.nullifier());
    saved.set_receipt(glass_core::claim::sigil::Receipt::L1(
        PublisherKey::new(SecretKey::from_slice(&[9; 32]).unwrap()).receipt(&old),
    ));
    let mut alice = open_saved_wallet(network.clone(), &saved.to_keyfile()).await;
    let pending = alice.handoff_for(0).await.unwrap();
    assert!(matches!(pending, CoinHandoff::Pending(_)));

    // The original goes stale; the sender signs again, and it lands.
    for height in 0..glass_core::parameters::MAX_ANCHOR_AGE {
        let root = vrpc_tip(&nodes).await;
        nodes
            .publisher
            .lock()
            .await
            .submit(glass_core::testing::sigil_anchored(
                91_000 + u128::from(height),
                root,
            ))
            .unwrap();
        nodes.flush_and_scan().await;
    }
    assert!(alice.publish().await.unwrap().resigned);
    assert_ne!(*alice.wallet().pending_sigil().unwrap(), old);
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let proof = alice.handoff_for(0).await.unwrap();
    assert!(matches!(proof, CoinHandoff::Coin(_)));
    // The replacement's proof comes first, bare, and is kept.
    post_to(
        &courier,
        &request,
        &CourierMessage::Handoff { handoff: proof },
    );
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().rejected, 1);
    assert_eq!(bob.wallet().kept_proofs().len(), 1);
    // Then the original's noted pending handoff: it is taken, and crediting
    // from the kept proof fails to save, in the pass that finds the
    // original can no longer land.
    post_to(&courier, &request, &noted_handoff(pending, &note));
    storage.fail_after(1, false);
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.balance(), Value(0));
    assert_eq!(bob.wallet().kept_proofs().len(), 1);
    assert_eq!(bob.wallet().incoming().len(), 1);
    assert_eq!(bob.wallet().incoming()[0].pending.sigil, old);
    assert_eq!(bob.wallet().incoming()[0].note.as_deref(), Some(&note[..]));

    let receipts = bob.complete_incoming().await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(bob.balance(), Value(3));
    assert!(bob.wallet().incoming().is_empty());
    assert!(bob.wallet().kept_proofs().is_empty());
    assert_eq!(
        bob.wallet().note(&alice.history()[0].coin),
        Some(note.as_slice())
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A refused proof is kept only when it would credit but for its note: one
/// whose anchor cannot be placed now (the proof services out) is not kept,
/// and its entry is deleted all the same, not left for a later pull; nor
/// is one that does not verify, nor a copy of a coin already credited. Of
/// more valid ones than the set holds, the newest are kept.
#[tokio::test]
async fn a_refused_proof_is_kept_only_if_it_would_credit_but_for_its_note() {
    let mut nodes = Nodes::start().await;
    let (mut alice, bob, network, courier, dir) = noted_pair(&nodes).await;
    let mut bob = bob;
    let carol = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap()
    .0;
    let standing = bob.new_noted_request(None, None).await.unwrap();
    let plain = bob.new_request(None, None).await.unwrap();
    let mut carol = carol;
    let elsewhere = carol.new_request(None, None).await.unwrap();
    let services = [
        nodes.network.vrpc.clone().unwrap(),
        nodes.network.archive.clone().unwrap(),
        nodes.network.validator_url.clone().unwrap(),
    ];
    let fault = faulty(format!("down:{}", services.join("|")), false);
    let (opened, _) = reopened_over(&bob, &network, fault.clone()).await;
    bob = opened;
    let kept = glass_wallet::KEPT_PROOFS;
    alice.mint(Value(100)).await.unwrap();
    let mut paid: Vec<_> = (0..=kept)
        .map(|i| Recipient {
            note: Some(vec![i as u8]),
            ..recipient(&elsewhere, Some(1), None)
        })
        .collect();
    paid.push(recipient(&plain, Some(2), None));
    alice.pay_deferred(paid).await.unwrap();
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let mut proofs = Vec::new();
    for id in 0..=kept as u64 + 1 {
        let CoinHandoff::Coin(proof) = alice.handoff_for(id).await.unwrap() else {
            panic!("proven once ratcheted on");
        };
        proofs.push(*proof);
    }
    let mailbox = standing.mailbox();
    let refused = |receipts: glass_wallet::service::Receipts, case: &str| {
        assert_eq!(
            (
                receipts.received.len(),
                receipts.pending,
                receipts.rejected,
                receipts.deferred
            ),
            (0, 0, 1, 0),
            "{case}"
        );
        assert!(
            courier.list(&mailbox, unix_now()).unwrap().is_empty(),
            "{case}: deleted"
        );
    };
    let bare = |proof: &glass_wallet::SentCoin| CourierMessage::Handoff {
        handoff: CoinHandoff::Coin(Box::new(proof.clone())),
    };

    // Its anchor cannot be placed now: refused and deleted, not kept.
    fault
        .active
        .store(true, std::sync::atomic::Ordering::SeqCst);
    post_to(&courier, &standing, &bare(&proofs[0]));
    refused(bob.receive(Origin::Courier).await.unwrap(), "unplaced");
    fault
        .active
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(bob.wallet().kept_proofs().is_empty());

    // It does not verify: not kept.
    let mut forged = proofs[1].clone();
    forged.coin.amount = Value(99);
    post_to(&courier, &standing, &bare(&forged));
    refused(bob.receive(Origin::Courier).await.unwrap(), "forged");
    assert!(bob.wallet().kept_proofs().is_empty());

    // One more valid proof than the set holds: the newest are kept.
    for proof in &proofs[..=kept] {
        post_to(&courier, &standing, &bare(proof));
        refused(bob.receive(Origin::Courier).await.unwrap(), "valid");
    }
    assert_eq!(bob.wallet().kept_proofs(), &proofs[1..=kept]);

    // A coin already credited is a copy, deleted and not kept.
    let own = &proofs[kept + 1];
    post_to(&courier, &plain, &bare(own));
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.balance(), Value(2));
    post_to(&courier, &standing, &bare(own));
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.received.len(), receipts.rejected), (0, 0));
    assert!(courier.list(&mailbox, unix_now()).unwrap().is_empty());
    assert_eq!(bob.wallet().kept_proofs(), &proofs[1..=kept]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn pending_coins_from_one_finalisation_require_the_verified_exclusion_ordinal() {
    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    // Publish once so the two payments are anchored at a non-genesis root.
    alice.publish().await.unwrap();
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        RatchetOutcome::Landed(_)
    ));

    let request = signed_request(&bob, None, None);
    alice
        .create_outgoing_coin(&request, Value(3))
        .await
        .unwrap();
    alice
        .create_outgoing_coin(&request, Value(2))
        .await
        .unwrap();
    alice.publish().await.unwrap();
    let CoinHandoff::Pending(first) = alice.handoff_for(0).await.unwrap() else {
        panic!("first payment is pending");
    };
    let CoinHandoff::Pending(second) = alice.handoff_for(1).await.unwrap() else {
        panic!("second payment is pending");
    };
    assert_eq!(first.coin.prepared, second.coin.prepared);
    assert_ne!(first.coin.coin.seed, second.coin.coin.seed);
    assert_ne!(first.sigil.anchor, nodes.network.genesis().n);

    let mut changed = second.clone();
    changed.coin.prepared.proof = glass_core::relations::prepare::PrepareProof([1; 32]);
    assert!(matches!(
        bob.receive(Origin::Handoff(Handoff::Pending(changed.clone())))
            .await,
        Err(Error::Wallet(WalletError::CoinProofRejected))
    ));
    assert_eq!(bob.incoming().count(), 0);

    let receipts = bob
        .receive(Origin::Handoff(Handoff::Pending(first)))
        .await
        .unwrap();
    assert!(receipts.received.is_empty());
    assert_eq!(receipts.pending, 1);

    // Try a different ordinal after warming the cache, so remembering the
    // first rejected statement cannot account for the second rejection.
    changed.coin.prepared.proof = glass_core::relations::prepare::PrepareProof([2; 32]);
    assert!(matches!(
        bob.receive(Origin::Handoff(Handoff::Pending(changed)))
            .await,
        Err(Error::Wallet(WalletError::CoinProofRejected))
    ));
    assert_eq!(bob.incoming().count(), 1);

    let receipts = bob
        .receive(Origin::Handoff(Handoff::Pending(second)))
        .await
        .unwrap();
    assert!(receipts.received.is_empty());
    assert_eq!(receipts.pending, 2);
    assert_eq!(bob.balance(), Value(0));

    nodes.flush_and_scan().await;
    let receipts = bob.complete_incoming().await.unwrap();
    assert_eq!(receipts.received.len(), 2);
    assert_eq!(receipts.rejected, 0);
    assert_eq!(receipts.pending, 0);
    assert_eq!(bob.balance(), Value(5));
}

/// A pruned vRPC that no longer opens a pending coin's exclusion root still
/// proves its sigil landed, and that is enough to credit it: the completed
/// proof binds the ordinal the opening would have shown. With no archive,
/// a handoff delivered a block after it was signed is credited at once, and
/// one with another ordinal is refused.
#[tokio::test]
async fn a_landed_pending_coin_is_credited_from_a_pruned_vrpc_alone() {
    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    // Publish once so the payment is anchored at a non-genesis root.
    alice.publish().await.unwrap();
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        RatchetOutcome::Landed(_)
    ));
    // The vRPC retains `B` blocks, which rebuild the current window alone
    // once the ledger has more than that many.
    for i in 0..B {
        let root = vrpc_tip(&nodes).await;
        nodes
            .publisher
            .lock()
            .await
            .submit(glass_core::testing::sigil_anchored(
                23_000 + u128::from(i),
                root,
            ))
            .unwrap();
        nodes.flush_and_scan().await;
    }
    alice.update_ledger_state().await.unwrap();
    let request = signed_request(&bob, None, None);
    alice
        .create_outgoing_coin(&request, Value(3))
        .await
        .unwrap();
    alice.publish().await.unwrap();
    let CoinHandoff::Pending(pending) = alice.handoff_for(0).await.unwrap() else {
        panic!("the payment is pending");
    };
    nodes.flush_and_scan().await;

    let pruned = Network {
        archive: None,
        ..nodes.network.clone()
    };
    let mut bob = open_saved_wallet(pruned, &bob.wallet().to_keyfile()).await;
    let mut changed = pending.clone();
    changed.coin.prepared.proof = glass_core::relations::prepare::PrepareProof([1; 32]);
    assert!(matches!(
        bob.receive(Origin::Handoff(Handoff::Pending(changed)))
            .await,
        Err(Error::Wallet(WalletError::CoinProofRejected))
    ));
    assert_eq!(bob.balance(), Value(0));
    let receipts = bob
        .receive(Origin::Handoff(Handoff::Pending(pending)))
        .await
        .unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(receipts.pending, 0);
    assert_eq!(bob.balance(), Value(3));
}

/// A dormant account catches up over at least three Exclude steps. Its
/// second intermediate range starts on the grid and includes a tile at
/// the anchor, so the wallet uses just the three tiles after the anchor.
#[tokio::test]
async fn a_dormant_account_catches_up_in_several_exclude_steps() {
    let window = 4;
    let mut nodes = Nodes::with_consensus(Consensus::new(window, window)).await;
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let anchor = alice.wallet().anchor();
    for i in 0..6 * window + 1 {
        let root = vrpc_tip(&nodes).await;
        nodes
            .publisher
            .lock()
            .await
            .submit(glass_core::testing::sigil_anchored(
                24_000 + u128::from(i),
                root,
            ))
            .unwrap();
        nodes.flush_and_scan().await;
    }
    let tip = nodes.archive.lock().await.ledger().root();
    let tiles = nodes
        .archive
        .lock()
        .await
        .range_non_inclusion_as_of(alice.wallet().next_nullifier(), &anchor, &tip)
        .unwrap()
        .range
        .tiles
        .len();
    assert!(
        tiles > 2 * glass_core::parameters::EXCLUSION_TILES,
        "{tiles} tiles take more than two steps"
    );
    assert!(matches!(
        alice.update_ledger_state().await.unwrap(),
        LedgerStateAdvance::Advanced { to, .. } if to == tip
    ));
    assert_eq!(alice.wallet().anchor(), tip);
    assert_eq!(alice.wallet().ledger_state(), tip);
    alice.publish().await.unwrap();
}

/// Land `blocks` blocks of one unrelated sigil each, every one anchored at
/// the vRPC's root then.
async fn land_filler(nodes: &mut Nodes, first: u128, blocks: u32) {
    for i in 0..blocks {
        let root = vrpc_tip(nodes).await;
        nodes
            .publisher
            .lock()
            .await
            .submit(glass_core::testing::sigil_anchored(
                first + u128::from(i),
                root,
            ))
            .unwrap();
        nodes.flush_and_scan().await;
    }
}

/// What [`PagingTransport`] does to a request for a page of a lifetime
/// range (one with `?max_tiles=`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pages {
    /// Sent on as asked.
    Served,
    /// Sent on without the cap, as to a service that ignores it.
    Uncapped,
    /// Failed, unless it starts at the anchor `.0` (hex).
    FailingPast(&'static str),
    /// Served, and every range to a named root (an Exclude step's) after
    /// the first `.0` of them failed.
    StepsFailingAfter(usize),
    /// Asked, if of the service at `.0`, of the one at `.1` instead: a
    /// service whose pages are from another history.
    Redirected(&'static str, &'static str),
}

/// A transport that counts the pages of a lifetime range a wallet asks for,
/// and serves them as [`Pages`] says.
struct PagingTransport {
    inner: glass_wallet::transport::SharedTransport,
    pages: std::sync::Mutex<Pages>,
    asked: std::sync::atomic::AtomicUsize,
    /// Ranges to a named root asked for.
    steps: std::sync::atomic::AtomicUsize,
}

impl PagingTransport {
    fn shared(pages: Pages) -> Arc<Self> {
        Arc::new(Self {
            inner: ReqwestTransport::shared(),
            pages: std::sync::Mutex::new(pages),
            asked: Default::default(),
            steps: Default::default(),
        })
    }

    fn asked(&self) -> usize {
        self.asked.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl glass_wallet::transport::Transport for PagingTransport {
    fn request<'a>(
        &'a self,
        method: &'static str,
        url: &'a str,
        authorization: Option<String>,
        body: Vec<u8>,
        cap: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        self.inner.request(method, url, authorization, body, cap)
    }

    fn get<'a>(
        &'a self,
        url: &'a str,
        cap: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        Box::pin(async move {
            let Some(at) = url.find("?max_tiles=") else {
                let step = url
                    .split_once("/non-inclusion-range/")
                    .is_some_and(|(_, path)| {
                        path.matches('/').count() == 2 && !path.ends_with("/deadline")
                    });
                if let Pages::StepsFailingAfter(served) = *self.pages.lock().unwrap()
                    && step
                    && self.steps.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= served
                {
                    return Err("the proof service is out".into());
                }
                return self.inner.get(url, cap).await;
            };
            self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let pages = *self.pages.lock().unwrap();
            match pages {
                Pages::Served => self.inner.get(url, cap).await,
                Pages::Uncapped => self.inner.get(&url[..at], cap).await,
                Pages::FailingPast(anchor) if !url[..at].ends_with(anchor) => {
                    Err("the proof service is out".into())
                }
                Pages::Redirected(from, to) => match url.strip_prefix(from) {
                    Some(rest) => self.inner.get(&format!("{to}{rest}"), cap).await,
                    None => self.inner.get(url, cap).await,
                },
                Pages::FailingPast(_) | Pages::StepsFailingAfter(_) => {
                    self.inner.get(url, cap).await
                }
            }
        })
    }

    fn post<'a>(
        &'a self,
        url: &'a str,
        ty: &'static str,
        body: Vec<u8>,
        cap: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        self.inner.post(url, ty, body, cap)
    }

    fn put<'a>(
        &'a self,
        url: &'a str,
        ty: &'static str,
        body: Vec<u8>,
        cap: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        self.inner.put(url, ty, body, cap)
    }
}

/// The tiles of the lifetime range for `wallet`'s key from its anchor to
/// the archive's tip, in one piece, and that tip.
async fn whole_range(nodes: &Nodes, wallet: &WalletService) -> (usize, StateRoot) {
    let archive = nodes.archive.lock().await;
    let tip = archive.ledger().root();
    let tiles = archive
        .range_non_inclusion_as_of(
            wallet.wallet().next_nullifier(),
            &wallet.wallet().anchor(),
            &tip,
        )
        .unwrap()
        .range
        .tiles
        .len();
    (tiles, tip)
}

/// A dormant account whose lifetime range is several pages long takes it a
/// page at a time, each from the anchor the last one reached, and signs at
/// the tip over the whole of it.
#[tokio::test]
async fn a_dormant_account_catches_up_a_page_at_a_time() {
    let window = 4;
    let mut nodes = Nodes::with_consensus(Consensus::new(window, window)).await;
    let transport = PagingTransport::shared(Pages::Served);
    let (mut alice, _) = WalletService::create(
        nodes.network.clone(),
        transport.clone(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    land_filler(&mut nodes, 25_000, 12 * window + 1).await;
    let (tiles, tip) = whole_range(&nodes, &alice).await;
    alice.set_range_page_tiles(4);
    assert!(tiles > 3 * 4, "{tiles} tiles take more than three pages");

    let finalised = alice.publish().await.unwrap();
    let checks = finalised.checks.unwrap();
    assert!(transport.asked() >= 4, "{} pages", transport.asked());
    assert_eq!(checks.tiles, tiles);
    assert!(matches!(
        checks.ledger_state,
        LedgerStateAdvance::Advanced { to, .. } if to == tip
    ));
    assert_eq!(alice.wallet().anchor(), tip);
    assert_eq!(alice.wallet().ledger_state(), tip);
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        RatchetOutcome::Landed(_)
    ));
}

/// A page can end behind the ledger state the wallet holds: an account
/// dormant since its anchor that received a coin since holds the sender's
/// newer ledger. Each such page is chained within the ledger state, which
/// stays where it is until the last page passes it.
#[tokio::test]
async fn a_page_behind_the_ledger_state_is_chained_within_it() {
    let window = 4;
    let mut nodes = Nodes::with_consensus(Consensus::new(window, window)).await;
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    alice.mint(Value(1)).await.unwrap();
    bob.mint(Value(10)).await.unwrap();
    let to = alice.new_request(None, None).await.unwrap();
    land_filler(&mut nodes, 26_000, 12 * window + 1).await;
    let anchor = alice.wallet().anchor();

    let sent = bob.create_outgoing_coin(&to, Value(3)).await.unwrap();
    bob.publish().await.unwrap();
    nodes.flush_and_scan().await;
    let RatchetOutcome::Landed(ratcheted) = bob.ratchet().await.unwrap() else {
        panic!("the sigil landed");
    };
    let handoff: Handoff = bob
        .coin_proof(sent.code)
        .await
        .unwrap()
        .proof
        .to_string()
        .parse()
        .unwrap();
    alice.receive(Origin::Handoff(handoff)).await.unwrap();
    assert_eq!(alice.wallet().anchor(), anchor);
    assert_eq!(alice.wallet().ledger_state(), ratcheted.anchored_at);
    land_filler(&mut nodes, 27_000, 2).await;
    let (tiles, tip) = whole_range(&nodes, &alice).await;
    alice.set_range_page_tiles(3);
    assert!(tiles > 3 * 3, "{tiles} tiles take more than three pages");

    assert!(matches!(
        alice.update_ledger_state().await.unwrap(),
        LedgerStateAdvance::Advanced { to, .. } if to == tip
    ));
    assert_eq!(alice.wallet().anchor(), tip);
    assert_eq!(alice.wallet().ledger_state(), tip);
    assert_eq!(alice.balance(), Value(4));
    alice.publish().await.unwrap();
}

/// A service that ignores the cap and sends the range to its tip whole has
/// sent a full page: the wallet catches up onto it, asks once more from
/// the tip, and stops at the short page that answers.
#[tokio::test]
async fn a_service_that_ignores_the_page_cap_is_caught_up_on_whole() {
    let window = 4;
    let mut nodes = Nodes::with_consensus(Consensus::new(window, window)).await;
    let transport = PagingTransport::shared(Pages::Uncapped);
    let (mut alice, _) = WalletService::create(
        nodes.network.clone(),
        transport.clone(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    land_filler(&mut nodes, 28_000, 6 * window + 1).await;
    let (tiles, tip) = whole_range(&nodes, &alice).await;
    alice.set_range_page_tiles(3);
    assert!(tiles > 3);

    assert!(matches!(
        alice.update_ledger_state().await.unwrap(),
        LedgerStateAdvance::Advanced { to, .. } if to == tip
    ));
    assert_eq!(alice.wallet().anchor(), tip);
    // The vRPC, beyond its retention, then the archive, for each page.
    assert_eq!(transport.asked(), 3, "the whole range, then the tip's");
    alice.publish().await.unwrap();
}

/// Each full page is saved once caught up on: a later page that fails
/// leaves storage at the anchor reached, and the wallet reopened from it
/// goes on from there.
#[tokio::test]
async fn a_catch_up_that_fails_part_way_resumes_from_the_page_reached() {
    let window = 4;
    let mut nodes = Nodes::with_consensus(Consensus::new(window, window)).await;
    let storage = Arc::new(MemoryStorage::new());
    let (mut alice, _) = WalletService::create(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SharedStorage(storage.clone())),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    land_filler(&mut nodes, 29_000, 12 * window + 1).await;
    let (_, tip) = whole_range(&nodes, &alice).await;
    let anchor = alice.wallet().anchor();
    let keyfile = alice.wallet().to_keyfile();
    drop(alice);

    let first: &'static str = Box::leak(hex::encode(anchor.digest()).into_boxed_str());
    let transport = PagingTransport::shared(Pages::FailingPast(first));
    let mut alice = WalletService::open(
        nodes.network.clone(),
        transport.clone(),
        Box::new(SharedStorage(storage.clone())),
    )
    .await
    .unwrap();
    alice.set_range_page_tiles(4);
    assert!(alice.update_ledger_state().await.is_err());
    let reached = alice.wallet().anchor();
    assert_ne!(reached, anchor, "the first page was caught up on");
    assert_ne!(reached, tip);
    drop(alice);
    let saved = storage.load().await.unwrap().unwrap();
    assert_ne!(saved, keyfile);

    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SharedStorage(storage)),
    )
    .await
    .unwrap();
    assert_eq!(alice.wallet().anchor(), reached);
    alice.set_range_page_tiles(4);
    alice.update_ledger_state().await.unwrap();
    assert_eq!(alice.wallet().anchor(), tip);
    alice.publish().await.unwrap();
}

/// Each Exclude step of a catch-up is saved once made: a later step that
/// fails leaves storage anchored where the last one made ended, and the
/// wallet reopened from it goes on from there.
#[tokio::test]
async fn a_catch_up_whose_later_step_fails_resumes_from_the_step_reached() {
    let window = 4;
    let mut nodes = Nodes::with_consensus(Consensus::new(window, window)).await;
    let storage = Arc::new(MemoryStorage::new());
    // Two steps' ranges served (each asked of the vRPC, beyond its
    // retention, then of the archive), then none.
    let transport = PagingTransport::shared(Pages::StepsFailingAfter(4));
    let (mut alice, _) = WalletService::create(
        nodes.network.clone(),
        transport.clone(),
        Box::new(SharedStorage(storage.clone())),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    land_filler(&mut nodes, 30_000, 12 * window + 1).await;
    let (tiles, tip) = whole_range(&nodes, &alice).await;
    assert!(tiles > 4 * glass_core::parameters::EXCLUSION_TILES);
    let anchor = alice.wallet().anchor();

    assert!(alice.update_ledger_state().await.is_err());
    let reached = alice.wallet().anchor();
    assert_ne!(reached, anchor, "a step was made");
    assert_ne!(reached, tip);
    drop(alice);

    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SharedStorage(storage)),
    )
    .await
    .unwrap();
    assert_eq!(alice.wallet().anchor(), reached);
    alice.update_ledger_state().await.unwrap();
    assert_eq!(alice.wallet().anchor(), tip);
    alice.publish().await.unwrap();
}

/// A vRPC can serve a full page of a lifetime range, verified and
/// attested, that ends on another history than the ledger state the wallet
/// holds: the wallet could not catch up onto it. Such a page is no answer,
/// and the archive is asked for the page instead, before the wallet moves.
#[tokio::test]
async fn a_full_page_from_another_history_is_passed_over_for_the_archives() {
    let window = 4;
    let mut nodes = Nodes::with_consensus(Consensus::new(window, window)).await;
    // Another history from the same genesis, whose roots the validator's
    // key signs as well.
    let mut other = Nodes::with_consensus(Consensus::new(window, window)).await;
    let leak = |url: Option<String>| -> &'static str { Box::leak(url.unwrap().into_boxed_str()) };
    let transport = PagingTransport::shared(Pages::Redirected(
        leak(nodes.network.vrpc.clone()),
        leak(other.network.archive.clone()),
    ));
    let (mut alice, _) = WalletService::create(
        nodes.network.clone(),
        transport.clone(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    land_filler(&mut nodes, 31_000, 12 * window + 1).await;
    land_filler(&mut other, 32_000, 12 * window + 1).await;
    let (tiles, tip) = whole_range(&nodes, &alice).await;
    let (_, elsewhere) = whole_range(&other, &alice).await;
    assert_ne!(tip, elsewhere, "two histories");
    alice.set_range_page_tiles(4);
    assert!(tiles > 3 * 4, "{tiles} tiles take more than three pages");

    assert!(matches!(
        alice.update_ledger_state().await.unwrap(),
        LedgerStateAdvance::Advanced { to, .. } if to == tip
    ));
    assert_eq!(alice.wallet().anchor(), tip);
    assert_eq!(alice.wallet().ledger_state(), tip);
    alice.publish().await.unwrap();
}

/// The anchor of the wallet `storage` holds.
async fn stored_anchor(nodes: &Nodes, storage: &FailNextSave) -> StateRoot {
    WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SharedStorage(storage.inner.clone())),
    )
    .await
    .unwrap()
    .wallet()
    .anchor()
}

/// A dormant account in `storage`, `blocks` filler blocks behind the tip
/// on windows of 4, and that tip.
async fn dormant_in(
    storage: &FailNextSave,
    blocks: u32,
    first: u128,
) -> (Nodes, WalletService, StateRoot) {
    let window = 4;
    let mut nodes = Nodes::with_consensus(Consensus::new(window, window)).await;
    let (mut alice, _) = WalletService::create(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    land_filler(&mut nodes, first, blocks).await;
    let (_, tip) = whole_range(&nodes, &alice).await;
    (nodes, alice, tip)
}

/// A save that fails part way through a catch-up of several pages, before
/// anything is written or after the keyfile is, leaves the wallet in
/// memory where storage has it; a retry goes on from there to the tip, and
/// storage holds that.
#[tokio::test]
async fn a_catch_up_page_whose_save_fails_leaves_the_wallet_as_saved() {
    use std::sync::atomic::Ordering::SeqCst;
    for (written, first) in [(false, 33_000), (true, 34_000)] {
        let storage = FailNextSave::default();
        let (nodes, mut alice, tip) = dormant_in(&storage, 12 * 4 + 1, first).await;
        let anchor = alice.wallet().anchor();
        alice.set_range_page_tiles(4);
        // A page of four tiles is two Exclude steps, the first saved, then
        // the page: the second page's first step fails to save.
        storage.written.store(written, SeqCst);
        storage.skip.store(2, SeqCst);
        storage.fail.store(true, SeqCst);
        assert!(alice.update_ledger_state().await.is_err());
        assert!(!storage.fail.load(SeqCst), "a save failed");
        let saved = stored_anchor(&nodes, &storage).await;
        assert_eq!(alice.wallet().anchor(), saved, "written: {written}");
        assert_ne!(saved, anchor);
        assert_ne!(saved, tip);

        assert!(matches!(
            alice.update_ledger_state().await.unwrap(),
            LedgerStateAdvance::Advanced { to, .. } if to == tip
        ));
        assert_eq!(stored_anchor(&nodes, &storage).await, tip);
        alice.publish().await.unwrap();
    }
}

/// The same of a catch-up of one page and several Exclude steps.
#[tokio::test]
async fn a_catch_up_step_whose_save_fails_leaves_the_wallet_as_saved() {
    use std::sync::atomic::Ordering::SeqCst;
    let storage = FailNextSave::default();
    let (nodes, mut alice, tip) = dormant_in(&storage, 12 * 4 + 1, 35_000).await;
    let anchor = alice.wallet().anchor();
    storage.skip.store(1, SeqCst);
    storage.fail.store(true, SeqCst);
    assert!(alice.update_ledger_state().await.is_err());
    assert!(!storage.fail.load(SeqCst), "a save failed");
    let saved = stored_anchor(&nodes, &storage).await;
    assert_eq!(alice.wallet().anchor(), saved);
    assert_ne!(saved, anchor);
    assert_ne!(saved, tip);

    alice.update_ledger_state().await.unwrap();
    assert_eq!(alice.wallet().anchor(), tip);
    assert_eq!(stored_anchor(&nodes, &storage).await, tip);
    alice.publish().await.unwrap();
}

/// The catch-up's last step is saved by the update itself. A save of it
/// that fails puts the wallet back where storage has it, or, when storage
/// cannot be read back to tell, leaves it unsaved for the retry to save:
/// either way a retry does not report the tip while storage is short of it.
#[tokio::test]
async fn a_catch_up_whose_last_save_fails_is_saved_by_the_retry() {
    use std::sync::atomic::Ordering::SeqCst;
    for (blind, first) in [(false, 36_000), (true, 37_000)] {
        let storage = FailNextSave::default();
        let (nodes, mut alice, tip) = dormant_in(&storage, 12 * 4 + 1, first).await;
        let (tiles, _) = whole_range(&nodes, &alice).await;
        // Every step but the last is saved before it.
        storage.skip.store(
            (tiles - 1) / glass_core::parameters::EXCLUSION_TILES,
            SeqCst,
        );
        storage.blind.store(blind, SeqCst);
        storage.fail.store(true, SeqCst);
        assert!(alice.update_ledger_state().await.is_err());
        assert!(!storage.fail.load(SeqCst), "a save failed");
        storage.unreadable.store(false, SeqCst);
        let saved = stored_anchor(&nodes, &storage).await;
        assert_ne!(saved, tip, "the last step was not saved");
        if blind {
            assert_eq!(alice.wallet().anchor(), tip, "kept, storage unknown");
        } else {
            assert_eq!(alice.wallet().anchor(), saved);
        }

        alice.update_ledger_state().await.unwrap();
        assert_eq!(alice.wallet().anchor(), tip);
        assert_eq!(stored_anchor(&nodes, &storage).await, tip, "blind: {blind}");
        alice.publish().await.unwrap();
    }
}

/// The last save can replace the keyfile and then fail to make it durable.
/// Storage reads back the new keyfile, so the wallet keeps the tip, but a
/// retry does not take that for saved: it writes the same keyfile again, at
/// the same revision, before it reports the tip.
#[tokio::test]
async fn a_catch_up_whose_last_save_is_not_durable_is_saved_again_by_the_retry() {
    use std::sync::atomic::Ordering::SeqCst;
    let storage = FailNextSave::default();
    let (nodes, mut alice, tip) = dormant_in(&storage, 12 * 4 + 1, 39_000).await;
    let (tiles, _) = whole_range(&nodes, &alice).await;
    storage.skip.store(
        (tiles - 1) / glass_core::parameters::EXCLUSION_TILES,
        SeqCst,
    );
    storage.written.store(true, SeqCst);
    storage.fail.store(true, SeqCst);
    assert!(alice.update_ledger_state().await.is_err());
    assert!(!storage.fail.load(SeqCst), "a save failed");
    assert_eq!(alice.wallet().anchor(), tip, "storage holds the tip");
    assert_eq!(stored_anchor(&nodes, &storage).await, tip);
    let (revision, saves) = (alice.wallet().revision(), storage.saves.load(SeqCst));

    alice.update_ledger_state().await.unwrap();
    assert!(
        storage.saves.load(SeqCst) > saves,
        "the keyfile is saved again"
    );
    assert_eq!(alice.wallet().revision(), revision, "as the same revision");
    assert_eq!(stored_anchor(&nodes, &storage).await, tip);
    // Known saved, a further update writes nothing.
    let saves = storage.saves.load(SeqCst);
    alice.update_ledger_state().await.unwrap();
    assert_eq!(storage.saves.load(SeqCst), saves);
}

/// Publishing catches up the same way: a page whose save fails leaves the
/// wallet where storage has it, and publishing again signs at the tip.
#[tokio::test]
async fn a_publish_whose_catch_up_save_fails_leaves_the_wallet_as_saved() {
    use std::sync::atomic::Ordering::SeqCst;
    let storage = FailNextSave::default();
    let (nodes, mut alice, tip) = dormant_in(&storage, 12 * 4 + 1, 38_000).await;
    let anchor = alice.wallet().anchor();
    alice.set_range_page_tiles(4);
    storage.skip.store(2, SeqCst);
    storage.fail.store(true, SeqCst);
    assert!(alice.publish().await.is_err());
    assert!(!storage.fail.load(SeqCst), "a save failed");
    let saved = stored_anchor(&nodes, &storage).await;
    assert_eq!(alice.wallet().anchor(), saved);
    assert_ne!(saved, anchor);
    assert!(!alice.wallet().ratchet_pending(), "nothing signed");

    alice.publish().await.unwrap();
    assert_eq!(alice.wallet().anchor(), tip);
    assert_eq!(stored_anchor(&nodes, &storage).await, tip);
}

/// A wallet on `network` with nothing in it.
async fn fresh_wallet(network: &Network) -> WalletService {
    WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap()
    .0
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A handoff in a courier is sealed to its recipient's mailbox key: another
/// wallet pulling its own mailboxes finds nothing and the entry is still
/// there, and the recipient's pull credits it and deletes it.
#[tokio::test]
async fn a_handoff_is_readable_only_by_its_recipient_and_deleted_once_processed() {
    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let request = bob.new_request(None, None).await.unwrap();
    alice
        .pay(
            vec![recipient(&request, Some(3), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let CoinHandoff::Pending(pending) = alice.handoff_for(0).await.unwrap() else {
        panic!("pending until the sigil lands");
    };
    let entries = courier.list(&request.mailbox(), 0).unwrap();
    assert_eq!(entries.len(), 1);
    let envelope = courier
        .fetch(&request.mailbox(), &entries[0].id, 0)
        .unwrap()
        .unwrap();
    // Nothing of the coin shows in what the courier holds.
    assert!(!envelope.windows(32).any(|w| w == pending.coin.coin.seed));
    assert!(
        !envelope
            .windows(32)
            .any(|w| w == pending.coin.prepared.statement.pending().root)
    );

    // Carol holds the opening bytes, which anyone can post under, but not
    // Bob's key: she reads nothing, and her own mailboxes hold nothing.
    let hrp = Chain::Local.hrp();
    let carol_key = carol.wallet().mailbox_key(0);
    assert!(
        glass_wallet::message::open_message(hrp, &request.opening, &carol_key, None, &envelope)
            .is_none()
    );
    let receipts = carol.receive(Origin::Courier).await.unwrap();
    assert!(receipts.received.is_empty());
    assert_eq!((receipts.pending, receipts.rejected), (0, 0));
    assert_eq!(courier.list(&request.mailbox(), 0).unwrap().len(), 1);

    // Bob's key opens it. Keeping the coin pending saves the wallet, then
    // deletes the entry; a later pull has nothing to do.
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.pending, 1);
    assert_eq!(receipts.rejected, 0);
    assert_eq!(bob.incoming().count(), 1);
    assert!(courier.list(&request.mailbox(), 0).unwrap().is_empty());
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (1, 0));
    nodes.flush_and_scan().await;
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(bob.balance(), Value(3));
    std::fs::remove_dir_all(dir).unwrap();
}

/// One pull lists every issued address in a single request to the courier.
#[tokio::test]
async fn a_pull_lists_every_issued_address_in_one_request() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    let lists = Arc::new(AtomicUsize::new(0));
    let counted = lists.clone();
    let url = glass_node::testing::spawn_courier_with(courier.clone(), |router| {
        router.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let counted = counted.clone();
                async move {
                    if req.method() == axum::http::Method::POST && req.uri().path() == "/list" {
                        counted.fetch_add(1, Ordering::SeqCst);
                    }
                    next.run(req).await
                }
            },
        ))
    })
    .await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let mut requests = Vec::new();
    for _ in 0..3 {
        requests.push(bob.new_request(None, None).await.unwrap());
    }
    // Two of three addresses hold a payment.
    let paid = alice
        .pay(
            vec![
                recipient(&requests[0], Some(1), None),
                recipient(&requests[2], Some(2), None),
            ],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(paid.deliveries.iter().all(|(_, d)| d.is_ok()));
    assert!(bob.wallet().addresses_issued() >= 4);

    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.pending, 2);
    assert_eq!(receipts.rejected, 0);
    assert_eq!(lists.load(Ordering::SeqCst), 1);
    nodes.flush_and_scan().await;
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        2
    );
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(lists.load(Ordering::SeqCst), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A courier over `courier` that answers a request `refuse` picks, by its
/// method and path, with the status `refuse` gives, and passes every other
/// request on.
async fn courier_refusing(
    courier: Arc<CourierStore>,
    refuse: impl Fn(&axum::http::Method, &str) -> Option<axum::http::StatusCode>
    + Clone
    + Send
    + Sync
    + 'static,
) -> String {
    glass_node::testing::spawn_courier_with(courier, move |router| {
        router.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let refused = refuse(req.method(), req.uri().path());
                async move {
                    match refused {
                        Some(status) => axum::response::IntoResponse::into_response((
                            status,
                            "refused by the test courier",
                        )),
                        None => next.run(req).await,
                    }
                }
            },
        ))
    })
    .await
}

/// A refusal of the `/list` requests `refuse` picks by their number (from
/// 0) with a `429`, the requests counted in `lists`.
fn refusing_lists(
    lists: Arc<std::sync::atomic::AtomicUsize>,
    refuse: fn(usize) -> bool,
) -> impl Fn(&axum::http::Method, &str) -> Option<axum::http::StatusCode> + Clone + Send + Sync + 'static
{
    move |method, path| {
        (*method == axum::http::Method::POST && path == "/list")
            .then(|| lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
            .filter(|&n| refuse(n))
            .map(|_| axum::http::StatusCode::TOO_MANY_REQUESTS)
    }
}

/// A refusal of the first fetch of an entry of `mailbox` with `status`.
fn refusing_a_fetch(
    mailbox: glass_core::resource::id::MailboxId,
    status: axum::http::StatusCode,
) -> impl Fn(&axum::http::Method, &str) -> Option<axum::http::StatusCode> + Clone + Send + Sync + 'static
{
    let prefix = format!("/{}/", hex::encode(mailbox.0));
    let refused = Arc::new(std::sync::atomic::AtomicBool::new(false));
    move |method, path| {
        (*method == axum::http::Method::GET
            && path.starts_with(&prefix)
            && !refused.swap(true, std::sync::atomic::Ordering::SeqCst))
        .then_some(status)
    }
}

/// Bob, with `addresses` addresses, paid 1 by Alice on the third and 2 on
/// the last, both delivered to his courier and published.
async fn bob_paid_twice(
    nodes: &mut Nodes,
    network: &Network,
    addresses: usize,
) -> (WalletService, Vec<PaymentRequest>) {
    let mut alice = fresh_wallet(network).await;
    let mut bob = fresh_wallet(network).await;
    alice.mint(Value(10)).await.unwrap();
    let mut requests = Vec::new();
    for _ in 0..addresses {
        requests.push(bob.new_request(None, None).await.unwrap());
    }
    let paid = alice
        .pay(
            vec![
                recipient(&requests[2], Some(1), None),
                recipient(&requests[addresses - 1], Some(2), None),
            ],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(paid.deliveries.iter().all(|(_, d)| d.is_ok()));
    nodes.flush_and_scan().await;
    (bob, requests)
}

fn amounts(receipts: &Receipts) -> Vec<Value> {
    receipts.received.iter().map(|r| r.amount).collect()
}

/// A courier that refuses a pull's listing partway (a `429` once the address
/// has listed its budget of mailboxes) still has the mailboxes listed before
/// the refusal pulled, and the pull returns what it took, naming the courier
/// as unfinished with the mailboxes it listed; the next pull lists from the
/// first mailbox left unlisted to the last.
#[tokio::test]
async fn a_pull_refused_partway_takes_what_was_listed_and_resumes_there() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    // The second listing request, and every other one after it, is refused.
    let lists = Arc::new(AtomicUsize::new(0));
    let url = courier_refusing(
        courier.clone(),
        refusing_lists(lists.clone(), |n| n % 2 == 1),
    )
    .await;
    let network = Network {
        courier: Some(url.clone()),
        ..nodes.network.clone()
    };
    // More addresses than one listing request names (32): one payment in
    // the first request's mailboxes, one past them.
    let (mut bob, _) = bob_paid_twice(&mut nodes, &network, 41).await;
    assert!(bob.wallet().addresses_issued() > 32);

    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(lists.load(Ordering::SeqCst), 2);
    let [partial] = &receipts.partial[..] else {
        panic!("one unfinished courier: {:?}", receipts.partial);
    };
    assert_eq!((&partial.courier, partial.listed), (&url, 32));
    // The payment's entries in the mailboxes listed were fetched.
    assert!(partial.fetched > 0);
    assert!(receipts.unreachable.is_empty());
    assert_eq!(amounts(&receipts), [Value(1)]);
    assert_eq!(bob.balance(), Value(1));
    // The next pull lists from the refused request's mailboxes to the last,
    // in the one request it takes, so it lists everything left.
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(lists.load(Ordering::SeqCst), 3);
    assert!(receipts.partial.is_empty() && receipts.unreachable.is_empty());
    assert_eq!(amounts(&receipts), [Value(2)]);
    assert_eq!(bob.balance(), Value(3));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A courier that refuses a pull's first listing request for the rate limit
/// lists nothing: the pull returns, crediting nothing, with the courier
/// unfinished, none of its mailboxes listed, and the next pull lists them.
#[tokio::test]
async fn a_pull_refused_at_its_first_listing_is_unfinished() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    let lists = Arc::new(AtomicUsize::new(0));
    let url = courier_refusing(courier.clone(), refusing_lists(lists.clone(), |n| n == 0)).await;
    let network = Network {
        courier: Some(url.clone()),
        ..nodes.network.clone()
    };
    let (mut bob, _) = bob_paid_twice(&mut nodes, &network, 4).await;

    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        receipts.partial,
        [PartialPull {
            courier: url.clone(),
            listed: 0,
            fetched: 0,
        }]
    );
    assert!(receipts.received.is_empty() && receipts.unreachable.is_empty());
    assert_eq!(lists.load(Ordering::SeqCst), 1);
    assert_eq!(bob.balance(), Value(0));
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert!(receipts.partial.is_empty() && receipts.unreachable.is_empty());
    assert_eq!(lists.load(Ordering::SeqCst), 2);
    assert_eq!(bob.balance(), Value(3));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A first listing refused for another reason fails the courier: the only
/// one, and nothing taken, so the pull returns the refusal.
#[tokio::test]
async fn a_pull_whose_only_courier_fails_at_its_first_listing_fails() {
    let mut nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    let url = courier_refusing(courier.clone(), |method, path| {
        (*method == axum::http::Method::POST && path == "/list")
            .then_some(axum::http::StatusCode::SERVICE_UNAVAILABLE)
    })
    .await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let (mut bob, _) = bob_paid_twice(&mut nodes, &network, 4).await;
    assert!(matches!(
        bob.receive(Origin::Courier).await,
        Err(Error::Courier(
            glass_wallet::courier::ClientError::Rejected { status: 503, .. }
        ))
    ));
    assert_eq!(bob.balance(), Value(0));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A fetch refused for the rate limit after an earlier entry of the same
/// pull was credited: the pull returns that credit with the courier
/// unfinished, and the next pull goes on from the mailbox whose entry was
/// refused.
#[tokio::test]
async fn a_fetch_refused_for_the_rate_limit_leaves_the_rest_to_the_next_pull() {
    let mut nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    let (mut bob, requests) = {
        let url = glass_node::testing::spawn_courier(courier.clone()).await;
        let network = Network {
            courier: Some(url),
            ..nodes.network.clone()
        };
        bob_paid_twice(&mut nodes, &network, 6).await
    };
    let url = courier_refusing(
        courier.clone(),
        refusing_a_fetch(
            requests[5].mailbox(),
            axum::http::StatusCode::TOO_MANY_REQUESTS,
        ),
    )
    .await;
    bob.set_courier(Some(url.clone())).unwrap();

    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(amounts(&receipts), [Value(1)]);
    let [partial] = &receipts.partial[..] else {
        panic!("one unfinished courier: {:?}", receipts.partial);
    };
    assert_eq!(partial.courier, url);
    assert!(partial.listed > 0);
    assert!(receipts.unreachable.is_empty());
    assert_eq!(bob.balance(), Value(1));
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(amounts(&receipts), [Value(2)]);
    assert!(receipts.partial.is_empty() && receipts.unreachable.is_empty());
    assert_eq!(bob.balance(), Value(3));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A fetch failing for another reason after an earlier entry of the same
/// pull was credited, at the only courier: the pull returns the credit, the
/// courier named unreachable.
#[tokio::test]
async fn a_fetch_failure_after_a_credit_keeps_the_credit() {
    let mut nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    let (mut bob, requests) = {
        let url = glass_node::testing::spawn_courier(courier.clone()).await;
        let network = Network {
            courier: Some(url),
            ..nodes.network.clone()
        };
        bob_paid_twice(&mut nodes, &network, 6).await
    };
    let url = courier_refusing(
        courier.clone(),
        refusing_a_fetch(
            requests[5].mailbox(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
        ),
    )
    .await;
    bob.set_courier(Some(url.clone())).unwrap();

    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(amounts(&receipts), [Value(1)]);
    assert_eq!(receipts.unreachable, [url]);
    assert!(receipts.partial.is_empty());
    assert_eq!(bob.balance(), Value(1));
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(amounts(&receipts), [Value(2)]);
    assert_eq!(bob.balance(), Value(3));
    std::fs::remove_dir_all(dir).unwrap();
}

/// Of two couriers, one refusing its first listing for the rate limit and
/// one serving a payment: the pull credits the payment with the refusing
/// courier unfinished, and the next pull goes on with that courier only,
/// sending none to the one pulled to its end, and credits what it holds.
#[tokio::test]
async fn a_rate_limited_courier_beside_a_serving_one_is_pulled_again() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    // The serving courier refuses nothing; its listings are counted.
    let served = Arc::new(AtomicUsize::new(0));
    let url = courier_refusing(courier.clone(), refusing_lists(served.clone(), |_| false)).await;
    let (_, other_store, other_dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let (mut bob, requests) = bob_paid_twice(&mut nodes, &network, 4).await;
    // The payment to the last address is held at the other courier only.
    let mailbox = requests[3].mailbox();
    for body in envelopes(&courier, &mailbox) {
        other_store.post(&mailbox, &body, unix_now()).unwrap();
    }
    for entry in courier.list(&mailbox, 0).unwrap() {
        courier.delete(&mailbox, &entry.id, 0).unwrap();
    }
    let lists = Arc::new(AtomicUsize::new(0));
    let other = courier_refusing(
        other_store.clone(),
        refusing_lists(lists.clone(), |n| n == 0),
    )
    .await;
    bob.set_collect_couriers(vec![other.clone()]);

    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(amounts(&receipts), [Value(1)]);
    assert_eq!(
        receipts.partial,
        [PartialPull {
            courier: other.clone(),
            listed: 0,
            fetched: 0,
        }]
    );
    assert!(receipts.unreachable.is_empty());
    let listed = served.load(Ordering::SeqCst);
    assert!(listed > 0);
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(amounts(&receipts), [Value(2)]);
    assert!(receipts.partial.is_empty() && receipts.unreachable.is_empty());
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(served.load(Ordering::SeqCst), listed);
    assert_eq!(lists.load(Ordering::SeqCst), 2);
    // Every courier finished: the next pull is a full one again.
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(served.load(Ordering::SeqCst), listed + 1);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(other_dir).unwrap();
}

/// A pull going on with an unfinished courier only that moves it on no
/// further (refused again before listing anything) is followed by a full
/// one, so that a courier refusing pull after pull does not keep the others
/// from being pulled.
#[tokio::test]
async fn a_continuing_pull_that_moves_nothing_on_is_followed_by_a_full_one() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    let served = Arc::new(AtomicUsize::new(0));
    let url = courier_refusing(courier.clone(), refusing_lists(served.clone(), |_| false)).await;
    let (_, other_store, other_dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let (mut bob, _) = bob_paid_twice(&mut nodes, &network, 4).await;
    let lists = Arc::new(AtomicUsize::new(0));
    // The other courier refuses its first two listings.
    let other = courier_refusing(
        other_store.clone(),
        refusing_lists(lists.clone(), |n| n < 2),
    )
    .await;
    bob.set_collect_couriers(vec![other.clone()]);

    // Full: both pulled, the other refused.
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.partial.len(), 1);
    assert_eq!(amounts(&receipts), [Value(1), Value(2)]);
    assert_eq!(
        (served.load(Ordering::SeqCst), lists.load(Ordering::SeqCst)),
        (1, 1)
    );
    // Going on with the other only, refused again: nothing moved on.
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.partial.len(), 1);
    assert_eq!(
        (served.load(Ordering::SeqCst), lists.load(Ordering::SeqCst)),
        (1, 2)
    );
    // So the next pull is a full one again, and the other finishes.
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert!(receipts.partial.is_empty() && receipts.unreachable.is_empty());
    assert_eq!(
        (served.load(Ordering::SeqCst), lists.load(Ordering::SeqCst)),
        (2, 3)
    );
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(other_dir).unwrap();
}

/// What [`deferred_ahead_of_a_payment`] sets up.
struct DeferredAhead {
    bob: WalletService,
    courier: Arc<CourierStore>,
    mailbox: glass_core::resource::id::MailboxId,
    fetches: Arc<std::sync::atomic::AtomicUsize>,
    limit: Arc<std::sync::atomic::AtomicUsize>,
    dir: std::path::PathBuf,
}

/// Bob paid 2 by Alice, the payment's mailbox holding `deferred` entries
/// ahead of it, copies of the coin's proof under a root no validator
/// attests (deferred by every pull that fetches them), at a courier that
/// answers `429` to the fetches of that mailbox past `limit`
/// (`fetches_per_pull` at first) in a pull.
async fn deferred_ahead_of_a_payment(
    nodes: &mut Nodes,
    deferred: usize,
    fetches_per_pull: usize,
) -> DeferredAhead {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (url, courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let request = bob.new_request(None, None).await.unwrap();
    let paid = alice
        .pay(
            vec![recipient(&request, Some(2), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(paid.deliveries.iter().all(|(_, d)| d.is_ok()));
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    // Copies of the coin's proof under a root no validator attests, each
    // sealed afresh: deferred by every pull that fetches them.
    let code = alice.history()[0].coin_code();
    let mut unknown = alice.coin_proof(code).await.unwrap().proof;
    let glass_core::relations::prepare::PrepareStatement::Finalised(finalisation) =
        &mut unknown.prepared.statement
    else {
        panic!("a finalised proof");
    };
    finalisation.published.root = [0xab; 32];
    let to = request.mailbox();
    let forged: Vec<_> = (0..deferred)
        .map(|_| {
            sealed(
                &request.opening,
                CoinHandoff::Coin(Box::new(unknown.clone())),
            )
        })
        .collect();
    post_ahead(&courier, &to, &forged);
    // A courier answering `429` to the fetches of the mailbox past `limit`
    // in a pull, `fetches` counting them (reset by the test between pulls).
    let fetches = Arc::new(AtomicUsize::new(0));
    let counted = fetches.clone();
    let limit = Arc::new(AtomicUsize::new(fetches_per_pull));
    let allowed = limit.clone();
    let prefix = format!("/{}/", hex::encode(to.0));
    let limited = courier_refusing(courier.clone(), move |method, path| {
        (*method == axum::http::Method::GET && path.starts_with(&prefix))
            .then(|| counted.fetch_add(1, Ordering::SeqCst))
            .filter(|&n| n >= allowed.load(Ordering::SeqCst))
            .map(|_| axum::http::StatusCode::TOO_MANY_REQUESTS)
    })
    .await;
    bob.set_courier(Some(limited.clone())).unwrap();
    DeferredAhead {
        bob,
        courier,
        mailbox: to,
        fetches,
        limit,
        dir,
    }
}

/// A mailbox whose leading entries are deferred, ahead of a payment, at a
/// courier that allows fewer fetches per pull than there are deferred
/// entries: each pull goes on from the entry whose fetch was refused, past
/// the deferred ones before it, so successive pulls reach the payment and
/// credit it; the scan after that, from the first mailbox, fetches the
/// deferred entries again.
#[tokio::test]
async fn a_pull_goes_on_past_deferred_entries_from_the_refused_one() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const DEFERRED: usize = 4;
    const FETCHES: usize = 2;
    let mut nodes = Nodes::start().await;
    let fixture = deferred_ahead_of_a_payment(&mut nodes, DEFERRED, FETCHES).await;
    let (mut bob, fetches, dir) = (fixture.bob, fixture.fetches, fixture.dir);
    async fn pull(bob: &mut WalletService, fetches: &AtomicUsize) -> Receipts {
        fetches.store(0, Ordering::SeqCst);
        bob.receive(Origin::Courier).await.unwrap()
    }

    // Each pull fetches two entries, both deferred, and goes on past them.
    for _ in 0..DEFERRED / FETCHES {
        let receipts = pull(&mut bob, &fetches).await;
        assert!(receipts.received.is_empty());
        assert_eq!(receipts.deferred, FETCHES);
        let [partial] = &receipts.partial[..] else {
            panic!("one unfinished courier: {:?}", receipts.partial);
        };
        // Stopped within the payment's mailbox, having fetched two.
        assert_eq!(partial.fetched, FETCHES);
    }
    let receipts = pull(&mut bob, &fetches).await;
    assert_eq!(amounts(&receipts), [Value(2)]);
    let mut credited = receipts;
    // Whatever entries the payment left, the scan finishes.
    while !credited.partial.is_empty() {
        credited = pull(&mut bob, &fetches).await;
    }
    assert_eq!(bob.balance(), Value(2));
    // The next scan starts from the first entry: the entries deferred
    // before are fetched again (the coin now credited, they are no longer
    // counted deferred), and the fetches run out on them as at first.
    let receipts = pull(&mut bob, &fetches).await;
    let [partial] = &receipts.partial[..] else {
        panic!("one unfinished courier: {:?}", receipts.partial);
    };
    assert_eq!(partial.fetched, FETCHES);
    assert!(receipts.received.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// The entry a pull's fetch was refused at, deleted before the next pull
/// (by another copy of the wallet, say): the next pull scans that mailbox
/// from its first entry, so the entries after it are still fetched, and
/// the payment among them credited.
#[tokio::test]
async fn a_pull_whose_refused_entry_is_gone_scans_the_mailbox_again() {
    use std::sync::atomic::Ordering;
    const DEFERRED: usize = 4;
    let mut nodes = Nodes::start().await;
    let fixture = deferred_ahead_of_a_payment(&mut nodes, DEFERRED, 2).await;
    let DeferredAhead {
        mut bob,
        courier,
        mailbox,
        fetches,
        limit,
        dir,
    } = fixture;
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.deferred, receipts.partial.len()), (2, 1));
    // The third entry, whose fetch was refused, is deleted.
    let held = courier.list(&mailbox, 0).unwrap();
    courier.delete(&mailbox, &held[2].id, 0).unwrap();
    fetches.store(0, Ordering::SeqCst);
    limit.store(usize::MAX, Ordering::SeqCst);
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(amounts(&receipts), [Value(2)]);
    assert!(receipts.partial.is_empty() && receipts.unreachable.is_empty());
    // From the first entry: the two fetched before are fetched again, then
    // the one deferred entry left and the payment's.
    assert!(fetches.load(Ordering::SeqCst) > DEFERRED - 1);
    assert_eq!(receipts.deferred, DEFERRED - 1);
    assert_eq!(bob.balance(), Value(2));
    std::fs::remove_dir_all(dir).unwrap();
}

/// An unfinished courier down on a pull going on with it alone: the pull
/// names it unreachable rather than failing, what the pull before took
/// standing, and the next pull is a full one.
#[tokio::test]
async fn an_outage_on_a_continuing_pull_is_named_not_returned() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut nodes = Nodes::start().await;
    let (url, _, dir) = nodes.courier_url().await;
    let (_, other_store, other_dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url.clone()),
        ..nodes.network.clone()
    };
    let (mut bob, _) = bob_paid_twice(&mut nodes, &network, 4).await;
    // The other courier refuses its first listing for the rate limit, and
    // is down after that.
    let lists = Arc::new(AtomicUsize::new(0));
    let counted = lists.clone();
    let other = courier_refusing(other_store.clone(), move |method, path| {
        (*method == axum::http::Method::POST && path == "/list").then(|| {
            match counted.fetch_add(1, Ordering::SeqCst) {
                0 => axum::http::StatusCode::TOO_MANY_REQUESTS,
                _ => axum::http::StatusCode::SERVICE_UNAVAILABLE,
            }
        })
    })
    .await;
    bob.set_collect_couriers(vec![other.clone()]);

    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(amounts(&receipts), [Value(1), Value(2)]);
    assert_eq!(receipts.partial.len(), 1);
    assert_eq!(receipts.pulled, [url.clone(), other.clone()]);
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.pulled, std::slice::from_ref(&other));
    assert_eq!(receipts.unreachable, std::slice::from_ref(&other));
    assert!(receipts.partial.is_empty() && receipts.received.is_empty());
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.pulled, [url, other.clone()]);
    assert_eq!(receipts.unreachable, [other]);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(other_dir).unwrap();
}

/// Anyone holding a sigil's receipt can attach it to a proof that fails. Such
/// a handoff, and an identical copy of it, are refused, and the genuine
/// handoff on that sigil, which arrives after them, is still credited.
#[tokio::test]
async fn a_junk_handoff_with_a_genuine_receipt_does_not_block_the_genuine_one() {
    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let request = bob.new_request(None, None).await.unwrap();
    alice
        .pay(
            vec![recipient(&request, Some(3), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let CoinHandoff::Pending(genuine) = alice.handoff_for(0).await.unwrap() else {
        panic!("pending until the sigil lands");
    };
    // The same sigil and receipt, and a coin that opens, under a proof
    // statement whose excluded point is not the one proved: it fails
    // verification. (The sigil anchor is not in the statement's digest.)
    let mut junk = genuine.clone();
    if let glass_core::relations::prepare::PrepareStatement::Sigil { excluded, .. } =
        &mut junk.coin.prepared.statement
    {
        excluded.anchor.root = [9; 32];
    }
    assert!(!MOCK.verify_prepared(&junk.coin.prepared));
    assert!(
        junk.coin
            .prepared
            .statement
            .pending()
            .opens(&junk.coin.coin.outgoing_leaf(), &junk.coin.opening)
    );
    // Listed before the genuine handoff, which the payer's pay posted.
    let now = unix_now();
    for age in [3, 2] {
        courier
            .post(
                &request.mailbox(),
                &sealed(&request.opening, CoinHandoff::Pending(junk.clone())),
                now - age,
            )
            .unwrap();
    }
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 2);
    assert_eq!(receipts.pending, 1);
    assert!(receipts.received.is_empty());
    let incoming: Vec<_> = bob.incoming().collect();
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0].nullifier, genuine.nullifier());
    // The refused copies and the kept coin are all deleted.
    assert!(courier.list(&request.mailbox(), 0).unwrap().is_empty());
    nodes.flush_and_scan().await;
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(bob.balance(), Value(3));
    std::fs::remove_dir_all(dir).unwrap();
}

/// The words alone restore a wallet from its encrypted backup at the
/// courier, pending sigil and all, and a stale copy of the wallet cannot
/// overwrite a newer backup.
#[tokio::test]
async fn a_wallet_is_restored_from_its_words_and_its_backup() {
    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url.clone()),
        backup: Some(url),
        ..nodes.network.clone()
    };
    let create = async || {
        WalletService::create(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap()
        .0
    };
    let restore = async |words: &str| {
        WalletService::restore(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
            words,
        )
        .await
    };
    let mut alice = create().await;
    let mut bob = create().await;
    let words = alice.wallet().mnemonic().unwrap().to_string();
    assert!(matches!(restore(&words).await, Err(Error::NoBackup)));
    alice.mint(Value(10)).await.unwrap();
    alice.new_address().await.unwrap();
    let request = bob.new_request(None, None).await.unwrap();
    alice
        .pay(
            vec![recipient(&request, Some(3), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    // The app data rides along: refused when too large, in the backup when not.
    assert!(matches!(
        alice
            .set_app_data(vec![0; glass_wallet::MAX_APP_DATA_BYTES + 1])
            .await,
        Err(Error::Wallet(WalletError::AppDataTooLarge))
    ));
    alice.set_app_data(br#"{"v":1}"#.to_vec()).await.unwrap();
    alice.back_up().await.unwrap();
    let key = alice.wallet().backup_key();
    let held = || {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        courier.backup(&key, now).unwrap().unwrap()
    };
    let first = held();
    // Nothing changed, nothing is uploaded.
    alice.back_up().await.unwrap();
    assert_eq!(held(), first);

    // Restored from the words: the same account, balance, addresses,
    // history and pending sigil with its receipt, counting two addresses
    // beyond the backup's as issued.
    let mut restored = restore(&words).await.unwrap();
    assert_eq!(restored.wallet().mnemonic(), alice.wallet().mnemonic());
    // Another copy of the wallet, of the same seed: a fresh instance, which
    // a second restore from the same words changes again.
    assert_ne!(restored.instance(), alice.instance());
    assert_ne!(
        restore(&words).await.unwrap().instance(),
        restored.instance()
    );
    assert_eq!(
        restored.wallet().pending_sigil(),
        alice.wallet().pending_sigil()
    );
    assert_eq!(restored.balance(), Value(7));
    assert_eq!(restored.app_data(), br#"{"v":1}"#);
    assert_eq!(restored.wallet().addresses_issued(), 4);
    assert_eq!(
        restored.address_at(1).unwrap(),
        alice.address_at(1).unwrap()
    );
    assert_eq!(restored.history(), alice.history());
    assert!(restored.ratchet_pending());
    assert!(restored.holds_receipt());
    assert!(matches!(
        WalletService::restore(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
            "not twelve words",
        )
        .await,
        Err(Error::Wallet(WalletError::BadMnemonic))
    ));

    // The restored wallet carries on: its sigil lands, it ratchets on it,
    // and its backup moves on.
    nodes.flush_and_scan().await;
    assert!(matches!(
        restored.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    restored.new_address().await.unwrap();
    restored.back_up().await.unwrap();
    assert_ne!(held(), first);

    // The copy left behind, moved on its own way, cannot replace that
    // backup with its own.
    alice.ratchet().await.unwrap();
    alice.mint(Value(1)).await.unwrap();
    assert!(matches!(alice.back_up().await, Err(Error::BackupConflict)));
    let again = restore(&words).await.unwrap();
    assert_eq!(
        again.wallet().addresses_issued(),
        restored.wallet().addresses_issued() + 2
    );
    assert_eq!(again.history(), restored.history());

    // A later state, opened afresh, replaces the older backup it finds.
    let storage = MemoryStorage::new();
    storage.save(&restored.wallet().to_keyfile()).await.unwrap();
    let mut reopened = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    reopened.new_address().await.unwrap();
    reopened.back_up().await.unwrap();
    let latest = restore(&words).await.unwrap();
    assert_eq!(
        latest.wallet().addresses_issued(),
        reopened.wallet().addresses_issued() + 2
    );
    assert_eq!(latest.history(), reopened.history());

    // A session uploads the backup once even when nothing changed, so the
    // courier keeps it.
    let before = held();
    let storage = MemoryStorage::new();
    storage.save(&reopened.wallet().to_keyfile()).await.unwrap();
    let mut unchanged = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    unchanged.back_up().await.unwrap();
    assert_ne!(held(), before, "uploaded again");
    let restored = restore(&words).await.unwrap();
    assert_eq!(
        restored.wallet().addresses_issued(),
        reopened.wallet().addresses_issued() + 2
    );
    assert_eq!(restored.history(), reopened.history());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A network with a courier that also keeps backups, and a payer on it
/// with 10 to pay.
async fn backed_up_pair(
    nodes: &Nodes,
) -> (
    WalletService,
    WalletService,
    Network,
    Arc<CourierStore>,
    std::path::PathBuf,
) {
    let (url, courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url.clone()),
        backup: Some(url),
        ..nodes.network.clone()
    };
    let create = async || {
        WalletService::create(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap()
        .0
    };
    let mut alice = create().await;
    alice.mint(Value(10)).await.unwrap();
    let bob = create().await;
    (alice, bob, network, courier, dir)
}

/// A copy of the wallet opened from `keyfile`, an earlier state of it,
/// that then saves `saves` times without taking anything.
async fn later_copy(network: &Network, keyfile: &[u8], saves: usize) -> WalletService {
    let storage = MemoryStorage::new();
    storage.save(keyfile).await.unwrap();
    let mut copy = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    for _ in 0..saves {
        copy.new_address().await.unwrap();
    }
    copy
}

/// A copy of the wallet that never took a noted pending handoff, saved
/// more often than the copy that took it, replaces that copy's backup only
/// after taking the coin over with its note: it then holds the coin
/// pending, credits it once its sigil lands, and a wallet restored from
/// the words alone holds it too.
#[tokio::test]
async fn replacing_an_earlier_backup_takes_over_its_noted_pending_coin() {
    let mut nodes = Nodes::start().await;
    let (mut alice, mut bob, network, courier, dir) = backed_up_pair(&nodes).await;
    let standing = bob.new_noted_request(None, None).await.unwrap();
    let index = bob.wallet().addresses_issued() - 1;
    bob.back_up().await.unwrap();
    let earlier = bob.wallet().to_keyfile();
    let note = b"kept by one copy".to_vec();
    alice
        .pay_deferred(vec![noted_to(&standing, &note)])
        .await
        .unwrap();
    let pending = alice.handoff_for(0).await.unwrap();
    assert!(matches!(pending, CoinHandoff::Pending(_)));
    post_to(&courier, &standing, &noted_handoff(pending, &note));
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().pending, 1);
    bob.back_up().await.unwrap();

    let mut copy = later_copy(&network, &earlier, 4).await;
    assert!(copy.wallet().incoming().is_empty());
    assert!(copy.wallet().revision() > bob.wallet().revision());
    copy.back_up().await.unwrap();
    assert_eq!(copy.wallet().incoming().len(), 1);
    assert_eq!(
        copy.wallet().incoming()[0].noted(),
        Some((index, note.as_slice()))
    );
    // What the courier now holds is that merged state.
    let words = copy.wallet().mnemonic().unwrap().to_string();
    let restored = WalletService::restore(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
    )
    .await
    .unwrap();
    assert_eq!(
        restored.wallet().addresses_issued(),
        copy.wallet().addresses_issued() + 2
    );
    assert_eq!(
        restored.wallet().incoming()[0].noted(),
        Some((index, note.as_slice()))
    );
    // Taken over once: the next upload has nothing more to take.
    copy.new_address().await.unwrap();
    copy.back_up().await.unwrap();
    assert_eq!(copy.wallet().incoming().len(), 1);

    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    copy.receive(Origin::Courier).await.unwrap();
    assert_eq!(copy.balance(), Value(3));
    assert!(copy.wallet().incoming().is_empty());
    assert_eq!(
        copy.wallet().note(&alice.history()[0].coin),
        Some(note.as_slice())
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A copy whose incoming queue has no room for the noted pending coin of
/// the earlier backup it would replace leaves that backup in place and says
/// why; once its own pending coins have landed, the next upload takes the
/// coin over and replaces it.
#[tokio::test]
async fn a_backup_holding_a_noted_pending_coin_waits_for_room_to_take_it_over() {
    let mut nodes = Nodes::start().await;
    let (mut alice, mut bob, network, courier, dir) = backed_up_pair(&nodes).await;
    let standing = bob.new_noted_request(None, None).await.unwrap();
    let index = bob.wallet().addresses_issued() - 1;
    bob.back_up().await.unwrap();
    let earlier = bob.wallet().to_keyfile();
    let note = b"waits for room".to_vec();
    alice
        .pay_deferred(vec![noted_to(&standing, &note)])
        .await
        .unwrap();
    let pending = alice.handoff_for(0).await.unwrap();
    post_to(&courier, &standing, &noted_handoff(pending, &note));
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().pending, 1);
    bob.back_up().await.unwrap();

    // The copy fills its queue with coins from another payer.
    let mut copy = later_copy(&network, &earlier, 0).await;
    let mut carol = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap()
    .0;
    carol.mint(Value(100)).await.unwrap();
    let mut paid = Vec::new();
    for _ in 0..glass_wallet::INCOMING_KEPT {
        let request = copy.new_request(None, None).await.unwrap();
        paid.push(recipient(&request, Some(1), None));
    }
    carol.pay(paid, Duration::ZERO, |_| async {}).await.unwrap();
    copy.receive(Origin::Courier).await.unwrap();
    assert_eq!(copy.wallet().incoming().len(), glass_wallet::INCOMING_KEPT);
    assert!(copy.wallet().revision() > bob.wallet().revision());

    let key = copy.wallet().backup_key();
    let held = || courier.backup(&key, unix_now()).unwrap().unwrap();
    let before = held();
    assert!(matches!(
        copy.back_up().await,
        Err(Error::BackupAwaitsIncoming)
    ));
    assert_eq!(held(), before);
    assert!(copy.wallet().incoming().iter().all(|i| i.noted().is_none()));

    // Its coins land and are credited: now there is room.
    nodes.flush_and_scan().await;
    copy.receive(Origin::Courier).await.unwrap();
    assert!(copy.wallet().incoming().is_empty());
    copy.back_up().await.unwrap();
    assert_ne!(held(), before);
    assert_eq!(
        copy.wallet().incoming()[0].noted(),
        Some((index, note.as_slice()))
    );
    copy.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        copy.balance(),
        Value(glass_wallet::INCOMING_KEPT as u64 + 3)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// Both copies hold the same pending handoff of a coin to an issued
/// address, whose note is uncommitted: the one that took it with its note
/// backs up, and the other, holding it with no note, takes the note over
/// before it replaces that backup, so its restore and its credit have the
/// note. Held there with another note, it keeps its own.
#[tokio::test]
async fn a_backup_takeover_gives_a_note_to_the_same_candidate_held_without_one() {
    for theirs_only in [true, false] {
        let mut nodes = Nodes::start().await;
        let (mut alice, mut bob, network, courier, dir) = backed_up_pair(&nodes).await;
        let plain = bob.new_request(None, None).await.unwrap();
        bob.back_up().await.unwrap();
        let earlier = bob.wallet().to_keyfile();
        let note = b"the refund request".to_vec();
        alice
            .pay_deferred(vec![noted_to(&plain, &note)])
            .await
            .unwrap();
        let pending = alice.handoff_for(0).await.unwrap();
        post_to(&courier, &plain, &noted_handoff(pending.clone(), &note));
        assert_eq!(bob.receive(Origin::Courier).await.unwrap().pending, 1);
        bob.back_up().await.unwrap();

        let mut copy = later_copy(&network, &earlier, 0).await;
        let own = b"another note".to_vec();
        let message = if theirs_only {
            CourierMessage::Handoff { handoff: pending }
        } else {
            noted_handoff(pending, &own)
        };
        post_to(&courier, &plain, &message);
        assert_eq!(copy.receive(Origin::Courier).await.unwrap().pending, 1);
        for _ in 0..4 {
            copy.new_address().await.unwrap();
        }
        copy.back_up().await.unwrap();
        let expected = if theirs_only { &note } else { &own };
        assert_eq!(
            copy.wallet().incoming()[0].note.as_deref(),
            Some(expected.as_slice()),
            "{theirs_only}"
        );
        assert_eq!(copy.wallet().incoming().len(), 1);
        let words = copy.wallet().mnemonic().unwrap().to_string();
        let restored = WalletService::restore(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
            &words,
        )
        .await
        .unwrap();
        assert_eq!(
            restored.wallet().incoming()[0].note.as_deref(),
            Some(expected.as_slice())
        );
        nodes.flush_and_scan().await;
        copy.receive(Origin::Courier).await.unwrap();
        assert_eq!(copy.balance(), Value(3));
        assert_eq!(
            copy.wallet().note(&alice.history()[0].coin),
            Some(expected.as_slice())
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// A pending handoff of a coin to an issued address taken bare, then a
/// duplicate of it with a note: the candidate takes the note, saved before
/// the duplicate's entry is deleted (a save that fails leaves the entry for
/// the next pull), and the coin is credited with it once its sigil lands.
#[tokio::test]
async fn a_noted_duplicate_handoff_gives_its_note_to_the_candidate_taken_bare() {
    let mut nodes = Nodes::start().await;
    let (mut alice, bob, network, courier, dir) = noted_pair(&nodes).await;
    let mut bob = bob;
    let plain = bob.new_request(None, None).await.unwrap();
    let storage = FailNextSaveStorage::default();
    bob = storage.open(&network, &bob.wallet().to_keyfile()).await;
    let note = b"the refund request".to_vec();
    alice
        .pay_deferred(vec![noted_to(&plain, &note)])
        .await
        .unwrap();
    let coin = alice.history()[0].coin;
    let pending = alice.handoff_for(0).await.unwrap();
    post_to(
        &courier,
        &plain,
        &CourierMessage::Handoff {
            handoff: pending.clone(),
        },
    );
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().pending, 1);
    assert_eq!(bob.wallet().incoming()[0].note, None);

    post_to(&courier, &plain, &noted_handoff(pending, &note));
    let mailbox = plain.mailbox();
    storage.fail_next(false);
    assert!(matches!(
        bob.receive(Origin::Courier).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(courier.list(&mailbox, unix_now()).unwrap().len(), 1);
    assert_eq!(bob.wallet().incoming()[0].note, None);
    bob.receive(Origin::Courier).await.unwrap();
    assert!(courier.list(&mailbox, unix_now()).unwrap().is_empty());
    assert_eq!(bob.wallet().incoming().len(), 1);
    assert_eq!(bob.wallet().note(&coin), Some(note.as_slice()));
    let stored =
        glass_wallet::Wallet::from_keyfile(&storage.stored.load().await.unwrap().unwrap()).unwrap();
    assert_eq!(stored.note(&coin), Some(note.as_slice()));

    nodes.flush_and_scan().await;
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(bob.wallet().note(&coin), Some(note.as_slice()));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A bare coin to an issued address, handed over under its finalisation
/// after its sender paid again, is credited with the note of its noted
/// pending handoff.
#[tokio::test]
async fn a_bare_coin_handed_over_after_a_later_payment_keeps_its_candidates_note() {
    let mut nodes = Nodes::start().await;
    let (mut alice, mut bob, _network, courier, dir) = noted_pair(&nodes).await;
    let plain = bob.new_request(None, None).await.unwrap();
    let other = bob.new_request(None, None).await.unwrap();
    let note = b"kept from the candidate".to_vec();
    alice
        .pay_deferred(vec![noted_to(&plain, &note)])
        .await
        .unwrap();
    let coin = alice.history()[0].coin;
    let pending = alice.handoff_for(0).await.unwrap();
    post_to(&courier, &plain, &noted_handoff(pending, &note));
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().pending, 1);
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    alice
        .pay_deferred(vec![recipient(&other, Some(1), None)])
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let CoinHandoff::Coin(later) = alice.handoff_for(0).await.unwrap() else {
        panic!("proven once ratcheted on");
    };
    assert!(later.landing.is_none(), "under its finalisation");
    post_to(
        &courier,
        &plain,
        &CourierMessage::Handoff {
            handoff: CoinHandoff::Coin(later),
        },
    );
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(bob.balance(), Value(3));
    assert!(bob.wallet().incoming().is_empty());
    assert_eq!(bob.wallet().note(&coin), Some(note.as_slice()));
    std::fs::remove_dir_all(dir).unwrap();
}

/// What a backup takeover takes: a noted pending coin the copy has not
/// credited, and not one it has (the pending intake refuses it), nor a
/// pending coin with no note.
#[tokio::test]
async fn a_backup_takeover_skips_credited_and_un_noted_pending_coins() {
    let mut nodes = Nodes::start().await;
    let (mut alice, mut bob, network, courier, dir) = backed_up_pair(&nodes).await;
    let standing = bob.new_noted_request(None, None).await.unwrap();
    let plain = bob.new_request(None, None).await.unwrap();
    let index = bob.wallet().addresses_issued() - 2;
    bob.back_up().await.unwrap();
    let earlier = bob.wallet().to_keyfile();
    let (credited, taken) = (b"credited by the copy".to_vec(), b"taken over".to_vec());
    alice
        .pay_deferred(vec![
            noted_to(&standing, &credited),
            noted_to(&standing, &taken),
            recipient(&plain, Some(3), None),
        ])
        .await
        .unwrap();
    for (id, to, note) in [
        (0, &standing, Some(&credited)),
        (1, &standing, Some(&taken)),
        (2, &plain, None),
    ] {
        let pending = alice.handoff_for(id).await.unwrap();
        let message = match note {
            Some(note) => noted_handoff(pending, note),
            None => CourierMessage::Handoff { handoff: pending },
        };
        post_to(&courier, to, &message);
    }
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().pending, 3);
    bob.back_up().await.unwrap();

    // The copy credits the first coin from its noted proof, then saves
    // more often than the copy that took the three.
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let mut copy = later_copy(&network, &earlier, 0).await;
    let proof = alice.handoff_for(0).await.unwrap();
    post_to(&courier, &standing, &noted_handoff(proof, &credited));
    copy.receive(Origin::Courier).await.unwrap();
    assert_eq!(copy.balance(), Value(3));
    for _ in 0..4 {
        copy.new_address().await.unwrap();
    }
    assert!(copy.wallet().revision() > bob.wallet().revision());
    copy.back_up().await.unwrap();
    let held: Vec<_> = copy
        .wallet()
        .incoming()
        .iter()
        .map(|i| (i.pending.coin.coin.seed, i.noted()))
        .collect();
    assert_eq!(
        held,
        vec![(alice.history()[1].coin, Some((index, taken.as_slice())))]
    );
    copy.receive(Origin::Courier).await.unwrap();
    assert_eq!(copy.balance(), Value(6));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A device lost after its sigil reached the publisher and before the
/// wallet's next backup is restored with that sigil: the backup is uploaded
/// before the sigil is submitted.
#[tokio::test]
async fn a_backup_holds_a_sigil_before_the_publisher_does() {
    let mut nodes = Nodes::start().await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let network = Network {
        backup: Some(url),
        ..nodes.network.clone()
    };
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    let (mut alice, _) = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap();
    let words = alice.wallet().mnemonic().unwrap().to_string();
    alice.mint(Value(10)).await.unwrap();
    alice.back_up().await.unwrap();
    alice
        .pay(
            vec![recipient(&to, Some(3), Some(Destination::FileDownload))],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let signed = *alice.wallet().pending_sigil().unwrap();
    // The device is lost here: nothing more is backed up.
    drop(alice);
    let mut restored = WalletService::restore(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
    )
    .await
    .unwrap();
    assert_eq!(restored.wallet().pending_sigil(), Some(&signed));
    assert_eq!(restored.history().len(), 1);
    assert_eq!(restored.balance(), Value(7));
    // It sends the same sigil again and carries on.
    assert!(restored.publish().await.unwrap().resubmitted);
    nodes.flush_and_scan().await;
    assert!(matches!(
        restored.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A wallet restored from a backup made before its last sigil landed
/// cannot sign: its next key is spent. It says so, rather than that a range
/// proof failed, and signs nothing.
#[tokio::test]
async fn a_wallet_restored_from_a_stale_backup_says_so() {
    let mut nodes = Nodes::start().await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let network = Network {
        backup: Some(url),
        ..nodes.network.clone()
    };
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    let pay = |amount| {
        vec![recipient(
            &to,
            Some(amount),
            Some(Destination::FileDownload),
        )]
    };

    let (mut carol, _) = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap();
    let words = carol.wallet().mnemonic().unwrap().to_string();
    carol.mint(Value(10)).await.unwrap();
    carol.back_up().await.unwrap();
    // It pays with no backup courier in reach, and the sigil lands.
    let storage = MemoryStorage::new();
    storage.save(&carol.wallet().to_keyfile()).await.unwrap();
    drop(carol);
    let mut carol = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    carol
        .pay(pay(3), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    drop(carol);

    let mut stale = WalletService::restore(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
    )
    .await
    .unwrap();
    assert!(!stale.ratchet_pending());
    assert_eq!(stale.balance(), Value(10));
    let refused = stale
        .pay(pay(1), Duration::from_secs(1), |_| async {})
        .await;
    assert!(
        matches!(refused, Err(Error::StaleWallet)),
        "{:?}",
        refused.err()
    );
    // Nothing was signed, and the coin was unmade.
    assert!(!stale.ratchet_pending());
    assert!(stale.history().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// Two wallets that are contacts of each other, on one courier: `bob` has
/// introduced himself to `alice`'s public card and she accepted. Returns
/// each one's id for the other.
async fn befriend(alice: &mut WalletService, bob: &mut WalletService) -> (u32, u32) {
    let card = bob.public_card().await.unwrap();
    let alices_id = alice.add_contact("bob".into(), &card).await.unwrap();
    assert!(alice.contact(alices_id).unwrap().pending);
    introduce(alice, alices_id).await;
    bob.receive(Origin::Courier).await.unwrap();
    let from = alice.contact(alices_id).unwrap().mine[0];
    let [introduction] = bob.introductions() else {
        panic!("one introduction");
    };
    // It carries the card Alice issued for Bob.
    assert_eq!(
        introduction.card.mailbox(),
        alice.opening_at(from).unwrap().mailbox()
    );
    let address = introduction.card.mailbox();
    let bobs_id = bob
        .accept_introduction(address, "alice".into())
        .await
        .unwrap();
    assert!(bob.introductions().is_empty());
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(alices_id).unwrap().pending);
    (alices_id, bobs_id)
}

/// The envelopes in the mailbox `mailbox`.
fn envelopes(
    courier: &CourierStore,
    mailbox: &glass_core::resource::id::MailboxId,
) -> Vec<Vec<u8>> {
    courier
        .list(mailbox, 0)
        .unwrap()
        .iter()
        .map(|e| courier.fetch(mailbox, &e.id, 0).unwrap().unwrap())
        .collect()
}

/// Post `bodies` to the mailbox `mailbox` ahead of the entries it holds.
/// The courier lists entries in the order they were posted, so those are
/// taken out and posted again after `bodies`.
fn post_ahead(
    courier: &CourierStore,
    mailbox: &glass_core::resource::id::MailboxId,
    bodies: &[Vec<u8>],
) {
    let held = envelopes(courier, mailbox);
    for entry in courier.list(mailbox, 0).unwrap() {
        courier.delete(mailbox, &entry.id, 0).unwrap();
    }
    for body in bodies.iter().chain(&held) {
        courier.post(mailbox, body, unix_now()).unwrap();
    }
}

/// A recipient of `to` that is told who paid.
fn tell(to: &PaymentRequest, amount: Option<u64>) -> Recipient {
    Recipient {
        tell_sender: true,
        intent: None,
        note: None,
        ..recipient(to, amount, None)
    }
}

async fn contact_fixture() -> (Nodes, Arc<CourierStore>, std::path::PathBuf, Network) {
    let nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    (nodes, courier, dir, network)
}

/// A payment a contact told its payee about names that contact in the
/// payee's history, kept with the coin: for a coin kept pending and credited
/// once its sigil lands, and after a reload. An untold payment, and one from
/// someone who is no contact, name nobody.
#[tokio::test]
async fn a_told_payment_names_its_payer_once_credited_and_after_a_reload() {
    let (mut nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    carol.mint(Value(10)).await.unwrap();
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    let to = alice.contact_card(alices_id).unwrap();
    // Told, and taken pending: credited only once the sigil lands.
    alice
        .pay(vec![tell(&to, Some(3))], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.received.len()), (1, 0));
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    let [received] = &receipts.received[..] else {
        panic!("the told coin, credited");
    };
    assert_eq!(received.from, Some(bobs_id));
    // Untold, to the same card; and anonymous, from Carol, who is no
    // contact, to Bob's public card.
    alice
        .pay(
            vec![recipient(&to, Some(2), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let public = bob.public_card().await.unwrap();
    carol
        .pay(
            vec![recipient(&public, Some(1), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    carol.ratchet().await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let payers = |bob: &WalletService| {
        let mut payers: Vec<_> = bob
            .history()
            .iter()
            .filter(|t| t.direction == Direction::Received)
            .map(|t| (t.amount.0, bob.payer(t).map(|c| c.id)))
            .collect();
        payers.sort();
        payers
    };
    assert_eq!(
        payers(&bob),
        [(1, None), (2, None), (3, Some(bobs_id))],
        "only the told payment names its payer"
    );
    let reloaded = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    assert_eq!(payers(&reloaded), payers(&bob), "kept with the coin");
    // Once the contact is removed, nobody is named.
    bob.remove_contact(bobs_id).await.unwrap();
    assert!(payers(&bob).iter().all(|(_, payer)| payer.is_none()));
    std::fs::remove_dir_all(dir).unwrap();
}

/// Only a told payment names its payer. An attached card shows who
/// delivered that copy of the handoff, not who spent the coin: anyone
/// holding the handoff can post it again with a card of their own. So a
/// payment that carried a card names nobody, even once the payee adds the
/// card's holder; a told handoff posted again with another card keeps its
/// told payer; and once that contact is removed, nobody is named.
#[tokio::test]
async fn an_attached_card_never_names_a_payer() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let carol = fresh_wallet(&network).await;
    let mut dave = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    dave.mint(Value(10)).await.unwrap();
    let hrp = Chain::Local.hrp();
    let received = |bob: &WalletService, amount: u64| {
        bob.history()
            .iter()
            .find(|t| t.direction == Direction::Received && t.amount == Value(amount))
            .cloned()
            .unwrap()
    };
    let payer = |bob: &WalletService, amount: u64| {
        bob.payer(&received(bob, amount)).map(|contact| contact.id)
    };

    // Dave, no contact, pays Bob's request with his card attached: the card
    // is kept to add Dave from, and names nobody, before or after.
    dave.set_share_card(true).await.unwrap();
    let request = bob.new_request(Some(Value(4)), None).await.unwrap();
    let paid = dave
        .pay(
            vec![recipient(&request, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    settle(&mut nodes, &mut dave, &network, paid.ids[0]).await;
    bob.receive(Origin::Courier).await.unwrap();
    let attached = bob.payer_card(received(&bob, 4).id).unwrap();
    assert_eq!(payer(&bob, 4), None);
    let daves = bob.add_contact("dave".into(), &attached).await.unwrap();
    assert_eq!(payer(&bob, 4), None, "the card's holder is not the payer");
    let reloaded = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    assert_eq!(payer(&reloaded, 4), None, "nor after a reload");

    // Alice, a contact, tells Bob she paid; the same coin then comes again,
    // posted by Carol with her own card, which Bob adds Carol from. Alice
    // stays the payer.
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    let to = alice.contact_card(alices_id).unwrap();
    let paid = alice
        .pay(vec![tell(&to, Some(3))], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    let key = bob
        .wallet()
        .mailbox_key(bob.wallet().index_of_mailbox(to.mailbox()).unwrap());
    let handoff = envelopes(&courier, &to.mailbox())
        .iter()
        .find_map(|envelope| {
            match glass_wallet::message::open_message(hrp, &to.opening, &key, None, envelope) {
                Some(CourierMessage::AttributedHandoff { handoff, .. }) => Some(handoff),
                _ => None,
            }
        })
        .expect("the told handoff");
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(payer(&bob, 3), Some(bobs_id));
    let card = card_at(&carol, 0);
    let carded = glass_wallet::message::seal_message(
        hrp,
        &to.opening,
        Some(&carol.wallet().mailbox_key(0)),
        &CourierMessage::CardedHandoff {
            handoff,
            card: Box::new(card.clone()),
            attribution: Vec::new(),
        },
    )
    .unwrap();
    courier.post(&to.mailbox(), &carded, unix_now()).unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        bob.payer_card(received(&bob, 3).id).unwrap().mailbox(),
        card.mailbox()
    );
    let carols = bob.add_contact("carol".into(), &card).await.unwrap();
    assert_eq!(payer(&bob, 3), Some(bobs_id), "the told payer stays");

    // With the told contact removed, nobody is named: not Carol, whose card
    // came with a copy she posted.
    bob.remove_contact(bobs_id).await.unwrap();
    assert_eq!(payer(&bob, 3), None);
    assert!(bob.contact(carols).is_ok() && bob.contact(daves).is_ok());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A contact is introduced through a public card and accepted, asks the
/// other to pay, and is paid, the payer telling who paid.
#[tokio::test]
async fn contacts_introduce_each_other_request_and_pay() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    // Bob's public card is any-amount, stable until it is rotated.
    let card = bob.public_card().await.unwrap();
    assert_eq!(card.amount, None);
    assert_eq!(bob.public_card().await.unwrap().mailbox(), card.mailbox());
    // The introduction is anonymous, to Bob's public card.
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    assert_eq!(alice.contact(alices_id).unwrap().name, "bob");
    assert_eq!(bob.contact(bobs_id).unwrap().name, "alice");
    // Each one's contact is the other's current card.
    assert_ne!(
        alice.contact_card(alices_id).unwrap().mailbox(),
        card.mailbox()
    );
    assert_eq!(
        alice.contact_card(alices_id).unwrap().mailbox(),
        bob.opening_at(bob.contact(bobs_id).unwrap().my_card())
            .unwrap()
            .mailbox()
    );

    // Bob asks Alice for 7, authenticated, and she lists it with his name.
    let request = bob
        .send_contact_request(bobs_id, Some(Value(7)), Some("lunch".into()))
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let [listed] = &alice.requests()[..] else {
        panic!("one request");
    };
    assert_eq!(listed.request, request);
    assert_eq!(alice.contact(listed.from).unwrap().name, "bob");
    // Pulling again lists it once.
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.requests().len(), 1);

    // Alice pays it, telling Bob. The handoff opens with Bob's key, and
    // Bob can also check its attribution against Alice's card for him.
    // The request is settled and deleted from Alice's courier mailbox.
    alice
        .pay(vec![tell(&request, None)], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert!(alice.requests().is_empty());
    let hrp = Chain::Local.hrp();
    let index = bob.wallet().index_of_mailbox(request.mailbox()).unwrap();
    let key = bob.wallet().mailbox_key(index);
    let alices_card_key = alice
        .wallet()
        .mailbox_key(alice.contact(alices_id).unwrap().my_card())
        .derive_pubkey();
    let [envelope] = &envelopes(&courier, &request.mailbox())[..] else {
        panic!("one handoff");
    };
    let open =
        |sender| glass_wallet::message::open_message(hrp, &request.opening, &key, sender, envelope);
    let Some(CourierMessage::AttributedHandoff {
        handoff,
        attribution,
    }) = open(None)
    else {
        panic!("a recoverable handoff with attribution");
    };
    assert!(glass_wallet::message::verifies_attribution(
        hrp,
        request.mailbox(),
        &key,
        &alices_card_key,
        &handoff,
        &attribution,
    ));
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (1, 0));
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();

    // Paid without telling, the handoff is anonymous, and Bob takes it too.
    let second = bob
        .send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    alice
        .pay(
            vec![recipient(&second, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let index = bob.wallet().index_of_mailbox(second.mailbox()).unwrap();
    let key = bob.wallet().mailbox_key(index);
    let [envelope] = &envelopes(&courier, &second.mailbox())[..] else {
        panic!("one handoff");
    };
    assert!(
        glass_wallet::message::open_message(hrp, &second.opening, &key, None, envelope).is_some()
    );
    assert!(
        glass_wallet::message::open_message(
            hrp,
            &second.opening,
            &key,
            Some(&alices_card_key),
            envelope
        )
        .is_none()
    );
    // The first coin landed meanwhile, and is credited with this pull.
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.received.len()), (1, 1));
    // A contact that has not accepted yet cannot be sent an authenticated
    // message, so a cancellation is refused.
    let carol = fresh_wallet(&network).await;
    let mut dave = fresh_wallet(&network).await;
    let pending = dave
        .add_contact("carol".into(), &card_at(&carol, 0))
        .await
        .unwrap();
    assert!(matches!(
        dave.cancel_contact_request(pending, [0; 32]).await,
        Err(Error::ContactPending(_))
    ));
    std::fs::remove_dir_all(dir).unwrap();
}

/// The flow that once lost a request: Alice shows Bob an any-amount request
/// with no message, which names no more than a card does, and Bob pastes it
/// into Add contact. It is refused as a card, rather than making a contact
/// whose requests would go, as introductions, to an address Alice reads none
/// on. Her public card is the card to add, and Bob's request reaches her.
#[tokio::test]
async fn a_payment_request_pasted_as_a_card_is_refused_so_no_request_is_lost() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;

    let shown = alice.new_request(None, None).await.unwrap();
    assert!(shown.amount.is_none() && shown.memo.is_none() && !shown.card);
    assert!(matches!(
        bob.add_contact("alice".into(), &shown).await,
        Err(Error::NotACard)
    ));
    assert!(bob.contacts().is_empty());

    // What the refusal spares Bob: an introduction posted to the request's
    // address, as such a contact's request would be, is never listed.
    bob.new_request(None, None).await.unwrap();
    let index = bob.wallet().addresses_issued() - 1;
    glass_wallet::courier::CourierClient::with_transport(
        shown.courier.as_ref().unwrap(),
        ReqwestTransport::shared(),
        Chain::Local.hrp(),
    )
    .unwrap()
    .post(
        &shown.opening,
        &sealed_introduction(&bob, index, &shown.opening),
    )
    .await
    .unwrap();
    let _ = alice.receive(Origin::Courier).await;
    assert!(alice.introductions().is_empty());

    let card = alice.public_card().await.unwrap();
    assert!(card.card);
    let id = bob.add_contact("alice".into(), &card).await.unwrap();
    let asked = bob
        .send_contact_request(id, Some(Value(3)), Some("tickets".into()))
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let [introduction] = alice.introductions() else {
        panic!("one introduction");
    };
    assert_eq!(introduction.requests[0].request, asked);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Signing a card again with another courier, as the browser's
/// `with_courier` does, keeps it a card: the mark is signed again with every
/// other term, so another wallet adds it as a contact, collected at the new
/// courier. A request keeps its amount and memo the same way.
#[tokio::test]
async fn a_card_signed_again_with_another_courier_is_still_a_card() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let elsewhere = Some("https://courier.example".to_string());
    let card = bob.public_card().await.unwrap();
    let moved = bob
        .resign(&PaymentRequest {
            courier: elsewhere.clone(),
            ..card.clone()
        })
        .unwrap();
    assert_eq!(
        (moved.card, moved.mailbox(), &moved.courier),
        (true, card.mailbox(), &elsewhere)
    );
    // As the browser passes it on, in text.
    let moved = alice.parse_request(&moved.encode().unwrap()).unwrap();
    let id = alice.add_contact("bob".into(), &moved).await.unwrap();
    assert_eq!(alice.contact_card(id).unwrap().courier, elsewhere);

    let request = bob
        .new_request(Some(Value(5)), Some("rent".into()))
        .await
        .unwrap();
    let moved = bob
        .resign(&PaymentRequest {
            courier: elsewhere.clone(),
            ..request.clone()
        })
        .unwrap();
    assert_eq!(
        (
            moved.amount,
            moved.memo.as_deref(),
            moved.card,
            moved.courier
        ),
        (Some(Value(5)), Some("rent"), false, elsewhere)
    );
    assert_ne!(moved.nonce, request.nonce);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A request to a pending contact sent while its cards named one courier is
/// collected there after the courier changes again, also once a later
/// request named another: the acceptance posted to the introduction's card,
/// and the payment to the request, both arrive. A request's address is
/// collected where it named whatever came of the request, and only there:
/// a later request's address is not collected at an earlier one's courier.
#[tokio::test]
async fn a_pending_contacts_request_is_collected_where_it_named() {
    let (nodes, a_store, dir, network) = contact_fixture().await;
    let (b, b_store, dir_b) = nodes.courier_url().await;
    let (c, _c_store, dir_c) = nodes.courier_url().await;
    let (d, _d_store, dir_d) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    // Alice adds Bob at the first courier, moves his cards to the second,
    // asks him, moves them to a third, asks again, and moves them to a
    // fourth.
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    alice
        .set_contacts_courier(Some(id), Some(b.clone()))
        .await
        .unwrap();
    let request = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    assert_eq!(request.courier, Some(b.clone()));
    alice
        .set_contacts_courier(Some(id), Some(c.clone()))
        .await
        .unwrap();
    let later = alice.send_contact_request(id, None, None).await.unwrap();
    assert_eq!(later.courier, Some(c.clone()));
    alice
        .set_contacts_courier(Some(id), Some(d.clone()))
        .await
        .unwrap();

    // Bob accepts: his update goes to the courier the introduction's card
    // named, the second or the third, where Alice still collects her card for
    // him, and he pays the first request at the second.
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    bob.accept_introduction(card, "alice".into()).await.unwrap();
    assert!(bob.requests().iter().any(|r| r.request == later));
    bob.pay(
        vec![recipient(&request, None, None)],
        Duration::ZERO,
        |_| async {},
    )
    .await
    .unwrap();
    assert_eq!(b_store.list(&request.mailbox(), 0).unwrap().len(), 1);
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    assert_eq!(alice.incoming().count(), 1);
    assert!(b_store.list(&request.mailbox(), 0).unwrap().is_empty());
    assert!(b_store.list(&card, 0).unwrap().is_empty());

    // Erin asks Frank, an accepted contact, at the first courier and takes
    // it back, moves his cards to the second and asks again. Frank pays the
    // first before hearing of the cancellation, and the second at the
    // second.
    let mut erin = fresh_wallet(&network).await;
    let mut frank = fresh_wallet(&network).await;
    frank.mint(Value(10)).await.unwrap();
    let (erins, _) = befriend(&mut erin, &mut frank).await;
    let first = erin
        .send_contact_request(erins, Some(Value(1)), None)
        .await
        .unwrap();
    assert_eq!(first.courier, network.courier);
    erin.cancel_contact_request(erins, first.request_hash().unwrap())
        .await
        .unwrap();
    erin.set_contacts_courier(Some(erins), Some(b.clone()))
        .await
        .unwrap();
    let second = erin
        .send_contact_request(erins, Some(Value(1)), None)
        .await
        .unwrap();
    assert_eq!(second.courier, Some(b.clone()));
    frank
        .pay(
            vec![
                recipient(&first, None, None),
                recipient(&second, None, None),
            ],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert_eq!(a_store.list(&first.mailbox(), 0).unwrap().len(), 1);
    // The cancelled request's payment arrives at the courier it named, and
    // the later one's at its own.
    erin.receive(Origin::Courier).await.unwrap();
    assert_eq!(erin.incoming().count(), 2);
    assert!(a_store.list(&first.mailbox(), 0).unwrap().is_empty());
    assert!(b_store.list(&second.mailbox(), 0).unwrap().is_empty());

    // Erin asks once more at the first courier and leaves it open. The
    // second request's address is still not collected there: a stray
    // message for it at the first courier is not taken.
    erin.set_contacts_courier(Some(erins), network.courier.clone())
        .await
        .unwrap();
    erin.send_contact_request(erins, None, None).await.unwrap();
    erin.set_contacts_courier(Some(erins), Some(b.clone()))
        .await
        .unwrap();
    let stray = glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        &second.opening,
        None,
        &CourierMessage::Introduction {
            card: frank.public_card().await.unwrap(),
            request: None,
            attribution: Vec::new(),
        },
    )
    .unwrap();
    a_store.post(&second.mailbox(), &stray, unix_now()).unwrap();
    let receipts = erin.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 0);
    assert_eq!(a_store.list(&second.mailbox(), 0).unwrap().len(), 1);
    for dir in [dir, dir_b, dir_c, dir_d] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// The request an accepted introduction carried stays payable after the
/// public card it came to is rotated: a later session still lists it from
/// the retired card's mailbox, while an unknown card's introduction posted
/// there is refused, and so is a fresh request under the contact's card.
#[tokio::test]
async fn an_accepted_request_survives_rotating_the_public_card() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let request = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    assert_eq!(bob.requests().len(), 1);
    bob.rotate_public_card().await.unwrap();
    // Carol still holds the retired card.
    let carols = carol.add_contact("bob".into(), &public).await.unwrap();
    carol
        .send_contact_request(carols, None, None)
        .await
        .unwrap();
    // Alice, who has not heard of the acceptance, asks again under the card
    // Bob accepted: a request he never listed.
    let fresh = alice.send_contact_request(id, None, None).await.unwrap();
    assert_eq!(courier.list(&public.mailbox(), 0).unwrap().len(), 3);

    let mut bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 2);
    assert!(bob.requests().iter().all(|r| r.request != fresh));
    assert!(bob.introductions().is_empty());
    let [listed] = &bob.requests()[..] else {
        panic!("the accepted request is listed");
    };
    assert_eq!(listed.request, request);
    assert_eq!(listed.from, alices);
    assert_eq!(courier.list(&public.mailbox(), 0).unwrap().len(), 1);
    // It is payable, and paying it deals with its entry.
    bob.pay(
        vec![recipient(&request, None, None)],
        Duration::ZERO,
        |_| async {},
    )
    .await
    .unwrap();
    assert!(bob.requests().is_empty());
    assert!(courier.list(&public.mailbox(), 0).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// Alice introduces herself to Bob's public card with a request, which Bob
/// accepts. Returns Bob's public card, Alice's request and Bob's id for her.
async fn accept_a_request(
    alice: &mut WalletService,
    bob: &mut WalletService,
) -> (PaymentRequest, PaymentRequest, u32) {
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let request = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    assert_eq!(bob.wallet().contacts().open_requests().count(), 1);
    (public, request, alices)
}

/// An accepted request outlives any number of newer requests: after more
/// than the settled history holds, all open, and a rotation of the public
/// card it came to, a reopened wallet still lists it and keeps its entry.
#[tokio::test]
async fn an_accepted_request_outlives_the_request_history() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (public, request, alices) = accept_a_request(&mut alice, &mut bob).await;
    let hash = request.request_hash().unwrap();
    let [entry] = &courier.list(&public.mailbox(), 0).unwrap()[..] else {
        panic!("the accepted request's entry");
    };
    let entry = entry.id;
    // Two contacts ask 102 times, within what a mailbox holds each.
    for _ in 0..2 {
        let mut asking = fresh_wallet(&network).await;
        let (id, _) = befriend(&mut asking, &mut bob).await;
        for _ in 0..51 {
            asking.send_contact_request(id, None, None).await.unwrap();
        }
    }
    bob.receive(Origin::Courier).await.unwrap();
    // Every open request is kept, this one among them.
    assert_eq!(bob.received_requests().len(), 103);
    assert!(
        bob.received_requests()
            .iter()
            .any(|r| r.hash == hash && r.from == alices && r.state == RequestState::Open)
    );
    bob.rotate_public_card().await.unwrap();

    let mut bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    assert!(
        bob.requests()
            .iter()
            .any(|r| r.request == request && r.from == alices)
    );
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 0);
    assert!(
        courier
            .list(&public.mailbox(), 0)
            .unwrap()
            .iter()
            .any(|e| e.id == entry)
    );
    assert!(
        bob.wallet()
            .contacts()
            .open_requests()
            .any(|r| r.request.0 == request && r.from == alices)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// An accepted request outlives the contact's earlier cards: after the
/// contact moved its card often enough to drop the one that carried it, its
/// entry is still the contact's request, not a stranger's introduction.
#[tokio::test]
async fn an_accepted_request_outlives_the_contacts_earlier_cards() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (public, request, alices) = accept_a_request(&mut alice, &mut bob).await;
    alice.receive(Origin::Courier).await.unwrap();
    let id = alice.contacts()[0].id;
    let first = alice
        .opening_at(alice.contact(id).unwrap().mine[0])
        .unwrap()
        .mailbox();
    for _ in 0..17 {
        alice.new_contact_card(id).await.unwrap();
        bob.receive(Origin::Courier).await.unwrap();
        alice.receive(Origin::Courier).await.unwrap();
    }
    assert!(bob.wallet().contacts().holding(first).is_none());

    let mut bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 0);
    assert!(bob.introductions().is_empty());
    let listed: Vec<_> = bob
        .requests()
        .into_iter()
        .filter(|r| r.request == request)
        .collect();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].from, alices);
    assert_eq!(courier.list(&public.mailbox(), 0).unwrap().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An accepted request left on a retired public card is still collected at
/// the courier its entry was found at after the wallet moved to another, and
/// is payable as soon as a later session opens.
#[tokio::test]
async fn an_accepted_request_is_collected_where_it_was_found() {
    let (nodes, courier, dir, network) = contact_fixture().await;
    let (other, _other_store, other_dir) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let (public, request, alices) = accept_a_request(&mut alice, &mut bob).await;
    bob.rotate_public_card().await.unwrap();

    // A later session on the other courier.
    let moved = Network {
        courier: Some(other),
        ..network.clone()
    };
    let mut bob = open_saved_wallet(moved, &bob.wallet().to_keyfile()).await;
    let [listed] = &bob.requests()[..] else {
        panic!("the accepted request is listed at once");
    };
    assert_eq!(listed.request, request);
    assert_eq!(listed.from, alices);
    // Its entry is still collected at the first courier: the pull finds it
    // and lists nothing twice.
    let entry = courier.list(&public.mailbox(), 0).unwrap()[0].id;
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 0);
    assert_eq!(bob.requests().len(), 1);
    assert_eq!(courier.list(&public.mailbox(), 0).unwrap()[0].id, entry);
    // Paying it settles it and deletes its entry there.
    bob.pay(
        vec![recipient(&request, None, None)],
        Duration::ZERO,
        |_| async {},
    )
    .await
    .unwrap();
    assert!(bob.requests().is_empty());
    assert!(bob.wallet().contacts().open_requests().next().is_none());
    assert!(courier.list(&public.mailbox(), 0).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(other_dir).unwrap();
}

/// A settled request's entry whose deletion fails stays on its record, with
/// the courier it was found at, which may be the only thing left that names
/// it there: a later pull deletes it, also after a save and a reopen, and
/// only then does it leave the record. An entry already gone counts as
/// deleted, so nothing is tried for ever.
#[tokio::test]
async fn a_failed_deletion_is_tried_again_by_a_later_pull() {
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicBool, Ordering};
    let nodes = Nodes::start().await;
    let (_, store, dir) = nodes.courier_url().await;
    let refuse = Arc::new(AtomicBool::new(false));
    let flag = refuse.clone();
    let url = glass_node::testing::spawn_courier_with(store.clone(), move |router| {
        router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let refuse =
                    request.method() == axum::http::Method::DELETE && flag.load(Ordering::SeqCst);
                async move {
                    if refuse {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        next.run(request).await
                    }
                }
            },
        ))
    })
    .await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let (other, _other_store, other_dir) = nodes.courier_url().await;
    let moved = Network {
        courier: Some(other),
        ..network.clone()
    };
    for expired in [false, true] {
        let mut alice = fresh_wallet(&network).await;
        let mut bob = fresh_wallet(&network).await;
        let (public, request, _) = accept_a_request(&mut alice, &mut bob).await;
        let hash = request.request_hash().unwrap();
        // Bob's public card is retired and his wallet moves to another
        // courier: the request's entry is collected at the first only while
        // it is open.
        bob.rotate_public_card().await.unwrap();
        let mut bob = open_saved_wallet(moved.clone(), &bob.wallet().to_keyfile()).await;
        bob.receive(Origin::Courier).await.unwrap();
        let arrivals = |bob: &WalletService| {
            bob.received_requests()
                .iter()
                .find(|r| r.hash == hash)
                .map(|r| r.arrivals.len())
        };
        assert_eq!(arrivals(&bob), Some(1));
        // The first courier refuses deletions while Bob dismisses it.
        refuse.store(true, Ordering::SeqCst);
        bob.dismiss_request(hash).await.unwrap();
        refuse.store(false, Ordering::SeqCst);
        assert_eq!(received_state(&bob, hash), RequestState::Dismissed);
        let [entry] = &store.list(&public.mailbox(), 0).unwrap()[..] else {
            panic!("the dismissed request's entry stays");
        };
        assert_eq!(arrivals(&bob), Some(1), "expired {expired}");
        if expired {
            store.delete(&public.mailbox(), &entry.id, 0).unwrap();
        }
        // Saved and reopened, it is still recorded; a later pull deletes it,
        // or finds it gone, and only then does it leave the record, which
        // may then be dropped from the history.
        let mut bob = open_saved_wallet(moved.clone(), &bob.wallet().to_keyfile()).await;
        assert_eq!(arrivals(&bob), Some(1));
        bob.receive(Origin::Courier).await.unwrap();
        assert!(store.list(&public.mailbox(), 0).unwrap().is_empty());
        assert_eq!(arrivals(&bob), Some(0));
        assert!(!bob.wallet().contacts().has_settled_arrivals());
    }
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(other_dir).unwrap();
}

/// A pull that deletes a settled request's entry at a courier it no longer
/// collects at, and changes nothing else, saves what the deletion left: the
/// keyfile storage holds no longer records the entry, so a reopened wallet
/// does not bring it back. A save of it that fails is the pull's error, and
/// the next pull makes it.
#[tokio::test]
async fn a_quiet_pull_saves_the_entries_it_deleted() {
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicBool, Ordering};
    let nodes = Nodes::start().await;
    let (_, store, dir) = nodes.courier_url().await;
    let refuse = Arc::new(AtomicBool::new(false));
    let flag = refuse.clone();
    let url = glass_node::testing::spawn_courier_with(store.clone(), move |router| {
        router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let refuse =
                    request.method() == axum::http::Method::DELETE && flag.load(Ordering::SeqCst);
                async move {
                    if refuse {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        next.run(request).await
                    }
                }
            },
        ))
    })
    .await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let (other, _other_store, other_dir) = nodes.courier_url().await;
    let moved = Network {
        courier: Some(other),
        ..network.clone()
    };
    for fails in [false, true] {
        let mut alice = fresh_wallet(&network).await;
        let mut bob = fresh_wallet(&network).await;
        let (public, request, _) = accept_a_request(&mut alice, &mut bob).await;
        let hash = request.request_hash().unwrap();
        // Bob's public card is retired and his wallet moves to another
        // courier; the request is dismissed while the first courier refuses
        // deletions, so its entry there stays recorded.
        bob.rotate_public_card().await.unwrap();
        let mut bob = open_saved_wallet(moved.clone(), &bob.wallet().to_keyfile()).await;
        bob.receive(Origin::Courier).await.unwrap();
        refuse.store(true, Ordering::SeqCst);
        bob.dismiss_request(hash).await.unwrap();
        refuse.store(false, Ordering::SeqCst);
        let arrivals = |bob: &WalletService| {
            bob.received_requests()
                .iter()
                .find(|r| r.hash == hash)
                .map(|r| r.arrivals.len())
        };
        assert_eq!(arrivals(&bob), Some(1));
        // A later session's pull deletes it there, and takes nothing else.
        let storage = FailNextSaveStorage::default();
        let mut bob = storage.open(&moved, &bob.wallet().to_keyfile()).await;
        let stored = || async {
            let keyfile = storage.stored.load().await.unwrap().unwrap();
            arrivals(&open_saved_wallet(moved.clone(), &keyfile).await)
        };
        if fails {
            // The save confirming the keyfile before the deletion succeeds,
            // the one after it fails.
            storage.fail_after(1, false);
            assert!(matches!(
                bob.receive(Origin::Courier).await,
                Err(Error::Storage(_))
            ));
            assert!(store.list(&public.mailbox(), 0).unwrap().is_empty());
            assert_eq!(arrivals(&bob), Some(0));
            assert_eq!(stored().await, Some(1));
        }
        let receipts = bob.receive(Origin::Courier).await.unwrap();
        assert!(receipts.received.is_empty() && receipts.rejected == 0);
        assert!(store.list(&public.mailbox(), 0).unwrap().is_empty());
        assert_eq!(arrivals(&bob), Some(0));
        assert_eq!(stored().await, Some(0), "fails {fails}");
    }
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(other_dir).unwrap();
}

/// A request accepted from one contact, forwarded by another under its own
/// card, is not the first contact's: the card's key authenticated who sent
/// it, so it is listed as the forwarder's and the kept copy stays the first
/// contact's.
#[tokio::test]
async fn a_request_forwarded_by_another_contact_is_not_the_first_contacts() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    let (public, request, alices) = accept_a_request(&mut alice, &mut bob).await;
    let (carols_id, carols) = befriend(&mut carol, &mut bob).await;
    let mine = carol.contact(carols_id).unwrap().mine[0];
    let envelope = glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        &public.opening,
        Some(&carol.wallet().mailbox_key(mine)),
        &CourierMessage::Introduction {
            card: card_at(&carol, mine),
            request: Some(Box::new(request.clone())),
            attribution: Vec::new(),
        },
    )
    .unwrap();
    courier
        .post(&public.mailbox(), &envelope, unix_now())
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let from: Vec<_> = bob
        .requests()
        .iter()
        .filter(|r| r.request == request)
        .map(|r| r.from)
        .collect();
    assert!(from.contains(&alices) && from.contains(&carols), "{from:?}");
    let kept = bob.wallet().contacts().received();
    let alices_card = alice
        .opening_at(alice.contacts()[0].mine[0])
        .unwrap()
        .mailbox();
    assert!(
        kept.iter()
            .any(|r| r.from == alices && r.card == alices_card && r.request.0 == request)
    );
    // Who asked for what: one request hash, two identities.
    let ids: Vec<_> = bob
        .requests()
        .iter()
        .filter(|r| r.request == request)
        .map(|r| r.id())
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    assert_ne!(ids[0].to_string(), ids[1].to_string());
    assert!(
        ids.iter()
            .all(|id| id.hash == request.request_hash().unwrap())
    );
    // A later session lists it once for each, from the copies kept.
    let mut bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    bob.receive(Origin::Courier).await.unwrap();
    let mut from: Vec<_> = bob
        .requests()
        .iter()
        .filter(|r| r.request == request)
        .map(|r| r.from)
        .collect();
    from.sort();
    let mut expected = vec![alices, carols];
    expected.sort();
    assert_eq!(from, expected);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A request taken from a contact whose save fails keeps its entry
/// retryable: the next pull takes and saves it, so a reopen still has it.
#[tokio::test]
async fn an_accepted_request_whose_save_fails_is_taken_again() {
    an_accepted_request_whose_save_fails(false).await;
    an_accepted_request_whose_save_fails(true).await;
}

async fn an_accepted_request_whose_save_fails(unreadable: bool) {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (_, _, alices) = accept_a_request(&mut alice, &mut bob).await;
    bob.receive(Origin::Courier).await.unwrap();
    // Alice, who has not heard of the acceptance, asks again in an
    // introduction under the card Bob accepted.
    let id = alice.contacts()[0].id;
    let second = alice.send_contact_request(id, None, None).await.unwrap();
    let kept = |bob: &WalletService| {
        bob.wallet()
            .contacts()
            .open_requests()
            .any(|r| r.request.0 == second && r.from == alices)
    };

    let storage = FailNextSaveStorage::default();
    let mut bob = storage.open(&network, &bob.wallet().to_keyfile()).await;
    storage.fail_next(unreadable);
    assert!(matches!(
        bob.receive(Origin::Courier).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(kept(&bob), unreadable);
    bob.receive(Origin::Courier).await.unwrap();
    assert!(kept(&bob));
    assert!(
        bob.requests()
            .iter()
            .any(|r| r.request == second && r.from == alices)
    );
    let reloaded = open_saved_wallet(
        network.clone(),
        &storage.stored.load().await.unwrap().unwrap(),
    )
    .await;
    assert!(kept(&reloaded));
    assert!(
        reloaded
            .received_requests()
            .iter()
            .any(|r| r.hash == second.request_hash().unwrap())
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A kept request stays listed however many newer requests a session
/// lists: every open request is.
#[tokio::test]
async fn an_accepted_request_stays_listed_past_the_session_cap() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (_, request, alices) = accept_a_request(&mut alice, &mut bob).await;
    let listed = |bob: &WalletService| {
        bob.requests()
            .iter()
            .any(|r| r.request == request && r.from == alices)
    };
    let mut asking = fresh_wallet(&network).await;
    let (id, _) = befriend(&mut asking, &mut bob).await;
    for _ in 0..=glass_wallet::service::INTRODUCTIONS_KEPT {
        asking.send_contact_request(id, None, None).await.unwrap();
    }
    bob.receive(Origin::Courier).await.unwrap();
    assert!(listed(&bob));
    assert_eq!(
        bob.requests().len(),
        glass_wallet::service::INTRODUCTIONS_KEPT + 2
    );
    // And in a later session, which lists it at once and then pulls them all.
    let mut bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    bob.receive(Origin::Courier).await.unwrap();
    assert!(listed(&bob));
    std::fs::remove_dir_all(dir).unwrap();
}

/// Dismissing a kept request after more requests than the settled history
/// holds still declines it to the contact it was taken from: its record,
/// open, was kept.
#[tokio::test]
async fn a_kept_request_dismissed_past_the_history_is_declined() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (_, request, _) = accept_a_request(&mut alice, &mut bob).await;
    alice.receive(Origin::Courier).await.unwrap();
    let hash = request.request_hash().unwrap();
    for _ in 0..2 {
        let mut asking = fresh_wallet(&network).await;
        let (id, _) = befriend(&mut asking, &mut bob).await;
        for _ in 0..51 {
            asking.send_contact_request(id, None, None).await.unwrap();
        }
    }
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(received_state(&bob, hash), RequestState::Open);
    assert_eq!(sent_state(&alice, hash), RequestState::Open);

    let mut bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    bob.dismiss_request(hash).await.unwrap();
    assert_eq!(received_state(&bob, hash), RequestState::Dismissed);
    assert!(bob.requests().iter().all(|r| r.request != request));
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(sent_state(&alice, hash), RequestState::Declined);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A copy with more saves replaces a backup holding a kept request only if
/// it keeps that request or records it settled: one that never collected
/// the introduction carrying it would lose the only durable copy.
#[tokio::test]
async fn a_backup_holding_a_kept_request_is_replaced_only_by_a_copy_that_settled_it() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (_, _, alices) = accept_a_request(&mut alice, &mut bob).await;
    bob.receive(Origin::Courier).await.unwrap();
    let saved = bob.wallet().to_keyfile();
    // Alice asks again, still pending, in an introduction.
    let id = alice.contacts()[0].id;
    let second = alice.send_contact_request(id, None, None).await.unwrap();

    // One copy collects it.
    let mut collected = open_saved_wallet(network.clone(), &saved).await;
    collected.receive(Origin::Courier).await.unwrap();
    assert!(
        collected
            .wallet()
            .contacts()
            .open_requests()
            .any(|r| r.request.0 == second && r.from == alices)
    );
    // Another saves more often without pulling.
    let mut other = open_saved_wallet(network.clone(), &saved).await;
    for n in 0..5 {
        other
            .rename_contact(alices, format!("alice {n}"))
            .await
            .unwrap();
    }
    let base = glass_wallet::Wallet::from_keyfile(&saved).unwrap();
    assert!(base.precedes(other.wallet()));
    assert!(!collected.wallet().precedes(other.wallet()));
    // A copy that settled it may replace the backup.
    let mut settled = open_saved_wallet(network.clone(), &collected.wallet().to_keyfile()).await;
    settled
        .dismiss_request(second.request_hash().unwrap())
        .await
        .unwrap();
    assert!(collected.wallet().precedes(settled.wallet()));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A fresh request in an introduction under a card the contact has since
/// replaced is refused, even on the public card: the replaced card's key may
/// have leaked.
#[tokio::test]
async fn a_fresh_request_under_a_replaced_card_is_refused() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    let first = alice.contact(alices_id).unwrap().mine[0];
    let replaced = card_at(&alice, first);
    // Alice moves to a new card, which Bob applies.
    alice.new_contact_card(alices_id).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_ne!(
        bob.contact_card(bobs_id).unwrap().mailbox(),
        replaced.mailbox()
    );

    // An introduction under the replaced card, authenticated under its key,
    // posted to Bob's public card.
    let public = bob.public_card().await.unwrap();
    let asking = alice.new_request(Some(Value(3)), None).await.unwrap();
    let envelope = glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        &public.opening,
        Some(&alice.wallet().mailbox_key(first)),
        &CourierMessage::Introduction {
            card: replaced,
            request: Some(Box::new(asking.clone())),
            attribution: Vec::new(),
        },
    )
    .unwrap();
    courier
        .post(&public.mailbox(), &envelope, unix_now())
        .unwrap();
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 1);
    assert!(bob.requests().iter().all(|r| r.request != asking));
    assert!(bob.introductions().is_empty());
    assert!(courier.list(&public.mailbox(), 0).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A settlement never goes back to open through a backup: a copy that
/// still holds a request open, with more saves, does not replace the backup
/// of one that dismissed it, also once the dismissed record was dropped for
/// its tombstone, and a later copy of the settled one does. That request
/// posted again is deleted unlisted.
#[tokio::test]
async fn a_settlement_never_reverts_to_open_through_backup_precedence() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (public, request, alices) = accept_a_request(&mut alice, &mut bob).await;
    alice.receive(Origin::Courier).await.unwrap();
    let hash = request.request_hash().unwrap();
    let [entry] = &envelopes(&courier, &public.mailbox())[..] else {
        panic!("the request's entry");
    };
    let entry = entry.clone();
    let saved = bob.wallet().to_keyfile();
    let base = glass_wallet::Wallet::from_keyfile(&saved).unwrap();

    // One copy dismisses it; another, still holding it open, saves more.
    let mut settled = open_saved_wallet(network.clone(), &saved).await;
    settled.dismiss_request(hash).await.unwrap();
    assert!(settled.wallet().contacts().declines(alices).is_empty());
    let mut stale = open_saved_wallet(network.clone(), &saved).await;
    let outsave = async |stale: &mut WalletService, settled: &WalletService| {
        while stale.wallet().revision() <= settled.wallet().revision() {
            stale.rename_contact(alices, "alice".into()).await.unwrap();
        }
    };
    outsave(&mut stale, &settled).await;
    assert!(base.precedes(stale.wallet()) && base.precedes(settled.wallet()));
    assert!(!settled.wallet().precedes(stale.wallet()));

    // A hundred and one more requests settle, cancelled by their sender, in
    // rounds a mailbox holds: the dismissed record, the oldest settled, goes
    // for its tombstone.
    let mut asking = fresh_wallet(&network).await;
    let (id, _) = befriend(&mut asking, &mut settled).await;
    for round in [30, 30, 30, 11] {
        let mut asked = Vec::new();
        for _ in 0..round {
            asked.push(asking.send_contact_request(id, None, None).await.unwrap());
        }
        settled.receive(Origin::Courier).await.unwrap();
        for request in &asked {
            asking
                .cancel_contact_request(id, request.request_hash().unwrap())
                .await
                .unwrap();
        }
        settled.receive(Origin::Courier).await.unwrap();
    }
    assert!(settled.received_requests().iter().all(|r| r.hash != hash));
    assert!(settled.wallet().contacts().is_tombstoned(&hash, alices));
    outsave(&mut stale, &settled).await;
    assert!(!settled.wallet().precedes(stale.wallet()));
    let mut later = open_saved_wallet(network.clone(), &settled.wallet().to_keyfile()).await;
    later.rename_contact(alices, "alice".into()).await.unwrap();
    assert!(settled.wallet().precedes(later.wallet()));

    // Posted again, it is deleted unlisted.
    courier.post(&public.mailbox(), &entry, unix_now()).unwrap();
    let receipts = settled.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 0);
    assert!(settled.requests().iter().all(|r| r.hash() != hash));
    assert!(courier.list(&public.mailbox(), 0).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// Deleting a settled request's entries changes the records in memory, saved
/// with the next change: the backup uploaded after a cancellation is the
/// keyfile storage holds, so the next session, opening the keyfile, uploads
/// over it without a conflict, and its pull finds the entry gone.
#[tokio::test]
async fn a_backup_after_a_cancellation_is_the_wallet_stored() {
    let nodes = Nodes::start().await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url.clone()),
        backup: Some(url),
        ..nodes.network.clone()
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (_, bobs_id) = befriend(&mut alice, &mut bob).await;
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let storage = FailNextSaveStorage::default();
    let mut alice = storage.open(&network, &alice.wallet().to_keyfile()).await;
    let request = bob
        .send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    let hash = request.request_hash().unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    bob.cancel_contact_request(bobs_id, hash).await.unwrap();
    // The pull takes the cancellation and deletes the request's entry.
    alice.receive(Origin::Courier).await.unwrap();
    let [record] = alice.received_requests() else {
        panic!("Bob's request");
    };
    assert_eq!(record.state, RequestState::Cancelled);
    assert!(record.arrivals.is_empty());
    alice.back_up().await.unwrap();
    // The next session opens what storage holds: the wallet backed up.
    let stored = storage.stored.load().await.unwrap().unwrap();
    let mut next = open_saved_wallet(network.clone(), &stored).await;
    next.back_up().await.unwrap();
    next.receive(Origin::Courier).await.unwrap();
    assert!(next.received_requests()[0].arrivals.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A backup is never ahead of the keyfile: a change whose save fails before
/// writing, kept in memory because storage cannot be read back either, is not
/// uploaded while the backup's own save of it fails too, though an earlier
/// change saved made the backup due; once that save succeeds, the backup
/// holds it. The next session opens the keyfile and uploads over the backup
/// without a conflict.
#[tokio::test]
async fn a_backup_is_never_ahead_of_the_keyfile() {
    let nodes = Nodes::start().await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url.clone()),
        backup: Some(url),
        ..nodes.network.clone()
    };
    let storage = FailNextSaveStorage::default();
    let mut alice = storage
        .open(
            &network,
            &fresh_wallet(&network).await.wallet().to_keyfile(),
        )
        .await;
    alice.set_app_data(b"saved".to_vec()).await.unwrap();
    storage.fail_next(true);
    assert!(matches!(
        alice.set_app_data(b"unsaved".to_vec()).await,
        Err(Error::Storage(_))
    ));
    // Kept in memory, a revision ahead of the keyfile.
    assert_eq!(alice.app_data(), b"unsaved");
    storage.fail_next(true);
    assert!(matches!(alice.back_up().await, Err(Error::Storage(_))));
    let stored = storage.stored.load().await.unwrap().unwrap();
    assert_eq!(
        open_saved_wallet(network.clone(), &stored).await.app_data(),
        b"saved"
    );
    alice.back_up().await.unwrap();
    let stored = storage.stored.load().await.unwrap().unwrap();
    let mut next = open_saved_wallet(network.clone(), &stored).await;
    assert_eq!(next.app_data(), b"unsaved");
    next.back_up().await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

/// Application data set again after a save that wrote it but could not
/// confirm it (renamed into place, its directory not synced) is saved again:
/// a caller that goes ahead on the answer is not told it is saved while no
/// save of it has succeeded.
#[tokio::test]
async fn app_data_set_again_after_an_unconfirmed_save_is_saved_again() {
    let nodes = Nodes::start().await;
    let network = nodes.network.clone();
    let storage = FailNextSaveStorage::default();
    let mut alice = storage
        .open(
            &network,
            &fresh_wallet(&network).await.wallet().to_keyfile(),
        )
        .await;
    storage.fail_next_written();
    assert!(alice.set_app_data(b"mark".to_vec()).await.is_err());
    // Storage holds it, so the running wallet keeps it.
    assert_eq!(alice.app_data(), b"mark");
    storage.fail_next_written();
    assert!(
        alice.set_app_data(b"mark".to_vec()).await.is_err(),
        "told saved though no save of it succeeded"
    );
    alice.set_app_data(b"mark".to_vec()).await.unwrap();
}

/// A backup uploads a keyfile only once a save is known to have made it
/// durable. The backup's save of a change memory kept writes the keyfile
/// and then fails (renamed into place, its directory not synced), so the
/// backup fails; retried, it saves those same bytes again, with no new
/// revision, and uploads nothing while that save fails too. Uploaded on the
/// read-back alone, the backup could hold a keyfile a crash then loses, and
/// the next change saved would meet it as a conflict. Once a save succeeds,
/// the backup holds the change, and the next session opening the keyfile
/// uploads over it.
#[tokio::test]
async fn a_backup_retried_after_its_save_failed_waits_for_a_durable_save() {
    let nodes = Nodes::start().await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url.clone()),
        backup: Some(url),
        ..nodes.network.clone()
    };
    let storage = FailNextSaveStorage::default();
    let mut alice = storage
        .open(
            &network,
            &fresh_wallet(&network).await.wallet().to_keyfile(),
        )
        .await;
    let words = alice.wallet().mnemonic().unwrap().to_string();
    let restore = || {
        WalletService::restore(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
            &words,
        )
    };
    alice.set_app_data(b"saved".to_vec()).await.unwrap();
    alice.back_up().await.unwrap();
    // A change whose save fails before writing, kept in memory because
    // storage cannot be read back either.
    storage.fail_next(true);
    assert!(matches!(
        alice.set_app_data(b"unsaved".to_vec()).await,
        Err(Error::Storage(_))
    ));
    // The backup's save of it writes the keyfile, then fails.
    storage.fail_next_written();
    assert!(matches!(alice.back_up().await, Err(Error::Storage(_))));
    let written = storage.stored.load().await.unwrap().unwrap();
    let reopened = open_saved_wallet(network.clone(), &written).await;
    assert_eq!(reopened.app_data(), b"unsaved");
    // Retried, the backup saves the keyfile read back again before it
    // uploads; that save fails too, and nothing is uploaded.
    storage.fail_next_written();
    assert!(matches!(alice.back_up().await, Err(Error::Storage(_))));
    assert_eq!(restore().await.unwrap().app_data(), b"saved");
    // Once a save succeeds, the backup holds the change: the same bytes,
    // with no new revision.
    alice.back_up().await.unwrap();
    assert_eq!(storage.stored.load().await.unwrap().unwrap(), written);
    assert_eq!(restore().await.unwrap().app_data(), b"unsaved");
    let mut next = open_saved_wallet(network.clone(), &written).await;
    next.back_up().await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

/// A prover with an account proof format of its own, which Mock cannot read:
/// Mock's proof behind a tag, as a prover with its own proofs would carry.
/// It proves and decides a genesis account, all that creating a wallet,
/// saving it and backing it up ask of it.
mod tagged {
    use glass_core::account::AccountRecord;
    use glass_core::claim::coin::Coin;
    use glass_core::hash::Digest;
    use glass_core::ledger::accumulator::ReceivedAbsence;
    use glass_core::parameters::SEND_SLOTS;
    use glass_core::relations::{
        AccountProver, Chain, Mock, RelationError,
        coin::SentCoin,
        landing::Landing,
        prepare::{PrepareWitness, Prepared},
        state_transition::{
            Account, AccountValidityProof, deposit::DepositCoin, disprove::Disproof,
            exclude::Exclusion,
        },
    };

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Tagged(pub Mock);

    /// No variant of Mock's account proof.
    const TAG: u8 = 0xaa;

    const UNUSED: &str = "a wallet only created, saved and backed up";

    impl AccountProver for Tagged {
        type AccountProof = (u8, <Mock as AccountProver>::AccountProof);
        type PrepareProof = <Mock as AccountProver>::PrepareProof;

        fn genesis(
            &self,
            state: AccountRecord,
            blind: u128,
            seed: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            let account = self.0.genesis(state, blind, seed)?;
            Ok(Account::from_transition(
                account.state.clone(),
                account.blind(),
                (TAG, *account.proof.relation()),
                account.proof.uniqueness_window,
            ))
        }

        fn mint(
            &self,
            _: Account<Self>,
            _: AccountRecord,
            _: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            unimplemented!("{UNUSED}")
        }

        fn send(
            &self,
            _: Account<Self>,
            _: AccountRecord,
            _: &[Coin; SEND_SLOTS],
            _: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            unimplemented!("{UNUSED}")
        }

        fn exclude(
            &self,
            _: Account<Self>,
            _: AccountRecord,
            _: &Exclusion,
            _: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            unimplemented!("{UNUSED}")
        }

        fn disprove(
            &self,
            _: Account<Self>,
            _: AccountRecord,
            _: &Disproof,
            _: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            unimplemented!("{UNUSED}")
        }

        fn ratchet(
            &self,
            _: &Prepared<Self>,
            _: AccountRecord,
            _: u128,
            _: AccountRecord,
            _: &Landing,
            _: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            unimplemented!("{UNUSED}")
        }

        fn receive(
            &self,
            _: Account<Self>,
            _: AccountRecord,
            _: &SentCoin<Self>,
            _: Digest,
            _: &ReceivedAbsence,
            _: &Chain,
            _: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            unimplemented!("{UNUSED}")
        }

        fn receive_deposit(
            &self,
            _: Account<Self>,
            _: AccountRecord,
            _: &DepositCoin,
            _: Digest,
            _: &ReceivedAbsence,
            _: &Chain,
            _: [u8; 32],
        ) -> Result<Account<Self>, RelationError> {
            unimplemented!("{UNUSED}")
        }

        fn prepare(
            &self,
            _: &Account<Self>,
            _: &PrepareWitness,
            _: [u8; 32],
        ) -> Result<Prepared<Self>, RelationError> {
            unimplemented!("{UNUSED}")
        }

        fn verify_account(&self, proof: &AccountValidityProof<Self>) -> bool {
            let (tag, relation) = *proof.relation();
            tag == TAG
                && self
                    .0
                    .verify_account(&proof.with_relation::<Mock>(relation))
        }

        fn verify_prepared(&self, _: &Prepared<Self>) -> bool {
            unimplemented!("{UNUSED}")
        }
        fn uniqueness_window(&self) -> u32 {
            self.0.uniqueness_window
        }
    }
}

/// A wallet proved by a prover whose proofs Mock cannot read reads its
/// committed keyfile with that prover: it backs up, and a change whose save
/// fails, with storage reading back the keyfile before it, is undone.
#[tokio::test]
async fn a_wallet_of_another_prover_backs_up_and_undoes_a_failed_save() {
    let nodes = Nodes::start().await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let network = Network {
        backup: Some(url),
        ..nodes.network.clone()
    };
    let storage = FailNextSaveStorage::default();
    let prover = tagged::Tagged(Mock {
        uniqueness_window: network.consensus.uniqueness_window,
    });
    let (mut alice, _) = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        prover,
    )
    .await
    .unwrap();
    assert!(glass_wallet::Wallet::from_keyfile(&alice.wallet().to_keyfile()).is_err());
    alice.back_up().await.unwrap();
    alice.set_app_data(b"saved".to_vec()).await.unwrap();
    storage.fail_next(false);
    assert!(matches!(
        alice.set_app_data(b"unsaved".to_vec()).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(alice.app_data(), b"saved");
    alice.back_up().await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

/// Alice's card has introductions in two of Bob's mailboxes, his public
/// card and a card he gave with a payment. Listed as one introduction, each
/// entry keeps the mailbox it was found in: dismissing deletes both, and
/// accepting keeps each request in its own mailbox, where paying it deletes
/// its entry and a later session finds it. Alice holds either card, and the
/// card given is pulled first either way: the acceptance reaches her
/// whichever mailbox she wrote to first.
#[tokio::test]
async fn each_introduction_entry_is_collected_at_its_own_mailbox() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    for (accept, holds_given) in [(false, false), (true, false), (true, true)] {
        let mut alice = fresh_wallet(&network).await;
        let mut bob = fresh_wallet(&network).await;
        let carol = fresh_wallet(&network).await;
        bob.mint(Value(10)).await.unwrap();
        // Bob gives a card with a payment, to Alice or to Carol, before his
        // public card is issued: its mailbox is pulled first.
        bob.set_share_card(true).await.unwrap();
        let payee = if holds_given { &alice } else { &carol };
        let payee = payee.request_at(0, None, None).unwrap();
        let paid = bob
            .pay(
                vec![recipient(&payee, Some(1), None)],
                Duration::ZERO,
                |_| async {},
            )
            .await
            .unwrap();
        let shared = bob.wallet().addresses_issued() - 1;
        let shared = bob.opening_at(shared).unwrap();
        settle(&mut nodes, &mut bob, &network, paid.ids[0]).await;
        let public = bob.public_card().await.unwrap();
        assert!(
            bob.wallet().index_of_mailbox(shared.mailbox())
                < bob.wallet().index_of_mailbox(public.mailbox())
        );
        // Alice adds Bob from his public card, or from the card he gave her,
        // and asks him there in an introduction; under the same card of hers
        // she asks him again at the other.
        let held_card = if holds_given {
            alice.receive(Origin::Courier).await.unwrap();
            let id = alice.history().last().unwrap().id;
            alice.payer_card(id).expect("the card Bob gave")
        } else {
            public.clone()
        };
        let other = if holds_given { public.opening } else { shared };
        let id = alice.add_contact("bob".into(), &held_card).await.unwrap();
        let first = alice
            .send_contact_request(id, Some(Value(2)), None)
            .await
            .unwrap();
        let mine = alice.contact(id).unwrap().mine[0];
        let second = alice.new_request(Some(Value(3)), None).await.unwrap();
        let envelope = glass_wallet::message::seal_message(
            Chain::Local.hrp(),
            &other,
            Some(&alice.wallet().mailbox_key(mine)),
            &CourierMessage::Introduction {
                card: card_at(&alice, mine),
                request: Some(Box::new(second.clone())),
                attribution: Vec::new(),
            },
        )
        .unwrap();
        courier
            .post(&other.mailbox(), &envelope, unix_now())
            .unwrap();
        bob.receive(Origin::Courier).await.unwrap();
        let [introduction] = bob.introductions() else {
            panic!("one introduction from Alice's card");
        };
        assert_eq!(introduction.requests.len(), 2);
        let card = introduction.card.mailbox();
        let held = |address| courier.list(&address, 0).unwrap().len();
        assert_eq!((held(public.mailbox()), held(shared.mailbox())), (1, 1));
        if !accept {
            let hashes: Vec<_> = introduction
                .requests
                .iter()
                .map(|r| r.request.request_hash().unwrap())
                .collect();
            assert!(bob.dismiss_introduction(card, &hashes).await.unwrap());
            assert_eq!((held(public.mailbox()), held(shared.mailbox())), (0, 0));
            continue;
        }
        let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
        // The acceptance is one Alice can open, under the card she holds.
        alice.receive(Origin::Courier).await.unwrap();
        assert!(
            !alice.contact(id).unwrap().pending,
            "holds the card given: {holds_given}"
        );
        // A later session lists both from the entries in their mailboxes.
        let mut bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
        let receipts = bob.receive(Origin::Courier).await.unwrap();
        assert_eq!(receipts.rejected, 0);
        let listed: Vec<_> = bob
            .requests()
            .into_iter()
            .map(|r| (r.request, r.from))
            .collect();
        assert_eq!(listed.len(), 2);
        for request in [&first, &second] {
            assert!(listed.contains(&(request.clone(), alices)));
        }
        // Paying the second deletes its entry where it is, and only that.
        bob.pay(
            vec![recipient(&second, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
        assert_eq!((held(held_card.mailbox()), held(other.mailbox())), (1, 0));
        let [left] = &bob.requests()[..] else {
            panic!("the first is still open");
        };
        assert_eq!(left.request, first);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// Rotating the public card drops only the introduction entries found on
/// it: an introduction with entries there and on a card given with a
/// payment stays listed with the latter and their requests, which accepting
/// takes, answered under the card given alone; one found only on the
/// public card goes.
#[tokio::test]
async fn rotating_the_public_card_keeps_introduction_entries_found_elsewhere() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let carol = fresh_wallet(&network).await;
    let mut dave = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    // The public card first: its mailbox is pulled ahead of the card given.
    let public = bob.public_card().await.unwrap();
    bob.set_share_card(true).await.unwrap();
    let paid = bob
        .pay(
            vec![recipient(
                &carol.request_at(0, None, None).unwrap(),
                Some(1),
                None,
            )],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let shared = bob.wallet().addresses_issued() - 1;
    let shared = bob.opening_at(shared).unwrap();
    settle(&mut nodes, &mut bob, &network, paid.ids[0]).await;
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let first = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    let mine = alice.contact(id).unwrap().mine[0];
    let second = alice.new_request(Some(Value(3)), None).await.unwrap();
    let envelope = glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        &shared,
        Some(&alice.wallet().mailbox_key(mine)),
        &CourierMessage::Introduction {
            card: card_at(&alice, mine),
            request: Some(Box::new(second.clone())),
            attribution: Vec::new(),
        },
    )
    .unwrap();
    courier
        .post(&shared.mailbox(), &envelope, unix_now())
        .unwrap();
    let daves = dave.add_contact("bob".into(), &public).await.unwrap();
    dave.send_contact_request(daves, None, None).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.introductions().len(), 2);

    bob.rotate_public_card().await.unwrap();
    let [introduction] = bob.introductions() else {
        panic!("Alice's introduction stays, with the entry on the card given");
    };
    let card = introduction.card.mailbox();
    assert_eq!(card, alice.opening_at(mine).unwrap().mailbox());
    let requests: Vec<_> = introduction.requests.iter().map(|r| &r.request).collect();
    assert_eq!(requests, vec![&second]);
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    let listed: Vec<_> = bob.requests().into_iter().map(|r| r.request).collect();
    assert_eq!(listed, vec![second]);
    assert!(listed.iter().all(|r| *r != first));
    assert!(!bob.contact(alices).unwrap().reply_pending());
    // Answered under the card given only.
    assert_eq!(
        courier
            .list(&alice.opening_at(mine).unwrap().mailbox(), 0)
            .unwrap()
            .len(),
        1
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A payment that tells who paid is attributed to the contact that can
/// recognise the payer: the one whose card it pays, or the one contact that
/// sent the request it pays. Once two contacts sent the same request it goes
/// anonymously, since which of them owns its address cannot be told.
#[tokio::test]
async fn a_payment_tells_only_the_one_contact_that_can_recognise_it() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let (public, request, alices) = accept_a_request(&mut alice, &mut bob).await;
    alice.receive(Origin::Courier).await.unwrap();
    let named =
        |bob: &WalletService, to: &PaymentRequest| bob.attribution(&to.opening).map(|c| c.id);
    // Alice read the acceptance, but Bob cannot know it until she confirms.
    assert_eq!(named(&bob, &request), None);
    // Her next pull sends the update accepting owes Bob, which confirms it.
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(named(&bob, &request), Some(alices));
    assert_eq!(
        named(&bob, &bob.contact_card(alices).unwrap()),
        Some(alices)
    );
    // A pending contact's card takes anonymous payments only.
    let pending = bob
        .add_contact("carol".into(), &carol.public_card().await.unwrap())
        .await
        .unwrap();
    assert_eq!(named(&bob, &bob.contact_card(pending).unwrap()), None);
    // Dave passes Alice's request on under his own card.
    let mut dave = fresh_wallet(&network).await;
    let (daves_id, daves) = befriend(&mut dave, &mut bob).await;
    let mine = dave.contact(daves_id).unwrap().mine[0];
    let envelope = glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        &public.opening,
        Some(&dave.wallet().mailbox_key(mine)),
        &CourierMessage::Introduction {
            card: card_at(&dave, mine),
            request: Some(Box::new(request.clone())),
            attribution: Vec::new(),
        },
    )
    .unwrap();
    courier
        .post(&public.mailbox(), &envelope, unix_now())
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let mut from: Vec<_> = bob
        .requests()
        .into_iter()
        .filter(|r| r.request == request)
        .map(|r| r.from)
        .collect();
    from.sort();
    assert_eq!(from, vec![alices, daves]);
    assert_eq!(named(&bob, &request), None);
    // Paid telling, it goes anonymously, and settles both.
    bob.pay(vec![tell(&request, None)], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    let key = alice
        .wallet()
        .mailbox_key(alice.wallet().index_of_mailbox(request.mailbox()).unwrap());
    let [handoff] = &envelopes(&courier, &request.mailbox())[..] else {
        panic!("one handoff");
    };
    assert!(matches!(
        glass_wallet::message::open_message(
            Chain::Local.hrp(),
            &request.opening,
            &key,
            None,
            handoff
        ),
        Some(CourierMessage::Handoff { .. })
    ));
    assert!(bob.requests().is_empty());
    assert!(
        bob.received_requests()
            .iter()
            .filter(|r| r.hash == request.request_hash().unwrap())
            .all(|r| r.state == RequestState::Paid)
    );
    let _ = carol;
    std::fs::remove_dir_all(dir).unwrap();
}

/// Once two contacts sent requests paying one address, a payment to it
/// tells neither who paid, also after the record of one is dropped from the
/// history and in a later session: the wallet keeps with the records left
/// that several contacts asked for that address.
#[tokio::test]
async fn attribution_stays_withheld_once_two_contacts_asked_for_an_address() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    let (alices_id, alices) = befriend(&mut alice, &mut bob).await;
    let (carols_id, carols) = befriend(&mut carol, &mut bob).await;
    // Each sends the update accepting owes Bob, which confirms his
    // acceptance once his next pull applies it.
    alice.receive(Origin::Courier).await.unwrap();
    carol.receive(Origin::Courier).await.unwrap();
    // Alice asks Bob, and Carol passes Alice's request on as her own.
    let request = alice
        .send_contact_request(alices_id, Some(Value(2)), None)
        .await
        .unwrap();
    let hash = request.request_hash().unwrap();
    let bobs_card = carol.contact_card(carols_id).unwrap();
    let envelope = glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        &bobs_card.opening,
        Some(
            &carol
                .wallet()
                .mailbox_key(carol.contact(carols_id).unwrap().my_card()),
        ),
        &CourierMessage::Request {
            request: request.clone(),
        },
    )
    .unwrap();
    courier
        .post(&bobs_card.mailbox(), &envelope, unix_now())
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let named =
        |bob: &WalletService, to: &PaymentRequest| bob.attribution(&to.opening).map(|c| c.id);
    assert_eq!(bob.requests().len(), 2);
    assert_eq!(named(&bob, &request), None);

    // Alice takes hers back, and more requests settle after it than the
    // history keeps, so its record goes.
    alice.cancel_contact_request(alices_id, hash).await.unwrap();
    let mut asking = fresh_wallet(&network).await;
    let (id, _) = befriend(&mut asking, &mut bob).await;
    for round in [30, 30, 30, 11] {
        let mut asked = Vec::new();
        for _ in 0..round {
            asked.push(asking.send_contact_request(id, None, None).await.unwrap());
        }
        bob.receive(Origin::Courier).await.unwrap();
        for request in &asked {
            asking
                .cancel_contact_request(id, request.request_hash().unwrap())
                .await
                .unwrap();
        }
        bob.receive(Origin::Courier).await.unwrap();
    }
    assert!(
        bob.received_requests()
            .iter()
            .all(|r| !(r.hash == hash && r.from == alices))
    );
    let [left] = &bob.requests()[..] else {
        panic!("Carol's request is still open");
    };
    assert_eq!((left.hash(), left.from), (hash, carols));
    assert_eq!(named(&bob, &request), None);
    let bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    assert_eq!(named(&bob, &request), None);
    // Each contact's own card still names it.
    assert_eq!(
        named(&bob, &bob.contact_card(carols).unwrap()),
        Some(carols)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A payment records the contact it went to, as the wallet decides when it
/// pays: the holder of the card it pays, a pending contact's too, or the one
/// contact that sent the request it pays, and nobody where two contacts
/// sent requests to its mailbox. What it recorded names the payment when
/// another contact later passes a request to that mailbox on, which leaves
/// nobody named there now, and in a later session.
#[tokio::test]
async fn a_payment_records_the_contact_it_went_to() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    let mut dave = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let (alices_id, alices) = befriend(&mut alice, &mut bob).await;
    let (carols_id, _) = befriend(&mut carol, &mut bob).await;
    // Each sends the update accepting owes Bob, which confirms his
    // acceptance once his next pull applies it.
    alice.receive(Origin::Courier).await.unwrap();
    carol.receive(Origin::Courier).await.unwrap();
    let daves = bob
        .add_contact("dave".into(), &dave.public_card().await.unwrap())
        .await
        .unwrap();
    // Carol passes `request` on to Bob as her own.
    let forward = |carol: &WalletService, request: &PaymentRequest| {
        let bobs_card = carol.contact_card(carols_id).unwrap();
        let mine = carol.contact(carols_id).unwrap().my_card();
        let envelope = glass_wallet::message::seal_message(
            Chain::Local.hrp(),
            &bobs_card.opening,
            Some(&carol.wallet().mailbox_key(mine)),
            &CourierMessage::Request {
                request: request.clone(),
            },
        )
        .unwrap();
        courier
            .post(&bobs_card.mailbox(), &envelope, unix_now())
            .unwrap();
    };
    let alone = alice
        .send_contact_request(alices_id, Some(Value(2)), None)
        .await
        .unwrap();
    let shared = alice
        .send_contact_request(alices_id, Some(Value(3)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    forward(&carol, &shared);
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.requests().len(), 3);
    let paid = bob
        .pay(
            vec![
                recipient(&bob.contact_card(alices).unwrap(), Some(1), None),
                recipient(&bob.contact_card(daves).unwrap(), Some(1), None),
                recipient(&alone, None, None),
                recipient(&shared, None, None),
            ],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let sent = |bob: &WalletService| -> Vec<glass_wallet::history::Transfer> {
        paid.ids
            .iter()
            .map(|id| bob.history().iter().find(|t| t.id == *id).unwrap().clone())
            .collect()
    };
    let recorded = |bob: &WalletService| sent(bob).iter().map(|t| t.payee).collect::<Vec<_>>();
    let named = |bob: &WalletService| {
        sent(bob)
            .iter()
            .map(|t| bob.payee(t).map(|c| c.id))
            .collect::<Vec<_>>()
    };
    let expected = vec![Some(alices), Some(daves), Some(alices), None];
    assert_eq!(recorded(&bob), expected);
    assert_eq!(named(&bob), expected);
    // Carol passes on a new request of Alice's to the mailbox of the one
    // Alice alone sent: nobody is named at that mailbox now, and its
    // payment still names Alice.
    assert_eq!(bob.attribution(&alone.opening).map(|c| c.id), Some(alices));
    let index = alice.wallet().index_of_mailbox(alone.mailbox()).unwrap();
    let again = alice
        .request_at(index, Some(Value(4)), None)
        .unwrap()
        .signed(&alice.wallet().mailbox_key(index))
        .unwrap();
    forward(&carol, &again);
    bob.receive(Origin::Courier).await.unwrap();
    assert!(bob.requests().iter().any(|r| r.request == again));
    assert_eq!(bob.attribution(&alone.opening).map(|c| c.id), None);
    assert_eq!(named(&bob), expected);
    // The keyfile keeps what each payment recorded.
    let bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    assert_eq!(recorded(&bob), expected);
    assert_eq!(named(&bob), expected);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A sent payment is paid again only to a contact whose card, current or
/// earlier, it paid: a contact's card links its mailbox to the contact, a
/// request only says who asked. A payment of a contact's request, or of a
/// stranger's invoice the one contact passing it on is recorded for, is
/// paid again to nobody, also once another contact passes that invoice on
/// too; a payment of a contact's card is paid again to that contact after
/// it moved to a new card, and in a later session.
#[tokio::test]
async fn a_payment_is_paid_again_only_to_the_contact_whose_card_it_paid() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    let mut eve = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let (alices_id, alices) = befriend(&mut alice, &mut bob).await;
    let (carols_id, carols) = befriend(&mut carol, &mut bob).await;
    alice.receive(Origin::Courier).await.unwrap();
    carol.receive(Origin::Courier).await.unwrap();
    // A contact passes `request` on to Bob as its own.
    let forward = |from: &WalletService, id: u32, request: &PaymentRequest| {
        let bobs_card = from.contact_card(id).unwrap();
        let mine = from.contact(id).unwrap().my_card();
        let envelope = glass_wallet::message::seal_message(
            Chain::Local.hrp(),
            &bobs_card.opening,
            Some(&from.wallet().mailbox_key(mine)),
            &CourierMessage::Request {
                request: request.clone(),
            },
        )
        .unwrap();
        courier
            .post(&bobs_card.mailbox(), &envelope, unix_now())
            .unwrap();
    };
    // Carol alone passes on Eve's invoice, a stranger's; Alice asks for
    // herself.
    let eves = eve.new_request(Some(Value(1)), None).await.unwrap();
    forward(&carol, carols_id, &eves);
    let alone = alice
        .send_contact_request(alices_id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.requests().len(), 2);
    let card = bob.contact_card(alices).unwrap();
    let paid = bob
        .pay(
            vec![
                recipient(&card, Some(1), None),
                recipient(&alone, None, None),
                recipient(&eves, None, None),
            ],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let sent = |bob: &WalletService| -> Vec<glass_wallet::history::Transfer> {
        paid.ids
            .iter()
            .map(|id| bob.history().iter().find(|t| t.id == *id).unwrap().clone())
            .collect()
    };
    let named = |bob: &WalletService| {
        sent(bob)
            .iter()
            .map(|t| bob.payee(t).map(|c| c.id))
            .collect::<Vec<_>>()
    };
    let again = |bob: &WalletService| {
        sent(bob)
            .iter()
            .map(|t| bob.pay_again_to(t).map(|c| c.id))
            .collect::<Vec<_>>()
    };
    // Each payment is named for whom it recorded; only the card's is paid
    // again.
    let expected = vec![Some(alices), Some(alices), Some(carols)];
    assert_eq!(named(&bob), expected);
    assert_eq!(again(&bob), vec![Some(alices), None, None]);
    // Alice passes on a new invoice of Eve's to that mailbox: it is
    // contested now, and names nobody.
    let index = eve.wallet().index_of_mailbox(eves.mailbox()).unwrap();
    let more = eve
        .request_at(index, Some(Value(4)), None)
        .unwrap()
        .signed(&eve.wallet().mailbox_key(index))
        .unwrap();
    forward(&alice, alices_id, &more);
    bob.receive(Origin::Courier).await.unwrap();
    assert!(bob.requests().iter().any(|r| r.request == more));
    assert_eq!(bob.payee_at(&eves.opening).map(|c| c.id), None);
    assert_eq!(named(&bob), expected);
    assert_eq!(again(&bob), vec![Some(alices), None, None]);
    // Alice moves to a new card: her payment is paid again to her, at it.
    alice.new_contact_card(alices_id).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_ne!(bob.contact_card(alices).unwrap(), card);
    assert_eq!(again(&bob), vec![Some(alices), None, None]);
    let bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    assert_eq!(named(&bob), expected);
    assert_eq!(again(&bob), vec![Some(alices), None, None]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Accepting a contact whose save fails sends nothing: the introducer is
/// not told of an acceptance a reopen would not have. Undone in memory, the
/// introduction is still listed and accepting it again works; kept in
/// memory when storage cannot be read back, the acceptance is sent by the
/// next pull once a save succeeds. Either way the stored wallet then holds
/// the contact and its request.
#[tokio::test]
async fn accepting_a_contact_whose_save_fails_sends_nothing() {
    accepting_a_contact_whose_save_fails(false).await;
    accepting_a_contact_whose_save_fails(true).await;
}

async fn accepting_a_contact_whose_save_fails(unreadable: bool) {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let request = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    let mine = alice
        .opening_at(alice.contact(id).unwrap().mine[0])
        .unwrap()
        .mailbox();

    let storage = FailNextSaveStorage::default();
    let mut bob = storage.open(&network, &bob.wallet().to_keyfile()).await;
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    storage.fail_next(unreadable);
    assert!(matches!(
        bob.accept_introduction(card, "alice".into()).await,
        Err(Error::Storage(_))
    ));
    // Nothing reached Alice.
    assert!(courier.list(&mine, 0).unwrap().is_empty());
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.contact(id).unwrap().pending);
    let alices = if unreadable {
        // Kept in memory: it is the contact's, and its acceptance waits.
        assert!(bob.introductions().is_empty());
        let [contact] = bob.contacts() else {
            panic!("the contact is kept in memory");
        };
        assert!(contact.reply_pending());
        let alices = contact.id;
        bob.receive(Origin::Courier).await.unwrap();
        assert!(!bob.contact(alices).unwrap().reply_pending());
        alices
    } else {
        assert!(bob.contacts().is_empty());
        assert_eq!(bob.introductions().len(), 1);
        bob.accept_introduction(card, "alice".into()).await.unwrap()
    };
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    let reloaded = open_saved_wallet(
        network.clone(),
        &storage.stored.load().await.unwrap().unwrap(),
    )
    .await;
    assert_eq!(reloaded.contact(alices).unwrap().name, "alice");
    assert!(!reloaded.contact(alices).unwrap().reply_pending());
    assert!(
        reloaded
            .requests()
            .iter()
            .any(|r| r.request == request && r.from == alices)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// Whichever save of accepting fails, the introducer is told of the
/// acceptance only once the stored wallet holds the contact: the acceptance
/// is never posted ahead of the save that makes the contact.
#[tokio::test]
async fn an_acceptance_is_posted_only_once_the_contact_is_stored() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    for saves in 0..3 {
        let mut alice = fresh_wallet(&network).await;
        let mut bob = fresh_wallet(&network).await;
        let card = bob.public_card().await.unwrap();
        let id = alice.add_contact("bob".into(), &card).await.unwrap();
        alice
            .send_contact_request(id, Some(Value(2)), None)
            .await
            .unwrap();
        let mine = alice
            .opening_at(alice.contact(id).unwrap().mine[0])
            .unwrap()
            .mailbox();
        let storage = FailNextSaveStorage::default();
        let mut bob = storage.open(&network, &bob.wallet().to_keyfile()).await;
        bob.receive(Origin::Courier).await.unwrap();
        let introduction = bob.introductions()[0].card.mailbox();
        storage.fail_after(saves, false);
        let accepted = bob.accept_introduction(introduction, "alice".into()).await;
        let told = !courier.list(&mine, 0).unwrap().is_empty();
        let stored =
            glass_wallet::Wallet::from_keyfile(&storage.stored.load().await.unwrap().unwrap())
                .unwrap()
                .contacts()
                .holding(mine)
                .is_some();
        assert!(
            !told || stored,
            "saves {saves}: told {told}, stored {stored}"
        );
        // Whatever failed, the contact is made and Alice told in the end.
        if accepted.is_err() {
            bob.accept_introduction(introduction, "alice".into())
                .await
                .unwrap();
        }
        bob.receive(Origin::Courier).await.unwrap();
        alice.receive(Origin::Courier).await.unwrap();
        assert!(!alice.contact(id).unwrap().pending, "saves {saves}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// An acceptance the courier refuses leaves the contact accepted, its
/// request listed and its acceptance owed, saved with it: a later pull, in
/// this session or a reopened one, posts the same acceptance, and the
/// introducer applies it. A payment names the introducer only once its
/// update confirms the acceptance, not once a courier took it.
#[tokio::test]
async fn an_acceptance_whose_reply_fails_is_sent_by_a_later_pull() {
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicBool, Ordering};
    let nodes = Nodes::start().await;
    let (_, store, dir) = nodes.courier_url().await;
    let down = Arc::new(AtomicBool::new(false));
    let flag = down.clone();
    let url = glass_node::testing::spawn_courier_with(store.clone(), move |router| {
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
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    for reopen in [false, true] {
        let mut alice = fresh_wallet(&network).await;
        let mut bob = fresh_wallet(&network).await;
        let public = bob.public_card().await.unwrap();
        let id = alice.add_contact("bob".into(), &public).await.unwrap();
        let request = alice
            .send_contact_request(id, Some(Value(2)), None)
            .await
            .unwrap();
        bob.receive(Origin::Courier).await.unwrap();
        let card = bob.introductions()[0].card.mailbox();
        down.store(true, Ordering::SeqCst);
        let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
        assert!(bob.contact(alices).unwrap().reply_pending());
        assert!(
            bob.requests()
                .iter()
                .any(|r| r.request == request && r.from == alices)
        );
        // Alice has not learnt Bob's card: no payment tells her who paid.
        let named =
            |bob: &WalletService, to: &PaymentRequest| bob.attribution(&to.opening).map(|c| c.id);
        let alices_card = bob.contact_card(alices).unwrap();
        assert_eq!(named(&bob, &request), None);
        assert_eq!(named(&bob, &alices_card), None);
        if reopen {
            bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
            assert!(bob.contact(alices).unwrap().reply_pending());
            assert_eq!(named(&bob, &request), None);
        }
        down.store(false, Ordering::SeqCst);
        alice.receive(Origin::Courier).await.unwrap();
        assert!(alice.contact(id).unwrap().pending);
        bob.receive(Origin::Courier).await.unwrap();
        assert!(!bob.contact(alices).unwrap().reply_pending());
        // Posted, and not confirmed: Alice may not have read it yet.
        assert!(bob.contact(alices).unwrap().acceptance_unconfirmed());
        assert_eq!(named(&bob, &request), None);
        alice.receive(Origin::Courier).await.unwrap();
        assert!(!alice.contact(id).unwrap().pending);
        // Alice can now ask as a contact, and Bob lists it as hers.
        let later = alice.send_contact_request(id, None, None).await.unwrap();
        bob.receive(Origin::Courier).await.unwrap();
        assert!(
            bob.requests()
                .iter()
                .any(|r| r.request == later && r.from == alices)
        );
        // Her next pull sends the update accepting owes Bob: applied, it
        // confirms the acceptance, and a payment tells her who paid.
        alice.receive(Origin::Courier).await.unwrap();
        bob.receive(Origin::Courier).await.unwrap();
        assert!(!bob.contact(alices).unwrap().acceptance_unconfirmed());
        assert_eq!(named(&bob, &request), Some(alices));
        assert_eq!(named(&bob, &alices_card), Some(alices));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// An acceptance owed to an introducer whose card named a courier that is
/// down follows the courier a newer introduction from that card names: the
/// introducer moved there, and collects its card for this wallet there. It
/// is owed again, and saved, before it is posted, so a save that fails posts
/// nothing; the introducer's own update then moves its card there; and the
/// older introduction, found again, does not move it back.
#[tokio::test]
async fn an_owed_acceptance_follows_the_courier_a_newer_introduction_names() {
    let (nodes, courier, dir, network) = contact_fixture().await;
    let (working, working_store, working_dir) = nodes.courier_url().await;
    let down = "http://127.0.0.1:1".to_string();
    let mut alice = fresh_wallet(&network).await;
    let storage = FailNextSaveStorage::default();
    let mut bob = storage
        .open(
            &network,
            &fresh_wallet(&network).await.wallet().to_keyfile(),
        )
        .await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let mine = alice
        .opening_at(alice.contact(id).unwrap().mine[0])
        .unwrap()
        .mailbox();
    // Alice's card for Bob names a courier that is down.
    alice
        .set_contacts_courier(Some(id), Some(down.clone()))
        .await
        .unwrap();
    alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.clone();
    assert_eq!(card.courier.as_deref(), Some(down.as_str()));
    let alices = bob
        .accept_introduction(card.mailbox(), "alice".into())
        .await
        .unwrap();
    assert!(bob.contact(alices).unwrap().reply_pending());

    // Hearing nothing, Alice moves her card for Bob to a courier that works
    // and asks again, in another introduction under the same card.
    alice
        .set_contacts_courier(Some(id), Some(working.clone()))
        .await
        .unwrap();
    let second = alice.send_contact_request(id, None, None).await.unwrap();
    let named = |bob: &WalletService| bob.contact_card(alices).unwrap().courier;
    // A pull whose save of it fails moves and posts nothing.
    storage.fail_next(false);
    assert!(matches!(
        bob.receive(Origin::Courier).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(named(&bob), Some(down.clone()));
    assert!(working_store.list(&mine, 0).unwrap().is_empty());
    // The next takes the request as Alice's and posts the acceptance where
    // her newer introduction names, once that is saved.
    bob.receive(Origin::Courier).await.unwrap();
    assert!(
        bob.requests()
            .iter()
            .any(|r| r.request == second && r.from == alices)
    );
    assert!(!bob.contact(alices).unwrap().reply_pending());
    assert_eq!(working_store.list(&mine, 0).unwrap().len(), 1);
    let stored = open_saved_wallet(
        network.clone(),
        &storage.stored.load().await.unwrap().unwrap(),
    )
    .await;
    assert!(!stored.contact(alices).unwrap().reply_pending());
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    // The update accepting owes Bob, sent by her next pull, moves her card
    // for him there.
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(named(&bob), Some(working.clone()));

    // Of two introductions listed together, the newer one's card is the one
    // accepted; with the acceptance still owed, a later session finds the
    // older again and leaves the newer courier in place.
    let other_down = "http://127.0.0.1:2".to_string();
    let mut owing = fresh_wallet(&network).await;
    let public = owing.public_card().await.unwrap();
    let mut asking = fresh_wallet(&network).await;
    let id = asking.add_contact("owing".into(), &public).await.unwrap();
    // The courier lists the second after the first, also when it takes both
    // in one second.
    for named in [&down, &other_down] {
        asking
            .set_contacts_courier(Some(id), Some(named.clone()))
            .await
            .unwrap();
        asking.send_contact_request(id, None, None).await.unwrap();
    }
    owing.receive(Origin::Courier).await.unwrap();
    let card = owing.introductions()[0].card.clone();
    assert_eq!(card.courier.as_deref(), Some(other_down.as_str()));
    let askers = owing
        .accept_introduction(card.mailbox(), "asking".into())
        .await
        .unwrap();
    assert!(owing.contact(askers).unwrap().reply_pending());
    let mut owing = open_saved_wallet(network.clone(), &owing.wallet().to_keyfile()).await;
    owing.receive(Origin::Courier).await.unwrap();
    assert_eq!(owing.requests().len(), 2);
    assert_eq!(
        owing.contact_card(askers).unwrap().courier,
        Some(other_down)
    );
    assert!(owing.contact(askers).unwrap().reply_pending());
    assert_eq!(courier.list(&public.mailbox(), 0).unwrap().len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(working_dir).unwrap();
}

/// An acceptance a courier took but its introducer never read (the entry
/// expired) is answered again when the introducer, still pending, asks again
/// in a fresh introduction naming another courier, though none was owed any
/// more: sealed afresh and posted where that introduction names, it reaches
/// the introducer, whose update then moves its card there.
#[tokio::test]
async fn an_acceptance_never_read_is_answered_again() {
    let (nodes, courier, dir, network) = contact_fixture().await;
    let (working, working_store, working_dir) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let mine = alice
        .opening_at(alice.contact(id).unwrap().mine[0])
        .unwrap()
        .mailbox();
    let first = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    assert!(!bob.contact(alices).unwrap().reply_pending());
    // Its entry expires unread.
    let [entry] = &courier.list(&mine, 0).unwrap()[..] else {
        panic!("the acceptance");
    };
    courier.delete(&mine, &entry.id, unix_now()).unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.contact(id).unwrap().pending);

    // Hearing nothing, Alice moves her card for Bob to another courier and
    // asks again, in another introduction under the same card.
    alice
        .set_contacts_courier(Some(id), Some(working.clone()))
        .await
        .unwrap();
    let second = alice.send_contact_request(id, None, None).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    for request in [&first, &second] {
        assert!(
            bob.requests()
                .iter()
                .any(|r| r.request == *request && r.from == alices)
        );
    }
    assert!(!bob.contact(alices).unwrap().reply_pending());
    assert_eq!(working_store.list(&mine, 0).unwrap().len(), 1);
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    // Her next pull sends Bob the update accepting owes him.
    alice.receive(Origin::Courier).await.unwrap();
    // Found again by a later session, it is not answered again; Alice's
    // update moves her card for Bob to the courier she named.
    let mut bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    bob.receive(Origin::Courier).await.unwrap();
    assert!(working_store.list(&mine, 0).unwrap().is_empty());
    assert_eq!(bob.contact_card(alices).unwrap().courier, Some(working));
    assert_eq!(bob.requests().len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(working_dir).unwrap();
}

/// An acceptance lost at the courier its introducer still names is answered
/// again when the introducer asks again there, though this wallet's clock is
/// half a minute ahead of the courier's: a fresh introduction is ordered
/// against the entries of its own mailbox, never against when this wallet
/// thinks it posted the acceptance.
#[tokio::test]
async fn an_acceptance_lost_at_the_same_courier_is_answered_again_whatever_the_clock() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.set_clock(Box::new(|| unix_now() + 30));
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let mine = alice
        .opening_at(alice.contact(id).unwrap().mine[0])
        .unwrap()
        .mailbox();
    alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    assert!(!bob.contact(alices).unwrap().reply_pending());
    // Its entry expires unread.
    let [entry] = &courier.list(&mine, 0).unwrap()[..] else {
        panic!("the acceptance");
    };
    courier.delete(&mine, &entry.id, unix_now()).unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.contact(id).unwrap().pending);

    // Hearing nothing, Alice asks again at the same courier, within the
    // half minute Bob's clock is ahead.
    let second = alice.send_contact_request(id, None, None).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert!(
        bob.requests()
            .iter()
            .any(|r| r.request == second && r.from == alices)
    );
    assert_eq!(courier.list(&mine, 0).unwrap().len(), 1);
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An introduction is told apart from those an acceptance answers by its
/// entry, not by the time the courier lists it under, which depends on the
/// entries it still holds: one posted in the second of an answered one that
/// was deleted since is listed under the same time, and is answered all the
/// same. Its deletion failing, a later session finds the same entry again
/// and does not answer it again.
#[tokio::test]
async fn an_introduction_is_answered_by_its_entry_not_its_time() {
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicBool, Ordering};
    let nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    let refused = Arc::new(AtomicBool::new(false));
    let flag = refused.clone();
    let url = glass_node::testing::spawn_courier_with(courier.clone(), move |router| {
        router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let refuse =
                    flag.load(Ordering::SeqCst) && request.method() == axum::http::Method::DELETE;
                async move {
                    if refuse {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        next.run(request).await
                    }
                }
            },
        ))
    })
    .await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let index = alice.contact(id).unwrap().mine[0];
    let mine = alice.opening_at(index).unwrap().mailbox();
    introduce(&alice, id).await;
    bob.receive(Origin::Courier).await.unwrap();
    let [introduction] = bob.introductions() else {
        panic!("one introduction");
    };
    let (card, posted_at) = (introduction.card.mailbox(), introduction.posted_at);
    bob.accept_introduction(card, "alice".into()).await.unwrap();
    // The introduction, which carried no request, is deleted, and the
    // acceptance expires unread.
    assert!(courier.list(&public.mailbox(), 0).unwrap().is_empty());
    let [entry] = &courier.list(&mine, 0).unwrap()[..] else {
        panic!("the acceptance");
    };
    courier.delete(&mine, &entry.id, 0).unwrap();

    // Alice introduces herself again in that second: the mailbox empty, the
    // courier lists it under the time it listed the first under.
    let again = sealed_introduction(&alice, index, &public.opening);
    courier.post(&public.mailbox(), &again, posted_at).unwrap();
    assert_eq!(
        courier.list(&public.mailbox(), 0).unwrap()[0].posted_at,
        posted_at
    );
    // Bob answers it, and cannot delete it.
    refused.store(true, Ordering::SeqCst);
    bob.receive(Origin::Courier).await.unwrap();
    let [answer] = &courier.list(&mine, 0).unwrap()[..] else {
        panic!("the acceptance, answered again");
    };
    courier.delete(&mine, &answer.id, 0).unwrap();
    assert_eq!(courier.list(&public.mailbox(), 0).unwrap().len(), 1);
    // A later session finds the same entry and does not answer it again.
    let mut bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    bob.receive(Origin::Courier).await.unwrap();
    assert!(courier.list(&mine, 0).unwrap().is_empty());
    assert_eq!(courier.list(&public.mailbox(), 0).unwrap().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Bob gives Alice a fresh card before she read his acceptance, which her
/// courier lost: his rotation's update, under the card she never learnt,
/// does not open for her, and his answer to her next introduction carries
/// the fresh card, which she applies as his acceptance. Her first update, at
/// that card, shows she holds it: it confirms the acceptance and finishes
/// the rotation, so a payment Bob tells her of is authenticated under the
/// card she holds, and names him.
#[tokio::test]
async fn an_acceptance_answered_with_a_fresh_card_finishes_its_rotation() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let mine = alice
        .opening_at(alice.contact(id).unwrap().mine[0])
        .unwrap()
        .mailbox();
    introduce(&alice, id).await;
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    // The acceptance expires unread, and Bob gives Alice a fresh card.
    let [entry] = &courier.list(&mine, 0).unwrap()[..] else {
        panic!("the acceptance");
    };
    courier.delete(&mine, &entry.id, 0).unwrap();
    bob.new_contact_card(alices).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.contact(id).unwrap().pending);

    // Hearing nothing, Alice introduces herself again, and applies Bob's
    // answer, which carries the fresh card.
    introduce(&alice, id).await;
    bob.receive(Origin::Courier).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let fresh = bob
        .opening_at(bob.contact(alices).unwrap().my_card())
        .unwrap()
        .mailbox();
    assert_eq!(alice.contact_card(id).unwrap().mailbox(), fresh);
    // Her next pull sends Bob the update accepting owes him, at that card.
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert!(!bob.contact(alices).unwrap().acceptance_unconfirmed());

    // Bob pays her, telling her; only the completed proof reaches her.
    let to = bob.contact_card(alices).unwrap();
    bob.pay(vec![tell(&to, Some(1))], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    for entry in courier.list(&to.mailbox(), 0).unwrap() {
        courier.delete(&to.mailbox(), &entry.id, 0).unwrap();
    }
    nodes.flush_and_scan().await;
    bob.ratchet().await.unwrap();
    bob.deliver(0, Destination::Courier(network.courier.clone().unwrap()))
        .await
        .unwrap();
    let receipts = alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(receipts.received[0].from, Some(id));
    std::fs::remove_dir_all(dir).unwrap();
}

/// An introduction posted after the acceptance it asks for, but before its
/// introducer read that, asks for the acceptance again, which is posted
/// again: the introducer finds two, applies one as its first update and
/// leaves the other unopened, since only its contact's current card opens an
/// update once one applied. Its state is that of one acceptance, and its
/// update confirms the acceptance.
#[tokio::test]
async fn an_acceptance_posted_twice_is_applied_once() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let mine = alice
        .opening_at(alice.contact(id).unwrap().mine[0])
        .unwrap()
        .mailbox();
    alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    assert_eq!(courier.list(&mine, 0).unwrap().len(), 1);
    // Before reading it, Alice asks again, and Bob answers again.
    alice.send_contact_request(id, None, None).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(courier.list(&mine, 0).unwrap().len(), 2);

    alice.receive(Origin::Courier).await.unwrap();
    let bobs_card = bob
        .opening_at(bob.contact(alices).unwrap().my_card())
        .unwrap()
        .mailbox();
    let applied = alice.contact(id).unwrap().clone();
    assert!(!applied.pending);
    assert_eq!(applied.card.0.mailbox(), bobs_card);
    assert_eq!(
        applied
            .earlier
            .iter()
            .map(|card| card.0.mailbox())
            .collect::<Vec<_>>(),
        vec![public.mailbox()]
    );
    // The other is left at the courier to expire, and a later pull, which
    // sends the update accepting owes Bob, changes nothing it applied.
    assert_eq!(courier.list(&mine, 0).unwrap().len(), 1);
    alice.receive(Origin::Courier).await.unwrap();
    let contact = alice.contact(id).unwrap();
    assert_eq!(contact.card, applied.card);
    assert_eq!(contact.earlier, applied.earlier);
    assert_eq!(contact.applied_at, applied.applied_at);
    assert_eq!(courier.list(&mine, 0).unwrap().len(), 1);
    bob.receive(Origin::Courier).await.unwrap();
    assert!(!bob.contact(alices).unwrap().acceptance_unconfirmed());
    std::fs::remove_dir_all(dir).unwrap();
}

/// The introducer read the acceptance, and the update it then sent, which
/// would confirm it, expired unread at the courier. Its next request,
/// authenticated under its card and sent to the card the acceptance gave it,
/// shows it holds that card: taking it confirms the acceptance, saved with
/// the request, and a payment names the contact.
#[tokio::test]
async fn a_request_from_the_contact_confirms_an_acceptance_whose_update_expired() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let storage = FailNextSaveStorage::default();
    let mut bob = storage
        .open(
            &network,
            &fresh_wallet(&network).await.wallet().to_keyfile(),
        )
        .await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let first = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    // No contact yet: a payment to her request can carry Bob's card.
    assert!(bob.can_attach_card(&first.opening));
    let card = bob.introductions()[0].card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    // Alice reads the acceptance, and her next pull sends the update it
    // owes Bob, which expires unread at his card for her.
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    alice.receive(Origin::Courier).await.unwrap();
    let bobs_card = bob
        .opening_at(bob.contact(alices).unwrap().my_card())
        .unwrap()
        .mailbox();
    let lost = courier.list(&bobs_card, 0).unwrap();
    assert!(!lost.is_empty());
    for entry in lost {
        courier.delete(&bobs_card, &entry.id, unix_now()).unwrap();
    }
    bob.receive(Origin::Courier).await.unwrap();
    assert!(bob.contact(alices).unwrap().acceptance_unconfirmed());
    assert_eq!(bob.attribution(&first.opening).map(|c| c.id), None);
    // Told nothing, yet accepted: no card goes to her either, which front
    // ends read to offer no Attach.
    assert!(!bob.can_attach_card(&first.opening));

    // Her next request goes to that card, authenticated under hers.
    let later = alice.send_contact_request(id, None, None).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert!(
        bob.requests()
            .iter()
            .any(|r| r.request == later && r.from == alices)
    );
    assert!(!bob.contact(alices).unwrap().acceptance_unconfirmed());
    assert_eq!(bob.attribution(&first.opening).map(|c| c.id), Some(alices));
    let stored = open_saved_wallet(
        network.clone(),
        &storage.stored.load().await.unwrap().unwrap(),
    )
    .await;
    assert!(!stored.contact(alices).unwrap().acceptance_unconfirmed());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A payment carries out what its payer reviewed, or nothing: where the
/// contacts changed between the review and `pay` (another tab accepted the
/// introduction, then the acceptance was confirmed), a reviewed card that
/// can no longer go, or a reviewed contact the wallet would no longer tell,
/// is refused before any coin or card is made. An anonymous review stays
/// anonymous, and one without a card carries none, whatever the setting.
#[tokio::test]
async fn a_payment_carries_out_its_reviewed_disclosure_or_nothing() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    bob.set_share_card(true).await.unwrap();
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let first = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    // Reviewed: nobody told, Bob's card attached.
    assert_eq!(bob.attribution(&first.opening).map(|c| c.id), None);
    assert!(bob.can_attach_card(&first.opening));
    let reviewed = |tell: Option<u32>, attach_card: bool| Recipient {
        // What the review shows decides, not these.
        tell_sender: tell.is_none(),
        attach_card: Some(!attach_card),
        expect: Some(Disclosure { tell, attach_card }),
        ..recipient(&first, None, None)
    };
    let card = bob.introductions()[0].card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    let (balance, transfers, issued) = (
        bob.wallet().balance(),
        bob.history().len(),
        bob.wallet().addresses_issued(),
    );
    let unchanged = |bob: &WalletService| {
        assert_eq!(bob.wallet().balance(), balance);
        assert_eq!(bob.history().len(), transfers);
        assert_eq!(bob.wallet().addresses_issued(), issued);
    };
    // Accepted since: no card can go to her.
    let refused = bob
        .pay(
            vec![recipient(&first, None, None), reviewed(None, true)],
            Duration::ZERO,
            |_| async {},
        )
        .await;
    assert!(matches!(
        refused,
        Err(Error::DisclosureChanged { index: 1 })
    ));
    assert_eq!(
        refused.as_ref().err().map(Error::payment_outcome),
        Some(PaymentOutcome::NotMade)
    );
    unchanged(&bob);
    // Nor can she be told before the wallet confirms the acceptance.
    assert!(matches!(
        bob.pay(
            vec![reviewed(Some(alices), false)],
            Duration::ZERO,
            |_| async {}
        )
        .await,
        Err(Error::DisclosureChanged { index: 0 })
    ));
    unchanged(&bob);

    // Her confirmation arrives: the wallet would name her now, and a
    // payment reviewed as anonymous, without a card, goes as reviewed.
    alice.receive(Origin::Courier).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.attribution(&first.opening).map(|c| c.id), Some(alices));
    let paid = bob
        .pay(vec![reviewed(None, false)], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    let anonymous = bob.history().iter().find(|t| t.id == paid.ids[0]).unwrap();
    assert_eq!(anonymous.sender_card, None, "nobody told");
    assert!(!anonymous.card_shared, "and no card, whatever the setting");
    std::fs::remove_dir_all(dir).unwrap();
}

/// A note goes only in an anonymous handoff with no card, judged by what
/// the payment would disclose once its review stands in for `tell_sender`
/// and `attach_card`: a noted payment reviewed to carry a card, or to tell
/// a contact who paid, is refused whole, before anything is made, rather
/// than sent without the card or with the note in an authenticated
/// handoff. One reviewed as anonymous without a card pays as reviewed.
#[tokio::test]
async fn a_noted_payment_reviewed_to_tell_or_carry_a_card_is_refused() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    bob.set_share_card(true).await.unwrap();
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let first = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let reviewed = |tell: Option<u32>, attach_card: bool| Recipient {
        // What the review shows decides, not these.
        tell_sender: tell.is_none(),
        attach_card: Some(!attach_card),
        expect: Some(Disclosure { tell, attach_card }),
        note: Some(b"for alice".to_vec()),
        ..recipient(&first, None, None)
    };
    let (balance, transfers, issued) = (
        bob.wallet().balance(),
        bob.history().len(),
        bob.wallet().addresses_issued(),
    );
    let unchanged = |bob: &WalletService| {
        assert_eq!(bob.wallet().balance(), balance);
        assert_eq!(bob.history().len(), transfers);
        assert_eq!(bob.wallet().addresses_issued(), issued);
    };
    // A card could go to her now: reviewed with one, a noted payment is
    // refused.
    assert!(bob.can_attach_card(&first.opening));
    let refused = bob
        .pay(vec![reviewed(None, true)], Duration::ZERO, |_| async {})
        .await;
    assert!(matches!(refused, Err(Error::InvalidNote)), "{refused:?}");
    unchanged(&bob);
    // Accepted and confirmed: the wallet would tell her who paid. Reviewed
    // so, a noted payment is refused.
    let card = bob.introductions()[0].card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.attribution(&first.opening).map(|c| c.id), Some(alices));
    let (balance, transfers, issued) = (
        bob.wallet().balance(),
        bob.history().len(),
        bob.wallet().addresses_issued(),
    );
    let unchanged = |bob: &WalletService| {
        assert_eq!(bob.wallet().balance(), balance);
        assert_eq!(bob.history().len(), transfers);
        assert_eq!(bob.wallet().addresses_issued(), issued);
    };
    let refused = bob
        .pay(
            vec![reviewed(Some(alices), false)],
            Duration::ZERO,
            |_| async {},
        )
        .await;
    assert!(matches!(refused, Err(Error::InvalidNote)), "{refused:?}");
    unchanged(&bob);
    // Reviewed as anonymous without a card, it pays so, with its note.
    let paid = bob
        .pay(vec![reviewed(None, false)], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    let sent = bob.history().iter().find(|t| t.id == paid.ids[0]).unwrap();
    assert_eq!(sent.sender_card, None, "nobody told");
    assert!(!sent.card_shared, "and no card");
    assert_eq!(bob.wallet().note(&sent.coin), Some(&b"for alice"[..]));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A payment of a request listed as open (`require_unpaid`) is refused,
/// unmade, once the wallet has paid or dismissed that signed request, or
/// where a batch names it twice.
#[tokio::test]
async fn a_request_listed_as_open_is_not_paid_once_settled_or_twice() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let first = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    let second = alice
        .send_contact_request(id, Some(Value(1)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let open = |request| Recipient {
        require_unpaid: true,
        listed: None,
        ..recipient(request, None, None)
    };
    let balance = bob.wallet().balance();
    // Named twice in one batch, whether or not the other asks for the check.
    for twice in [
        vec![open(&first), open(&first)],
        vec![recipient(&first, None, None), open(&first)],
    ] {
        let refused = bob.pay(twice, Duration::ZERO, |_| async {}).await;
        assert!(matches!(refused, Err(Error::RequestAlreadySettled)));
        assert_eq!(
            refused.as_ref().err().map(Error::payment_outcome),
            Some(PaymentOutcome::NotMade)
        );
        assert_eq!(bob.wallet().balance(), balance);
    }
    bob.pay(vec![open(&first)], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    // A stale listing still offers it: paid, it is refused.
    assert!(matches!(
        bob.pay(
            vec![open(&first), open(&second)],
            Duration::ZERO,
            |_| async {}
        )
        .await,
        Err(Error::RequestAlreadySettled)
    ));
    // The other request is still open.
    assert_eq!(bob.history().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A request paid from where it was listed (`listed`) is paid only while
/// that listing still holds it open: an introduction dismissed since (which
/// records no dismissal of its requests), or a contact's request the
/// contact cancelled since, is refused, unmade, though no paid or dismissed
/// record names it.
#[tokio::test]
async fn a_request_is_paid_from_its_listing_only_while_the_listing_holds_it() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let first = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    let from = |listed| Recipient {
        require_unpaid: true,
        listed: Some(listed),
        ..recipient(&first, None, None)
    };
    let introduced = Listed::Introduced {
        card,
        hash: first.request_hash().unwrap(),
    };
    let balance = bob.wallet().balance();
    // Another request's hash under that introduction is not this one.
    let other = Listed::Introduced {
        card,
        hash: [7; 32],
    };
    assert!(matches!(
        bob.pay(vec![from(other)], Duration::ZERO, |_| async {})
            .await,
        Err(Error::RequestAlreadySettled)
    ));
    // Another tab of the wallet lists the same introduction.
    let mut other_tab = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    other_tab.receive(Origin::Courier).await.unwrap();
    assert_eq!(other_tab.introductions().len(), 1);
    // Dismissed since in this one: the dismissal is saved, as a record of
    // the request as that introduction carried it, before its entries go,
    // so every copy reading the saved wallet knows it.
    let hash = first.request_hash().unwrap();
    assert!(bob.dismiss_introduction(card, &[hash]).await.unwrap());
    let saved = bob.wallet().to_keyfile();
    assert!(
        open_saved_wallet(network.clone(), &saved)
            .await
            .wallet()
            .contacts()
            .introduction_dismissed(card, &hash)
    );
    // The other tab takes up the saved wallet at its next turn, as the
    // browser's lock does, and its row pays nothing.
    let storage = MemoryStorage::new();
    storage.save(&saved).await.unwrap();
    let mut other_tab = other_tab.reopen(Box::new(storage)).await.unwrap();
    assert!(matches!(
        other_tab
            .pay(vec![from(introduced)], Duration::ZERO, |_| async {})
            .await,
        Err(Error::RequestAlreadySettled)
    ));
    // Nor does a row still showing it here.
    let refused = bob
        .pay(vec![from(introduced)], Duration::ZERO, |_| async {})
        .await;
    assert!(matches!(refused, Err(Error::RequestAlreadySettled)));
    assert_eq!(
        refused.as_ref().err().map(Error::payment_outcome),
        Some(PaymentOutcome::NotMade)
    );
    assert_eq!(bob.wallet().balance(), balance);

    // A contact's request, cancelled by the contact since it was listed.
    let second = alice
        .send_contact_request(id, Some(Value(1)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let hash = second.request_hash().unwrap();
    let listed = bob
        .received_requests()
        .iter()
        .find(|r| r.hash == hash && r.from == alices)
        .map(|r| Listed::Received(r.id()))
        .expect("listed from Alice");
    let pay_second = |listed| Recipient {
        require_unpaid: true,
        listed: Some(listed),
        ..recipient(&second, None, None)
    };
    alice.cancel_contact_request(id, hash).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert!(matches!(
        bob.pay(vec![pay_second(listed)], Duration::ZERO, |_| async {})
            .await,
        Err(Error::RequestAlreadySettled)
    ));
    assert_eq!(bob.wallet().balance(), balance);
    // One its listing still holds open is paid.
    let third = alice
        .send_contact_request(id, Some(Value(1)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let hash = third.request_hash().unwrap();
    let listed = bob
        .received_requests()
        .iter()
        .find(|r| r.hash == hash)
        .map(|r| Listed::Received(r.id()))
        .expect("listed from Alice");
    bob.pay(
        vec![Recipient {
            require_unpaid: true,
            listed: Some(listed),
            ..recipient(&third, None, None)
        }],
        Duration::ZERO,
        |_| async {},
    )
    .await
    .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

/// Dismissing an introduction closes that introduction's listing of its
/// requests, and no other: a request a contact sent, which another sender
/// forwarded in an introduction, stays open and payable from the contact's
/// row once the forwarded copy is dismissed, in this copy of the wallet and
/// in one reopened from what it saved.
#[tokio::test]
async fn dismissing_a_forwarded_request_leaves_the_contacts_own_open() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let carol = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let public = bob.public_card().await.unwrap();
    // Alice is Bob's contact, and asks him for 2.
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let asked = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    let hash = asked.request_hash().unwrap();
    // Carol, no contact, forwards Alice's request to Bob in an introduction.
    let forwarded = glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        &public.opening,
        Some(&carol.wallet().mailbox_key(0)),
        &CourierMessage::Introduction {
            card: card_at(&carol, 0),
            request: Some(Box::new(asked.clone())),
            attribution: Vec::new(),
        },
    )
    .unwrap();
    courier
        .post(&public.opening.mailbox(), &forwarded, unix_now())
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let carols = bob
        .introductions()
        .iter()
        .find(|i| i.requests.iter().any(|r| r.request == asked))
        .expect("Carol's introduction carries it")
        .card
        .mailbox();
    assert!(bob.dismiss_introduction(carols, &[hash]).await.unwrap());
    let alice_row = |bob: &WalletService| {
        bob.received_requests()
            .iter()
            .find(|r| r.hash == hash && r.from == alices)
            .map(|r| (r.state, Listed::Received(r.id())))
            .expect("Alice's row")
    };
    // Carol's listing is closed; Alice's is not, here or once reopened.
    let mut bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    assert!(
        bob.wallet()
            .contacts()
            .introduction_dismissed(carols, &hash)
    );
    let (state, listed) = alice_row(&bob);
    assert_eq!(state, glass_wallet::contacts::RequestState::Open);
    bob.pay(
        vec![Recipient {
            require_unpaid: true,
            listed: Some(listed),
            ..recipient(&asked, None, None)
        }],
        Duration::ZERO,
        |_| async {},
    )
    .await
    .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

/// A request paid from its listing is one listed as open: naming the
/// listing (`listed`) asks the same of the wallet as `require_unpaid`, so a
/// caller that names only the listing does not pay an introduction's
/// request twice while the introduction is still listed.
#[tokio::test]
async fn a_listed_request_is_paid_once_whatever_else_the_caller_asks() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let asked = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let listed = Listed::Introduced {
        card: bob.introductions()[0].card.mailbox(),
        hash: asked.request_hash().unwrap(),
    };
    let from_listing = || Recipient {
        listed: Some(listed),
        ..recipient(&asked, None, None)
    };
    bob.pay(vec![from_listing()], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    // Still listed (its payment not yet settled), and paid: refused.
    assert_eq!(bob.introductions().len(), 1);
    let refused = bob
        .pay(vec![from_listing()], Duration::ZERO, |_| async {})
        .await;
    assert!(matches!(refused, Err(Error::RequestAlreadySettled)));
    assert_eq!(bob.wallet().balance(), Value(8), "paid once");
    std::fs::remove_dir_all(dir).unwrap();
}

/// A request the user dismissed with an introduction is not listed from
/// that card again: neither as another introduction's nor, once the sender
/// is accepted from a later introduction, as the new contact's.
#[tokio::test]
async fn a_request_dismissed_with_an_introduction_stays_dismissed_once_its_sender_is_accepted() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut carol = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let public = bob.public_card().await.unwrap();
    let id = carol.add_contact("bob".into(), &public).await.unwrap();
    let asked = carol
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    let hash = asked.request_hash().unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    assert!(bob.dismiss_introduction(card, &[hash]).await.unwrap());
    // Carol introduces herself again, with no request, and Bob accepts.
    let index = carol.contact(id).unwrap().mine[0];
    courier
        .post(
            &public.opening.mailbox(),
            &sealed_introduction(&carol, index, &public.opening),
            unix_now(),
        )
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let carols = bob.accept_introduction(card, "carol".into()).await.unwrap();
    // Then the dismissed request arrives again from her card.
    let again = glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        &public.opening,
        Some(&carol.wallet().mailbox_key(index)),
        &CourierMessage::Introduction {
            card: card_at(&carol, index),
            request: Some(Box::new(asked.clone())),
            attribution: Vec::new(),
        },
    )
    .unwrap();
    courier
        .post(&public.opening.mailbox(), &again, unix_now())
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert!(
        !bob.received_requests()
            .iter()
            .any(|r| r.hash == hash && r.from == carols),
        "not listed as the new contact's"
    );
    assert!(bob.introductions().is_empty(), "nor as an introduction's");
    // Nor when Carol, having heard of the acceptance and moved on from the
    // card she was accepted from by more cards than Bob keeps of hers,
    // sends the same signed request to the card Bob gave her, as a
    // contact's request.
    carol.receive(Origin::Courier).await.unwrap();
    assert!(
        !carol.contact(id).unwrap().pending,
        "Carol has the acceptance"
    );
    for _ in 0..17 {
        carol.new_contact_card(id).await.unwrap();
        bob.receive(Origin::Courier).await.unwrap();
        carol.receive(Origin::Courier).await.unwrap();
    }
    assert!(
        bob.wallet().contacts().holding(card).is_none(),
        "the card she was accepted from is no longer kept"
    );
    let bobs = carol.contact(id).unwrap().card.0.clone();
    let current = carol.contact(id).unwrap().my_card();
    let direct = glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        &bobs.opening,
        Some(&carol.wallet().mailbox_key(current)),
        &CourierMessage::Request {
            request: asked.clone(),
        },
    )
    .unwrap();
    courier
        .post(&bobs.opening.mailbox(), &direct, unix_now())
        .unwrap();
    let rejected = bob.receive(Origin::Courier).await.unwrap().rejected;
    assert_eq!(rejected, 0, "taken as the contact's message");
    assert!(
        !bob.received_requests().iter().any(|r| r.hash == hash),
        "not listed from a contact's request either"
    );
    assert!(bob.requests().iter().all(|r| r.request != asked));
    // Nor is it paid from the introduction's listing a row may still show.
    let balance = bob.wallet().balance();
    let refused = bob
        .pay(
            vec![Recipient {
                listed: Some(Listed::Introduced { card, hash }),
                ..recipient(&asked, None, None)
            }],
            Duration::ZERO,
            |_| async {},
        )
        .await;
    assert!(matches!(refused, Err(Error::RequestAlreadySettled)));
    assert_eq!(bob.wallet().balance(), balance, "nothing paid");
    std::fs::remove_dir_all(dir).unwrap();
}

/// A card goes only with a coin handed over through a courier: a payment
/// handed over by file that was to carry one, reviewed or asked for, is
/// refused before anything is made, and the sharing setting gives one
/// handed over by file none, so no card is recorded that the payee never
/// gets.
#[tokio::test]
async fn a_card_goes_only_with_a_courier_handoff() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut bob = fresh_wallet(&network).await;
    let carol = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    bob.set_share_card(true).await.unwrap();
    let to = carol.request_at(0, None, None).unwrap();
    assert!(bob.can_attach_card(&to.opening));
    let (balance, issued) = (bob.wallet().balance(), bob.wallet().addresses_issued());
    for destination in [Destination::Manual, Destination::FileDownload] {
        for refused in [
            Recipient {
                expect: Some(Disclosure {
                    tell: None,
                    attach_card: true,
                }),
                ..recipient(&to, Some(1), Some(destination.clone()))
            },
            Recipient {
                attach_card: Some(true),
                ..recipient(&to, Some(1), Some(destination.clone()))
            },
        ] {
            let refused = bob.pay(vec![refused], Duration::ZERO, |_| async {}).await;
            assert!(matches!(refused, Err(Error::CardNeedsCourier { index: 0 })));
            assert_eq!(
                refused.as_ref().err().map(Error::payment_outcome),
                Some(PaymentOutcome::NotMade)
            );
            assert_eq!(bob.wallet().balance(), balance);
            assert_eq!(bob.wallet().addresses_issued(), issued, "no card issued");
        }
    }
    let paid = bob
        .pay(
            vec![recipient(&to, Some(1), Some(Destination::Manual))],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let manual = bob.history().iter().find(|t| t.id == paid.ids[0]).unwrap();
    assert!(!manual.card_shared, "the setting gives a file none");
    assert_eq!(bob.wallet().addresses_issued(), issued);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Alice introduced herself at Bob's public card and, a minute later by the
/// courier's clock, at a card he gave with a payment; she holds his public
/// card. Each variant of the acceptance answers the newest entry of its own
/// mailbox, so when the acceptance is lost and Alice asks again at the
/// public card, naming another courier, her introduction is fresh in that
/// mailbox, though older than the entry at the card given, and the
/// acceptance follows it there.
#[tokio::test]
async fn each_acceptance_variant_is_ordered_within_its_own_mailbox() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let (working, _working_store, working_dir) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let carol = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    // Bob gives Carol a card with a payment, then issues his public card.
    bob.set_share_card(true).await.unwrap();
    let paid = bob
        .pay(
            vec![recipient(
                &carol.request_at(0, None, None).unwrap(),
                Some(1),
                None,
            )],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let shared = bob.wallet().addresses_issued() - 1;
    let shared = bob.opening_at(shared).unwrap();
    settle(&mut nodes, &mut bob, &network, paid.ids[0]).await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let index = alice.contact(id).unwrap().mine[0];
    let mine = alice.opening_at(index).unwrap().mailbox();
    alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    let at_shared = glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        &shared,
        Some(&alice.wallet().mailbox_key(index)),
        &CourierMessage::Introduction {
            card: alice
                .wallet()
                .signed_card(Chain::Local, index, network.courier.clone())
                .unwrap(),
            request: None,
            attribution: Vec::new(),
        },
    )
    .unwrap();
    courier
        .post(&shared.mailbox(), &at_shared, unix_now() + 60)
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let [introduction] = bob.introductions() else {
        panic!("one introduction from Alice's card");
    };
    let card = introduction.card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    assert!(!bob.contact(alices).unwrap().reply_pending());
    // Both variants expire unread.
    let lost = courier.list(&mine, 0).unwrap();
    assert_eq!(lost.len(), 2);
    for entry in lost {
        courier.delete(&mine, &entry.id, unix_now()).unwrap();
    }
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.contact(id).unwrap().pending);

    // Hearing nothing, Alice moves her card for Bob to another courier and
    // asks again at his public card.
    alice
        .set_contacts_courier(Some(id), Some(working.clone()))
        .await
        .unwrap();
    alice.send_contact_request(id, None, None).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert!(!bob.contact(alices).unwrap().reply_pending());
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(working_dir).unwrap();
}

/// How a [`controlled_courier`] answers.
const SERVES: u8 = 0;
/// It stores a post and answers `503`, as a courier whose response was lost.
const LOSES_RESPONSES: u8 = 1;
/// It answers `503` to everything, as a courier that is down.
const DOWN: u8 = 2;

/// A courier over a store of its own, answering as its mode says: its URL,
/// the mode, how many posts reached it, and the store's directory.
async fn controlled_courier(
    nodes: &Nodes,
) -> (
    String,
    Arc<std::sync::atomic::AtomicU8>,
    Arc<std::sync::atomic::AtomicUsize>,
    std::path::PathBuf,
) {
    use axum::response::IntoResponse;
    use std::sync::atomic::Ordering::SeqCst;
    let (_, store, dir) = nodes.courier_url().await;
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(SERVES));
    let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (layer_mode, layer_posts) = (mode.clone(), posts.clone());
    let url = glass_node::testing::spawn_courier_with(store, move |router| {
        router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let mode = layer_mode.load(SeqCst);
                let post =
                    request.method() == axum::http::Method::POST && request.uri().path() != "/list";
                if post {
                    layer_posts.fetch_add(1, SeqCst);
                }
                async move {
                    match mode {
                        DOWN => axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        LOSES_RESPONSES if post => {
                            next.run(request).await;
                            axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                        }
                        _ => next.run(request).await,
                    }
                }
            },
        ))
    })
    .await;
    (url, mode, posts, dir)
}

/// An acceptance the courier took though its response was lost is still
/// read by the introducer, whose update then names another courier, the
/// first going down. Applying that update confirms the acceptance: it is
/// owed no more, nothing is posted at the old courier again, and a payment
/// names the contact.
#[tokio::test]
async fn an_update_confirms_an_acceptance_whose_post_seemed_to_fail() {
    use std::sync::atomic::Ordering::SeqCst;
    let (nodes, _courier, dir, network) = contact_fixture().await;
    let (lossy, mode, posts, lossy_dir) = controlled_courier(&nodes).await;
    let (working, _working_store, working_dir) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    alice
        .set_contacts_courier(Some(id), Some(lossy.clone()))
        .await
        .unwrap();
    let request = alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    // The courier takes the acceptance, and Bob hears an error.
    mode.store(LOSES_RESPONSES, SeqCst);
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    assert!(bob.contact(alices).unwrap().reply_pending());
    mode.store(SERVES, SeqCst);
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    // Alice moves her card for Bob to another courier, which her update
    // tells him, and the first goes down.
    alice
        .set_contacts_courier(Some(id), Some(working.clone()))
        .await
        .unwrap();
    mode.store(DOWN, SeqCst);
    bob.receive(Origin::Courier).await.unwrap();
    let contact = bob.contact(alices).unwrap();
    assert_eq!(contact.card.0.courier, Some(working));
    assert!(!contact.acceptance_unconfirmed() && !contact.reply_pending());
    assert_eq!(
        bob.attribution(&request.opening).map(|c| c.id),
        Some(alices)
    );
    let tried = posts.load(SeqCst);
    bob.receive(Origin::Courier).await.unwrap();
    let reopened = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    assert!(!reopened.contact(alices).unwrap().acceptance_unconfirmed());
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        posts.load(SeqCst),
        tried,
        "nothing posted at the old courier"
    );
    for dir in [dir, lossy_dir, working_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// An introducer holding Bob's public card introduced itself there and at a
/// card he gave with a payment, both naming a courier that is down: Bob's
/// acceptance has a variant under each card. A fresh introduction at the card
/// given replaces only that card's variant, and the one under the public
/// card, the only one the introducer can open, is posted once the courier is
/// back.
#[tokio::test]
async fn answering_again_keeps_the_acceptance_under_each_card() {
    use std::sync::atomic::Ordering::SeqCst;
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let (flaky, mode, _posts, flaky_dir) = controlled_courier(&nodes).await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let carol = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    // Bob gives Carol a card with a payment, then issues his public card.
    bob.set_share_card(true).await.unwrap();
    let paid = bob
        .pay(
            vec![recipient(
                &carol.request_at(0, None, None).unwrap(),
                Some(1),
                None,
            )],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let shared = bob.wallet().addresses_issued() - 1;
    let shared = bob.opening_at(shared).unwrap();
    settle(&mut nodes, &mut bob, &network, paid.ids[0]).await;
    let public = bob.public_card().await.unwrap();
    // Alice adds Bob from his public card; her card for him names the
    // courier that goes down. She asks him there, and at the card given.
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    alice
        .set_contacts_courier(Some(id), Some(flaky.clone()))
        .await
        .unwrap();
    alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    let mine = alice.contact(id).unwrap().mine[0];
    let at_shared = |alice: &WalletService| {
        glass_wallet::message::seal_message(
            Chain::Local.hrp(),
            &shared,
            Some(&alice.wallet().mailbox_key(mine)),
            &CourierMessage::Introduction {
                card: alice
                    .wallet()
                    .signed_card(Chain::Local, mine, Some(flaky.clone()))
                    .unwrap(),
                request: None,
                attribution: Vec::new(),
            },
        )
        .unwrap()
    };
    courier
        .post(&shared.mailbox(), &at_shared(&alice), unix_now())
        .unwrap();
    mode.store(DOWN, SeqCst);
    bob.receive(Origin::Courier).await.unwrap();
    let [introduction] = bob.introductions() else {
        panic!("one introduction from Alice's card");
    };
    let card = introduction.card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    assert!(bob.contact(alices).unwrap().reply_pending());
    // Hearing nothing, Alice introduces herself again at the card given.
    courier
        .post(&shared.mailbox(), &at_shared(&alice), unix_now() + 1)
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert!(bob.contact(alices).unwrap().reply_pending());
    // The courier is back: the acceptance under the public card reaches her.
    mode.store(SERVES, SeqCst);
    bob.receive(Origin::Courier).await.unwrap();
    assert!(!bob.contact(alices).unwrap().reply_pending());
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    for dir in [dir, flaky_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// Two introductions from one card that the courier took in the same second,
/// naming different couriers: the courier lists them in the order they were
/// posted, so the acceptance goes to the courier the later one names, where
/// its sender collects, though by their digests the earlier would be listed
/// last.
#[tokio::test]
async fn an_acceptance_goes_where_the_later_introduction_of_one_second_names() {
    let (nodes, courier, dir, network) = contact_fixture().await;
    let (working, _working_store, working_dir) = nodes.courier_url().await;
    let down = "http://127.0.0.1:1".to_string();
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    // Alice collects her card for Bob at the courier that works.
    alice
        .set_contacts_courier(Some(id), Some(working.clone()))
        .await
        .unwrap();
    let mine = alice.contact(id).unwrap().mine[0];
    let introduction = |named: &str| {
        glass_wallet::message::seal_message(
            Chain::Local.hrp(),
            &public.opening,
            Some(&alice.wallet().mailbox_key(mine)),
            &CourierMessage::Introduction {
                card: alice
                    .wallet()
                    .signed_card(Chain::Local, mine, Some(named.to_string()))
                    .unwrap(),
                request: None,
                attribution: Vec::new(),
            },
        )
        .unwrap()
    };
    // The one naming the courier that is down is posted first, and has the
    // greater digest.
    let working_one = introduction(&working);
    let down_one = loop {
        let sealed = introduction(&down);
        if glass_core::hash::hash(glass_core::hash::Untagged, &[&sealed])
            > glass_core::hash::hash(glass_core::hash::Untagged, &[&working_one])
        {
            break sealed;
        }
    };
    let at = unix_now();
    for sealed in [&down_one, &working_one] {
        courier.post(&public.mailbox(), sealed, at).unwrap();
    }
    bob.receive(Origin::Courier).await.unwrap();
    let [listed] = bob.introductions() else {
        panic!("one introduction from Alice's card");
    };
    assert_eq!(listed.card.courier.as_deref(), Some(working.as_str()));
    let alices = bob
        .accept_introduction(listed.card.mailbox(), "alice".into())
        .await
        .unwrap();
    assert!(!bob.contact(alices).unwrap().reply_pending());
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(working_dir).unwrap();
}

/// A contact's card is never a payment request: a later introduction from
/// the contact's card carrying one for its card, with an amount and a memo,
/// is refused, like one offered first, and the contact keeps its card,
/// also while its acceptance is owed.
#[tokio::test]
async fn an_introduction_never_makes_a_request_the_contacts_card() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let down = "http://127.0.0.1:1".to_string();
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    // Her card for Bob names a courier that is down: the acceptance stays
    // owed.
    alice
        .set_contacts_courier(Some(id), Some(down.clone()))
        .await
        .unwrap();
    alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    let alices = bob.accept_introduction(card, "alice".into()).await.unwrap();
    assert!(bob.contact(alices).unwrap().reply_pending());
    // A later introduction under her card, whose card asks for an amount.
    let mine = alice.contact(id).unwrap().mine[0];
    let asking = alice
        .wallet()
        .signed_request(
            Chain::Local,
            mine,
            network.courier.clone(),
            Some(Value(5)),
            Some("rent".into()),
        )
        .unwrap();
    let envelope = glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        &public.opening,
        Some(&alice.wallet().mailbox_key(mine)),
        &CourierMessage::Introduction {
            card: asking,
            request: None,
            attribution: Vec::new(),
        },
    )
    .unwrap();
    courier
        .post(&public.mailbox(), &envelope, unix_now() + 1)
        .unwrap();
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    let held = bob.contact_card(alices).unwrap();
    assert_eq!(held.mailbox(), card);
    assert_eq!((held.amount, held.memo), (None, None));
    assert_eq!(receipts.rejected, 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A request for more than the maximum money, which no coin can pay (and,
/// past 2^53 - 1, a front end could not list), is not made, and uses up no
/// address nor opts one in to note-derived coins. It is refused like any
/// malformed message where it arrives: in an introduction on the public
/// card, deleted, and from a contact, left in its mailbox. Neither stops the
/// wallet listing its introductions and requests, nor taking the next coin.
#[tokio::test]
async fn a_request_above_the_maximum_money_is_refused_and_stops_nothing() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let carol = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let (alices_id, _) = befriend(&mut alice, &mut bob).await;
    let issued = alice.wallet().addresses_issued();
    let noted = |w: &WalletService| {
        (0..w.wallet().addresses_issued())
            .filter(|&index| w.wallet().accepts_noted_at(index))
            .count()
    };
    let opted_in = noted(&alice);
    let too_much = Some(Value(MAX_MONEY + 1));
    let refused = [
        alice.send_contact_request(alices_id, too_much, None).await,
        alice.new_request(too_much, None).await,
        alice.new_noted_request(too_much, None).await,
    ];
    for result in refused {
        assert!(matches!(
            result,
            Err(Error::Request(
                glass_wallet::request::RequestError::Malformed(_)
            ))
        ));
    }
    assert_eq!(alice.wallet().addresses_issued(), issued);
    assert_eq!(noted(&alice), opted_in);
    // Signed by hand, as a wallet signed one before amounts were bounded.
    let over = |from: &WalletService, index: u32| {
        let request = PaymentRequest {
            amount: Some(Value(MAX_MONEY + 1)),
            ..from.request_at(index, None, None).unwrap()
        };
        let key = from.wallet().mailbox_key(index);
        PaymentRequest {
            signature: Some(glass_core::courier::sign(
                &key,
                &request.request_hash().unwrap(),
            )),
            ..request
        }
    };
    let hrp = Chain::Local.hrp();
    // From Alice, a contact, beside a request that can be paid.
    let asked = alice
        .send_contact_request(alices_id, Some(Value(2)), None)
        .await
        .unwrap();
    let contact = alice.contact(alices_id).unwrap();
    let mine = contact.my_card();
    let from_alice = glass_wallet::message::seal_message(
        hrp,
        &contact.card.0.opening,
        Some(&alice.wallet().mailbox_key(mine)),
        &CourierMessage::Request {
            request: over(&alice, mine),
        },
    )
    .unwrap();
    courier
        .post(&contact.card.0.mailbox(), &from_alice, unix_now())
        .unwrap();
    // From Carol, in an introduction, beside one that carries no request.
    let public = bob.public_card().await.unwrap();
    let from_carol = glass_wallet::message::seal_message(
        hrp,
        &public.opening,
        Some(&carol.wallet().mailbox_key(0)),
        &CourierMessage::Introduction {
            card: card_at(&carol, 0),
            request: Some(Box::new(over(&carol, 0))),
            attribution: Vec::new(),
        },
    )
    .unwrap();
    courier
        .post(&public.mailbox(), &from_carol, unix_now())
        .unwrap();
    courier
        .post(
            &public.mailbox(),
            &sealed_introduction(&carol, 0, &public.opening),
            unix_now() + 1,
        )
        .unwrap();

    // The introduction is deleted on the first pull; Alice's request stays
    // in its mailbox, skipped by each.
    for rejected in [1, 0] {
        let receipts = bob.receive(Origin::Courier).await.unwrap();
        assert_eq!(receipts.rejected, rejected);
        let [introduction] = bob.introductions() else {
            panic!("Carol's introduction");
        };
        assert_eq!(introduction.card.mailbox(), card_at(&carol, 0).mailbox());
        assert!(introduction.requests.is_empty());
        let requests: Vec<_> = bob.requests().into_iter().map(|r| r.request).collect();
        assert_eq!(requests, std::slice::from_ref(&asked));
        assert_eq!(courier.list(&public.mailbox(), 0).unwrap().len(), 1);
    }

    // The next coin is taken.
    let to = alice.contact_card(alices_id).unwrap();
    let paid = alice
        .pay(
            vec![recipient(&to, Some(3), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(bob.requests().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Adding a contact sends nothing; a request to one that has not accepted
/// goes in an introduction, and several from one card are listed as one.
#[tokio::test]
async fn a_request_to_a_pending_contact_travels_in_an_introduction() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let card = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &card).await.unwrap();
    assert!(alice.contact(id).unwrap().pending);
    assert!(courier.list(&card.mailbox(), 0).unwrap().is_empty());
    bob.receive(Origin::Courier).await.unwrap();
    assert!(bob.introductions().is_empty());

    let first = alice
        .send_contact_request(id, Some(Value(5)), Some("lunch".into()))
        .await
        .unwrap();
    let second = alice.send_contact_request(id, None, None).await.unwrap();
    assert!(alice.contact(id).unwrap().pending);
    assert_eq!(alice.contact(id).unwrap().requests.len(), 2);
    assert_eq!(courier.list(&card.mailbox(), 0).unwrap().len(), 2);
    // A request cannot be taken back until the contact has accepted.
    assert!(matches!(
        alice
            .cancel_contact_request(id, first.request_hash().unwrap())
            .await,
        Err(Error::ContactPending(_))
    ));

    bob.receive(Origin::Courier).await.unwrap();
    let [introduction] = bob.introductions() else {
        panic!("one introduction for both requests");
    };
    let from = alice.contact(id).unwrap().mine[0];
    assert_eq!(
        introduction.card.mailbox(),
        alice.opening_at(from).unwrap().mailbox()
    );
    let carried: Vec<_> = introduction.requests.iter().map(|r| &r.request).collect();
    assert_eq!(carried, [&first, &second]);
    // Before acceptance they are not requests from a contact.
    assert!(bob.requests().is_empty());

    // Accepting makes them requests from the new contact, still in the
    // mailbox, and listed once however often it is pulled.
    let address = introduction.card.mailbox();
    let bobs_id = bob
        .accept_introduction(address, "alice".into())
        .await
        .unwrap();
    assert!(bob.introductions().is_empty());
    assert_eq!(bob.requests().len(), 2);
    assert!(bob.requests().iter().all(|r| r.from == bobs_id));
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.requests().len(), 2);
    assert_eq!(courier.list(&card.mailbox(), 0).unwrap().len(), 2);
    // A later session finds them again, as requests from the contact.
    let mut again = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    again.receive(Origin::Courier).await.unwrap();
    assert_eq!(again.requests().len(), 2);
    // Dealing with one deletes its entry.
    bob.dismiss_request(bob.requests()[0].hash()).await.unwrap();
    assert_eq!(courier.list(&card.mailbox(), 0).unwrap().len(), 1);

    // Alice learns of the acceptance, and asks as she would any contact.
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    assert_eq!(alice.contact(id).unwrap().requests.len(), 2);
    let third = alice.send_contact_request(id, None, None).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let asked: Vec<_> = bob.requests().into_iter().map(|r| r.request).collect();
    assert!(asked.contains(&third));
    assert_eq!(bob.requests().len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Dismissing an introduction deletes it and the requests it carried, only
/// when named with exactly those: one that arrived after the listing keeps
/// them all.
#[tokio::test]
async fn dismissing_an_introduction_deletes_its_requests() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let card = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &card).await.unwrap();
    let first = alice.send_contact_request(id, None, None).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let address = bob.introductions()[0].card.mailbox();
    let shown = [first.request_hash().unwrap()];
    // A second request arrives after the first was listed: dismissing what
    // was shown is refused, and deletes nothing.
    let second = alice.send_contact_request(id, None, None).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert!(!bob.dismiss_introduction(address, &shown).await.unwrap());
    assert_eq!(bob.introductions()[0].requests.len(), 2);
    assert_eq!(courier.list(&card.mailbox(), 0).unwrap().len(), 2);
    // Nor does naming none, as for an introduction with no request.
    assert!(!bob.dismiss_introduction(address, &[]).await.unwrap());
    assert_eq!(courier.list(&card.mailbox(), 0).unwrap().len(), 2);
    let both = [shown[0], second.request_hash().unwrap()];
    assert!(bob.dismiss_introduction(address, &both).await.unwrap());
    assert!(courier.list(&card.mailbox(), 0).unwrap().is_empty());
    bob.receive(Origin::Courier).await.unwrap();
    assert!(bob.introductions().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// An introduction is refused unless it is authenticated under the key of
/// the card it carries: nobody can post a request under someone else's card.
#[tokio::test]
async fn an_introduction_not_authenticated_under_its_card_is_refused() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    let hers = card_at(&alice, alice.contact(id).unwrap().mine[0]);
    let asking = carol.new_request(Some(Value(9)), None).await.unwrap();
    let hrp = Chain::Local.hrp();
    let carols_key = carol.wallet().mailbox_key(0);
    let alices_key = alice
        .wallet()
        .mailbox_key(alice.contact(id).unwrap().mine[0]);
    let introduce = |sender: Option<&glass_core::resource::id::PrivateKey>, request| {
        let message = CourierMessage::Introduction {
            card: hers.clone(),
            request,
            attribution: Vec::new(),
        };
        glass_wallet::message::seal_message(hrp, &public.opening, sender, &message).unwrap()
    };
    for envelope in [
        // Carol's request under Alice's card, authenticated as Carol.
        introduce(Some(&carols_key), Some(Box::new(asking.clone()))),
        // Unauthenticated.
        introduce(None, Some(Box::new(asking.clone()))),
    ] {
        courier
            .post(&public.mailbox(), &envelope, unix_now())
            .unwrap();
    }
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 2);
    assert!(bob.introductions().is_empty());
    assert!(courier.list(&public.mailbox(), 0).unwrap().is_empty());
    // Authenticated as Alice, the same card is listed.
    courier
        .post(
            &public.mailbox(),
            &introduce(Some(&alices_key), Some(Box::new(asking))),
            unix_now(),
        )
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.introductions().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Settle `alice`'s payment `id`: its sigil lands, she ratchets, and her
/// proof goes to the courier.
async fn settle(nodes: &mut Nodes, alice: &mut WalletService, network: &Network, id: u64) {
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    alice
        .deliver(id, Destination::Courier(network.courier.clone().unwrap()))
        .await
        .unwrap();
}

/// A payer's card goes with a payment only once the setting is on, for a
/// payee that is no contact; the payee verifies it under the card's key,
/// drops one authenticated under another, and can add the payer from it.
#[tokio::test]
async fn a_payment_carries_the_payers_card_only_when_sharing_is_on() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let carol = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    assert!(!alice.share_card());
    let hrp = Chain::Local.hrp();
    let received_id = |bob: &WalletService| bob.history().last().unwrap().id;

    // Off by default: the handoff is anonymous and carries no card.
    let first = bob.new_request(Some(Value(1)), None).await.unwrap();
    let paid = alice
        .pay(
            vec![recipient(&first, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let key = bob
        .wallet()
        .mailbox_key(bob.wallet().index_of_mailbox(first.mailbox()).unwrap());
    let [envelope] = &envelopes(&courier, &first.mailbox())[..] else {
        panic!("one handoff");
    };
    let Some(CourierMessage::Handoff { handoff }) =
        glass_wallet::message::open_message(hrp, &first.opening, &key, None, envelope)
    else {
        panic!("a plain handoff");
    };
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    bob.receive(Origin::Courier).await.unwrap();
    let id = received_id(&bob);
    assert_eq!(bob.payer_card(id), None);

    // The same coin posted again with a card authenticated under another key
    // is dropped; under the card's own key it is kept.
    let card = card_at(&carol, 0);
    let carded = |card: &glass_wallet::request::PaymentRequest,
                  sender: &glass_core::resource::id::PrivateKey| {
        glass_wallet::message::seal_message(
            hrp,
            &first.opening,
            Some(sender),
            &CourierMessage::CardedHandoff {
                handoff: handoff.clone(),
                card: Box::new(card.clone()),
                attribution: Vec::new(),
            },
        )
        .unwrap()
    };
    let wrong = alice.wallet().mailbox_key(0);
    courier
        .post(&first.mailbox(), &carded(&card, &wrong), unix_now())
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.payer_card(id), None);
    let right = carol.wallet().mailbox_key(0);
    // A card that names no courier is dropped too, though its own key
    // authenticates it: its payer could not be added from it.
    let bare = carol.wallet().signed_card(Chain::Local, 0, None).unwrap();
    courier
        .post(&first.mailbox(), &carded(&bare, &right), unix_now())
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.payer_card(id), None);
    courier
        .post(&first.mailbox(), &carded(&card, &right), unix_now())
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.payer_card(id).unwrap().mailbox(), card.mailbox());
    // The card is kept across a reopen.
    let reopened = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    assert_eq!(reopened.payer_card(id).unwrap().mailbox(), card.mailbox());

    // On: the card is a fresh address of Alice's that takes introductions.
    alice.set_share_card(true).await.unwrap();
    assert!(alice.share_card());
    let second = bob.new_request(Some(Value(1)), None).await.unwrap();
    let paid = alice
        .pay(
            vec![recipient(&second, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let key = bob
        .wallet()
        .mailbox_key(bob.wallet().index_of_mailbox(second.mailbox()).unwrap());
    let [envelope] = &envelopes(&courier, &second.mailbox())[..] else {
        panic!("one handoff");
    };
    let Some(CourierMessage::CardedHandoff {
        handoff,
        card: shared,
        attribution,
    }) = glass_wallet::message::open_message(hrp, &second.opening, &key, None, envelope)
    else {
        panic!("a handoff with a card");
    };
    assert!(glass_wallet::message::verifies_carried_card(
        hrp,
        second.mailbox(),
        &key,
        &handoff,
        &shared,
        &attribution,
    ));
    assert!(alice.wallet().index_of_mailbox(shared.mailbox()).is_some());
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    bob.receive(Origin::Courier).await.unwrap();
    let id = received_id(&bob);
    let attached = bob.payer_card(id).unwrap();
    assert_eq!(attached.mailbox(), shared.mailbox());

    // Bob adds Alice from it, and asking her reaches her as an introduction
    // on that card, which she accepts.
    let alices = bob.add_contact("alice".into(), &attached).await.unwrap();
    let asked = bob
        .send_contact_request(alices, Some(Value(2)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let [introduction] = alice.introductions() else {
        panic!("one introduction");
    };
    assert_eq!(introduction.requests[0].request, asked);
    let address = introduction.card.mailbox();
    alice
        .accept_introduction(address, "bob".into())
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert!(!bob.contact(alices).unwrap().pending);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Sharing a card gives a contact that has not accepted yet a fresh card,
/// not the one its own introductions carry: a payee that adds the payer from
/// it is a separate contact, and the pending contact's introduction still
/// reaches the payee as its own. A wallet whose cards would name no courier
/// attaches none, and does not ask a pending contact.
#[tokio::test]
async fn sharing_a_card_follows_the_payees_contact() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    alice.set_share_card(true).await.unwrap();
    let id = alice
        .add_contact("bob".into(), &bob.public_card().await.unwrap())
        .await
        .unwrap();
    let mine = alice.contact(id).unwrap().mine[0];
    let issued = alice.wallet().addresses_issued();
    // Bob's public card is the pending contact's: paying it attaches a fresh
    // card, not the one Alice made for him.
    let request = bob.public_card().await.unwrap();
    let paid = alice
        .pay(
            vec![recipient(&request, Some(1), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert_eq!(alice.wallet().addresses_issued(), issued + 1);
    let key = bob
        .wallet()
        .mailbox_key(bob.wallet().index_of_mailbox(request.mailbox()).unwrap());
    let [envelope] = &envelopes(&courier, &request.mailbox())[..] else {
        panic!("one handoff");
    };
    let Some(CourierMessage::CardedHandoff { card, .. }) = glass_wallet::message::open_message(
        Chain::Local.hrp(),
        &request.opening,
        &key,
        None,
        envelope,
    ) else {
        panic!("a handoff with a card");
    };
    assert_ne!(card.mailbox(), alice.opening_at(mine).unwrap().mailbox());
    assert_eq!(
        alice.wallet().index_of_mailbox(card.mailbox()),
        Some(issued)
    );
    assert_eq!(card.courier, network.courier);

    // Bob adds Alice from that card, and asking her reaches her as an
    // introduction on it: she accepts, and Bob's contact is no longer pending.
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    bob.receive(Origin::Courier).await.unwrap();
    let attached = bob
        .payer_card(bob.history().last().unwrap().id)
        .expect("the card came with the payment");
    let alices = bob.add_contact("alice".into(), &attached).await.unwrap();
    let asked = bob
        .send_contact_request(alices, Some(Value(2)), None)
        .await
        .unwrap();
    let receipts = alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 0);
    let [introduction] = alice.introductions() else {
        panic!("one introduction");
    };
    assert_eq!(introduction.requests[0].request, asked);
    let address = introduction.card.mailbox();
    alice
        .accept_introduction(address, "bob again".into())
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert!(!bob.contact(alices).unwrap().pending);
    // The card is now an earlier card of Bob's contact, which still holds
    // it: the browser's history no longer offers to add its payer.
    assert_ne!(
        bob.contact_card(alices).unwrap().mailbox(),
        attached.mailbox()
    );
    assert_eq!(
        bob.wallet()
            .contacts()
            .holding(attached.mailbox())
            .map(|c| c.id),
        Some(alices)
    );

    // Alice's first contact for Bob is still pending, and its request
    // reaches Bob as an introduction of its own, not as one from the Alice
    // he added: accepting it makes a second contact, and the request can
    // then be taken back.
    assert!(alice.contact(id).unwrap().pending);
    let hers = alice
        .send_contact_request(id, Some(Value(3)), None)
        .await
        .unwrap();
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 0);
    assert!(bob.requests().iter().all(|r| r.request != hers));
    let [introduction] = bob.introductions() else {
        panic!("one introduction from the pending contact");
    };
    assert_eq!(
        introduction.card.mailbox(),
        alice.opening_at(mine).unwrap().mailbox()
    );
    assert_eq!(introduction.requests[0].request, hers);
    let again = bob
        .accept_introduction(
            alice.opening_at(mine).unwrap().mailbox(),
            "alice again".into(),
        )
        .await
        .unwrap();
    assert_ne!(again, alices);
    assert!(
        bob.requests()
            .iter()
            .any(|r| r.request == hers && r.from == again)
    );
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    alice
        .cancel_contact_request(id, hers.request_hash().unwrap())
        .await
        .unwrap();

    // Dave's cards would name no courier, so nobody could be added from
    // one: his payment carries none, and no address is issued for it.
    let mut dave = fresh_wallet(&Network {
        courier: None,
        ..network.clone()
    })
    .await;
    dave.mint(Value(10)).await.unwrap();
    dave.set_share_card(true).await.unwrap();
    let request = bob.new_request(Some(Value(1)), None).await.unwrap();
    let issued = dave.wallet().addresses_issued();
    dave.pay(
        vec![recipient(&request, None, None)],
        Duration::ZERO,
        |_| async {},
    )
    .await
    .unwrap();
    assert_eq!(dave.wallet().addresses_issued(), issued);
    let key = bob
        .wallet()
        .mailbox_key(bob.wallet().index_of_mailbox(request.mailbox()).unwrap());
    let [envelope] = &envelopes(&courier, &request.mailbox())[..] else {
        panic!("one handoff");
    };
    assert!(matches!(
        glass_wallet::message::open_message(
            Chain::Local.hrp(),
            &request.opening,
            &key,
            None,
            envelope
        ),
        Some(CourierMessage::Handoff { .. })
    ));

    // Erin added Carol while she had a courier, then cleared it: paying
    // Carol, still pending, attaches no card, and asking her fails before
    // anything is issued or sent, since Carol would refuse the introduction.
    let mut erin = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    erin.mint(Value(10)).await.unwrap();
    erin.set_share_card(true).await.unwrap();
    let public = carol.public_card().await.unwrap();
    let carols = erin.add_contact("carol".into(), &public).await.unwrap();
    erin.set_contacts_courier(None, None).await.unwrap();
    let issued = erin.wallet().addresses_issued();
    erin.pay(
        vec![recipient(&public, Some(1), None)],
        Duration::ZERO,
        |_| async {},
    )
    .await
    .unwrap();
    assert_eq!(erin.wallet().addresses_issued(), issued);
    let key = carol
        .wallet()
        .mailbox_key(carol.wallet().index_of_mailbox(public.mailbox()).unwrap());
    let [envelope] = &envelopes(&courier, &public.mailbox())[..] else {
        panic!("one handoff");
    };
    assert!(matches!(
        glass_wallet::message::open_message(
            Chain::Local.hrp(),
            &public.opening,
            &key,
            None,
            envelope
        ),
        Some(CourierMessage::Handoff { .. })
    ));
    assert!(matches!(
        erin.send_contact_request(carols, None, None).await,
        Err(Error::NoCourier)
    ));
    assert_eq!(erin.wallet().addresses_issued(), issued);
    assert!(erin.contact(carols).unwrap().requests.is_empty());
    assert_eq!(courier.list(&public.mailbox(), 0).unwrap().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A recipient's own choice decides whether its payment carries a card,
/// whatever the wallet's setting says.
#[tokio::test]
async fn a_recipients_choice_overrides_the_sharing_setting() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let hrp = Chain::Local.hrp();

    for (setting, attach) in [(false, true), (true, false)] {
        alice.set_share_card(setting).await.unwrap();
        let request = bob.new_request(Some(Value(1)), None).await.unwrap();
        let paid = alice
            .pay(
                vec![Recipient {
                    attach_card: Some(attach),
                    ..recipient(&request, None, None)
                }],
                Duration::ZERO,
                |_| async {},
            )
            .await
            .unwrap();
        let key = bob
            .wallet()
            .mailbox_key(bob.wallet().index_of_mailbox(request.mailbox()).unwrap());
        let [envelope] = &envelopes(&courier, &request.mailbox())[..] else {
            panic!("one handoff");
        };
        let message =
            glass_wallet::message::open_message(hrp, &request.opening, &key, None, envelope);
        if attach {
            let Some(CourierMessage::CardedHandoff { card, .. }) = message else {
                panic!("a handoff with a card");
            };
            assert!(alice.wallet().index_of_mailbox(card.mailbox()).is_some());
        } else {
            assert!(matches!(message, Some(CourierMessage::Handoff { .. })));
        }
        settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// An introduction is dismissed as settled only with exactly the requests
/// the caller saw, each paid and its payment confirmed: a request that
/// arrived since keeps it, with its entries.
#[tokio::test]
async fn a_settled_introduction_is_dismissed_only_with_the_requests_seen() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let card = alice.public_card().await.unwrap();
    let id = bob.add_contact("alice".into(), &card).await.unwrap();
    let first = bob
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let [introduction] = alice.introductions() else {
        panic!("one introduction");
    };
    let from = introduction.card.mailbox();
    let seen = [first.request_hash().unwrap()];
    assert!(!alice.paid_introduced(&introduction.requests[0]));
    let paid = alice
        .pay(
            vec![recipient(&first, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(alice.paid_introduced(&alice.introductions()[0].requests[0]));
    // Paid, not yet confirmed: not settled, which front ends read.
    assert!(!alice.settled_introduced(&alice.introductions()[0].requests[0]));
    assert!(
        !alice
            .dismiss_settled_introduction(from, &seen)
            .await
            .unwrap()
    );
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    assert!(alice.settled_introduced(&alice.introductions()[0].requests[0]));
    // Another request arrives before the dismissal.
    let second = bob
        .send_contact_request(id, Some(Value(3)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.introductions()[0].requests.len(), 2);
    assert!(
        !alice
            .dismiss_settled_introduction(from, &seen)
            .await
            .unwrap()
    );
    assert_eq!(alice.introductions()[0].requests.len(), 2);
    assert!(!alice.paid_introduced(&alice.introductions()[0].requests[1]));
    let both = [seen[0], second.request_hash().unwrap()];
    assert!(
        !alice
            .dismiss_settled_introduction(from, &both)
            .await
            .unwrap()
    );
    assert_eq!(courier.list(&card.mailbox(), 0).unwrap().len(), 2);
    // Exactly the first, once the second is gone too, is dismissed.
    let paid = alice
        .pay(
            vec![recipient(&second, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    assert!(
        !alice
            .dismiss_settled_introduction(from, &seen)
            .await
            .unwrap()
    );
    // A standalone invitation from the same card can arrive after the snapshot.
    introduce(&bob, id).await;
    alice.receive(Origin::Courier).await.unwrap();
    assert!(
        alice
            .dismiss_settled_introduction(from, &both)
            .await
            .unwrap()
    );
    assert_eq!(alice.introductions().len(), 1);
    assert!(alice.introductions()[0].requests.is_empty());
    assert_eq!(courier.list(&card.mailbox(), 0).unwrap().len(), 1);
    assert!(alice.dismiss_introduction(from, &[]).await.unwrap());
    assert!(alice.introductions().is_empty());
    assert!(courier.list(&card.mailbox(), 0).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A request an introduction carried that this wallet paid is recorded when
/// the settled introduction is dismissed, and saved before its entries are
/// deleted: a reopened keyfile still holds it, with the payment that paid it.
/// A request not yet paid, or paid and not settled, leaves no record.
#[tokio::test]
async fn a_paid_introduced_request_is_kept_when_its_introduction_is_dismissed() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let path = dir.join("paid-introduced.bin");
    let storage = glass_wallet::storage::FileStorage::open(path.clone()).unwrap();
    let mut alice = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap()
    .0;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let card = alice.public_card().await.unwrap();
    let id = bob.add_contact("alice".into(), &card).await.unwrap();
    let asked = bob
        .send_contact_request(id, Some(Value(2)), Some("Coffee".into()))
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let from = alice.introductions()[0].card.mailbox();
    let seen = [asked.request_hash().unwrap()];
    assert!(
        !alice
            .dismiss_settled_introduction(from, &seen)
            .await
            .unwrap()
    );
    let paid = alice
        .pay(
            vec![recipient(&asked, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(
        !alice
            .dismiss_settled_introduction(from, &seen)
            .await
            .unwrap()
    );
    assert!(alice.wallet().contacts().paid_introduced().is_empty());
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    assert!(
        alice
            .dismiss_settled_introduction(from, &seen)
            .await
            .unwrap()
    );
    let [record] = alice.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    let record = record.clone();
    assert_eq!(record.card, from);
    assert_eq!(record.hash(), Some(seen[0]));
    assert_eq!(record.request.0.amount, Some(Value(2)));
    assert_eq!(record.request.0.memo.as_deref(), Some("Coffee"));
    assert_eq!(alice.payments_to_request(&record.request.0), paid.ids);
    assert_eq!(
        Some(record.paid_at),
        alice.history()[paid.ids[0] as usize].timestamp
    );
    // The entries are deleted all the same, and the introduction is gone.
    assert!(alice.introductions().is_empty());
    assert!(courier.list(&card.mailbox(), 0).unwrap().is_empty());
    drop(alice);
    let reopened = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(glass_wallet::storage::FileStorage::open(path).unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(reopened.wallet().contacts().paid_introduced(), [record]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A request an introduction carried that this wallet declined is not paid
/// by a separate payment to the same mailbox: its tombstone is a paid one's,
/// but no payment was made to that signed request. It is neither listed as
/// paid nor settled, the introduction is not dismissed as settled, and no
/// record of it as paid is kept.
#[tokio::test]
async fn a_declined_introduced_request_is_not_paid_by_another_payment_to_its_mailbox() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(20)).await.unwrap();
    let card = alice.public_card().await.unwrap();
    let id = bob.add_contact("alice".into(), &card).await.unwrap();
    let declined = bob
        .send_contact_request(id, Some(Value(3)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let from = alice.introductions()[0].card.mailbox();
    let seen = [declined.request_hash().unwrap()];
    alice.dismiss_request(seen[0]).await.unwrap();
    // Twelve paid to another signed request at the same mailbox.
    let index = bob.wallet().index_of_mailbox(declined.mailbox()).unwrap();
    let other = bob
        .wallet()
        .signed_request(
            declined.chain,
            index,
            declined.courier.clone(),
            Some(Value(12)),
            None,
        )
        .unwrap();
    assert_eq!(other.opening, declined.opening);
    let paid = alice
        .pay(
            vec![recipient(&other, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    assert!(alice.wallet().contacts().is_dismissed(&seen[0]));
    assert!(alice.has_paid(&declined.opening));
    let [introduction] = alice.introductions() else {
        panic!("one introduction");
    };
    let [request] = &introduction.requests[..] else {
        panic!("one request");
    };
    assert!(!alice.paid_introduced(request));
    assert!(!alice.settled_introduced(request));
    assert!(
        !alice
            .dismiss_settled_introduction(from, &seen)
            .await
            .unwrap()
    );
    assert!(alice.wallet().contacts().paid_introduced().is_empty());
    assert_eq!(courier.list(&card.mailbox(), 0).unwrap().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A request an introduction carried, paid and its payment confirmed, is
/// settled whatever else went to its mailbox: a later payment there for
/// another request, not yet confirmed, neither keeps it from being settled
/// nor counts among its payments, nor dates it.
#[tokio::test]
async fn a_settled_introduced_request_ignores_another_payment_to_its_mailbox() {
    let (mut nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(20)).await.unwrap();
    let card = alice.public_card().await.unwrap();
    let id = bob.add_contact("alice".into(), &card).await.unwrap();
    let asked = bob
        .send_contact_request(id, Some(Value(3)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let from = alice.introductions()[0].card.mailbox();
    let seen = [asked.request_hash().unwrap()];
    let paid = alice
        .pay(
            vec![recipient(&asked, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    // Twelve to another signed request at the same mailbox, not confirmed.
    let index = bob.wallet().index_of_mailbox(asked.mailbox()).unwrap();
    let other = bob
        .wallet()
        .signed_request(
            asked.chain,
            index,
            asked.courier.clone(),
            Some(Value(12)),
            None,
        )
        .unwrap();
    let later = alice
        .pay(
            vec![recipient(&other, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert_ne!(
        alice.history()[later.ids[0] as usize].confirmation,
        glass_wallet::history::Confirmation::Confirmed
    );
    assert_eq!(alice.payments_to_request(&asked), paid.ids);
    assert_eq!(alice.payments_to_request(&other), later.ids);
    assert!(alice.settled_introduced(&alice.introductions()[0].requests[0]));
    assert!(
        alice
            .dismiss_settled_introduction(from, &seen)
            .await
            .unwrap()
    );
    let [record] = alice.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    assert_eq!(
        Some(record.paid_at),
        alice.history()[paid.ids[0] as usize].timestamp
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A wallet closed after paying an introduced request, before its
/// introduction was dismissed as settled, keeps its history on reopening:
/// the pull that deletes its entry, which its tombstone settles, records it
/// as paid first, and the record is saved before the entry is deleted.
#[tokio::test]
async fn a_paid_introduced_request_is_recorded_after_a_reopen() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let path = dir.join("paid-reopened.bin");
    let storage = glass_wallet::storage::FileStorage::open(path.clone()).unwrap();
    let mut alice = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap()
    .0;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let card = alice.public_card().await.unwrap();
    let id = bob.add_contact("alice".into(), &card).await.unwrap();
    let asked = bob
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let from = alice.introductions()[0].card.mailbox();
    let seen = [asked.request_hash().unwrap()];
    let paid = alice
        .pay(
            vec![recipient(&asked, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    // Closed before the introduction is dismissed as settled.
    drop(alice);
    let mut alice = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(glass_wallet::storage::FileStorage::open(path.clone()).unwrap()),
    )
    .await
    .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.introductions().is_empty());
    assert!(courier.list(&card.mailbox(), 0).unwrap().is_empty());
    let [record] = alice.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    let record = record.clone();
    assert_eq!((record.card, record.hash()), (from, Some(seen[0])));
    assert_eq!(alice.payments_to_request(&record.request.0), paid.ids);
    drop(alice);
    let reopened = reopen(&network, &path).await;
    assert_eq!(reopened.wallet().contacts().paid_introduced(), [record]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An introduction still listed for a request not paid keeps the other
/// request it carried paid and settled, however many payments to other
/// signed requests follow: the evidence of a payment to a request is never
/// pushed out.
#[tokio::test]
async fn a_paid_introduced_request_stays_paid_after_many_later_payments() {
    let (mut nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(1000)).await.unwrap();
    let card = alice.public_card().await.unwrap();
    let id = bob.add_contact("alice".into(), &card).await.unwrap();
    let paid_request = bob
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    let unpaid = bob
        .send_contact_request(id, Some(Value(3)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let from = alice.introductions()[0].card.mailbox();
    let paid = alice
        .pay(
            vec![recipient(&paid_request, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    // 112 payments to other signed requests, sixteen a Send, whose proofs
    // the payer hands over itself (`Manual`), but for each Send's first,
    // which `settle` delivers.
    let index = bob
        .wallet()
        .index_of_mailbox(paid_request.mailbox())
        .unwrap();
    for batch in 0..7 {
        let recipients = (0..16)
            .map(|n| {
                let other = bob
                    .wallet()
                    .signed_request(
                        paid_request.chain,
                        index,
                        None,
                        Some(Value(1)),
                        Some(format!("other {batch} {n}")),
                    )
                    .unwrap();
                recipient(&other, None, Some(Destination::Manual))
            })
            .collect();
        let later = alice
            .pay(recipients, Duration::ZERO, |_| async {})
            .await
            .unwrap();
        settle(&mut nodes, &mut alice, &network, later.ids[0]).await;
    }
    let [introduction] = alice.introductions() else {
        panic!("still listed");
    };
    let listed = |hash| {
        introduction
            .requests
            .iter()
            .find(|r| r.request.request_hash().ok() == Some(hash))
            .expect("listed")
    };
    let first = listed(paid_request.request_hash().unwrap());
    assert!(alice.paid_introduced(first));
    assert!(alice.settled_introduced(first));
    assert_eq!(alice.payments_to_request(&paid_request), paid.ids);
    assert!(!alice.paid_introduced(listed(unpaid.request_hash().unwrap())));
    let hashes = [
        paid_request.request_hash().unwrap(),
        unpaid.request_hash().unwrap(),
    ];
    assert!(
        !alice
            .dismiss_settled_introduction(from, &hashes)
            .await
            .unwrap()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// An introduction carrying a request this wallet paid and one it did not,
/// set up in a wallet saved to `path`: the paid request (eight, "tickets"),
/// the unpaid one (three, "snacks"), the introducer's card mailbox and the
/// payment.
async fn mixed_introduction(
    network: &Network,
    path: &std::path::Path,
) -> (
    WalletService,
    WalletService,
    PaymentRequest,
    PaymentRequest,
    glass_core::resource::id::MailboxId,
    Vec<u64>,
) {
    let storage = glass_wallet::storage::FileStorage::open(path.to_path_buf()).unwrap();
    mixed_introduction_in(network, Box::new(storage)).await
}

/// [`mixed_introduction`] in a wallet saved to `storage`.
async fn mixed_introduction_in(
    network: &Network,
    storage: Box<dyn Storage>,
) -> (
    WalletService,
    WalletService,
    PaymentRequest,
    PaymentRequest,
    glass_core::resource::id::MailboxId,
    Vec<u64>,
) {
    let mut alice = WalletService::create(network.clone(), ReqwestTransport::shared(), storage)
        .await
        .unwrap()
        .0;
    let mut bob = fresh_wallet(network).await;
    alice.mint(Value(20)).await.unwrap();
    let card = alice.public_card().await.unwrap();
    let id = bob.add_contact("alice".into(), &card).await.unwrap();
    let tickets = bob
        .send_contact_request(id, Some(Value(8)), Some("tickets".into()))
        .await
        .unwrap();
    let snacks = bob
        .send_contact_request(id, Some(Value(3)), Some("snacks".into()))
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let from = alice.introductions()[0].card.mailbox();
    let paid = alice
        .pay(
            vec![recipient(&tickets, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    (alice, bob, tickets, snacks, from, paid.ids)
}

/// Reopen the wallet saved to `path`.
async fn reopen(network: &Network, path: &std::path::Path) -> WalletService {
    WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(glass_wallet::storage::FileStorage::open(path.to_path_buf()).unwrap()),
    )
    .await
    .unwrap()
}

/// Accepting an introduction that carries a request this wallet paid (not
/// yet confirmed) and one it did not keeps a record of the paid one, saved
/// with the contact before its entries are deleted; the unpaid one becomes
/// the contact's, and the paid one is not.
#[tokio::test]
async fn accepting_a_mixed_introduction_keeps_the_paid_request() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let path = dir.join("accept-mixed.bin");
    let (mut alice, _bob, tickets, snacks, from, paid) = mixed_introduction(&network, &path).await;
    let mailbox = alice.public_card().await.unwrap().mailbox();
    assert_eq!(courier.list(&mailbox, 0).unwrap().len(), 2);
    let id = alice.accept_introduction(from, "bob".into()).await.unwrap();
    assert!(alice.introductions().is_empty());
    let [record] = alice.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    let record = record.clone();
    assert_eq!(
        (record.card, record.hash()),
        (from, tickets.request_hash().ok())
    );
    assert_eq!(record.request.0.memo.as_deref(), Some("tickets"));
    assert_eq!(alice.payments_to_request(&record.request.0), paid);
    let received = alice.wallet().contacts().received();
    assert_eq!(
        received.len(),
        1,
        "the unpaid request alone is the contact's"
    );
    assert_eq!(
        (received[0].from, received[0].hash),
        (id, snacks.request_hash().unwrap())
    );
    // The paid request's entry is gone, the unpaid one's stays.
    assert_eq!(courier.list(&mailbox, 0).unwrap().len(), 1);
    drop(alice);
    let reopened = reopen(&network, &path).await;
    assert_eq!(reopened.wallet().contacts().paid_introduced(), [record]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Dismissing an introduction that carries a request this wallet paid (not
/// yet confirmed) and one it did not keeps a record of the paid one, saved
/// with the dismissal before any entry is deleted.
#[tokio::test]
async fn dismissing_a_mixed_introduction_keeps_the_paid_request() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let path = dir.join("dismiss-mixed.bin");
    let (mut alice, _bob, tickets, snacks, from, paid) = mixed_introduction(&network, &path).await;
    let mailbox = alice.public_card().await.unwrap().mailbox();
    let hashes = [
        tickets.request_hash().unwrap(),
        snacks.request_hash().unwrap(),
    ];
    assert!(alice.dismiss_introduction(from, &hashes).await.unwrap());
    assert!(alice.introductions().is_empty());
    assert!(courier.list(&mailbox, 0).unwrap().is_empty());
    let [record] = alice.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    let record = record.clone();
    assert_eq!((record.card, record.hash()), (from, Some(hashes[0])));
    assert_eq!(alice.payments_to_request(&record.request.0), paid);
    drop(alice);
    let reopened = reopen(&network, &path).await;
    assert_eq!(reopened.wallet().contacts().paid_introduced(), [record]);
    assert!(
        reopened
            .wallet()
            .contacts()
            .introduction_dismissed(from, &hashes[1])
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// Replacing the public card while an introduction on it carries a request
/// this wallet paid and one it did not keeps a record of the paid one, saved
/// with the new card: a reopened wallet whose pull deletes the retired
/// card's entries unlisted still holds it.
#[tokio::test]
async fn replacing_the_public_card_keeps_a_paid_introduced_request() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let path = dir.join("rotate-mixed.bin");
    let (mut alice, _bob, tickets, _snacks, from, paid) = mixed_introduction(&network, &path).await;
    let retired = alice.public_card().await.unwrap().mailbox();
    alice.rotate_public_card().await.unwrap();
    assert!(alice.introductions().is_empty());
    let [record] = alice.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    let record = record.clone();
    assert_eq!(
        (record.card, record.hash()),
        (from, tickets.request_hash().ok())
    );
    assert_eq!(alice.payments_to_request(&record.request.0), paid);
    drop(alice);
    let mut reopened = reopen(&network, &path).await;
    reopened.receive(Origin::Courier).await.unwrap();
    assert!(reopened.introductions().is_empty());
    assert!(
        courier.list(&retired, 0).unwrap().is_empty(),
        "the retired card's entries are deleted"
    );
    assert_eq!(reopened.wallet().contacts().paid_introduced(), [record]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A wallet reopened and given a new public card before any pull has no
/// introduction listed to record from: the pull that meets the paid request
/// on the retired card records it as paid before deleting its entry.
#[tokio::test]
async fn a_paid_request_on_a_retired_card_is_recorded_by_the_pull() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let path = dir.join("rotate-reopened.bin");
    let (mut alice, _bob, tickets, _snacks, from, paid) = mixed_introduction(&network, &path).await;
    let retired = alice.public_card().await.unwrap().mailbox();
    drop(alice);
    let mut alice = reopen(&network, &path).await;
    alice.rotate_public_card().await.unwrap();
    assert!(
        alice.wallet().contacts().paid_introduced().is_empty(),
        "nothing listed to record"
    );
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.introductions().is_empty());
    assert!(courier.list(&retired, 0).unwrap().is_empty());
    let [record] = alice.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    let record = record.clone();
    assert_eq!(
        (record.card, record.hash()),
        (from, tickets.request_hash().ok())
    );
    assert_eq!(alice.payments_to_request(&record.request.0), paid);
    drop(alice);
    let reopened = reopen(&network, &path).await;
    assert_eq!(reopened.wallet().contacts().paid_introduced(), [record]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A wallet reopened, given a new public card and then told of the
/// introducer as a contact from its card, all before any pull: the pull meets
/// the paid request on the retired card under a contact's card, refuses it
/// there, and records it as paid before deleting its entry.
#[tokio::test]
async fn a_paid_request_on_a_retired_card_from_a_contact_is_recorded() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let path = dir.join("rotate-then-contact.bin");
    let (mut alice, _bob, tickets, _snacks, from, paid) = mixed_introduction(&network, &path).await;
    let retired = alice.public_card().await.unwrap().mailbox();
    let card = alice.introductions()[0].card.clone();
    drop(alice);
    let mut alice = reopen(&network, &path).await;
    alice.rotate_public_card().await.unwrap();
    alice.add_contact("bob".into(), &card).await.unwrap();
    assert!(
        alice.wallet().contacts().paid_introduced().is_empty(),
        "nothing listed to record"
    );
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.introductions().is_empty());
    assert!(alice.wallet().contacts().received().is_empty());
    assert!(
        courier.list(&retired, 0).unwrap().is_empty(),
        "the retired card's entries are deleted"
    );
    let [record] = alice.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    let record = record.clone();
    assert_eq!(
        (record.card, record.hash()),
        (from, tickets.request_hash().ok())
    );
    assert_eq!(alice.payments_to_request(&record.request.0), paid);
    drop(alice);
    let reopened = reopen(&network, &path).await;
    assert_eq!(reopened.wallet().contacts().paid_introduced(), [record]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An introducer added as a contact from its card, not by accepting its
/// introduction: a reopened wallet's pull takes the unpaid request as the
/// contact's and deletes the paid one unlisted, recording it as paid first.
#[tokio::test]
async fn a_paid_request_from_an_introducer_added_by_card_is_recorded() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let path = dir.join("added-by-card.bin");
    let (mut alice, _bob, tickets, snacks, from, paid) = mixed_introduction(&network, &path).await;
    let mailbox = alice.public_card().await.unwrap().mailbox();
    let card = alice.introductions()[0].card.clone();
    alice.add_contact("bob".into(), &card).await.unwrap();
    drop(alice);
    let mut alice = reopen(&network, &path).await;
    alice.receive(Origin::Courier).await.unwrap();
    let received = alice.wallet().contacts().received();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].hash, snacks.request_hash().unwrap());
    assert_eq!(
        courier.list(&mailbox, 0).unwrap().len(),
        1,
        "the paid entry is deleted"
    );
    let [record] = alice.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    let record = record.clone();
    assert_eq!(
        (record.card, record.hash()),
        (from, tickets.request_hash().ok())
    );
    assert_eq!(alice.payments_to_request(&record.request.0), paid);
    drop(alice);
    let reopened = reopen(&network, &path).await;
    assert_eq!(reopened.wallet().contacts().paid_introduced(), [record]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An introduction pushed out of the session's list by newer ones has the
/// request this wallet paid recorded as paid first, saved by the pull.
#[tokio::test]
async fn an_introduction_pushed_out_of_the_list_keeps_its_paid_request() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let path = dir.join("pushed-out.bin");
    let (mut alice, _bob, tickets, _snacks, from, paid) = mixed_introduction(&network, &path).await;
    let card = alice.public_card().await.unwrap();
    for _ in 0..glass_wallet::service::INTRODUCTIONS_KEPT {
        let mut other = fresh_wallet(&network).await;
        let id = other.add_contact("alice".into(), &card).await.unwrap();
        other
            .send_contact_request(id, Some(Value(1)), None)
            .await
            .unwrap();
    }
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        alice.introductions().len(),
        glass_wallet::service::INTRODUCTIONS_KEPT
    );
    assert!(
        alice
            .introductions()
            .iter()
            .all(|i| i.card.mailbox() != from)
    );
    let [record] = alice.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    let record = record.clone();
    assert_eq!(
        (record.card, record.hash()),
        (from, tickets.request_hash().ok())
    );
    assert_eq!(alice.payments_to_request(&record.request.0), paid);
    drop(alice);
    let reopened = reopen(&network, &path).await;
    assert_eq!(reopened.wallet().contacts().paid_introduced(), [record]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An introduction pushed out of the list by an entry whose save fails is
/// listed again with the wallet rolled back, record and all: the pull that
/// takes the entry again pushes it out once more and saves its record.
#[tokio::test]
async fn an_introduction_pushed_out_by_a_failed_save_is_recorded_on_the_retry() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let storage = FailNextSaveStorage::default();
    let (mut alice, _bob, tickets, _snacks, from, paid) =
        mixed_introduction_in(&network, Box::new(storage.clone())).await;
    let card = alice.public_card().await.unwrap();
    for _ in 0..glass_wallet::service::INTRODUCTIONS_KEPT {
        let mut other = fresh_wallet(&network).await;
        let id = other.add_contact("alice".into(), &card).await.unwrap();
        other
            .send_contact_request(id, Some(Value(1)), None)
            .await
            .unwrap();
    }
    storage.fail_next(false);
    alice.receive(Origin::Courier).await.unwrap_err();
    assert!(alice.wallet().contacts().paid_introduced().is_empty());
    assert!(
        alice
            .introductions()
            .iter()
            .any(|i| i.card.mailbox() == from),
        "listed again with the record undone"
    );
    alice.receive(Origin::Courier).await.unwrap();
    assert!(
        alice
            .introductions()
            .iter()
            .all(|i| i.card.mailbox() != from)
    );
    let [record] = alice.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    let record = record.clone();
    assert_eq!(
        (record.card, record.hash()),
        (from, tickets.request_hash().ok())
    );
    assert_eq!(alice.payments_to_request(&record.request.0), paid);
    drop(alice);
    let keyfile = storage.stored.load().await.unwrap().unwrap();
    let reopened = storage.open(&network, &keyfile).await;
    assert_eq!(reopened.wallet().contacts().paid_introduced(), [record]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A copy of the wallet that never recorded a paid introduced request cannot
/// replace the backup of the copy that did, though it has more saves: the
/// request's courier entry is gone, so the record is its only trace. A
/// restore from the backup keeps it.
#[tokio::test]
async fn a_copy_without_a_paid_introduced_record_cannot_replace_the_backup() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let network = Network {
        backup: network.courier.clone(),
        ..network
    };
    let (alice, _bob, tickets, _snacks, from, _paid) =
        mixed_introduction_in(&network, Box::new(MemoryStorage::new())).await;
    let mailbox = alice.introductions()[0].card.mailbox();
    assert_eq!(mailbox, from);
    let keyfile = alice.wallet().to_keyfile();
    let words = alice.wallet().mnemonic().unwrap().to_string();
    drop(alice);
    let mut recording = open_saved_wallet(network.clone(), &keyfile).await;
    let mut other = open_saved_wallet(network.clone(), &keyfile).await;
    // Opened without the listing, the pull meets the paid request's entry,
    // records it as paid and deletes it.
    recording.receive(Origin::Courier).await.unwrap();
    let [record] = recording.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    let record = record.clone();
    assert_eq!(
        (record.card, record.hash()),
        (from, tickets.request_hash().ok())
    );
    recording.back_up().await.unwrap();
    let card = recording.public_card().await.unwrap().mailbox();
    assert_eq!(
        courier.list(&card, 0).unwrap().len(),
        1,
        "only the unpaid one"
    );
    while other.wallet().revision() <= recording.wallet().revision() {
        let on = other.share_card();
        other.set_share_card(!on).await.unwrap();
    }
    assert!(other.wallet().contacts().paid_introduced().is_empty());
    assert!(matches!(other.back_up().await, Err(Error::BackupConflict)));
    let restored = WalletService::restore(
        network,
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
    )
    .await
    .unwrap();
    assert_eq!(restored.wallet().contacts().paid_introduced(), [record]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A paid request is recorded once, from the first card met carrying it: a
/// copy of the wallet that recorded it from another sender's forward holds
/// it all the same, and replaces the backup of a copy that recorded it from
/// the original introduction. A restore lists it once, as paid.
#[tokio::test]
async fn a_copy_that_recorded_a_forwarded_paid_request_replaces_the_backup() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let network = Network {
        backup: network.courier.clone(),
        ..network
    };
    let (mut alice, _bob, tickets, _snacks, from, _paid) =
        mixed_introduction_in(&network, Box::new(MemoryStorage::new())).await;
    let public = alice.public_card().await.unwrap();
    let keyfile = alice.wallet().to_keyfile();
    let words = alice.wallet().mnemonic().unwrap().to_string();
    drop(alice);
    let mut first = open_saved_wallet(network.clone(), &keyfile).await;
    let mut newer = open_saved_wallet(network.clone(), &keyfile).await;
    // The first copy records the paid request from the original
    // introduction, deleting its entry, and backs up.
    first.receive(Origin::Courier).await.unwrap();
    let [record] = first.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    assert_eq!(
        (record.card, record.hash()),
        (from, tickets.request_hash().ok())
    );
    first.back_up().await.unwrap();
    // Carol forwards the same signed request; the newer copy meets only her
    // entry, and records the request from her card.
    let carol = fresh_wallet(&network).await;
    let forwarded = glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        &public.opening,
        Some(&carol.wallet().mailbox_key(0)),
        &CourierMessage::Introduction {
            card: card_at(&carol, 0),
            request: Some(Box::new(tickets.clone())),
            attribution: Vec::new(),
        },
    )
    .unwrap();
    courier
        .post(&public.opening.mailbox(), &forwarded, unix_now())
        .unwrap();
    newer.receive(Origin::Courier).await.unwrap();
    let [record] = newer.wallet().contacts().paid_introduced() else {
        panic!("one record");
    };
    let record = record.clone();
    assert_eq!(
        (record.card, record.hash()),
        (card_at(&carol, 0).mailbox(), tickets.request_hash().ok())
    );
    while newer.wallet().revision() <= first.wallet().revision() {
        let on = newer.share_card();
        newer.set_share_card(!on).await.unwrap();
    }
    newer.back_up().await.unwrap();
    let restored = WalletService::restore(
        network,
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
    )
    .await
    .unwrap();
    assert_eq!(restored.wallet().contacts().paid_introduced(), [record]);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A gift carries no card, whatever the wallet's sharing setting says.
#[tokio::test]
async fn a_gift_carries_no_card() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    alice.set_share_card(true).await.unwrap();
    let issued = alice.wallet().addresses_issued();
    let gift = Gift::generate(&network);
    alice
        .give(
            &gift,
            network.courier.clone().unwrap(),
            Value(4),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let transfer = &alice.history()[0];
    assert!(!transfer.card_shared);
    assert_eq!(transfer.sender_card, None);
    assert_eq!(alice.wallet().addresses_issued(), issued);
    let _ = courier;
    std::fs::remove_dir_all(dir).unwrap();
}

/// A card given with a payment keeps the courier it named: a delivery
/// retried after the courier changed, or was cleared, carries the same
/// card, and the card's mailbox is still collected there. Rotating the
/// public card keeps the introductions found on such a card.
#[tokio::test]
async fn a_shared_card_keeps_the_courier_it_named() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let (url2, _courier2, dir2) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    alice.set_share_card(true).await.unwrap();
    let request = bob.new_request(Some(Value(1)), None).await.unwrap();
    let paid = alice
        .pay(
            vec![recipient(&request, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    // The proof goes out after Alice cleared her courier: it carries the
    // card the pending handoff did, naming the courier it named.
    alice.set_contacts_courier(None, None).await.unwrap();
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    let key = bob
        .wallet()
        .mailbox_key(bob.wallet().index_of_mailbox(request.mailbox()).unwrap());
    let cards: Vec<_> = envelopes(&courier, &request.mailbox())
        .iter()
        .map(|envelope| {
            match glass_wallet::message::open_message(
                Chain::Local.hrp(),
                &request.opening,
                &key,
                None,
                envelope,
            ) {
                Some(CourierMessage::CardedHandoff { card, .. }) => *card,
                _ => panic!("a handoff with a card"),
            }
        })
        .collect();
    assert_eq!(cards.len(), 2);
    assert_eq!(cards[0].mailbox(), cards[1].mailbox());
    assert!(cards.iter().all(|card| card.courier == network.courier));

    // Alice moves to a second courier. Bob adds her from the card and asks
    // her at the first, where she still collects it.
    alice
        .set_contacts_courier(None, Some(url2.clone()))
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let attached = bob.payer_card(bob.history().last().unwrap().id).unwrap();
    assert_eq!(attached.mailbox(), cards[0].mailbox());
    assert_eq!(attached.courier, network.courier);
    let alices = bob.add_contact("alice".into(), &attached).await.unwrap();
    let asked = bob.send_contact_request(alices, None, None).await.unwrap();
    // Carol introduces herself to Alice's public card, at the second.
    let public = alice.public_card().await.unwrap();
    assert_eq!(public.courier, Some(url2.clone()));
    let carols = carol.add_contact("alice".into(), &public).await.unwrap();
    carol
        .send_contact_request(carols, None, None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.introductions().len(), 2);
    let bobs = alice
        .introductions()
        .iter()
        .find(|i| {
            i.card.mailbox()
                != carol
                    .opening_at(carol.contact(carols).unwrap().mine[0])
                    .unwrap()
                    .mailbox()
        })
        .unwrap();
    assert_eq!(bobs.requests[0].request, asked);

    // Rotating the public card drops Carol's introduction, found on it, and
    // keeps Bob's, found on the card given with the payment.
    alice.rotate_public_card().await.unwrap();
    let [kept] = alice.introductions() else {
        panic!("Bob's introduction stays");
    };
    assert_eq!(kept.requests[0].request, asked);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(dir2).unwrap();
}

/// A request sealed under a card a contact has since replaced is refused: an
/// earlier card's key may have leaked, so it opens coin handoffs only.
#[tokio::test]
async fn a_request_sealed_before_a_contact_update_is_refused_after_it() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    let card_before = alice.contact_card(alices_id).unwrap();
    let alices_card = bob.contact_card(bobs_id).unwrap();

    // Sealed under Bob's card key now, held back from Alice, who then
    // learns a fresh card from him.
    let old = bob
        .send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    let held = envelopes(&courier, &alices_card.mailbox());
    assert_eq!(held.len(), 1);
    let id = courier.list(&alices_card.mailbox(), 0).unwrap()[0].id;
    courier.delete(&alices_card.mailbox(), &id, 0).unwrap();
    bob.new_contact_card(bobs_id).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let card_after = alice.contact_card(alices_id).unwrap();
    assert_ne!(card_after.mailbox(), card_before.mailbox());
    assert_eq!(
        alice.contact(alices_id).unwrap().earlier[0].0.mailbox(),
        card_before.mailbox()
    );
    assert!(alice.requests().is_empty());

    // The held message arrives late: it does not open under the earlier
    // card as a request, so it is not listed, and it is left on the courier.
    courier
        .post(&alices_card.mailbox(), &held[0], unix_now())
        .unwrap();
    let receipts = alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 0);
    assert!(alice.requests().is_empty());
    assert_eq!(courier.list(&alices_card.mailbox(), 0).unwrap().len(), 1);
    assert_ne!(
        alice.contact_card(alices_id).unwrap().mailbox(),
        old.mailbox()
    );
    // And Bob's next message, under his new card, opens too.
    let newer = bob
        .send_contact_request(bobs_id, Some(Value(2)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.requests().iter().any(|r| r.request == newer));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A contact's key is tried only on the mailboxes kept for it: its message
/// on another contact's mailbox is refused, as junk would be.
#[tokio::test]
async fn an_authenticated_message_on_another_contacts_mailbox_is_refused() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    let (_, bobs_id) = befriend(&mut alice, &mut bob).await;
    let (_, carols_id) = befriend(&mut alice, &mut carol).await;
    let for_bob = bob.contact_card(bobs_id).unwrap();
    let for_carol = carol.contact_card(carols_id).unwrap();
    assert_ne!(for_bob.mailbox(), for_carol.mailbox());
    let request = bob.new_request(Some(Value(1)), None).await.unwrap();
    let bobs_key = bob
        .wallet()
        .mailbox_key(bob.contact(bobs_id).unwrap().my_card());
    let hrp = Chain::Local.hrp();
    let message = CourierMessage::Request {
        request: request.clone(),
    };

    // Bob's message on Carol's mailbox does not open: the courier holds it,
    // it is refused and deleted, and nothing is listed.
    let misplaced =
        glass_wallet::message::seal_message(hrp, &for_carol.opening, Some(&bobs_key), &message)
            .unwrap();
    courier
        .post(&for_carol.mailbox(), &misplaced, unix_now())
        .unwrap();
    let receipts = alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 0);
    assert!(alice.requests().is_empty());
    assert_eq!(courier.list(&for_carol.mailbox(), 0).unwrap().len(), 1);
    // The same message on his own mailbox is listed.
    let proper =
        glass_wallet::message::seal_message(hrp, &for_bob.opening, Some(&bobs_key), &message)
            .unwrap();
    courier
        .post(&for_bob.mailbox(), &proper, unix_now())
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.requests().len(), 1);
    // An anonymous request, or one on the public card or another address, is
    // refused too.
    let anonymous = sealed_message(&for_bob.opening, &message);
    courier
        .post(&for_bob.mailbox(), &anonymous, unix_now())
        .unwrap();
    let public = alice.public_card().await.unwrap();
    courier
        .post(
            &public.mailbox(),
            &glass_wallet::message::seal_message(hrp, &public.opening, Some(&bobs_key), &message)
                .unwrap(),
            unix_now(),
        )
        .unwrap();
    // The anonymous request and the one on the public card are refused and
    // deleted; an entry that does not open on a mailbox kept for a contact is
    // left to expire (see `unopenable_entries_stay_on_contact_mailboxes_only`).
    let receipts = alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 2);
    assert_eq!(alice.requests().len(), 1);
    assert!(courier.list(&public.mailbox(), 0).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A request posted again after it was paid, dismissed or cancelled is
/// ignored, even by a later session; one with the same terms and a new nonce
/// is a new request.
#[tokio::test]
async fn a_reposted_request_is_ignored_after_pay_dismiss_and_cancel() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let (_, bobs_id) = befriend(&mut alice, &mut bob).await;
    let card = bob.contact_card(bobs_id).unwrap();
    let mut sent = Vec::new();
    for amount in 1..=3 {
        let request = bob
            .send_contact_request(bobs_id, Some(Value(amount)), None)
            .await
            .unwrap();
        sent.push(request);
    }
    let copies = envelopes(&courier, &card.mailbox());
    assert_eq!(copies.len(), 3);
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.requests().len(), 3);

    // The first is dismissed, the second cancelled by Bob, the third paid.
    alice
        .dismiss_request(sent[0].request_hash().unwrap())
        .await
        .unwrap();
    bob.cancel_contact_request(bobs_id, sent[1].request_hash().unwrap())
        .await
        .unwrap();
    assert!(matches!(
        bob.cancel_contact_request(bobs_id, [7; 32]).await,
        Err(Error::NoSuchRequest)
    ));
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        alice
            .requests()
            .iter()
            .map(|r| r.request.clone())
            .collect::<Vec<_>>(),
        vec![sent[2].clone()]
    );
    alice
        .pay(
            vec![recipient(&sent[2], None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(alice.requests().is_empty());
    assert!(courier.list(&card.mailbox(), 0).unwrap().is_empty());

    // All three are posted again, to a later session: ignored and deleted.
    for copy in &copies {
        courier.post(&card.mailbox(), copy, unix_now()).unwrap();
    }
    assert_eq!(courier.list(&card.mailbox(), 0).unwrap().len(), 3);
    let mut later = open_saved_wallet(network.clone(), &alice.wallet().to_keyfile()).await;
    later.receive(Origin::Courier).await.unwrap();
    assert!(later.requests().is_empty());
    assert!(courier.list(&card.mailbox(), 0).unwrap().is_empty());

    // The dismissed request with a new nonce is listed again.
    let again = bob.resign(&sent[0]).unwrap();
    assert_ne!(
        again.request_hash().unwrap(),
        sent[0].request_hash().unwrap()
    );
    let bobs_key = bob
        .wallet()
        .mailbox_key(bob.contact(bobs_id).unwrap().my_card());
    courier
        .post(
            &card.mailbox(),
            &glass_wallet::message::seal_message(
                Chain::Local.hrp(),
                &card.opening,
                Some(&bobs_key),
                &CourierMessage::Request {
                    request: again.clone(),
                },
            )
            .unwrap(),
            unix_now(),
        )
        .unwrap();
    later.receive(Origin::Courier).await.unwrap();
    assert_eq!(later.requests().len(), 1);
    assert_eq!(later.requests()[0].request, again);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_card_rotation_retries_after_expiry_and_after_a_lost_acknowledgement() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alice_id, bob_id) = befriend(&mut alice, &mut bob).await;
    let original = bob.contact_card(bob_id).unwrap();
    let bobs_card = alice.contact_card(alice_id).unwrap();

    alice.new_contact_card(alice_id).await.unwrap();
    let index = alice.contact(alice_id).unwrap().my_card();
    let rotated = alice.opening_at(index).unwrap().mailbox();
    let [update] = &courier.list(&bobs_card.mailbox(), 0).unwrap()[..] else {
        panic!("one rotation update");
    };
    courier.delete(&bobs_card.mailbox(), &update.id, 0).unwrap();

    // Reload with the rotation still pending, then retry the same envelope.
    let mut alice = open_saved_wallet(network.clone(), &alice.wallet().to_keyfile()).await;
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        courier.list(&bobs_card.mailbox(), 0).unwrap()[0].id,
        update.id
    );
    assert_eq!(bob.contact_card(bob_id).unwrap(), original);
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.contact_card(bob_id).unwrap().mailbox(), rotated);
    let [ack] = &courier.list(&rotated, 0).unwrap()[..] else {
        panic!("one acknowledgement");
    };
    courier.delete(&rotated, &ack.id, 0).unwrap();

    // Trying to rotate again retries the original transition. The same Bob
    // session acknowledges the replay even though he has applied it already.
    alice.new_contact_card(alice_id).await.unwrap();
    assert_eq!(alice.contact(alice_id).unwrap().my_card(), index);
    bob.receive(Origin::Courier).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert!(courier.list(&bobs_card.mailbox(), 0).unwrap().is_empty());
    alice.new_contact_card(alice_id).await.unwrap();
    assert_ne!(alice.contact(alice_id).unwrap().my_card(), index);
    bob.receive(Origin::Courier).await.unwrap();
    alice
        .send_contact_request(alice_id, Some(Value(1)), None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.requests().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_pending_handoff_is_saved_before_the_courier_deletes_it_after_retry() {
    use glass_wallet::storage::StorageError;
    use glass_wallet::transport::BoxFuture;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FailNextSave {
        stored: Arc<MemoryStorage>,
        fail: AtomicBool,
    }

    impl Storage for FailNextSave {
        fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
            self.stored.load()
        }

        fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
            Box::pin(async move {
                if self.fail.swap(false, Ordering::SeqCst) {
                    return Err(std::io::Error::other("controlled save failure").into());
                }
                self.stored.save(bytes).await
            })
        }

        fn describe(&self) -> String {
            self.stored.describe()
        }
    }

    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let request = bob.new_request(None, None).await.unwrap();
    alice.mint(Value(10)).await.unwrap();
    alice
        .pay(
            vec![recipient(&request, Some(1), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let stored = Arc::new(MemoryStorage::new());
    stored.save(&bob.wallet().to_keyfile()).await.unwrap();
    let mut bob = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(FailNextSave {
            stored: stored.clone(),
            fail: AtomicBool::new(true),
        }),
    )
    .await
    .unwrap();
    assert!(matches!(
        bob.receive(Origin::Courier).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(courier.list(&request.mailbox(), 0).unwrap().len(), 1);
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().pending, 1);
    assert!(courier.list(&request.mailbox(), 0).unwrap().is_empty());

    let mut bob = open_saved_wallet(network, &stored.load().await.unwrap().unwrap()).await;
    assert_eq!(bob.wallet().incoming().len(), 1);
    nodes.flush_and_scan().await;
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(bob.balance(), Value(1));
    std::fs::remove_dir_all(dir).unwrap();
}

fn sent_state(wallet: &WalletService, hash: [u8; 32]) -> RequestState {
    wallet
        .sent_requests()
        .into_iter()
        .find(|(_, r)| r.request.0.request_hash().unwrap() == hash)
        .unwrap()
        .1
        .state
}

fn received_state(wallet: &WalletService, hash: [u8; 32]) -> RequestState {
    wallet
        .received_requests()
        .iter()
        .find(|r| r.hash == hash)
        .unwrap()
        .state
}

/// Dismissing a contact's request declines it: the requester shows it
/// declined, and a forged, misdirected or replayed decline changes nothing.
#[tokio::test]
async fn a_dismissed_request_is_declined_and_only_a_genuine_decline_counts() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    let (bobs_id_of_carol, carols_id) = befriend(&mut bob, &mut carol).await;
    let hash = |r: &PaymentRequest| r.request_hash().unwrap();
    let first = bob
        .send_contact_request(bobs_id, Some(Value(1)), Some("a".into()))
        .await
        .unwrap();
    let second = bob
        .send_contact_request(bobs_id, Some(Value(2)), None)
        .await
        .unwrap();
    let to_carol = bob
        .send_contact_request(bobs_id_of_carol, Some(Value(3)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let listed = alice.received_requests();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|r| r.state == RequestState::Open));
    // Two requests posted in one second may be listed in either order.
    let a = listed
        .iter()
        .find(|r| r.hash == hash(&first))
        .expect("the first request is listed");
    assert_eq!(a.memo(), Some("a"));
    assert_eq!(a.amount(), Some(Value(1)));
    assert_eq!(a.from, alices_id);

    alice.dismiss_request(hash(&first)).await.unwrap();
    assert_eq!(
        received_state(&alice, hash(&first)),
        RequestState::Dismissed
    );
    assert_eq!(received_state(&alice, hash(&second)), RequestState::Open);
    assert!(alice.wallet().contacts().declines_due().is_empty());
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(sent_state(&bob, hash(&first)), RequestState::Declined);
    assert_eq!(sent_state(&bob, hash(&second)), RequestState::Open);
    // Declines that are not genuine: under another key, for a request
    // never sent, for a request sent to another contact, and from another
    // contact, all of which leave the requests open.
    let mailbox_of = |wallet: &WalletService, id| {
        wallet
            .wallet()
            .opening_at(wallet.contact(id).unwrap().my_card())
    };
    let key_for = |wallet: &WalletService, id| {
        wallet
            .wallet()
            .mailbox_key(wallet.contact(id).unwrap().my_card())
    };
    let hrp = Chain::Local.hrp();
    let post = |opening: &MailboxOpening,
                key: &glass_core::resource::id::PrivateKey,
                request_hash: [u8; 32]| {
        let envelope = glass_wallet::message::seal_message(
            hrp,
            opening,
            Some(key),
            &CourierMessage::Decline { request_hash },
        )
        .unwrap();
        courier
            .post(&opening.mailbox(), &envelope, unix_now())
            .unwrap();
    };
    let bobs_card = mailbox_of(&bob, bobs_id);
    let alices_key = key_for(&alice, alices_id);
    post(&bobs_card, &carol.wallet().mailbox_key(0), hash(&second));
    post(&bobs_card, &alices_key, [7; 32]);
    post(&bobs_card, &alices_key, hash(&to_carol));
    post(
        &mailbox_of(&bob, bobs_id_of_carol),
        &key_for(&carol, carols_id),
        hash(&second),
    );
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(sent_state(&bob, hash(&second)), RequestState::Open);
    assert_eq!(sent_state(&bob, hash(&to_carol)), RequestState::Open);

    // A replay of the genuine decline does not move it again.
    let before = bob
        .sent_requests()
        .into_iter()
        .find(|(_, r)| hash(&r.request.0) == hash(&first))
        .unwrap()
        .1
        .clone();
    post(&bobs_card, &alices_key, hash(&first));
    bob.receive(Origin::Courier).await.unwrap();
    let after = bob
        .sent_requests()
        .into_iter()
        .find(|(_, r)| hash(&r.request.0) == hash(&first))
        .unwrap()
        .1
        .clone();
    assert_eq!(before, after);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A decline that cannot be sent when the request is dismissed is kept and
/// sent by a later pull.
#[tokio::test]
async fn a_decline_is_retried_when_the_courier_was_down() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let url = network.courier.clone().unwrap();
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    let request = bob
        .send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    let hash = request.request_hash().unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    // Bob's card for Alice moves to a courier that is down.
    bob.set_contacts_courier(None, Some("http://127.0.0.1:1".into()))
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    alice.dismiss_request(hash).await.unwrap();
    assert_eq!(received_state(&alice, hash), RequestState::Dismissed);
    assert_eq!(alice.wallet().contacts().declines(alices_id), vec![hash]);

    // It is back; Alice learns it, and the next pull sends the decline.
    bob.set_contacts_courier(None, Some(url)).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.wallet().contacts().declines_due().is_empty());
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(sent_state(&bob, hash), RequestState::Declined);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A cancelled request stays in the payee's list as cancelled, though the
/// courier no longer offers it.
#[tokio::test]
async fn a_cancelled_request_stays_in_the_payees_history() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (_, bobs_id) = befriend(&mut alice, &mut bob).await;
    let request = bob
        .send_contact_request(bobs_id, Some(Value(4)), None)
        .await
        .unwrap();
    let hash = request.request_hash().unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.requests().len(), 1);
    bob.cancel_contact_request(bobs_id, hash).await.unwrap();
    assert_eq!(sent_state(&bob, hash), RequestState::Cancelled);
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.requests().is_empty());
    assert_eq!(received_state(&alice, hash), RequestState::Cancelled);
    // A later session still has it.
    let later = open_saved_wallet(network.clone(), &alice.wallet().to_keyfile()).await;
    assert_eq!(received_state(&later, hash), RequestState::Cancelled);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Paying a request settles it on both sides, the requester's once the coin
/// is credited, and a restore from the backup keeps the outcomes.
#[tokio::test]
async fn a_paid_request_is_paid_on_both_sides_and_a_restore_keeps_outcomes() {
    let (mut nodes, _courier, dir, network) = contact_fixture().await;
    let network = Network {
        backup: network.courier.clone(),
        ..network
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let (_, bobs_id) = befriend(&mut alice, &mut bob).await;
    let paid = bob
        .send_contact_request(bobs_id, Some(Value(2)), None)
        .await
        .unwrap();
    let declined = bob
        .send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    alice
        .pay(
            vec![recipient(&paid, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    alice
        .dismiss_request(declined.request_hash().unwrap())
        .await
        .unwrap();
    let (paid, declined) = (
        paid.request_hash().unwrap(),
        declined.request_hash().unwrap(),
    );
    assert_eq!(received_state(&alice, paid), RequestState::Paid);
    assert_eq!(sent_state(&bob, paid), RequestState::Open);
    // Bob keeps the pending coin, and the decline lands. The request is not
    // paid until the coin is credited: a pending coin may yet be dropped.
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.incoming().count(), 1);
    assert_eq!(sent_state(&bob, paid), RequestState::Open);
    assert_eq!(sent_state(&bob, declined), RequestState::Declined);
    nodes.flush_and_scan().await;
    bob.complete_incoming().await.unwrap();
    assert_eq!(bob.incoming().count(), 0);
    assert_eq!(sent_state(&bob, paid), RequestState::Paid);
    // A dismissal of a paid request does not unsettle it.
    alice.dismiss_request(paid).await.unwrap();
    assert_eq!(received_state(&alice, paid), RequestState::Paid);

    bob.back_up().await.unwrap();
    let words = bob.wallet().mnemonic().unwrap().to_string();
    let restored = WalletService::restore(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
    )
    .await
    .unwrap();
    assert_eq!(sent_state(&restored, paid), RequestState::Paid);
    assert_eq!(sent_state(&restored, declined), RequestState::Declined);
    alice.back_up().await.unwrap();
    let words = alice.wallet().mnemonic().unwrap().to_string();
    let restored = WalletService::restore(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
    )
    .await
    .unwrap();
    assert_eq!(received_state(&restored, paid), RequestState::Paid);
    assert_eq!(received_state(&restored, declined), RequestState::Dismissed);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Storage whose next save fails, when set, without writing anything, and
/// whose next load then fails too, when set, so the save's outcome cannot be
/// read back. With saves to let through first, a later save fails instead.
/// Set to write first, the failing save writes the keyfile and then fails,
/// as one renamed into place whose directory could not be synced.
#[derive(Clone, Default)]
struct FailNextSaveStorage {
    stored: Arc<MemoryStorage>,
    fail: Arc<std::sync::atomic::AtomicBool>,
    fail_load: Arc<std::sync::atomic::AtomicBool>,
    pass: Arc<std::sync::atomic::AtomicUsize>,
    write: Arc<std::sync::atomic::AtomicBool>,
}

impl FailNextSaveStorage {
    /// A wallet service over this storage, holding `keyfile`.
    async fn open(&self, network: &Network, keyfile: &[u8]) -> WalletService {
        self.stored.save(keyfile).await.unwrap();
        WalletService::open(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(self.clone()),
        )
        .await
        .unwrap()
    }

    /// Fail the next save, and with `unreadable` the read-back after it.
    fn fail_next(&self, unreadable: bool) {
        self.fail_after(0, unreadable);
    }

    /// Let `saves` saves through, then fail the next, and with `unreadable`
    /// the read-back after it.
    fn fail_after(&self, saves: usize, unreadable: bool) {
        use std::sync::atomic::Ordering::SeqCst;
        self.pass.store(saves, SeqCst);
        self.fail.store(true, SeqCst);
        self.fail_load.store(unreadable, SeqCst);
        self.write.store(false, SeqCst);
    }

    /// Fail the next save after it wrote the keyfile: storage reads back
    /// what the save was given, though the save returned an error.
    fn fail_next_written(&self) {
        self.fail_written_after(0);
    }

    /// Let `saves` saves through, then fail the next after it wrote the
    /// keyfile.
    fn fail_written_after(&self, saves: usize) {
        self.fail_after(saves, false);
        self.write.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Take one of the saves let through, if any are left.
    fn pass_one(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        let mut left = self.pass.load(SeqCst);
        while left > 0 {
            match self.pass.compare_exchange(left, left - 1, SeqCst, SeqCst) {
                Ok(_) => return true,
                Err(now) => left = now,
            }
        }
        false
    }
}

impl Storage for FailNextSaveStorage {
    fn load(
        &self,
    ) -> glass_wallet::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
    > {
        Box::pin(async move {
            if self
                .fail_load
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(std::io::Error::other("controlled load failure").into());
            }
            self.stored.load().await
        })
    }

    fn save<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
    {
        Box::pin(async move {
            use std::sync::atomic::Ordering::SeqCst;
            if self.fail.load(SeqCst) && !self.pass_one() {
                self.fail.store(false, SeqCst);
                if self.write.swap(false, SeqCst) {
                    self.stored.save(bytes).await?;
                }
                return Err(std::io::Error::other("controlled save failure").into());
            }
            self.stored.save(bytes).await
        })
    }

    fn describe(&self) -> String {
        self.stored.describe()
    }
}

/// A decline whose save fails keeps its entry: the next pull saves it
/// before deleting the entry, so a reload has it. The decline is undone in
/// memory, or kept there unsaved when storage cannot be read back.
#[tokio::test]
async fn a_decline_whose_save_fails_is_taken_again() {
    a_decline_whose_save_fails(false).await;
    a_decline_whose_save_fails(true).await;
}

async fn a_decline_whose_save_fails(unreadable: bool) {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    // Settle what the introduction left at the courier, so the decline is
    // the only entry left for Bob.
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let request = bob.send_contact_request(bobs_id, None, None).await.unwrap();
    let hash = request.request_hash().unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    alice.dismiss_request(hash).await.unwrap();
    let mailbox = alice.contact_card(alices_id).unwrap().mailbox();
    assert_eq!(courier.list(&mailbox, 0).unwrap().len(), 1);

    let storage = FailNextSaveStorage::default();
    let mut bob = storage.open(&network, &bob.wallet().to_keyfile()).await;
    storage.fail_next(unreadable);
    assert!(matches!(
        bob.receive(Origin::Courier).await,
        Err(Error::Storage(_))
    ));
    let unsaved = if unreadable {
        RequestState::Declined
    } else {
        RequestState::Open
    };
    assert_eq!(sent_state(&bob, hash), unsaved);
    assert_eq!(courier.list(&mailbox, 0).unwrap().len(), 1);
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(sent_state(&bob, hash), RequestState::Declined);
    assert!(courier.list(&mailbox, 0).unwrap().is_empty());
    let reloaded = open_saved_wallet(
        network.clone(),
        &storage.stored.load().await.unwrap().unwrap(),
    )
    .await;
    assert_eq!(sent_state(&reloaded, hash), RequestState::Declined);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A payer's card whose save fails keeps its entry: the next pull saves it
/// before deleting the entry, so a reload has it. The card is undone in
/// memory, or kept there unsaved when storage cannot be read back.
#[tokio::test]
async fn a_payer_card_whose_save_fails_is_taken_again() {
    a_payer_card_whose_save_fails(false).await;
    a_payer_card_whose_save_fails(true).await;
}

async fn a_payer_card_whose_save_fails(unreadable: bool) {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let carol = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let request = bob.new_request(Some(Value(1)), None).await.unwrap();
    let paid = alice
        .pay(
            vec![recipient(&request, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let hrp = Chain::Local.hrp();
    let key = bob
        .wallet()
        .mailbox_key(bob.wallet().index_of_mailbox(request.mailbox()).unwrap());
    let [envelope] = &envelopes(&courier, &request.mailbox())[..] else {
        panic!("one handoff");
    };
    let Some(CourierMessage::Handoff { handoff }) =
        glass_wallet::message::open_message(hrp, &request.opening, &key, None, envelope)
    else {
        panic!("a plain handoff");
    };
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    bob.receive(Origin::Courier).await.unwrap();
    let id = bob.history().last().unwrap().id;
    assert_eq!(bob.payer_card(id), None);

    // The coin again, with Carol's card under her key.
    let card = card_at(&carol, 0);
    let carded = glass_wallet::message::seal_message(
        hrp,
        &request.opening,
        Some(&carol.wallet().mailbox_key(0)),
        &CourierMessage::CardedHandoff {
            handoff,
            card: Box::new(card.clone()),
            attribution: Vec::new(),
        },
    )
    .unwrap();
    courier
        .post(&request.mailbox(), &carded, unix_now())
        .unwrap();

    let storage = FailNextSaveStorage::default();
    let mut bob = storage.open(&network, &bob.wallet().to_keyfile()).await;
    storage.fail_next(unreadable);
    assert!(matches!(
        bob.receive(Origin::Courier).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(bob.payer_card(id).is_some(), unreadable);
    assert_eq!(courier.list(&request.mailbox(), 0).unwrap().len(), 1);
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.payer_card(id).unwrap().mailbox(), card.mailbox());
    assert!(courier.list(&request.mailbox(), 0).unwrap().is_empty());
    let reloaded = open_saved_wallet(
        network.clone(),
        &storage.stored.load().await.unwrap().unwrap(),
    )
    .await;
    assert_eq!(reloaded.payer_card(id).unwrap().mailbox(), card.mailbox());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A failed save while an entry is taken rolls back no further than the
/// last save that succeeded: a carded proof's coin is credited and saved,
/// then the save of its card fails. The coin stays credited here, as stored,
/// so a later save does not write back the wallet from before it, and the
/// next pull attaches the card and deletes the entry.
#[tokio::test]
async fn a_failed_save_never_undoes_a_credit_already_saved() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    alice.set_share_card(true).await.unwrap();
    let request = bob.new_request(Some(Value(1)), None).await.unwrap();
    let paid = alice
        .pay(
            vec![recipient(&request, None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    // Bob keeps the coin pending; its proof follows, with Alice's card.
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.incoming().count(), 1);
    settle(&mut nodes, &mut alice, &network, paid.ids[0]).await;
    assert_eq!(courier.list(&request.mailbox(), 0).unwrap().len(), 1);
    let credited = |bob: &WalletService| {
        bob.history()
            .iter()
            .any(|t| t.direction == Direction::Received)
    };

    let storage = FailNextSaveStorage::default();
    let mut bob = storage.open(&network, &bob.wallet().to_keyfile()).await;
    // The credit's save goes through; the card's, after it, fails.
    storage.fail_after(1, false);
    assert!(matches!(
        bob.receive(Origin::Courier).await,
        Err(Error::Storage(_))
    ));
    assert!(credited(&bob), "the credit saved is kept");
    // A save of something else keeps the credit in storage.
    bob.set_share_card(true).await.unwrap();
    let stored = storage.stored.load().await.unwrap().unwrap();
    assert!(credited(&open_saved_wallet(network.clone(), &stored).await));
    // The next pull attaches the card and deletes the entry.
    bob.receive(Origin::Courier).await.unwrap();
    let id = bob.history().last().unwrap().id;
    assert!(bob.payer_card(id).is_some());
    assert!(courier.list(&request.mailbox(), 0).unwrap().is_empty());
    let stored = storage.stored.load().await.unwrap().unwrap();
    let reloaded = open_saved_wallet(network.clone(), &stored).await;
    assert!(reloaded.payer_card(id).is_some());
    assert_eq!(reloaded.balance(), Value(1));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A save that returned an error is not taken as durable, though storage
/// reads back what it was given (a keyfile renamed into place whose
/// directory could not be synced): the contact accepted is kept, and its
/// acceptance is posted only once a later save succeeds.
#[tokio::test]
async fn an_acceptance_waits_for_a_save_that_succeeds_whatever_storage_reads_back() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    let mine = alice
        .opening_at(alice.contact(id).unwrap().mine[0])
        .unwrap()
        .mailbox();
    let storage = FailNextSaveStorage::default();
    let mut bob = storage.open(&network, &bob.wallet().to_keyfile()).await;
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    storage.fail_next_written();
    assert!(matches!(
        bob.accept_introduction(card, "alice".into()).await,
        Err(Error::Storage(_))
    ));
    let [contact] = bob.contacts() else {
        panic!("the contact storage reads back is kept");
    };
    assert!(contact.reply_pending());
    assert!(courier.list(&mine, 0).unwrap().is_empty());
    // A pull whose save fails the same way sends nothing either.
    storage.fail_next_written();
    let _ = bob.receive(Origin::Courier).await;
    assert!(courier.list(&mine, 0).unwrap().is_empty());
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.contact(id).unwrap().pending);
    // Once a save succeeds, it is posted.
    bob.receive(Origin::Courier).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A keyfile a reopen reads back is not known to be durable either: the
/// save that wrote it may have failed after (a keyfile renamed into place
/// whose directory could not be synced). The acceptance it holds owed is
/// posted only once a save of the reopened wallet succeeds, the same bytes
/// as read, and a reopen whose save fails posts nothing.
#[tokio::test]
async fn a_reopened_acceptance_waits_for_a_save_that_succeeds() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    alice
        .send_contact_request(id, Some(Value(2)), None)
        .await
        .unwrap();
    let mine = alice
        .opening_at(alice.contact(id).unwrap().mine[0])
        .unwrap()
        .mailbox();
    let storage = FailNextSaveStorage::default();
    let mut bob = storage.open(&network, &bob.wallet().to_keyfile()).await;
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.introductions()[0].card.mailbox();
    storage.fail_next_written();
    assert!(matches!(
        bob.accept_introduction(card, "alice".into()).await,
        Err(Error::Storage(_))
    ));
    assert!(courier.list(&mine, 0).unwrap().is_empty());

    // Another session reads back what the failed save wrote: the contact,
    // its acceptance owed.
    drop(bob);
    let mut bob = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    let [contact] = bob.contacts() else {
        panic!("the contact storage reads back");
    };
    let alices = contact.id;
    assert!(contact.reply_pending());
    // Its pull saves first, and that save fails: nothing is posted.
    storage.fail_next(false);
    let _ = bob.receive(Origin::Courier).await;
    assert!(courier.list(&mine, 0).unwrap().is_empty());
    assert!(bob.contact(alices).unwrap().reply_pending());
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.contact(id).unwrap().pending);
    // Once a save succeeds, it is posted.
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(courier.list(&mine, 0).unwrap().len(), 1);
    assert!(!bob.contact(alices).unwrap().reply_pending());
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A reopened keyfile may hold a public card's rotation whose save wrote it
/// and then failed, which the next save can still lose. An introduction on
/// the card it replaced, which the reopened wallet refuses there, is not
/// deleted while no save of the reopened wallet has succeeded: if the
/// rotation is lost, the card it was posted to still has it.
#[tokio::test]
async fn an_entry_refused_after_a_reopen_waits_for_a_save_that_succeeds() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let storage = FailNextSaveStorage::default();
    let mut bob = storage
        .open(
            &network,
            &fresh_wallet(&network).await.wallet().to_keyfile(),
        )
        .await;
    let public = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &public).await.unwrap();
    alice.send_contact_request(id, None, None).await.unwrap();
    // The rotation issues an address, saved, then its own save writes the
    // keyfile and fails.
    storage.fail_written_after(1);
    assert!(matches!(
        bob.rotate_public_card().await,
        Err(Error::Storage(_))
    ));
    // Another session reads back the rotated wallet, and its save fails.
    drop(bob);
    let reopen = || {
        WalletService::open(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage.clone()),
        )
    };
    let mut bob = reopen().await.unwrap();
    let retired = bob.wallet().index_of_mailbox(public.mailbox());
    assert_ne!(bob.wallet().contacts().public_card(), retired);
    storage.fail_next(false);
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 1);
    assert_eq!(courier.list(&public.mailbox(), 0).unwrap().len(), 1);
    // A session whose save succeeds deletes it.
    let mut bob = reopen().await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert!(courier.list(&public.mailbox(), 0).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A dismissal whose save fails deletes nothing and declines nothing until
/// a save holds it: undone when storage reads back without it, or kept here
/// when storage cannot be read, the request's entry stays at the courier
/// and the contact is not told before the stored wallet has the dismissal,
/// so whatever is reopened, the courier agrees with it.
#[tokio::test]
async fn a_dismissal_whose_save_fails_deletes_and_declines_nothing() {
    for unreadable in [false, true] {
        a_dismissal_whose_save_fails_deletes_nothing(unreadable).await;
    }
    a_dismissal_whose_save_fails_declines_nothing().await;
}

/// Bob's request to Alice, taken by a session of hers on `storage`, with
/// each one's id for the other and the request's hash.
async fn a_request_taken_on(
    storage: &FailNextSaveStorage,
    network: &Network,
) -> (WalletService, WalletService, u32, [u8; 32]) {
    let mut alice = fresh_wallet(network).await;
    let mut bob = fresh_wallet(network).await;
    let (_, bobs_id) = befriend(&mut alice, &mut bob).await;
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let mut alice = storage.open(network, &alice.wallet().to_keyfile()).await;
    let request = bob
        .send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    (alice, bob, bobs_id, request.request_hash().unwrap())
}

async fn a_dismissal_whose_save_fails_deletes_nothing(unreadable: bool) {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let storage = FailNextSaveStorage::default();
    let (mut alice, mut bob, bobs_id, hash) = a_request_taken_on(&storage, &network).await;
    // Bob's card for Alice moves to a courier that is down, so no decline
    // can reach him.
    bob.set_contacts_courier(None, Some("http://127.0.0.1:1".into()))
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let mailbox = bob.contact_card(bobs_id).unwrap().mailbox();
    assert_eq!(courier.list(&mailbox, 0).unwrap().len(), 1);

    storage.fail_next(unreadable);
    assert!(matches!(
        alice.dismiss_request(hash).await,
        Err(Error::Storage(_))
    ));
    alice.receive(Origin::Courier).await.unwrap();
    let stored = open_saved_wallet(
        network.clone(),
        &storage.stored.load().await.unwrap().unwrap(),
    )
    .await;
    let held = courier.list(&mailbox, 0).unwrap().len();
    // Kept here, the dismissal is saved before its entry is deleted;
    // undone, the entry stays with the open request.
    let (state, entries) = if unreadable {
        (RequestState::Dismissed, 0)
    } else {
        (RequestState::Open, 1)
    };
    assert_eq!(
        (received_state(&stored, hash), held),
        (state, entries),
        "unreadable {unreadable}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

async fn a_dismissal_whose_save_fails_declines_nothing() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let storage = FailNextSaveStorage::default();
    let (mut alice, mut bob, _, hash) = a_request_taken_on(&storage, &network).await;
    // Kept here, as storage cannot be read back.
    storage.fail_next(true);
    assert!(matches!(
        alice.dismiss_request(hash).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(received_state(&alice, hash), RequestState::Dismissed);
    // A pull whose first save fails sends no decline.
    storage.fail_next(false);
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(sent_state(&bob, hash), RequestState::Open);
    // Once storage holds the dismissal, the decline goes.
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(sent_state(&bob, hash), RequestState::Declined);
    let stored = open_saved_wallet(
        network.clone(),
        &storage.stored.load().await.unwrap().unwrap(),
    )
    .await;
    assert_eq!(received_state(&stored, hash), RequestState::Dismissed);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The same envelope found at two couriers is taken at each: its request
/// records where it was found at both, and settling it deletes it at both.
#[tokio::test]
async fn an_envelope_held_at_two_couriers_is_deleted_at_both() {
    let (nodes, courier, dir, network) = contact_fixture().await;
    let (other, other_store, other_dir) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (_, bobs_id) = befriend(&mut alice, &mut bob).await;
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let request = bob
        .send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    let hash = request.request_hash().unwrap();
    // The same envelope is held at another courier Alice collects at.
    let mailbox = bob.contact_card(bobs_id).unwrap().mailbox();
    let [envelope] = &envelopes(&courier, &mailbox)[..] else {
        panic!("one request");
    };
    other_store.post(&mailbox, envelope, unix_now()).unwrap();
    alice.set_collect_couriers(vec![other]);
    alice.receive(Origin::Courier).await.unwrap();
    let [record] = alice.received_requests() else {
        panic!("one record");
    };
    assert_eq!(record.arrivals.len(), 2);
    alice.dismiss_request(hash).await.unwrap();
    assert!(courier.list(&mailbox, 0).unwrap().is_empty());
    assert!(other_store.list(&mailbox, 0).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(other_dir).unwrap();
}

/// A settled request's entry whose deletion failed is tried again by a
/// later pull also when no mailbox is collected any more: the collection
/// courier it was found at, dropped since, is named by the record alone,
/// and the pull that finds nothing to collect still deletes it there.
#[tokio::test]
async fn a_failed_deletion_is_retried_when_nothing_is_collected() {
    use std::sync::atomic::Ordering::SeqCst;
    let (nodes, courier, dir, network) = contact_fixture().await;
    let (other, other_store, other_dir, other_down) = switchable_courier(&nodes).await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (_, bobs_id) = befriend(&mut alice, &mut bob).await;
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let request = bob
        .send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    let hash = request.request_hash().unwrap();
    // The same envelope is held at a collection courier of Alice's.
    let mailbox = bob.contact_card(bobs_id).unwrap().mailbox();
    let [envelope] = &envelopes(&courier, &mailbox)[..] else {
        panic!("one request");
    };
    other_store.post(&mailbox, envelope, unix_now()).unwrap();
    alice.set_collect_couriers(vec![other]);
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.received_requests()[0].arrivals.len(), 2);
    // Dismissed while that courier is down: its entry there stays recorded.
    other_down.store(true, SeqCst);
    alice.dismiss_request(hash).await.unwrap();
    assert_eq!(other_store.list(&mailbox, 0).unwrap().len(), 1);
    assert_eq!(alice.received_requests()[0].arrivals.len(), 1);
    // Alice then collects nowhere: her cards name no courier, and she
    // collects at none.
    alice.set_contacts_courier(None, None).await.unwrap();
    alice.set_collect_couriers(Vec::new());
    other_down.store(false, SeqCst);
    assert!(matches!(
        alice.receive(Origin::Courier).await,
        Err(Error::MissingConfig(_))
    ));
    assert!(other_store.list(&mailbox, 0).unwrap().is_empty());
    assert!(alice.received_requests()[0].arrivals.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(other_dir).unwrap();
}

/// A contact update applies once, in time order: a replayed or older one
/// does nothing, and the time moves on even when the clock does not.
#[tokio::test]
async fn a_replayed_or_older_contact_update_does_nothing() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    let card = bob.contact_card(bobs_id).unwrap();
    let sent_at = bob.contact(bobs_id).unwrap().sent_at;
    assert_eq!(alice.contact(alices_id).unwrap().applied_at, sent_at);

    bob.new_contact_card(bobs_id).await.unwrap();
    let first = envelopes(&courier, &card.mailbox());
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    bob.new_contact_card(bobs_id).await.unwrap();
    // Two updates within a second still have strictly later times.
    let (t1, t2) = (
        alice.contact(alices_id).unwrap().applied_at,
        bob.contact(bobs_id).unwrap().sent_at,
    );
    assert!(sent_at < t1 && t1 < t2);
    alice.receive(Origin::Courier).await.unwrap();
    let current = alice.contact_card(alices_id).unwrap();
    assert_eq!(alice.contact(alices_id).unwrap().applied_at, t2);

    // The first update again, as a later session sees it, is sealed under a
    // card since replaced: it does nothing, and is left to expire.
    for copy in &first {
        courier.post(&card.mailbox(), copy, unix_now()).unwrap();
    }
    let mut later = open_saved_wallet(network.clone(), &alice.wallet().to_keyfile()).await;
    later.receive(Origin::Courier).await.unwrap();
    assert_eq!(later.contact_card(alices_id).unwrap(), current);
    assert_eq!(later.contact(alices_id).unwrap().applied_at, t2);
    assert_eq!(courier.list(&card.mailbox(), 0).unwrap().len(), first.len());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A stale public card takes no introductions; a wallet's courier change
/// reaches a contact, which then posts where the wallet collects.
#[tokio::test]
async fn a_rotated_public_card_goes_stale_and_a_courier_change_is_told() {
    let (nodes, _courier, dir, network) = contact_fixture().await;
    let (url2, courier2, dir2) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    let old = alice.public_card().await.unwrap();
    let fresh = alice.rotate_public_card().await.unwrap();
    assert_ne!(old.mailbox(), fresh.mailbox());
    // Carol still holds the old card: its introduction is refused.
    let id = carol.add_contact("alice".into(), &old).await.unwrap();
    introduce(&carol, id).await;
    let receipts = alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.rejected, 1);
    assert!(alice.introductions().is_empty());
    // The fresh card takes introductions, and one can be dismissed.
    let id = bob.add_contact("alice".into(), &fresh).await.unwrap();
    introduce(&bob, id).await;
    alice.receive(Origin::Courier).await.unwrap();
    let address = alice.introductions()[0].card.mailbox();
    assert!(alice.dismiss_introduction(address, &[]).await.unwrap());
    assert!(alice.introductions().is_empty());
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.introductions().is_empty());

    // Bob and Alice are contacts; Alice moves his card to the second courier.
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    let before = bob.contact_card(bobs_id).unwrap();
    alice
        .set_contacts_courier(Some(alices_id), Some(url2.clone()))
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let moved = bob.contact_card(bobs_id).unwrap();
    // The card is kept, its courier changed.
    assert_eq!(moved.mailbox(), before.mailbox());
    assert_eq!(moved.courier, Some(url2.clone()));
    assert!(bob.contact(bobs_id).unwrap().earlier.is_empty());
    bob.send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    assert_eq!(courier2.list(&moved.mailbox(), 0).unwrap().len(), 1);
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.requests().len(), 1);

    // Alice moves every card to the second courier, then collects at the
    // first for a while, as a wallet using several couriers does: a card she
    // sends meanwhile still names the courier set for her contacts.
    alice
        .set_contacts_courier(None, Some(url2.clone()))
        .await
        .unwrap();
    alice.set_courier(network.courier.clone()).unwrap();
    alice.new_contact_card(alices_id).await.unwrap();
    alice.set_courier(Some(url2.clone())).unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let fresh = bob.contact_card(bobs_id).unwrap();
    assert_ne!(fresh.mailbox(), moved.mailbox());
    assert_eq!(fresh.courier, Some(url2));
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(dir2).unwrap();
}

/// A restored wallet collects two addresses beyond its backup's count, and
/// sends every contact a fresh update, which applies.
#[tokio::test]
async fn a_restored_wallet_collects_two_beyond_the_backup_and_updates_its_contacts() {
    let mut nodes = Nodes::start().await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url.clone()),
        backup: Some(url),
        ..nodes.network.clone()
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let words = alice.wallet().mnemonic().unwrap().to_string();
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    alice.back_up().await.unwrap();
    let n = alice.wallet().addresses_issued();
    // Two more are issued and paid after the backup.
    let beyond = [
        alice
            .send_contact_request(alices_id, Some(Value(1)), None)
            .await
            .unwrap(),
        alice.new_request(None, None).await.unwrap(),
    ];
    bob.receive(Origin::Courier).await.unwrap();
    // A third is out of reach of a restore.
    let lost = alice.new_request(None, None).await.unwrap();
    assert_eq!(alice.wallet().index_of_mailbox(lost.mailbox()), Some(n + 2));
    bob.pay(
        vec![
            tell(&beyond[0], None),
            recipient(&beyond[1], Some(1), None),
            recipient(&lost, Some(1), None),
        ],
        Duration::ZERO,
        |_| async {},
    )
    .await
    .unwrap();
    let sent_before = bob.contact(bobs_id).unwrap().applied_at;
    drop(alice);

    let mut restored = WalletService::restore(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
    )
    .await
    .unwrap();
    assert_eq!(restored.wallet().addresses_issued(), n + 2);
    assert_eq!(restored.wallet().contacts().due().len(), 1);
    // It collects n and n + 1, and not n + 2.
    let receipts = restored.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (2, 0));
    assert!(restored.wallet().contacts().due().is_empty());
    nodes.flush_and_scan().await;
    // Its contact applies the fresh update, which is later than the last.
    bob.receive(Origin::Courier).await.unwrap();
    assert!(bob.contact(bobs_id).unwrap().applied_at > sent_before);
    assert!(!restored.contact(alices_id).unwrap().pending);
    // And can still be asked, under the card it kept.
    bob.send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    let receipts = restored.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 2);
    assert_eq!(restored.balance(), Value(2));
    assert_eq!(restored.requests().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Where the cards tell contacts to post is where the mailboxes kept for
/// them are collected, whichever courier the wallet is set to meanwhile, and
/// where a request it sends names.
#[tokio::test]
async fn contact_mailboxes_are_collected_at_the_contacts_courier() {
    let (nodes, _courier, dir, network) = contact_fixture().await;
    let (url2, _courier2, dir2) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    alice
        .set_contacts_courier(None, Some(url2.clone()))
        .await
        .unwrap();
    assert_eq!(alice.contacts_courier(), Some(url2.as_str()));
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        bob.contact_card(bobs_id).unwrap().courier,
        Some(url2.clone())
    );

    // A wallet collecting at the first courier, as one using several does,
    // still collects the contact's mailboxes at the second, where the card
    // it gave Bob names.
    alice.set_courier(network.courier.clone()).unwrap();
    bob.send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.requests().len(), 1);
    // A request it sends names that courier too.
    let ask = alice
        .send_contact_request(alices_id, Some(Value(1)), None)
        .await
        .unwrap();
    assert_eq!(ask.courier, Some(url2));
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(dir2).unwrap();
}

/// A contact told a new courier and removed before the next backup upload
/// still replaces the backup that holds the old route: the removed record
/// keeps the route last advertised, and a restore collects there.
#[tokio::test]
async fn removal_after_a_route_change_replaces_the_backup() {
    let (nodes, _, dir, network) = contact_fixture().await;
    let (other_courier, _, other_dir) = nodes.courier_url().await;
    let network = Network {
        backup: network.courier.clone(),
        ..network
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    alice.back_up().await.unwrap();

    // A copy that has not uploaded since moves the contact to another
    // courier, tells it so, and removes it.
    let mut later = open_saved_wallet(network.clone(), &alice.wallet().to_keyfile()).await;
    later
        .set_contacts_courier(Some(alices_id), Some(other_courier.clone()))
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.contact_card(bobs_id).unwrap();
    assert_eq!(card.courier.as_deref(), Some(other_courier.as_str()));
    later.remove_contact(alices_id).await.unwrap();
    later.back_up().await.unwrap();

    // A restore pulls a payment posted at the advertised route.
    bob.pay(vec![tell(&card, Some(3))], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    let mut restored = WalletService::restore(
        network,
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &alice.wallet().mnemonic().unwrap().to_string(),
    )
    .await
    .unwrap();
    let receipts = restored.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.pending, 1);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(other_dir).unwrap();
}

/// A session that backed up, then moved a contact to another courier and
/// removed it, reads its own earlier backup before uploading over it, and
/// takes over the route that backup collected the contact's card at: the
/// contact never learnt of the move, and a restore still collects a payment
/// it posts at the card it was given.
#[tokio::test]
async fn removal_in_the_session_that_backed_up_takes_over_its_own_backups_route() {
    let (nodes, _, dir, network) = contact_fixture().await;
    let (other_courier, _, other_dir) = nodes.courier_url().await;
    let network = Network {
        backup: network.courier.clone(),
        ..network
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    alice.back_up().await.unwrap();
    let card = bob.contact_card(bobs_id).unwrap();

    // The contact never pulls the update and keeps the card it was given.
    alice
        .set_contacts_courier(Some(alices_id), Some(other_courier.clone()))
        .await
        .unwrap();
    assert_ne!(card.courier.as_deref(), Some(other_courier.as_str()));
    alice.remove_contact(alices_id).await.unwrap();
    alice.back_up().await.unwrap();

    bob.pay(vec![tell(&card, Some(3))], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    let mut restored = WalletService::restore(
        network,
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &alice.wallet().mnemonic().unwrap().to_string(),
    )
    .await
    .unwrap();
    let receipts = restored.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.pending, 1);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(other_dir).unwrap();
}

/// As above, but the removal's save writes the keyfile and then reports an
/// error: the removal stands, and the next backup still reads the one this
/// session uploaded and takes over its route.
#[tokio::test]
async fn removal_whose_save_fails_after_writing_takes_over_its_own_backups_route() {
    let (nodes, _, dir, network) = contact_fixture().await;
    let (other_courier, _, other_dir) = nodes.courier_url().await;
    let network = Network {
        backup: network.courier.clone(),
        ..network
    };
    let storage = FailNextSaveStorage::default();
    let keyfile = fresh_wallet(&network).await.wallet().to_keyfile();
    let mut alice = storage.open(&network, &keyfile).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    alice.back_up().await.unwrap();
    let card = bob.contact_card(bobs_id).unwrap();

    // The contact never pulls the update and keeps the card it was given.
    alice
        .set_contacts_courier(Some(alices_id), Some(other_courier.clone()))
        .await
        .unwrap();
    assert_ne!(card.courier.as_deref(), Some(other_courier.as_str()));
    storage.fail_next_written();
    assert!(matches!(
        alice.remove_contact(alices_id).await,
        Err(Error::Storage(_))
    ));
    assert!(alice.contact(alices_id).is_err());
    alice.back_up().await.unwrap();

    bob.pay(vec![tell(&card, Some(3))], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    let mut restored = WalletService::restore(
        network,
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &alice.wallet().mnemonic().unwrap().to_string(),
    )
    .await
    .unwrap();
    let receipts = restored.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.pending, 1);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(other_dir).unwrap();
}

/// A stale copy that never learned the contact's newer route replaces the
/// backup that holds it by removing the contact only after taking that route
/// over: its upload succeeds, and a restore still collects a payment the
/// contact posts there.
#[tokio::test]
async fn removal_by_a_stale_copy_takes_over_the_backups_advertised_route() {
    let (nodes, _, dir, network) = contact_fixture().await;
    let (other_courier, _, other_dir) = nodes.courier_url().await;
    let network = Network {
        backup: network.courier.clone(),
        ..network
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    let mut stale = open_saved_wallet(network.clone(), &alice.wallet().to_keyfile()).await;

    alice
        .set_contacts_courier(Some(alices_id), Some(other_courier.clone()))
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.contact_card(bobs_id).unwrap();
    assert_eq!(card.courier.as_deref(), Some(other_courier.as_str()));
    alice.back_up().await.unwrap();

    // Local revisions can advance without learning about the newer route.
    while stale.wallet().revision() <= alice.wallet().revision() {
        stale.rename_contact(alices_id, "Bob".into()).await.unwrap();
    }
    stale.remove_contact(alices_id).await.unwrap();
    stale.back_up().await.unwrap();

    // A restore must still be able to pull a handoff at the advertised route.
    bob.pay(vec![tell(&card, Some(3))], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    let mut restored = WalletService::restore(
        network,
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &alice.wallet().mnemonic().unwrap().to_string(),
    )
    .await
    .unwrap();
    let receipts = restored.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.pending, 1);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(other_dir).unwrap();
}

/// Two copies of one wallet tell the contact different couriers in the same
/// second; the contact applies one. The other copy, removing the contact,
/// cannot tell from its own update time that it missed that route, and
/// replaces the backup holding it only after taking it over: a restore
/// collects a payment posted there.
#[tokio::test]
async fn removal_takes_over_a_route_another_copy_told_in_the_same_second() {
    let (nodes, _, dir, network) = contact_fixture().await;
    let (first_courier, _, first_dir) = nodes.courier_url().await;
    let (second_courier, _, second_dir) = nodes.courier_url().await;
    let network = Network {
        backup: network.courier.clone(),
        ..network
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    alice.back_up().await.unwrap();

    let keyfile = alice.wallet().to_keyfile();
    let mut copies = [
        open_saved_wallet(network.clone(), &keyfile).await,
        open_saved_wallet(network.clone(), &keyfile).await,
    ];
    let now = unix_now();
    for (copy, courier) in copies.iter_mut().zip([&first_courier, &second_courier]) {
        copy.set_clock(Box::new(move || now));
        copy.set_contacts_courier(Some(alices_id), Some(courier.clone()))
            .await
            .unwrap();
    }
    let [first, second] = &copies;
    assert_eq!(
        first.contact(alices_id).unwrap().sent_at,
        second.contact(alices_id).unwrap().sent_at
    );
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.contact_card(bobs_id).unwrap();
    let held = card.courier.clone().unwrap();
    // The copy whose update the contact applied backs up; the other removes
    // the contact.
    let [mut kept, mut removing] = copies;
    if held == second_courier {
        std::mem::swap(&mut kept, &mut removing);
    } else {
        assert_eq!(held, first_courier);
    }
    kept.back_up().await.unwrap();
    while removing.wallet().revision() <= kept.wallet().revision() {
        removing
            .rename_contact(alices_id, "Bob".into())
            .await
            .unwrap();
    }
    removing.remove_contact(alices_id).await.unwrap();
    removing.back_up().await.unwrap();

    bob.pay(vec![tell(&card, Some(3))], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    let mut restored = WalletService::restore(
        network,
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &alice.wallet().mnemonic().unwrap().to_string(),
    )
    .await
    .unwrap();
    let receipts = restored.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.pending, 1);
    for dir in [dir, first_dir, second_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// Two copies of one wallet each ask the contact for a different amount at
/// the same next address. The copy that removes the contact cancelled only
/// its own request, so it cannot replace the backup that holds the other,
/// still open: the upload is refused.
#[tokio::test]
async fn removal_cannot_replace_a_backup_holding_another_request_at_the_same_address() {
    let (_nodes, _, dir, network) = contact_fixture().await;
    let network = Network {
        backup: network.courier.clone(),
        ..network
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alices_id, _) = befriend(&mut alice, &mut bob).await;
    alice.back_up().await.unwrap();

    let keyfile = alice.wallet().to_keyfile();
    let mut kept = open_saved_wallet(network.clone(), &keyfile).await;
    let mut removing = open_saved_wallet(network.clone(), &keyfile).await;
    kept.send_contact_request(alices_id, Some(Value(3)), None)
        .await
        .unwrap();
    removing
        .send_contact_request(alices_id, Some(Value(5)), None)
        .await
        .unwrap();
    let index = |copy: &WalletService| copy.contact(alices_id).unwrap().requests[0].index;
    assert_eq!(index(&kept), index(&removing));
    kept.back_up().await.unwrap();
    while removing.wallet().revision() <= kept.wallet().revision() {
        removing
            .rename_contact(alices_id, "Bob".into())
            .await
            .unwrap();
    }
    removing.remove_contact(alices_id).await.unwrap();
    assert!(matches!(
        removing.back_up().await,
        Err(Error::BackupConflict)
    ));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A removed contact is gone from the keyfile and its backup, and can be
/// added again as a new one; an unknown or already removed id is refused.
#[tokio::test]
async fn a_contact_is_removed_and_an_unknown_one_is_refused() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let network = Network {
        backup: network.courier.clone(),
        ..network
    };
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alices_id, _) = befriend(&mut alice, &mut bob).await;
    alice.back_up().await.unwrap();
    assert!(matches!(
        alice.remove_contact(alices_id + 1).await,
        Err(Error::NoSuchContact(_))
    ));
    assert_eq!(alice.contacts().len(), 1);

    let before = alice.wallet().clone();
    let issued = alice.wallet().addresses_issued();
    alice.remove_contact(alices_id).await.unwrap();
    assert!(alice.contacts().is_empty());
    assert_eq!(alice.wallet().addresses_issued(), issued);
    // The backup takes the wallet without the contact as a later state.
    assert!(before.precedes(alice.wallet()));
    alice.back_up().await.unwrap();
    for refused in [
        alice.remove_contact(alices_id).await.map(|_| ()),
        alice.rename_contact(alices_id, "bob".into()).await,
        alice
            .send_contact_request(alices_id, None, None)
            .await
            .map(|_| ()),
    ] {
        assert!(matches!(refused, Err(Error::NoSuchContact(id)) if id == alices_id));
    }
    let reopened = open_saved_wallet(network.clone(), &alice.wallet().to_keyfile()).await;
    assert!(reopened.contacts().is_empty());

    // The same card makes a new contact, under an id never used before.
    let card = bob.public_card().await.unwrap();
    let again = alice.add_contact("bob".into(), &card).await.unwrap();
    assert_ne!(again, alices_id);
    assert!(alice.contact(again).unwrap().pending);
    // One that has not accepted cannot be sent a cancellation: it is removed
    // with nothing sent, and the request it was asked stays with it to pay.
    let ask = alice
        .send_contact_request(again, Some(Value(2)), None)
        .await
        .unwrap();
    let posted = envelopes(&courier, &card.mailbox());
    let removed = alice.remove_contact(again).await.unwrap();
    assert!(removed.cancelled.is_empty());
    assert_eq!(removed.forgotten, [ask.request_hash().unwrap()]);
    assert!(alice.contacts().is_empty() && alice.sent_requests().is_empty());
    assert_eq!(envelopes(&courier, &card.mailbox()), posted);
    bob.receive(Origin::Courier).await.unwrap();
    let [introduction] = bob.introductions() else {
        panic!("one introduction");
    };
    assert_eq!(introduction.requests.len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Removing a contact cancels the open requests sent to it, which it learns,
/// and keeps the requests it sent as history, however each ended: the open
/// one is dismissed with no decline. A payment of the cancelled request
/// still arrives, from no one.
#[tokio::test]
async fn removing_a_contact_cancels_what_it_was_asked_and_keeps_its_requests() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    bob.mint(Value(10)).await.unwrap();
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    let mut theirs = Vec::new();
    for _ in 0..4 {
        let request = bob
            .send_contact_request(bobs_id, Some(Value(1)), None)
            .await
            .unwrap();
        theirs.push(request);
    }
    let [paid, dismissed, cancelled, open] =
        [0, 1, 2, 3].map(|i| theirs[i].request_hash().unwrap());
    alice.receive(Origin::Courier).await.unwrap();
    let ask = alice
        .send_contact_request(alices_id, Some(Value(4)), None)
        .await
        .unwrap();
    let ask_hash = ask.request_hash().unwrap();
    let taken_back = alice
        .send_contact_request(alices_id, Some(Value(5)), None)
        .await
        .unwrap()
        .request_hash()
        .unwrap();
    alice
        .cancel_contact_request(alices_id, taken_back)
        .await
        .unwrap();
    alice
        .pay(
            vec![recipient(&theirs[0], None, None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    alice.dismiss_request(dismissed).await.unwrap();
    bob.cancel_contact_request(bobs_id, cancelled)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!((alice.requests().len(), bob.requests().len()), (1, 1));
    let states = |wallet: &WalletService| {
        [paid, dismissed, cancelled, open].map(|hash| received_state(wallet, hash))
    };
    assert_eq!(
        states(&alice),
        [
            RequestState::Paid,
            RequestState::Dismissed,
            RequestState::Cancelled,
            RequestState::Open
        ]
    );
    let mine = alice
        .opening_at(alice.contact(alices_id).unwrap().my_card())
        .unwrap()
        .mailbox();
    let bobs = alice.contact_card(alices_id).unwrap().mailbox();
    assert_eq!(envelopes(&courier, &mine).len(), 1);
    let told = envelopes(&courier, &bobs).len();

    let removed = alice.remove_contact(alices_id).await.unwrap();
    // Only the open request is cancelled, and Bob is sent that alone: no
    // decline of his open request, which leaves the courier.
    assert_eq!(removed.cancelled, [ask_hash]);
    assert!(removed.forgotten.is_empty());
    assert_eq!(envelopes(&courier, &bobs).len(), told + 1);
    assert!(envelopes(&courier, &mine).is_empty());
    assert!(alice.requests().is_empty());
    assert!(alice.sent_requests().is_empty());
    // His requests stay, under his id; the open one is dismissed for him.
    let kept = [
        RequestState::Paid,
        RequestState::Dismissed,
        RequestState::Cancelled,
        RequestState::Dismissed,
    ];
    assert_eq!(states(&alice), kept);
    assert!(alice.wallet().contacts().is_removed(alices_id));
    assert!(
        alice
            .received_requests()
            .iter()
            .all(|r| r.from == alices_id)
    );
    // Settled for Bob alone: not dismissed for anyone else who sends it.
    let contacts = alice.wallet().contacts();
    assert!(contacts.is_tombstoned(&open, alices_id) && !contacts.is_dismissed(&open));
    let reopened = open_saved_wallet(network.clone(), &alice.wallet().to_keyfile()).await;
    assert_eq!(states(&reopened), kept);
    assert!(reopened.wallet().contacts().is_removed(alices_id));

    bob.receive(Origin::Courier).await.unwrap();
    assert!(bob.requests().is_empty());
    assert_eq!(received_state(&bob, ask_hash), RequestState::Cancelled);
    assert_eq!(sent_state(&bob, open), RequestState::Open);

    // Bob pays what Alice asked all the same, telling her: the coin
    // arrives, anonymous.
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    bob.pay(vec![tell(&ask, None)], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    let receipts = alice.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (1, 0));
    nodes.flush_and_scan().await;
    bob.ratchet().await.unwrap();
    let receipts = alice.receive(Origin::Courier).await.unwrap();
    let [received] = &receipts.received[..] else {
        panic!("one coin");
    };
    assert_eq!(received.from, None);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A removal whose cancellation cannot be posted fails and changes nothing:
/// the contact and the request stay, and it succeeds once the courier is
/// back.
#[tokio::test]
async fn a_contact_is_not_removed_while_its_request_cannot_be_cancelled() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let url = network.courier.clone().unwrap();
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    let theirs = bob
        .send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap()
        .request_hash()
        .unwrap();
    let hash = alice
        .send_contact_request(alices_id, Some(Value(4)), None)
        .await
        .unwrap()
        .request_hash()
        .unwrap();
    // Bob's card for Alice moves to a courier that is down.
    bob.set_contacts_courier(None, Some("http://127.0.0.1:1".into()))
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let before = alice.wallet().contacts().clone();
    assert!(matches!(
        alice.remove_contact(alices_id).await,
        Err(Error::ContactNotRemoved { id, .. }) if id == alices_id
    ));
    assert_eq!(alice.wallet().contacts(), &before);
    assert_eq!(sent_state(&alice, hash), RequestState::Open);
    assert_eq!(received_state(&alice, theirs), RequestState::Open);
    assert_eq!(alice.requests().len(), 1);

    // It is back; Alice learns it, and the removal cancels the request.
    bob.set_contacts_courier(None, Some(url)).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let removed = alice.remove_contact(alices_id).await.unwrap();
    assert_eq!(removed.cancelled, [hash]);
    assert!(alice.contacts().is_empty());
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(received_state(&bob, hash), RequestState::Cancelled);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The peer must see a pending rotation before it can authenticate the
/// cancellations sent under the new card, even if the original update expired.
#[tokio::test]
async fn removal_reposts_a_missing_rotation_before_cancelling_requests() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alice_id, bob_id) = befriend(&mut alice, &mut bob).await;
    let bob_mailbox = alice.contact_card(alice_id).unwrap().mailbox();
    let old_card = bob.contact_card(bob_id).unwrap();
    let request = alice
        .send_contact_request(alice_id, Some(Value(4)), None)
        .await
        .unwrap();
    let hash = request.request_hash().unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(received_state(&bob, hash), RequestState::Open);

    let prior = courier.list(&bob_mailbox, 0).unwrap();
    alice.new_contact_card(alice_id).await.unwrap();
    let new_mailbox = alice
        .opening_at(alice.contact(alice_id).unwrap().my_card())
        .unwrap()
        .mailbox();
    let updated = courier.list(&bob_mailbox, 0).unwrap();
    let added: Vec<_> = updated
        .iter()
        .filter(|e| !prior.iter().any(|old| old.id == e.id))
        .collect();
    let [rotation] = &added[..] else {
        panic!("one rotation update");
    };
    courier.delete(&bob_mailbox, &rotation.id, 0).unwrap();
    assert_eq!(bob.contact_card(bob_id).unwrap(), old_card);

    let removed = alice.remove_contact(alice_id).await.unwrap();
    assert_eq!(removed.cancelled, [hash]);

    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(received_state(&bob, hash), RequestState::Cancelled);
    assert_eq!(bob.contact_card(bob_id).unwrap().mailbox(), new_mailbox);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A removed contact still holds the card it was given, naming the courier
/// of that day: a payment to it is collected there, also after the wallet
/// and its other cards moved on, and by a reopened keyfile.
#[tokio::test]
async fn a_payment_to_a_removed_contacts_card_is_received_where_the_card_names() {
    let (mut nodes, _courier, dir, network) = contact_fixture().await;
    let (url2, _courier2, dir2) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    alice
        .set_contacts_courier(Some(alices_id), Some(url2.clone()))
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let card = bob.contact_card(bobs_id).unwrap();
    assert_eq!(card.courier, Some(url2));

    alice.remove_contact(alices_id).await.unwrap();
    bob.pay(vec![tell(&card, Some(3))], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    let mut alice = open_saved_wallet(network.clone(), &alice.wallet().to_keyfile()).await;
    let receipts = alice.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (1, 0));
    nodes.flush_and_scan().await;
    bob.ratchet().await.unwrap();
    let receipts = alice.receive(Origin::Courier).await.unwrap();
    let [received] = &receipts.received[..] else {
        panic!("one coin");
    };
    assert_eq!(received.from, None);
    assert_eq!(alice.balance(), Value(3));
    // Bob's later messages to that card open under no contact's key.
    bob.send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.requests().is_empty() && alice.introductions().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(dir2).unwrap();
}

/// A payment that is unmade leaves the request it paid listed, and on the
/// courier: only one that can no longer be unmade settles it.
#[tokio::test]
async fn an_unmade_payment_leaves_its_request_listed_and_on_the_courier() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let (_, bobs_id) = befriend(&mut alice, &mut bob).await;
    let card = bob.contact_card(bobs_id).unwrap();
    let request = bob
        .send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    let keyfile = alice.wallet().to_keyfile();
    drop(alice);
    // The proof services are out of reach, the archive that would stand in
    // for the vRPC included, so nothing is signed and the payment is unmade.
    let mut alice = open_saved_wallet(
        Network {
            vrpc: Some("http://127.0.0.1:1".into()),
            archive: Some("http://127.0.0.1:1".into()),
            ..network.clone()
        },
        &keyfile,
    )
    .await;
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.requests().len(), 1);
    let failed = alice
        .pay(
            vec![recipient(&request, None, None)],
            Duration::from_secs(1),
            |_| async {},
        )
        .await;
    assert!(
        matches!(&failed, Err(e) if !matches!(e, Error::PaymentAfterSpend { .. })),
        "{:?}",
        failed.err()
    );
    assert!(alice.history().is_empty());
    assert_eq!(alice.requests().len(), 1);
    assert_eq!(courier.list(&card.mailbox(), 0).unwrap().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A card key a contact replaced opens coin handoffs only: a request or an
/// update sealed under it is refused, and left on the courier, while a
/// handoff sealed under it is still credited.
#[tokio::test]
async fn an_earlier_card_key_opens_handoffs_but_not_updates() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    let request = bob
        .send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    // Alice pays it, authenticated under her card for Bob, then replaces
    // that card before Bob collects. Her old key is as if leaked.
    let old_key = alice
        .wallet()
        .mailbox_key(alice.contact(alices_id).unwrap().my_card());
    alice
        .pay(vec![tell(&request, None)], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    alice.new_contact_card(alices_id).await.unwrap();
    let bobs_card = alice.contact_card(alices_id).unwrap();
    // Bob collects: Alice's update applies, and the handoff under her old
    // key is credited.
    let card_before = bob.contact_card(bobs_id).unwrap();
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_ne!(
        bob.contact_card(bobs_id).unwrap().mailbox(),
        card_before.mailbox()
    );
    assert_eq!(
        bob.contact(bobs_id).unwrap().earlier[0].0.mailbox(),
        card_before.mailbox()
    );
    assert_eq!((receipts.pending, receipts.rejected), (1, 0));

    // Sealed under her old key, now an earlier card's, a request and an
    // update are refused.
    let hrp = Chain::Local.hrp();
    let hostile = carol.public_card().await.unwrap();
    let forged = [
        CourierMessage::Request {
            request: alice.new_request(Some(Value(5)), None).await.unwrap(),
        },
        CourierMessage::ContactUpdate {
            card: hostile,
            time: unix_now() + 1000,
        },
    ];
    for message in &forged {
        let envelope =
            glass_wallet::message::seal_message(hrp, &bobs_card.opening, Some(&old_key), message)
                .unwrap();
        courier
            .post(&bobs_card.mailbox(), &envelope, unix_now())
            .unwrap();
    }

    let card_now = bob.contact_card(bobs_id).unwrap();
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    // Neither forgery took effect, and both stay on the courier.
    assert_eq!(receipts.rejected, 0);
    assert_eq!(bob.contact_card(bobs_id).unwrap(), card_now);
    assert!(bob.requests().is_empty());
    assert_ne!(
        bob.contact_card(bobs_id).unwrap().mailbox(),
        carol.public_card().await.unwrap().mailbox()
    );
    // (Alice's earlier, now stale, update under the same old key may be left
    // there too, if the courier listed it after the newer one.)
    assert!(courier.list(&bobs_card.mailbox(), 0).unwrap().len() >= 2);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An update is due per contact: after a restore every one, after a courier
/// change for one contact that one, and after a failed send only the contact
/// it failed for. A contact accepting an introduction is due one too.
#[tokio::test]
async fn contact_updates_are_due_per_contact() {
    let (nodes, courier, dir, network) = contact_fixture().await;
    let (url2, courier2, dir2) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    let (bob_of_alice, bobs_id) = befriend(&mut alice, &mut bob).await;
    let (carol_of_alice, carols_id) = befriend(&mut alice, &mut carol).await;
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.wallet().contacts().due().is_empty());

    // A courier for one contact tells that contact alone.
    let carol_sent = alice.contact(carol_of_alice).unwrap().sent_at;
    alice
        .set_contacts_courier(Some(bob_of_alice), Some(url2.clone()))
        .await
        .unwrap();
    assert_eq!(alice.contact(carol_of_alice).unwrap().sent_at, carol_sent);
    assert!(alice.wallet().contacts().due().is_empty());
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        bob.contact_card(bobs_id).unwrap().courier,
        Some(url2.clone())
    );
    carol.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        carol.contact_card(carols_id).unwrap().courier,
        network.courier
    );

    // Bob's card moves to a courier that is down: the next send to him fails,
    // which is no error of the change, and leaves him due, and not Carol, who
    // was told.
    bob.set_contacts_courier(Some(bobs_id), Some("http://127.0.0.1:1".into()))
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        alice.contact_card(bob_of_alice).unwrap().courier,
        Some("http://127.0.0.1:1".into())
    );
    alice
        .set_contacts_courier(None, Some(url2.clone()))
        .await
        .unwrap();
    assert_eq!(alice.wallet().contacts().due(), vec![bob_of_alice]);
    assert!(
        alice
            .wallet()
            .contacts()
            .get(carol_of_alice)
            .is_some_and(|c| !c.due)
    );
    drop(courier);
    drop(courier2);
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(dir2).unwrap();
}

/// A contact that accepts an introduction is due an update, so it learns
/// the courier this wallet's cards name now if that changed while it was
/// pending.
#[tokio::test]
async fn accepting_an_introduction_makes_the_contact_due_an_update() {
    let (nodes, courier, dir, network) = contact_fixture().await;
    let (url2, _courier2, dir2) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let card = bob.public_card().await.unwrap();
    let id = alice.add_contact("bob".into(), &card).await.unwrap();
    introduce(&alice, id).await;
    bob.receive(Origin::Courier).await.unwrap();
    let address = bob.introductions()[0].card.mailbox();
    let bobs_id = bob
        .accept_introduction(address, "alice".into())
        .await
        .unwrap();
    // Alice changes the courier while Bob is pending. His acceptance and the
    // request he sends next are posted to the courier her introduction named,
    // and are still collected there.
    alice
        .set_contacts_courier(None, Some(url2.clone()))
        .await
        .unwrap();
    // The request is posted after the acceptance, so it opens under the card
    // the acceptance brings.
    let for_alice = bob.contact_card(bobs_id).unwrap();
    let bobs_key = bob
        .wallet()
        .mailbox_key(bob.contact(bobs_id).unwrap().my_card());
    let request = bob.new_request(Some(Value(1)), None).await.unwrap();
    courier
        .post(
            &for_alice.mailbox(),
            &glass_wallet::message::seal_message(
                Chain::Local.hrp(),
                &for_alice.opening,
                Some(&bobs_key),
                &CourierMessage::Request { request },
            )
            .unwrap(),
            unix_now() + 5,
        )
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().pending);
    assert!(alice.contact(id).unwrap().due);
    assert_eq!(alice.requests().len(), 1);
    alice.receive(Origin::Courier).await.unwrap();
    assert!(!alice.contact(id).unwrap().due);
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.contact_card(bobs_id).unwrap().courier, Some(url2));
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(dir2).unwrap();
}

/// A card that names no courier means: pay me directly and send me nothing.
/// Requests, cancellations and updates to it fail and the update stays due;
/// a payment is handed over by file; a later update with a courier restores
/// messaging.
#[tokio::test]
async fn a_contact_without_a_courier_is_paid_directly_and_sent_nothing() {
    let (nodes, _courier, dir, network) = contact_fixture().await;
    let url = network.courier.clone().unwrap();
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    let request = alice
        .send_contact_request(alices_id, Some(Value(1)), None)
        .await
        .unwrap();
    let hash = request.request_hash().unwrap();

    bob.set_contacts_courier(None, None).await.unwrap();
    assert_eq!(bob.contacts_courier(), None);
    alice.receive(Origin::Courier).await.unwrap();
    let card = alice.contact_card(alices_id).unwrap();
    assert_eq!(card.courier, None);

    assert!(matches!(
        alice.send_contact_request(alices_id, None, None).await,
        Err(Error::NoCourier)
    ));
    assert!(matches!(
        alice.cancel_contact_request(alices_id, hash).await,
        Err(Error::NoCourier)
    ));
    assert!(matches!(
        alice.new_contact_card(alices_id).await,
        Err(Error::NoCourier)
    ));
    alice
        .set_contacts_courier(Some(alices_id), None)
        .await
        .unwrap();
    assert_eq!(alice.wallet().contacts().due(), vec![alices_id]);

    // Paying it hands the coin over directly.
    let paid = alice
        .pay(
            vec![recipient(&card, Some(3), Some(Destination::FileDownload))],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let [(_, Ok(Delivered::Download(_)))] = &paid.deliveries[..] else {
        panic!("handed over by file");
    };

    // Bob names a courier again: messages flow.
    bob.set_courier(Some(url.clone())).unwrap();
    bob.set_contacts_courier(None, Some(url.clone()))
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        alice.contact_card(alices_id).unwrap().courier,
        Some(url.clone())
    );
    alice
        .send_contact_request(alices_id, None, None)
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.requests().len(), 2);
    assert_eq!(bob.contact(bobs_id).unwrap().told, Some(url));
    drop(nodes);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A courier that does not answer ends the pull of its mailboxes only: the
/// others are pulled, and the error is returned at the end.
#[tokio::test]
async fn an_unreachable_courier_does_not_stop_the_pull_at_another() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    let public = alice.public_card().await.unwrap();
    let (alices_id, _) = befriend(&mut alice, &mut bob).await;
    // The cards kept for Bob now name a courier that is down, and are
    // collected there, first.
    alice
        .set_contacts_courier(Some(alices_id), Some("http://127.0.0.1:1".into()))
        .await
        .unwrap();
    let id = carol.add_contact("alice".into(), &public).await.unwrap();
    introduce(&carol, id).await;
    let receipts = alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.unreachable, vec!["http://127.0.0.1:1".to_string()]);
    assert_eq!(alice.introductions().len(), 1);

    // Only when every courier failed is the pull an error.
    let mut lonely = fresh_wallet(&Network {
        courier: Some("http://127.0.0.1:1".into()),
        ..network.clone()
    })
    .await;
    assert!(lonely.receive(Origin::Courier).await.is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A wallet with no courier of its own still collects what contacts post
/// where it last told them to, and one pulling at a collection courier
/// sends its due updates naming no courier, not the one it collects at.
#[tokio::test]
async fn a_wallet_without_a_courier_still_pulls_and_collection_couriers_name_nothing() {
    let (nodes, _courier, dir, network) = contact_fixture().await;
    let url = network.courier.clone().unwrap();
    let down = "http://127.0.0.1:1".to_string();
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;

    // Collecting needs no courier of the wallet's own: Alice's contact
    // mailboxes are collected where her last card told Bob to post.
    // The acceptance left her owing an update; it is sent first.
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.wallet().contacts().due().is_empty());
    let keyfile = alice.wallet().to_keyfile();
    let mut alice = open_saved_wallet(
        Network {
            courier: None,
            ..network.clone()
        },
        &keyfile,
    )
    .await;
    bob.send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.requests().len(), 1);

    // Bob's courier is down, so Alice's update to him stays due.
    bob.set_contacts_courier(None, Some(down)).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    alice.set_contacts_courier(None, None).await.unwrap();
    assert_eq!(alice.wallet().contacts().due(), vec![alices_id]);
    // Bob is reachable again; Alice learns it and sends the update, with a
    // collection courier set that her card must not name.
    bob.set_contacts_courier(None, Some(url.clone()))
        .await
        .unwrap();
    alice.set_collect_couriers(vec![url.clone(), "https://Bad.example".into()]);
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.network().courier, None);
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.wallet().contacts().due().is_empty());
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.contact_card(bobs_id).unwrap().courier, None);
    drop(nodes);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Without a courier to name, an introduction would be unanswerable: it is
/// not sent, and one that arrives is deleted unlisted.
#[tokio::test]
async fn an_introduction_must_name_a_courier() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&Network {
        courier: None,
        ..network.clone()
    })
    .await;
    let bobs_card = bob.public_card().await.unwrap();
    let issued = carol.wallet().addresses_issued();
    assert!(matches!(
        carol.add_contact("bob".into(), &bobs_card).await,
        Err(Error::NoCourier)
    ));
    assert_eq!(carol.wallet().addresses_issued(), issued);

    let public = alice.public_card().await.unwrap();
    let card = card_at(&carol, 0);
    assert_eq!(card.courier, None);
    courier
        .post(
            &public.mailbox(),
            &glass_wallet::message::seal_message(
                Chain::Local.hrp(),
                &public.opening,
                Some(&carol.wallet().mailbox_key(0)),
                &CourierMessage::Introduction {
                    card,
                    request: None,
                    attribution: Vec::new(),
                },
            )
            .unwrap(),
            unix_now(),
        )
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert!(alice.introductions().is_empty());
    assert!(courier.list(&public.mailbox(), 0).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// Junk on the public card is deleted; an entry that does not open on a
/// mailbox kept for a contact stays at the courier.
#[tokio::test]
async fn unopenable_entries_stay_on_contact_mailboxes_only() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let public = alice.public_card().await.unwrap().mailbox();
    let (alices_id, _) = befriend(&mut alice, &mut bob).await;
    let mine = alice
        .opening_at(alice.contact(alices_id).unwrap().mine[0])
        .unwrap()
        .mailbox();
    courier.post(&public, &[7; 100], unix_now()).unwrap();
    courier.post(&mine, &[7; 100], unix_now()).unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert!(courier.list(&public, 0).unwrap().is_empty());
    assert_eq!(courier.list(&mine, 0).unwrap().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A courier URL a request could not name is refused.
#[tokio::test]
async fn a_courier_url_is_validated_where_it_is_set() {
    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let bad = "https://Courier.example".to_string();
    assert!(alice.set_courier(Some(bad.clone())).is_err());
    assert!(
        alice
            .set_contacts_courier(None, Some(bad.clone()))
            .await
            .is_err()
    );
    assert_eq!(alice.network().courier, network.courier);
    assert_eq!(alice.contacts_courier(), None);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A card is a request marked as one, naming no amount or memo; a request
/// from two contacts is listed for each.
#[tokio::test]
async fn cards_are_checked_and_requests_are_listed_per_sender() {
    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let mut carol = fresh_wallet(&network).await;
    let mut dave = fresh_wallet(&network).await;

    // A request is no card.
    let asking = dave
        .new_request(Some(Value(1)), Some("pay".into()))
        .await
        .unwrap();
    assert!(matches!(
        alice.add_contact("dave".into(), &asking).await,
        Err(Error::NotACard)
    ));
    // Nor is an any-amount request with no memo, though it names no more
    // than a card does: an introduction posted to it would go unread.
    let any = dave.new_request(None, None).await.unwrap();
    assert!(!any.card);
    assert!(matches!(
        alice.add_contact("dave".into(), &any).await,
        Err(Error::NotACard)
    ));
    assert!(dave.public_card().await.unwrap().card);
    let (alices_id, bobs_id) = befriend(&mut alice, &mut bob).await;
    // An update that carries one is not applied.
    let before = bob.contact_card(bobs_id).unwrap();
    let alices_card_key = alice
        .wallet()
        .mailbox_key(alice.contact(alices_id).unwrap().my_card());
    let card = alice.contact_card(alices_id).unwrap();
    let update = glass_wallet::message::seal_message(
        Chain::Local.hrp(),
        &card.opening,
        Some(&alices_card_key),
        &CourierMessage::ContactUpdate {
            card: asking,
            time: unix_now() + 1000,
        },
    )
    .unwrap();
    courier.post(&card.mailbox(), &update, unix_now()).unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.contact_card(bobs_id).unwrap(), before);

    // Carol posts the request Bob sent too: both are listed.
    let (_, carols_id) = befriend(&mut alice, &mut carol).await;
    let request = bob
        .send_contact_request(bobs_id, Some(Value(1)), None)
        .await
        .unwrap();
    let for_carol = carol.contact_card(carols_id).unwrap();
    let carols_key = carol
        .wallet()
        .mailbox_key(carol.contact(carols_id).unwrap().my_card());
    courier
        .post(
            &for_carol.mailbox(),
            &glass_wallet::message::seal_message(
                Chain::Local.hrp(),
                &for_carol.opening,
                Some(&carols_key),
                &CourierMessage::Request {
                    request: request.clone(),
                },
            )
            .unwrap(),
            unix_now(),
        )
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    let from: Vec<_> = alice.requests().iter().map(|r| r.from).collect();
    assert_eq!(from.len(), 2);
    assert_ne!(from[0], from[1]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn deliver_and_receive_move_proofs_through_the_courier() {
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
    let to = request.mailbox();
    // No destination given: the proof goes to the courier the request names.
    let paid = alice
        .pay(
            vec![recipient(&request, Some(3), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    let courier_url = alice.history()[0].courier.clone().unwrap();
    assert!(matches!(
        alice
            .deliver(paid.ids[0], Destination::Courier(courier_url))
            .await,
        Ok(Delivered::Courier)
    ));
    assert_eq!(alice.history()[0].status, Status::Delivered);
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, Event::PaymentDelivered(t) if t.id == 0))
    );
    alice.record_delivery(paid.ids[0], false).await.unwrap();
    assert_eq!(alice.history()[0].status, Status::Delivered);
    alice.record_delivery(paid.ids[0], true).await.unwrap();
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, Event::PaymentDelivered(t) if t.id == paid.ids[0]))
            .count(),
        1 // one payment notification across both handoffs
    );
    let code = alice.history()[0].coin_code();
    let mut unknown = alice.coin_proof(code).await.unwrap().proof;
    if let glass_core::relations::prepare::PrepareStatement::Finalised(finalisation) =
        &mut unknown.prepared.statement
    {
        finalisation.published.root = [0xab; 32];
    }
    post_ahead(
        &courier,
        &to,
        &[sealed(
            &request.opening,
            CoinHandoff::Coin(Box::new(unknown)),
        )],
    );
    courier.post(&to, b"not a coin proof", unix_now()).unwrap();
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(receipts.deferred, 1);
    assert_eq!(receipts.rejected, 1);
    assert_eq!(bob.balance(), Value(3));
    let again = bob.receive(Origin::Courier).await.unwrap();
    assert!(again.received.is_empty());
    assert_eq!(again.rejected, 0);

    // A failure of the wallet's own services fails the pull rather than
    // deferring the entry: here the vRPC and the archive that would stand in
    // for it are both unreachable.
    let flush = Arc::new(Mutex::new(nodes));
    let lander = flush.clone();
    let paid = alice
        .pay(
            vec![recipient(&request, Some(2), None)],
            Duration::from_secs(60),
            |_| {
                let nodes = lander.clone();
                async move { nodes.lock().await.flush_and_scan().await }
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        paid.deliveries[..],
        [(1, Ok(Delivered::Courier)), (1, Ok(Delivered::Courier))]
    ));
    let storage = MemoryStorage::new();
    storage.save(&bob.wallet().to_keyfile()).await.unwrap();
    let mut offline = WalletService::open(
        Network {
            vrpc: Some("http://127.0.0.1:1".into()),
            archive: Some("http://127.0.0.1:1".into()),
            ..network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    assert!(matches!(
        offline.receive(Origin::Courier).await,
        Err(Error::Rpc(_))
    ));
    std::fs::remove_dir_all(dir).unwrap();
}

/// With a maximum anchor age above the uniqueness window, a bundle scanned
/// again after a DA reorganisation could be accepted twice, and a sigil could
/// land too late to ratchet with the exclusion evidence its wallet stored.
#[tokio::test]
async fn a_max_anchor_age_above_the_uniqueness_window_is_refused() {
    let nodes = Nodes::start().await;
    let network = Network {
        consensus: Consensus::new(B + 1, B),
        ..nodes.network.clone()
    };
    assert!(matches!(
        WalletService::create(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new())
        )
        .await,
        Err(Error::WindowBounds(InvalidWindowBounds { max_anchor_age, uniqueness_window }))
            if (max_anchor_age, uniqueness_window) == (B + 1, B)
    ));
    let (wallet, _) = nodes.wallet().await;
    let storage = MemoryStorage::new();
    storage.save(&wallet.wallet().to_keyfile()).await.unwrap();
    assert!(matches!(
        WalletService::open(network, ReqwestTransport::shared(), Box::new(storage)).await,
        Err(Error::WindowBounds(_))
    ));
}

/// An entry that fails for a reason of its own, here a coin that overflows
/// the payee's balance, is skipped: it does not stop the pull, and a payment
/// listed after it still arrives.
#[tokio::test]
async fn a_failing_courier_entry_does_not_block_the_ones_after_it() {
    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let mut wallets = Vec::new();
    for _ in 0..3 {
        let (service, _) = nodes.wallet().await;
        let storage = MemoryStorage::new();
        storage.save(&service.wallet().to_keyfile()).await.unwrap();
        wallets.push(
            WalletService::open(
                network.clone(),
                ReqwestTransport::shared(),
                Box::new(storage),
            )
            .await
            .unwrap(),
        );
    }
    let mut carol = wallets.pop().unwrap();
    let mut mallory = wallets.pop().unwrap();
    let mut bob = wallets.pop().unwrap();
    bob.mint(Value(1)).await.unwrap();
    mallory.mint(Value(MAX_MONEY)).await.unwrap();
    carol.mint(Value(10)).await.unwrap();
    let request = bob.new_request(None, None).await.unwrap();
    let to = request.mailbox();

    let paid = carol
        .pay(
            vec![recipient(&request, Some(5), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    mallory
        .pay(
            vec![recipient(
                &request,
                Some(MAX_MONEY),
                Some(Destination::FileDownload),
            )],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    assert!(matches!(
        carol.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    assert!(matches!(
        mallory.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    let courier_url = carol.history()[0].courier.clone().unwrap();
    carol
        .deliver(paid.ids[0], Destination::Courier(courier_url))
        .await
        .unwrap();
    let code = mallory.history()[0].coin_code();
    let proof = mallory.coin_proof(code).await.unwrap().proof;

    // An intrinsically invalid sender proof is rejected too, rather than
    // being confused with a proof-service verification failure.
    let mut invalid = proof.clone();
    invalid.coin.amount = Value(1);
    assert!(invalid.check(&MOCK).is_err());
    // Mallory's entries are listed first.
    post_ahead(
        &courier,
        &to,
        &[
            sealed(&request.opening, CoinHandoff::Coin(Box::new(invalid))),
            sealed(&request.opening, CoinHandoff::Coin(Box::new(proof))),
        ],
    );

    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(receipts.rejected, 2);
    assert_eq!(bob.balance(), Value(6));
    let again = bob.receive(Origin::Courier).await.unwrap();
    assert!(again.received.is_empty());
    assert_eq!(again.rejected, 0);
    std::fs::remove_dir_all(dir).unwrap();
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
        uniqueness_window: B,
        max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
        retention: B,
    });
    let mut seed = [0u8; 32];
    (seed[0], seed[31]) = (7, 1);
    let sigil = glass_core::resource::id::IDSeed(seed)
        .genesis_privkey(&[0u8; 32])
        .sign_account_state(
            &glass_core::claim::sigil::AccountStateCommitment([7; 32]),
            &LedgerRef::genesis(),
            [0; 16],
        );
    let payload = glass_core::claim::sigil::encode_bundle(
        &PublisherKey::new(SecretKey::from_slice(&[0x33; 32]).unwrap())
            .sign(vec![sigil], &glass_core::testing::genesis_roots),
    );
    assert_eq!(stranger.ingest_block(1, [payload]).accepted, 1);
    let url = spawn_router(glass_node::vrpc::router(
        Arc::new(Mutex::new(stranger)),
        PublicationIndex::default(),
        Attestations::None,
    ))
    .await;

    let saved = wallet.wallet().to_keyfile();
    let storage = MemoryStorage::new();
    storage.save(&saved).await.unwrap();
    let mut wallet = WalletService::open(
        Network {
            vrpc: Some(url.clone()),
            archive: None,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    assert!(matches!(
        wallet.update_ledger_state().await,
        Err(Error::Unattested)
    ));
    assert_eq!(wallet.wallet().ledger_state(), StateRoot::genesis());

    // Beside an archive on the real history the stranger is passed over:
    // the wallet goes by the archive's attested root, and still by nothing
    // the stranger served.
    let real = {
        let mut archive = nodes.archive.lock().await;
        let payload = glass_core::testing::bundle(&[glass_core::testing::sigil_anchored(
            90_001,
            archive.ledger().tip(),
        )]);
        archive.commit_block(1, [0; 32], [payload]).unwrap();
        archive.ledger().root()
    };
    let storage = MemoryStorage::new();
    storage.save(&saved).await.unwrap();
    let mut beside = WalletService::open(
        Network {
            vrpc: Some(url),
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    beside.update_ledger_state().await.unwrap();
    assert_eq!(beside.wallet().ledger_state(), real);
}

/// The vRPC and archive relay the validator's signature with each proof, so
/// a wallet that can reach only them pays, is paid, and confirms without a
/// round trip to the validator: here none is possible, as nothing listens
/// at its URL.
#[tokio::test]
async fn relayed_signatures_spare_the_wallet_the_validator_round_trip() {
    let mut nodes = Nodes::start().await;
    nodes.network.validator_url = Some("http://127.0.0.1:1".into());
    let (mut alice, binding) = nodes.wallet().await;
    assert_eq!(
        binding,
        Binding::Root {
            root: StateRoot::genesis()
        }
    );
    let storage = Arc::new(MemoryStorage::new());
    let (mut bob, _) = WalletService::create(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SharedStorage(storage.clone())),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    let to = bob.new_request(None, None).await.unwrap();

    let sent = alice.create_outgoing_coin(&to, Value(3)).await.unwrap();
    let finalised = alice.publish().await.unwrap();
    assert_eq!(finalised.checks.unwrap().via, Source::Vrpc);
    nodes.flush_and_scan().await;
    let RatchetOutcome::Landed(ratcheted) = alice.ratchet().await.unwrap() else {
        panic!("the sigil landed");
    };
    assert_eq!(ratcheted.nullifier, sent.nullifier);
    assert_eq!(alice.history()[0].status, Status::Confirmed);
    let proven = alice.coin_proof(sent.code).await.unwrap();

    // Bob's ledger state is still genesis: crediting checks the coin's
    // anchor against the vRPC's root, attested as it was relayed.
    let handoff: Handoff = proven.proof.to_string().parse().unwrap();
    let receipts = bob.receive(Origin::Handoff(handoff)).await.unwrap();
    assert_eq!(receipts.received[0].amount, Value(3));
    assert!(matches!(
        receipts.received[0].ledger_state,
        LedgerStateAdvance::Advanced { .. }
    ));
    let tip = bob.wallet().ledger_state();
    assert_eq!(bob.wallet().anchor(), StateRoot::genesis());
    assert_eq!(
        bob.update_ledger_state().await.unwrap(),
        LedgerStateAdvance::Unchanged
    );
    assert_eq!(bob.wallet().anchor(), tip);
    let saved = storage.load().await.unwrap().unwrap();
    let reopened = open_saved_wallet(nodes.network.clone(), &saved).await;
    assert_eq!(reopened.wallet().anchor(), tip);
}

/// The validator may be a block behind the vRPC that serves a publication.
/// `pay` keeps asking through that, as it does while the sigil has not
/// landed at all.
#[tokio::test]
async fn pay_waits_for_a_validator_that_is_behind() {
    let nodes = Arc::new(Mutex::new(Nodes::start().await));
    let (mut alice, _) = nodes.lock().await.wallet().await;
    let (bob, _) = nodes.lock().await.wallet().await;
    alice.mint(Value(10)).await.unwrap();

    // The first wait lands the block on the publisher and the vRPC only; the
    // second brings the archive, which the validator attests from, up to it.
    let held = Arc::new(Mutex::new(None::<(u32, Vec<Vec<u8>>)>));
    let (flush, stash) = (nodes.clone(), held.clone());
    let paid = alice
        .pay(
            vec![recipient(
                &signed_request(&bob, None, None),
                Some(3),
                Some(Destination::FileDownload),
            )],
            Duration::from_secs(60),
            |_| {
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
    assert!(paid.ratcheted.is_some());
    assert_eq!(alice.history()[0].status, Status::Delivered);
}

/// The courier a wallet names can change, or go: new requests name the one
/// set, or none for a hand-over.
#[tokio::test]
async fn requests_name_the_courier_set() {
    let nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    alice
        .set_courier(Some("http://127.0.0.1:9/".into()))
        .unwrap();
    let request = alice.new_request(None, None).await.unwrap();
    assert_eq!(request.courier.as_deref(), Some("http://127.0.0.1:9/"));
    alice.set_courier(None).unwrap();
    assert_eq!(alice.new_request(None, None).await.unwrap().courier, None);
}

/// A payer who chooses a file over the request's courier keeps that
/// courier on the payment as the default for a later `deliver`, while
/// nothing delivers there on its own.
#[tokio::test]
async fn a_file_chosen_payment_keeps_the_requests_courier() {
    let nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&bob, Some("http://127.0.0.1:9/".into()), None);
    alice
        .pay(
            vec![recipient(&to, Some(3), Some(Destination::FileDownload))],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let sent = &alice.history()[0];
    assert_eq!(sent.courier, None);
    assert_eq!(sent.request_courier, to.courier);
}

/// A courier that does not take a proof marks the payment
/// `DeliveryFailed`; nothing retries it on its own, and it holds up no other
/// payment's delivery.
#[tokio::test]
async fn a_failed_delivery_is_marked_and_left_to_the_user() {
    let nodes = Nodes::start().await;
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
    let unreachable = bob.resign(&unreachable).unwrap();

    let flush = Arc::new(Mutex::new(nodes));
    let lander = flush.clone();
    let paid = alice
        .pay(
            vec![
                recipient(&unreachable, Some(3), None),
                recipient(&request, Some(2), None),
            ],
            Duration::from_secs(60),
            |_| {
                let nodes = lander.clone();
                async move { nodes.lock().await.flush_and_scan().await }
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        paid.deliveries[..],
        [
            (0, Err(Error::Courier(_))),
            (1, Ok(Delivered::Courier)),
            (0, Err(Error::Courier(_))),
            (1, Ok(Delivered::Courier))
        ]
    ));
    assert_eq!(alice.history()[0].status, Status::DeliveryFailed);
    assert_eq!(alice.history()[1].status, Status::Delivered);
    assert_eq!(
        alice
            .wallet()
            .undelivered_payments()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        [0]
    );

    // The user hands it over another way.
    assert!(matches!(
        alice.deliver(0, Destination::FileDownload).await,
        Ok(Delivered::Download(_))
    ));
    assert_eq!(alice.history()[0].status, Status::Delivered);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A publisher on `consensus` that answers every `POST /tx` with `status`
/// and `body`, counting the submissions.
async fn stub_publisher(
    consensus: Consensus,
    status: axum::http::StatusCode,
    body: &'static str,
) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = hits.clone();
    let router = axum::Router::new()
        .route(
            "/status",
            axum::routing::get(move || async move {
                axum::Json(PublisherStatus {
                    consensus_version: consensus.version,
                    pending: 0,
                    uniqueness_window: consensus.uniqueness_window,
                    max_anchor_age: consensus.max_anchor_age,
                    sequencing: consensus.sequencing,
                    root: None,
                })
            }),
        )
        .route(
            "/tx",
            axum::routing::post(move || {
                let counted = counted.clone();
                async move {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    (status, body)
                }
            }),
        );
    (spawn_router(router).await, hits)
}

/// A publisher on this consensus that takes no sigil: every submission is
/// answered with a server error, so a sigil signed for it stays pending,
/// unsubmitted.
async fn deaf_publisher() -> String {
    stub_publisher(
        CONSENSUS,
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "the publisher is not taking sigils",
    )
    .await
    .0
}

/// A `409 conflict` — the publisher holds another sigil under the key — is
/// an error, not a completed submission; the sigil stays pending.
#[tokio::test]
async fn a_conflicting_sigil_at_the_publisher_is_an_error() {
    let nodes = Nodes::start().await;
    let (alice, _) = nodes.wallet().await;
    let (url, _) = stub_publisher(
        CONSENSUS,
        axum::http::StatusCode::CONFLICT,
        "conflict: a different sigil under this nullifier is queued or in flight",
    )
    .await;
    let storage = MemoryStorage::new();
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let mut alice = WalletService::open(
        Network {
            publisher: url,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&alice, None, None);
    alice.create_outgoing_coin(&to, Value(1)).await.unwrap();
    assert!(matches!(
        alice.publish().await,
        Err(Error::PublisherConflict)
    ));
    assert!(alice.ratchet_pending());
    assert!(alice.wallet().pending_receipt().is_none());
}

/// A publisher on another consensus is refused before anything is signed
/// for it, so the state is left free to change and to be published
/// elsewhere.
#[tokio::test]
async fn a_publisher_on_another_consensus_is_refused() {
    let nodes = Nodes::start().await;
    let (alice, _) = nodes.wallet().await;
    // The old prepared-payment and withdrawal networks must not receive
    // this wallet's signed publication, despite their still-valid HTTP shape.
    for version in [7, 8, CONSENSUS_VERSION + 1] {
        let theirs = Consensus {
            version,
            ..CONSENSUS
        };
        let (url, hits) = stub_publisher(theirs, axum::http::StatusCode::OK, "").await;
        let storage = MemoryStorage::new();
        storage.save(&alice.wallet().to_keyfile()).await.unwrap();
        let mut alice = WalletService::open(
            Network {
                publisher: url,
                ..nodes.network.clone()
            },
            ReqwestTransport::shared(),
            Box::new(storage),
        )
        .await
        .unwrap();
        alice.mint(Value(10)).await.unwrap();
        let to = signed_request(&alice, None, None);
        alice.create_outgoing_coin(&to, Value(1)).await.unwrap();
        assert!(matches!(
            alice.publish().await,
            Err(Error::OtherConsensus(mismatch))
                if *mismatch == ConsensusMismatch { ours: CONSENSUS, theirs }
        ));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!alice.ratchet_pending());
        assert!(alice.wallet().pending_sigil().is_none());
        alice.create_outgoing_coin(&to, Value(1)).await.unwrap();
    }

    // Nor is anything signed for a publisher that cannot be asked.
    let storage = MemoryStorage::new();
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let mut alice = WalletService::open(
        Network {
            publisher: "http://127.0.0.1:1".into(),
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&alice, None, None);
    alice.create_outgoing_coin(&to, Value(1)).await.unwrap();
    assert!(matches!(alice.publish().await, Err(Error::Publisher(_))));
    assert!(!alice.ratchet_pending());
}

/// A wallet configured for another consensus than the nodes' is refused
/// before it creates an account or signs anything: the vRPC serves its
/// proofs under the nodes' consensus, and the validator signs under it.
#[tokio::test]
async fn a_validator_on_another_consensus_is_refused() {
    let nodes = Nodes::start().await;
    let (alice, _) = nodes.wallet().await;
    let ours = Consensus::new(B - 1, B);
    assert!(matches!(
        WalletService::create(
            Network {
                consensus: ours,
                ..nodes.network.clone()
            },
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await,
        Err(Error::OtherConsensus(mismatch))
            if *mismatch == ConsensusMismatch { ours, theirs: CONSENSUS }
    ));
    let storage = MemoryStorage::new();
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let mut alice = WalletService::open(
        Network {
            consensus: ours,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&alice, None, None);
    alice.create_outgoing_coin(&to, Value(1)).await.unwrap();
    assert!(matches!(
        alice.publish().await,
        Err(Error::OtherConsensus(mismatch))
            if *mismatch == ConsensusMismatch { ours, theirs: CONSENSUS }
    ));
    assert!(!alice.ratchet_pending());
    assert_eq!(nodes.publisher.lock().await.pending(), 0);
}

/// `pay` resends a sigil the publisher answers `429 backlogged` until its
/// timeout, then reports the backlog with the sigil still pending.
#[tokio::test]
async fn pay_resends_a_backlogged_sigil_until_its_timeout() {
    let nodes = Nodes::start().await;
    let (alice, _) = nodes.wallet().await;
    let (url, hits) = stub_publisher(
        CONSENSUS,
        axum::http::StatusCode::TOO_MANY_REQUESTS,
        "backlogged: the queue is too long for this anchor to stay admissible; resend later",
    )
    .await;
    let storage = MemoryStorage::new();
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let mut alice = WalletService::open(
        Network {
            publisher: url,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&alice, None, None);
    let paid = alice
        .pay(
            vec![recipient(
                &to,
                Some(1),
                Some(Destination::File(std::env::temp_dir().join("unused.proof"))),
            )],
            Duration::from_secs(20),
            |_| async {},
        )
        .await;
    // The payment is signed and in the wallet: its failure names it.
    assert!(matches!(
        &paid,
        Err(Error::PaymentAfterSpend { ids, cause })
            if ids == &[0] && matches!(**cause, Error::PublisherBacklogged)
    ));
    // Made, as the wallet says: never to be paid again.
    assert_eq!(
        paid.as_ref().err().map(Error::payment_outcome),
        Some(PaymentOutcome::Made)
    );
    assert!(hits.load(std::sync::atomic::Ordering::SeqCst) > 1, "resent");
    assert!(alice.ratchet_pending());
}

/// Exhausted ephemeral signed-history capacity cannot recover by retrying.
/// `pay` returns the permanent publisher error after one submission, keeping
/// the exact signed transaction durable for recovery with publisher storage.
#[tokio::test]
async fn pay_does_not_retry_a_publisher_that_requires_persistent_storage() {
    use glass_wallet::storage::FileStorage;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let (url, hits) = stub_publisher(
        CONSENSUS,
        axum::http::StatusCode::INSUFFICIENT_STORAGE,
        "persistence-required: ephemeral validator signed-history capacity is exhausted; configure durable publisher storage without discarding signed state",
    )
    .await;
    let network = Network {
        publisher: url,
        ..nodes.network.clone()
    };
    let dir = std::env::temp_dir().join(format!(
        "glass-publisher-persistence-required-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("wallet");
    let storage = FileStorage::open(path.clone()).unwrap();
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    drop(alice);
    let mut alice = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    let to = signed_request(&alice, None, None);
    let waits = AtomicUsize::new(0);
    let paid = alice
        .pay(
            vec![recipient(&to, Some(1), Some(Destination::FileDownload))],
            Duration::from_secs(60),
            |_| {
                waits.fetch_add(1, Ordering::SeqCst);
                async {}
            },
        )
        .await;
    assert!(matches!(
        &paid,
        Err(Error::PaymentAfterSpend { ids, cause })
            if ids == &[0] && matches!(&**cause, Error::Publisher(e) if e.is_persistence_required())
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(waits.load(Ordering::SeqCst), 0);
    assert_eq!(alice.history()[0].status, Status::Pending);
    assert!(alice.wallet().pending_receipt().is_none());
    let pending = alice.wallet().pending_transaction().unwrap().to_bytes();
    let anchor = alice.wallet().anchor();
    drop(alice);

    let reopened = WalletService::open(
        network,
        ReqwestTransport::shared(),
        Box::new(FileStorage::open(path).unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(reopened.history()[0].status, Status::Pending);
    assert_eq!(reopened.wallet().anchor(), anchor);
    assert_eq!(
        reopened.wallet().pending_transaction().unwrap().to_bytes(),
        pending
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}

/// CLI publication can sign a mint-only account without any outgoing coin.
/// Its saved keyfile remains a pending publication on reopen; browser retry
/// policy must identify that pending sigil directly, not through sent rows.
#[tokio::test]
async fn imported_pending_keyfile_without_sent_history_keeps_its_publication_identity() {
    use glass_wallet::storage::FileStorage;
    use std::sync::atomic::Ordering;

    let nodes = Nodes::start().await;
    let (mut wallet, _) = nodes.wallet().await;
    wallet.mint(Value(10)).await.unwrap();
    assert!(wallet.history().is_empty());
    let expected = wallet.wallet().next_nullifier();
    let (url, hits) = stub_publisher(
        CONSENSUS,
        axum::http::StatusCode::INSUFFICIENT_STORAGE,
        "persistence-required: configure durable publisher storage",
    )
    .await;
    let network = Network {
        publisher: url,
        ..nodes.network.clone()
    };
    let dir = std::env::temp_dir().join(format!(
        "glass-imported-pending-no-history-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("wallet");
    let storage = FileStorage::open(path.clone()).unwrap();
    storage.save(&wallet.wallet().to_keyfile()).await.unwrap();
    drop(wallet);
    let mut wallet = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    assert_eq!(wallet.pending_nullifier(), None);
    assert!(
        matches!(wallet.publish().await, Err(Error::Publisher(e)) if e.is_persistence_required())
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(wallet.pending_nullifier(), Some(expected));
    assert!(wallet.history().is_empty());
    let signed = wallet.wallet().pending_transaction().unwrap().to_bytes();
    drop(wallet);

    let mut imported = WalletService::open(
        network,
        ReqwestTransport::shared(),
        Box::new(FileStorage::open(path).unwrap()),
    )
    .await
    .unwrap();
    assert!(imported.ratchet_pending());
    assert!(imported.history().is_empty());
    assert_eq!(imported.pending_nullifier(), Some(expected));
    assert!(
        matches!(imported.publish().await, Err(Error::Publisher(e)) if e.is_persistence_required())
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(imported.pending_nullifier(), Some(expected));
    assert!(
        imported.wallet().pending_transaction().unwrap().to_bytes() == signed,
        "retry changed the saved pending publication"
    );
    assert!(imported.history().is_empty());
    drop(imported);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A vRPC's invalid consistency proof says nothing about a valid courier
/// payment. Both sender-anchor and receiver-history failures must leave that
/// entry available when the proof service recovers, without reopening a wallet.
#[tokio::test]
async fn a_bad_node_consistency_proof_does_not_consume_a_courier_payment() {
    use glass_core::vrpc::RootConsistencyResponse;
    use glass_wallet::transport::{BoxFuture, Response, Transport, TransportError};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct OnceBad {
        inner: ReqwestTransport,
        path: String,
        bad: AtomicBool,
    }
    impl Transport for OnceBad {
        fn request<'a>(
            &'a self,
            method: &'static str,
            url: &'a str,
            authorization: Option<String>,
            body: Vec<u8>,
            cap: usize,
        ) -> BoxFuture<'a, Result<Response, TransportError>> {
            self.inner.request(method, url, authorization, body, cap)
        }
        fn get<'a>(
            &'a self,
            url: &'a str,
            cap: usize,
        ) -> BoxFuture<'a, Result<Response, TransportError>> {
            Box::pin(async move {
                let mut response = self.inner.get(url, cap).await?;
                if url.contains(&self.path) && self.bad.swap(false, Ordering::SeqCst) {
                    let mut proof: RootConsistencyResponse =
                        wire::decode_exact(&response.body).unwrap();
                    proof.proof = glass_core::testing::unchained();
                    response.body = wire::encode(&proof);
                }
                Ok(response)
            })
        }
        fn post<'a>(
            &'a self,
            url: &'a str,
            ty: &'static str,
            body: Vec<u8>,
            cap: usize,
        ) -> BoxFuture<'a, Result<Response, TransportError>> {
            self.inner.post(url, ty, body, cap)
        }
        fn put<'a>(
            &'a self,
            url: &'a str,
            ty: &'static str,
            body: Vec<u8>,
            cap: usize,
        ) -> BoxFuture<'a, Result<Response, TransportError>> {
            self.inner.put(url, ty, body, cap)
        }
    }

    let mut nodes = Nodes::start().await;
    let (courier, store, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(courier.clone()),
        // The vRPC is the only proof service, so its bad proof is the
        // answer: an archive's good one would be used in its place.
        archive: None,
        ..nodes.network.clone()
    };
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    bob.set_courier(Some(courier.clone())).unwrap();
    let request = bob.new_request(None, None).await.unwrap();
    alice.mint(Value(10)).await.unwrap();
    let paid = alice
        .pay(
            vec![recipient(&request, Some(5), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let sender_anchor = alice.wallet().anchor();
    alice
        .deliver(paid.ids[0], Destination::Courier(courier))
        .await
        .unwrap();
    // A receiver deletes what it credits, so keep the posted envelope to
    // post it again for each failure.
    let posted = store.list(&request.mailbox(), 0).unwrap();
    let envelope = store
        .fetch(&request.mailbox(), &posted[0].id, 0)
        .unwrap()
        .unwrap();
    // Advance the tip beyond the delivered proof's anchor. Receiving now
    // needs both sender->tip and receiver->tip consistency proofs.
    alice
        .create_outgoing_coin(&request, Value(1))
        .await
        .unwrap();
    alice.publish().await.unwrap();
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();

    for sender_failure in [false, true] {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        store.post(&request.mailbox(), &envelope, now).unwrap();
        let storage = MemoryStorage::new();
        storage.save(&bob.wallet().to_keyfile()).await.unwrap();
        let from = if sender_failure {
            sender_anchor
        } else {
            bob.wallet().ledger_state()
        };
        let transport = Arc::new(OnceBad {
            inner: ReqwestTransport::new(),
            path: format!("/consistency-roots/{}/", hex::encode(from.digest())),
            bad: AtomicBool::new(true),
        });
        let mut receiver =
            WalletService::open(network.clone(), transport.clone(), Box::new(storage))
                .await
                .unwrap();
        let first = receiver.receive(Origin::Courier).await;
        // The courier holds the payment twice, pending and as its proof, and
        // either may be the envelope kept above. Completing the pending one
        // carries the publication root's attestation into crediting and
        // never asks for a proof from the sender's anchor: with nothing bad
        // served, there is nothing to survive.
        if transport.bad.load(Ordering::SeqCst) {
            assert!(sender_failure);
            assert_eq!(first.unwrap().received.len(), 1);
            assert_eq!(receiver.balance(), Value(5));
            continue;
        }
        assert!(
            matches!(first, Err(Error::InvalidProof(_))),
            "failed node proof must stay retryable: {first:?}"
        );
        assert_eq!(receiver.balance(), Value(0));
        assert!(receiver.history().is_empty());
        let received = receiver.receive(Origin::Courier).await.unwrap();
        assert_eq!(received.received.len(), 1);
        assert_eq!(received.rejected, 0);
        assert_eq!(receiver.balance(), Value(5));
        assert!(
            receiver
                .receive(Origin::Courier)
                .await
                .unwrap()
                .received
                .is_empty()
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// A gift is an ordinary payment to a throwaway account, which its holder
/// sweeps into a wallet that is left as it was; a sweep cut short is finished
/// by the same signed state.
#[tokio::test]
async fn a_gift_is_paid_to_a_throwaway_account_and_swept_into_a_wallet() {
    let nodes = Nodes::start().await;
    let (url, courier_store, dir) = nodes.courier_url().await;
    let courier = url.clone();
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let open = async |network: &Network| {
        let (service, _) = WalletService::create(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap();
        service
    };
    let mut alice = open(&network).await;
    let mut bob = open(&network).await;
    alice.mint(Value(10)).await.unwrap();
    bob.mint(Value(1)).await.unwrap();
    let bobs_identity = bob.wallet().identity();

    let nodes = Arc::new(Mutex::new(nodes));
    let lands = |nodes: &Arc<Mutex<Nodes>>| {
        let nodes = nodes.clone();
        move |_| {
            let nodes = nodes.clone();
            async move { nodes.lock().await.flush_and_scan().await }
        }
    };
    let gift = Gift::generate(&network);
    let other = Network {
        marker: "5c06".into(),
        unbound_for_testing: false,
        ..network.clone()
    };
    let foreign = Gift::from_secret(&other, &gift.secret).unwrap();
    assert_ne!(foreign.address, gift.address);
    let before = alice.wallet().to_keyfile();
    assert!(matches!(
        alice
            .give(
                &foreign,
                courier.clone(),
                Value(4),
                Duration::ZERO,
                lands(&nodes)
            )
            .await,
        Err(Error::GiftAddressMismatch)
    ));
    assert!(before == alice.wallet().to_keyfile());
    // A courier accepts opaque posts from anyone. An older malformed entry
    // must not hide the actual gift proof that arrives behind it.
    let posted_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .saturating_sub(1);
    courier_store
        .post(
            &gift.request(&network, None).unwrap().mailbox(),
            b"not a coin proof",
            posted_at,
        )
        .unwrap();
    let paid = alice
        .give(
            &gift,
            courier.clone(),
            Value(4),
            Duration::from_secs(60),
            lands(&nodes),
        )
        .await
        .unwrap();
    assert_eq!(alice.balance(), Value(6));
    assert!(matches!(
        paid.deliveries[..],
        [(0, Ok(Delivered::Courier)), (0, Ok(Delivered::Courier))]
    ));
    // The gift is an ordinary payment of Alice's, to the gift account's address.
    assert_eq!(alice.history()[0].coin_code().recipient, gift.address.0);

    // Its status is read with no account: the coin proof waits at the courier.
    let status = async |network: &Network, gift: &Gift| {
        WalletService::gift_status(network, ReqwestTransport::shared(), gift).await
    };
    assert_eq!(
        status(&network, &gift).await.unwrap(),
        GiftStatus::Ready { amount: Value(4) }
    );
    // A configured prover reads the mailbox with its own handoff decoder.
    let prover = glass_core::testing::Shim {
        mock: glass_core::relations::Mock {
            uniqueness_window: network.consensus.uniqueness_window,
        },
        rejects: false,
        reblind: false,
        refuses_genesis: false,
    };
    assert_eq!(
        WalletService::gift_status_with_prover(&network, ReqwestTransport::shared(), &gift, prover)
            .await
            .unwrap(),
        GiftStatus::Ready { amount: Value(4) }
    );
    // Status needs no genesis: a prover that verifies but proves no fresh
    // account still reads the gift.
    let genesis_refusing = glass_core::testing::Shim {
        refuses_genesis: true,
        ..prover
    };
    assert_eq!(
        WalletService::gift_status_with_prover(
            &network,
            ReqwestTransport::shared(),
            &gift,
            genesis_refusing
        )
        .await
        .unwrap(),
        GiftStatus::Ready { amount: Value(4) }
    );
    // Nor does reopening a saved gift account; only a new one is proved.
    let saved = WalletService::open_gift_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &gift,
        prover,
    )
    .await
    .unwrap();
    let storage = MemoryStorage::new();
    storage.save(&saved.wallet().to_keyfile()).await.unwrap();
    let reopened = WalletService::open_gift_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
        &gift,
        genesis_refusing,
    )
    .await
    .unwrap();
    assert_eq!(reopened.address(), gift.address);
    assert!(
        WalletService::open_gift_with_prover(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
            &gift,
            genesis_refusing,
        )
        .await
        .is_err()
    );
    let junk_only = Gift::generate(&network);
    courier_store
        .post(
            &junk_only.request(&network, None).unwrap().mailbox(),
            b"also not a coin proof",
            posted_at,
        )
        .unwrap();
    assert_eq!(
        status(&network, &junk_only).await.unwrap(),
        GiftStatus::NotReady
    );
    let no_courier = Network {
        courier: Some("http://127.0.0.1:1".into()),
        ..network.clone()
    };
    assert!(matches!(
        status(&no_courier, &junk_only).await,
        Err(Error::Courier(_))
    ));

    // The secret alone names the account: its address and a wallet for it.
    assert_eq!(Gift::from_secret(&network, &gift.secret).unwrap(), gift);
    assert!(matches!(
        Gift::from_secret(&network, "not hex"),
        Err(Error::BadGift)
    ));
    let account = async |gift: &Gift| {
        WalletService::open_gift(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
            gift,
        )
        .await
        .unwrap()
    };
    let to = bob.new_request(None, None).await.unwrap();
    let mut gifted = account(&gift).await;
    let swept = gifted
        .sweep(&to, Duration::from_secs(60), lands(&nodes))
        .await
        .unwrap();
    assert!(swept.delivered);
    assert_eq!(gifted.balance(), Value(0));
    assert_eq!(gifted.history().len(), 2);
    assert_eq!(status(&network, &gift).await.unwrap(), GiftStatus::Claimed);

    // Bob's wallet takes the coin as any payment, and is the one it was.
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received[0].amount, Value(4));
    assert_eq!(bob.balance(), Value(5));
    assert_eq!(bob.wallet().identity(), bobs_identity);
    // Swept again, the gift pays nothing out a second time.
    assert!(
        gifted
            .sweep(&to, Duration::ZERO, |_| async {})
            .await
            .unwrap()
            .delivered
    );
    assert!(
        bob.receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .is_empty()
    );
    assert_eq!(gifted.history().len(), 2);

    // Opened again from the secret, with no keyfile kept, the gift reports
    // that it was received, and signs nothing that could never publish.
    let mut again = account(&gift).await;
    assert!(matches!(
        again.sweep(&to, Duration::ZERO, |_| async {}).await,
        Err(Error::AlreadySwept)
    ));
    assert!(again.history().is_empty());

    // Under a validator the wallet does not pin the inclusion proof shows
    // nothing: the sweep is an error to try again, not "received", and
    // neither it nor the status says the gift is gone.
    let rogue = Network {
        validator: Some(glass_core::testing::validator_key(6).service_key()),
        ..network.clone()
    };
    let mut doubted = WalletService::open_gift(
        rogue.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &gift,
    )
    .await
    .unwrap();
    assert!(matches!(
        doubted.sweep(&to, Duration::ZERO, |_| async {}).await,
        Err(Error::UntrustedRoot | Error::WrongValidator { .. } | Error::Unattested)
    ));
    assert!(doubted.history().is_empty());
    assert!(matches!(
        status(&rogue, &gift).await,
        Err(Error::UntrustedRoot | Error::WrongValidator { .. } | Error::Unattested)
    ));

    // An account nobody paid has nothing to sweep.
    let mut empty = account(&Gift::generate(&network)).await;
    assert!(matches!(
        empty.sweep(&to, Duration::ZERO, |_| async {}).await,
        Err(Error::NothingToSweep)
    ));

    // A sweep that does not wait leaves its payment published; sweeping
    // again, from the saved account, finishes that payment. The gift is
    // given from a wallet whose prover proves no fresh account: giving
    // derives the gift's address without proving its genesis.
    let gift = Gift::generate(&network);
    let storage = MemoryStorage::new();
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let mut alice = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
        genesis_refusing,
    )
    .await
    .unwrap();
    alice
        .give(
            &gift,
            courier.clone(),
            Value(2),
            Duration::from_secs(60),
            lands(&nodes),
        )
        .await
        .unwrap();
    let mut gifted = account(&gift).await;
    gifted.receive(Origin::Courier).await.unwrap();
    gifted.create_outgoing_coin(&to, Value(2)).await.unwrap();
    // Sign with the publisher offline: the frozen sigil is saved, but never
    // submitted. A reopened sweep must resend it, not only poll for it.
    let storage = MemoryStorage::new();
    storage.save(&gifted.wallet().to_keyfile()).await.unwrap();
    let mut offline = WalletService::open_gift(
        Network {
            publisher: deaf_publisher().await,
            ..network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
        &gift,
    )
    .await
    .unwrap();
    assert!(matches!(offline.publish().await, Err(Error::Publisher(_))));
    let signed = *offline.wallet().pending_sigil().unwrap();
    let storage = MemoryStorage::new();
    storage.save(&offline.wallet().to_keyfile()).await.unwrap();
    drop(offline);
    let mut gifted = WalletService::open_gift(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
        &gift,
    )
    .await
    .unwrap();
    let swept = gifted
        .sweep(&to, Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert!(!swept.delivered);
    assert_eq!(gifted.wallet().pending_sigil(), Some(&signed));
    assert_eq!(nodes.lock().await.publisher.lock().await.pending(), 1);
    nodes.lock().await.flush_and_scan().await;
    let swept = gifted
        .sweep(&to, Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert!(swept.delivered);
    assert_eq!(gifted.history().len(), 2);
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received[0].amount,
        Value(2)
    );
    assert_eq!(bob.balance(), Value(7));
    std::fs::remove_dir_all(dir).unwrap();
}

/// The first of two simultaneous gift copies may publish while the other
/// already holds a signed sweep. Both sigils are admitted under the key; only
/// the winner's landing ahead of the loser's own, under a root the pinned
/// validator attests, makes the loser terminal.
#[tokio::test]
async fn a_losing_gift_copy_is_terminal_only_after_verified_publication() {
    let mut nodes = Nodes::start().await;
    let (courier, _, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(courier.clone()),
        ..nodes.network.clone()
    };
    let (mut giver, _) = nodes.wallet().await;
    let (mut recipient, _) = nodes.wallet().await;
    recipient.set_courier(Some(courier.clone())).unwrap();
    let to = recipient.new_request(None, None).await.unwrap();
    giver.mint(Value(10)).await.unwrap();
    let gift = Gift::generate(&network);
    let paid = giver
        .give(
            &gift,
            courier.clone(),
            Value(4),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    giver.ratchet().await.unwrap();
    giver
        .deliver(paid.ids[0], Destination::Courier(courier))
        .await
        .unwrap();

    let open = async |network: &Network, saved: Option<&[u8]>| {
        let storage = MemoryStorage::new();
        if let Some(bytes) = saved {
            storage.save(bytes).await.unwrap();
        }
        WalletService::open_gift(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage),
            &gift,
        )
        .await
        .unwrap()
    };
    // Pulling the gift's coin deletes it from the courier, so the second copy
    // of the account is handed the coin as the giver would hand it by hand.
    // The loser signs too, but its sigil does not reach the publisher.
    let mut winner = open(&network, None).await;
    let deaf = Network {
        publisher: deaf_publisher().await,
        ..network.clone()
    };
    let mut loser = open(&deaf, None).await;
    let by_hand = giver.handoff_for(paid.ids[0]).await.unwrap().to_string();
    loser
        .receive(Origin::Handoff(by_hand.parse().unwrap()))
        .await
        .unwrap();
    assert!(
        !winner
            .sweep(&to, Duration::ZERO, |_| async {})
            .await
            .unwrap()
            .delivered
    );
    assert!(matches!(
        loser.sweep(&to, Duration::ZERO, |_| async {}).await,
        Err(Error::Publisher(_))
    ));
    assert!(loser.ratchet_pending());
    let signed = *loser.wallet().pending_sigil().unwrap();
    let saved = loser.wallet().to_keyfile();

    nodes.flush_and_scan().await;
    assert!(
        winner
            .sweep(&to, Duration::ZERO, |_| async {})
            .await
            .unwrap()
            .delivered
    );
    assert_eq!(
        WalletService::gift_status(&network, ReqwestTransport::shared(), &gift)
            .await
            .unwrap(),
        GiftStatus::Claimed
    );

    // A different validator key must not turn the same publication into a
    // terminal verdict. The frozen signature is preserved for a safe retry.
    let wrong_validator = Network {
        validator: Some(glass_core::testing::validator_key(6).service_key()),
        ..network.clone()
    };
    let mut doubted = open(&wrong_validator, Some(&saved)).await;
    assert!(matches!(
        doubted.sweep(&to, Duration::ZERO, |_| async {}).await,
        Err(Error::UntrustedRoot | Error::WrongValidator { .. } | Error::Unattested)
    ));
    assert_eq!(doubted.wallet().pending_sigil(), Some(&signed));

    // Sent again, the loser's sigil is a second one under the key, and is
    // admitted. The loser and a reloaded copy receive the gift-specific
    // terminal verdict once the pinned validator verifies the winning sigil
    // landed ahead of it.
    let mut loser = open(&network, Some(&saved)).await;
    assert!(matches!(
        loser.sweep(&to, Duration::ZERO, |_| async {}).await,
        Err(Error::AlreadySwept)
    ));
    nodes.flush_and_scan().await;
    let mut reloaded = open(&network, Some(&saved)).await;
    assert!(matches!(
        reloaded.sweep(&to, Duration::ZERO, |_| async {}).await,
        Err(Error::AlreadySwept)
    ));
    assert_eq!(
        recipient
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .len(),
        1
    );
    assert_eq!(recipient.balance(), Value(4));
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
async fn prepared_gift_sweeps_keep_unsigned_recipients_and_persist_before_publication() {
    let mut nodes = Nodes::start().await;
    let (courier, _, _dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(courier.clone()),
        ..nodes.network.clone()
    };
    let (mut giver, _) = nodes.wallet().await;
    let (mut recipient, _) = nodes.wallet().await;
    recipient.set_courier(Some(courier.clone())).unwrap();
    giver.mint(Value(10)).await.unwrap();
    let to = recipient.new_request(None, None).await.unwrap();
    let other = recipient.new_request(None, None).await.unwrap();

    for saved_unsigned in [false, true] {
        let gift = Gift::generate(&network);
        let paid = giver
            .give(
                &gift,
                courier.clone(),
                Value(4),
                Duration::ZERO,
                |_| async {},
            )
            .await
            .unwrap();
        nodes.flush_and_scan().await;
        giver.ratchet().await.unwrap();
        giver
            .deliver(paid.ids[0], Destination::Courier(courier.clone()))
            .await
            .unwrap();
        let storage = Arc::new(MemoryStorage::new());
        let open = async || {
            WalletService::open_gift(
                network.clone(),
                ReqwestTransport::shared(),
                Box::new(SharedStorage(storage.clone())),
                &gift,
            )
            .await
            .unwrap()
        };
        if saved_unsigned {
            let mut account = open().await;
            account.receive(Origin::Courier).await.unwrap();
            account.create_outgoing_coin(&to, Value(4)).await.unwrap();
            let prepared = open().await.prepare_gift_sweep().await.unwrap().unwrap();
            assert_eq!(prepared.recipient(), Some(to.opening.address()));
            assert!(matches!(
                prepared.sign(&other).await,
                Err(Error::GiftRecipientMismatch)
            ));
            assert!(!open().await.ratchet_pending());
        }

        let prepared = open().await.prepare_gift_sweep().await.unwrap().unwrap();
        assert_eq!(
            prepared.recipient(),
            saved_unsigned.then_some(to.opening.address())
        );
        prepared.sign(&to).await.unwrap();

        let mut signed = open().await;
        assert!(signed.ratchet_pending());
        assert!(signed.history().iter().any(|entry| {
            entry.direction == glass_wallet::Direction::Sent
                && entry.counterparty == to.opening.address()
        }));
        assert!(open().await.prepare_gift_sweep().await.unwrap().is_none());
        signed
            .sweep(&other, Duration::ZERO, |_| async {})
            .await
            .unwrap();
        nodes.flush_and_scan().await;
        assert!(
            signed
                .sweep(&other, Duration::ZERO, |_| async {})
                .await
                .unwrap()
                .delivered
        );
        assert_eq!(
            recipient.receive(Origin::Courier).await.unwrap().received[0].amount,
            Value(4)
        );
    }
}

/// A signed sweep whose anchor goes stale before any publisher took it is
/// not signed again by the resume: its dead signature is dropped and the
/// sweep handed back unsigned, so the destination is checked before the new
/// signature as before the first.
#[tokio::test]
async fn a_resumed_gift_sweep_never_signs_again_without_preparation() {
    let mut nodes = Nodes::start().await;
    let (courier, _, _dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(courier.clone()),
        ..nodes.network.clone()
    };
    let (mut giver, _) = nodes.wallet().await;
    let (mut recipient, _) = nodes.wallet().await;
    recipient.set_courier(Some(courier.clone())).unwrap();
    giver.mint(Value(10)).await.unwrap();
    let to = recipient.new_request(None, None).await.unwrap();
    let other = recipient.new_request(None, None).await.unwrap();
    let gift = Gift::generate(&network);
    let paid = giver
        .give(
            &gift,
            courier.clone(),
            Value(4),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    giver.ratchet().await.unwrap();
    giver
        .deliver(paid.ids[0], Destination::Courier(courier.clone()))
        .await
        .unwrap();
    let storage = Arc::new(MemoryStorage::new());
    let open = async || {
        WalletService::open_gift(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(SharedStorage(storage.clone())),
            &gift,
        )
        .await
        .unwrap()
    };

    // Nothing signed yet: the resume signs nothing, and says so.
    assert!(matches!(
        open()
            .await
            .resume_sweep(Duration::ZERO, |_| async {})
            .await,
        Err(Error::GiftSweepUnsigned)
    ));
    assert!(!open().await.ratchet_pending());

    // Signed to `to`, and never submitted. The ledger then moves on until
    // the signature's anchor is stale.
    let prepared = open().await.prepare_gift_sweep().await.unwrap().unwrap();
    prepared.sign(&to).await.unwrap();
    assert!(open().await.ratchet_pending());
    for filler in 0..=glass_core::parameters::MAX_ANCHOR_AGE {
        let root = vrpc_tip(&nodes).await;
        nodes
            .publisher
            .lock()
            .await
            .submit(glass_core::testing::sigil_anchored(
                40_000 + u128::from(filler),
                root,
            ))
            .unwrap();
        nodes.flush_and_scan().await;
    }

    // The resume proves the signature dead and drops it, and does not sign
    // another: the payment stays, unsigned, naming its destination.
    assert!(matches!(
        open()
            .await
            .resume_sweep(Duration::ZERO, |_| async {})
            .await,
        Err(Error::GiftSweepUnsigned)
    ));
    let unsigned = open().await;
    assert!(!unsigned.ratchet_pending());
    assert!(unsigned.wallet().pending_sigil().is_none());

    // Prepared again, it is signed only to the address it names.
    let prepared = open().await.prepare_gift_sweep().await.unwrap().unwrap();
    assert_eq!(prepared.recipient(), Some(to.opening.address()));
    assert!(matches!(
        prepared.sign(&other).await,
        Err(Error::GiftRecipientMismatch)
    ));
    let prepared = open().await.prepare_gift_sweep().await.unwrap().unwrap();
    prepared.sign(&to).await.unwrap();
    let mut signed = open().await;
    signed
        .resume_sweep(Duration::ZERO, |_| async {})
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    assert!(
        signed
            .resume_sweep(Duration::ZERO, |_| async {})
            .await
            .unwrap()
            .delivered
    );
    assert_eq!(
        recipient.receive(Origin::Courier).await.unwrap().received[0].amount,
        Value(4)
    );
}

/// A sweep may land while its browser is closed, then be resumed after the
/// signing anchor has expired. Its inclusion must be ratcheted before trying
/// publication again; a losing copy is terminal only on authenticated evidence.
#[tokio::test]
async fn landed_gift_sweeps_resume_before_at_and_after_anchor_expiry() {
    let mut nodes = Nodes::start().await;
    // Locating a landing at block `n` from the tip `t` takes the window at
    // `n`, so blocks `(n - B, t]`: the sweep lands at anchor age 1 and is
    // located up to age `A + 1`.
    let max_age = glass_core::parameters::MAX_ANCHOR_AGE;
    *nodes.vrpc.lock().await = Vrpc::new(VrpcConfig {
        uniqueness_window: B,
        max_anchor_age: max_age,
        retention: max_age + B,
    });
    let (courier, _, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(courier.clone()),
        ..nodes.network.clone()
    };
    let (mut giver, _) = nodes.wallet().await;
    let (mut recipient, _) = nodes.wallet().await;
    recipient.set_courier(Some(courier.clone())).unwrap();
    let to = recipient.new_request(None, None).await.unwrap();
    giver.mint(Value(10)).await.unwrap();
    let gift = Gift::generate(&network);
    let paid = giver
        .give(
            &gift,
            courier.clone(),
            Value(4),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    giver.ratchet().await.unwrap();
    giver
        .deliver(paid.ids[0], Destination::Courier(courier))
        .await
        .unwrap();

    let open = async |network: &Network, saved: Option<&[u8]>| {
        let storage = MemoryStorage::new();
        if let Some(bytes) = saved {
            storage.save(bytes).await.unwrap();
        }
        WalletService::open_gift(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage),
            &gift,
        )
        .await
        .unwrap()
    };
    // Pulling the gift's coin deletes it from the courier, so the copies of
    // the account are handed the coin as the giver would hand it by hand.
    let by_hand = giver.handoff_for(paid.ids[0]).await.unwrap().to_string();
    let mut winner = open(&network, None).await;
    // The loser's sigil does not reach the publisher before the winner's
    // lands.
    let deaf = Network {
        publisher: deaf_publisher().await,
        ..network.clone()
    };
    let mut loser = open(&deaf, None).await;
    let mut unsigned = open(&network, None).await;
    for copy in [&mut winner, &mut loser, &mut unsigned] {
        copy.receive(Origin::Handoff(by_hand.parse().unwrap()))
            .await
            .unwrap();
    }
    // A third copy persisted its outgoing coin, but closed before signing.
    // A spent first key must be terminal for this recovery stage as well.
    unsigned.create_outgoing_coin(&to, Value(4)).await.unwrap();
    assert!(!unsigned.ratchet_pending());
    let unsigned_saved = unsigned.wallet().to_keyfile();
    drop(unsigned);
    assert!(
        !winner
            .sweep(&to, Duration::ZERO, |_| async {})
            .await
            .unwrap()
            .delivered
    );
    assert!(matches!(
        loser.sweep(&to, Duration::ZERO, |_| async {}).await,
        Err(Error::Publisher(_))
    ));
    // Both browsers close before the winning sweep lands. Keep their exact
    // signed state to exercise reload rather than an already-ratcheted wallet.
    let winning_saved = winner.wallet().to_keyfile();
    let losing_saved = loser.wallet().to_keyfile();
    let signed = *winner.wallet().pending_sigil().unwrap();
    drop(winner);
    drop(loser);
    nodes.flush_and_scan().await;

    let mut age = 1u32; // The sweep's own publication is one block after its anchor.
    let mut filler = 0u32;
    let wrong_validator = Network {
        validator: Some(glass_core::testing::validator_key(6).service_key()),
        ..network.clone()
    };
    for target_age in [max_age - 1, max_age, max_age + 1] {
        while age < target_age {
            let root = vrpc_tip(&nodes).await;
            nodes
                .publisher
                .lock()
                .await
                .submit(glass_core::testing::sigil_anchored(
                    30_000 + u128::from(filler),
                    root,
                ))
                .unwrap();
            nodes.flush_and_scan().await;
            age += 1;
            filler += 1;
        }
        // A wrong validator cannot authorize recovery or discarding the
        // frozen sigil, even after its publication anchor becomes stale.
        let mut doubted = open(&wrong_validator, Some(&winning_saved)).await;
        assert!(matches!(
            doubted.sweep(&to, Duration::ZERO, |_| async {}).await,
            Err(Error::UntrustedRoot | Error::WrongValidator { .. } | Error::Unattested)
        ));
        assert_eq!(doubted.wallet().pending_sigil(), Some(&signed));
        let mut doubted_unsigned = open(&wrong_validator, Some(&unsigned_saved)).await;
        assert!(matches!(
            doubted_unsigned
                .sweep(&to, Duration::ZERO, |_| async {})
                .await,
            Err(Error::UntrustedRoot | Error::WrongValidator { .. } | Error::Unattested)
        ));
        assert!(!doubted_unsigned.ratchet_pending());
        assert_eq!(doubted_unsigned.history().len(), 2);
        assert_eq!(doubted_unsigned.balance(), Value(0));

        let mut recovered = open(&network, Some(&winning_saved)).await;
        let result = recovered.sweep(&to, Duration::ZERO, |_| async {}).await;
        assert!(
            matches!(result, Ok(swept) if swept.delivered),
            "landed sweep must resume at anchor age {target_age}: {result:?}"
        );
        assert!(!recovered.ratchet_pending());

        let mut unsigned = open(&network, Some(&unsigned_saved)).await;
        assert!(
            matches!(
                unsigned.sweep(&to, Duration::ZERO, |_| async {}).await,
                Err(Error::AlreadySwept)
            ),
            "an unsigned losing copy is terminal at anchor age {target_age}"
        );

        let mut lost = open(&network, Some(&losing_saved)).await;
        assert!(
            matches!(
                lost.sweep(&to, Duration::ZERO, |_| async {}).await,
                Err(Error::AlreadySwept)
            ),
            "a verified losing copy is terminal at anchor age {target_age}"
        );
    }
    // Once the sweep landed, recovery needs proof services and its courier,
    // not a live publisher. This must still work after the anchor expired.
    let offline_publisher = Network {
        publisher: "http://127.0.0.1:1".into(),
        ..network.clone()
    };
    let mut recovered = open(&offline_publisher, Some(&winning_saved)).await;
    assert!(
        recovered
            .sweep(&to, Duration::ZERO, |_| async {})
            .await
            .unwrap()
            .delivered
    );
    assert_eq!(
        recipient
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .len(),
        1
    );
    assert_eq!(recipient.balance(), Value(4));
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

/// A shared delivery pass refused for a full mailbox backs the transfer off:
/// the next pass neither uploads it nor reports it, and leaves it in the
/// batch, until its delivery is due again.
#[tokio::test]
async fn shared_delivery_backs_off_a_full_mailbox_until_due() {
    use glass_wallet::service::DeliveryBatch;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    nodes.network.courier = Some(url);
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    let ahead = Arc::new(AtomicU64::new(0));
    let clock = ahead.clone();
    alice.set_clock(Box::new(move || unix_now() + clock.load(Ordering::SeqCst)));
    let request = bob.new_request(None, None).await.unwrap();
    alice.mint(Value(10)).await.unwrap();
    let paid = alice
        .pay_deferred(vec![recipient(&request, Some(3), None)])
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let payment = paid.ids[0];
    let mailbox = request.mailbox();
    for n in 0..CourierLimits::default().mailbox_cap {
        courier.post(&mailbox, &[n as u8; 32], unix_now()).unwrap();
    }
    let alice = Mutex::new(alice);
    let mut batch = DeliveryBatch::new(paid.ids);
    let uploads = AtomicUsize::new(0);
    let pass = async |batch: &mut DeliveryBatch<_>| {
        WalletService::deliver_shared_observed(
            || alice.lock(),
            batch,
            || true,
            || {
                uploads.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await
    };
    let failures = pass(&mut batch).await;
    assert!(
        matches!(&failures[..], [(id, Error::Courier(e))] if *id == payment && e.is_mailbox_full())
    );
    assert_eq!(uploads.load(Ordering::SeqCst), 1);
    assert!(alice.lock().await.mailbox_full(payment));
    // Room is made, but the next pass waits out the backoff: no upload, no
    // failure, and the transfer stays in the batch.
    for entry in courier.list(&mailbox, unix_now()).unwrap() {
        courier.delete(&mailbox, &entry.id, unix_now()).unwrap();
    }
    assert!(!alice.lock().await.delivery_due(payment));
    assert!(pass(&mut batch).await.is_empty());
    assert_eq!(uploads.load(Ordering::SeqCst), 1);
    assert!(!batch.is_empty());
    // Once due, the next pass delivers it.
    ahead.store(15, Ordering::SeqCst);
    assert!(alice.lock().await.delivery_due(payment));
    assert!(pass(&mut batch).await.is_empty());
    assert_eq!(uploads.load(Ordering::SeqCst), 2);
    assert!(batch.is_empty());
    let alice = alice.into_inner();
    assert!(!alice.mailbox_full(payment));
    assert_eq!(
        alice
            .history()
            .iter()
            .find(|t| t.id == payment)
            .unwrap()
            .status,
        Status::Delivered
    );
    assert_eq!(courier.list(&mailbox, unix_now()).unwrap().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A failed transfer retains its bytes across a later ratchet, while the
/// successful transfer to the same address is removed from the batch.
#[tokio::test]
async fn shared_delivery_retries_only_failed_transfer_with_prepared_bytes() {
    use glass_wallet::service::DeliveryBatch;
    let mut nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    let uploads = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
    let observed = uploads.clone();
    nodes.network.courier = Some(
        glass_node::testing::spawn_courier_with(courier.clone(), |router| {
            router.layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let observed = observed.clone();
                    async move {
                        let (parts, body) = req.into_parts();
                        let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
                        // A post to a mailbox, not a batch listing.
                        let reject = if parts.method == axum::http::Method::POST
                            && parts.uri.path() != "/list"
                        {
                            let mut observed = observed.lock().unwrap();
                            observed.push(bytes.to_vec());
                            observed.len() == 2
                        } else {
                            false
                        };
                        if reject {
                            return axum::response::IntoResponse::into_response(
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            );
                        }
                        next.run(axum::extract::Request::from_parts(
                            parts,
                            axum::body::Body::from(bytes),
                        ))
                        .await
                    }
                },
            ))
        })
        .await,
    );
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    let request = bob.new_request(None, None).await.unwrap();
    alice.mint(Value(20)).await.unwrap();
    let paid = alice
        .pay_deferred(vec![
            recipient(&request, Some(3), None),
            recipient(&request, Some(4), None),
        ])
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    // The faucet explicitly defers uploads even when an earlier sigil landed.
    let deferred = alice
        .pay_deferred(vec![recipient(&request, Some(1), None)])
        .await
        .unwrap();
    assert!(deferred.deliveries.is_empty());
    assert!(uploads.lock().unwrap().is_empty());
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let alice = Mutex::new(alice);
    let mut batch = DeliveryBatch::new(paid.ids);
    // Expiry after waiting for the wallet must prevent the HTTP request.
    let starts = std::sync::atomic::AtomicUsize::new(0);
    let allowed = std::sync::atomic::AtomicBool::new(true);
    let locks = std::sync::atomic::AtomicUsize::new(0);
    assert!(
        WalletService::deliver_shared_observed(
            || {
                if locks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    allowed.store(false, std::sync::atomic::Ordering::SeqCst);
                }
                alice.lock()
            },
            &mut batch,
            || allowed.load(std::sync::atomic::Ordering::SeqCst),
            || {
                starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        )
        .await
        .is_empty()
    );
    assert!(uploads.lock().unwrap().is_empty());
    assert!(!batch.is_empty());
    assert_eq!(
        starts.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "expiry while acquiring the wallet must not charge an upload"
    );
    // Expiry during the first upload must prevent the next transfer's upload.
    let acquisitions = std::sync::atomic::AtomicUsize::new(0);
    assert!(
        WalletService::deliver_shared_while(
            || {
                acquisitions.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                alice.lock()
            },
            &mut batch,
            || uploads.lock().unwrap().is_empty()
        )
        .await
        .is_empty()
    );
    assert_eq!(
        acquisitions.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "a prepared transfer carries its courier client: the wallet is needed only \
         to check its backoff and record the result"
    );
    assert_eq!(uploads.lock().unwrap().len(), 1);
    assert!(!batch.is_empty());
    assert_eq!(
        WalletService::deliver_shared(|| alice.lock(), &mut batch)
            .await
            .len(),
        1
    );
    assert!(!batch.is_empty());
    let later = bob.new_request(None, None).await.unwrap();
    alice
        .lock()
        .await
        .pay_deferred(vec![recipient(&later, Some(2), None)])
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    alice.lock().await.ratchet().await.unwrap();
    assert!(
        WalletService::deliver_shared(|| alice.lock(), &mut batch)
            .await
            .is_empty()
    );
    assert!(batch.is_empty());
    let uploads = uploads.lock().unwrap();
    assert_eq!(uploads.len(), 3);
    // Each upload is sealed afresh, but the retry carries the prepared proof.
    let handoffs: Vec<_> = uploads
        .iter()
        .map(|body| posted_handoff(&bob, body).unwrap())
        .collect();
    assert_eq!(handoffs[1], handoffs[2]);
    assert_eq!(courier.list(&request.mailbox(), 0).unwrap().len(), 2);
    drop(uploads);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A job captured at ratchet can prove and deliver after the wallet advances.
/// The wallet owns the acknowledgement and a retry covers only the refusal.
#[tokio::test]
async fn confirmed_job_binds_the_wallet_finalisation_and_recipient() {
    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    nodes.network.courier = Some(url);
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    let first = bob.new_request(None, None).await.unwrap();
    let full = bob.new_request(None, None).await.unwrap();
    alice.mint(Value(10)).await.unwrap();
    let ids = alice
        .pay_deferred(vec![
            recipient(&first, Some(2), None),
            recipient(&full, Some(3), None),
        ])
        .await
        .unwrap()
        .ids;
    assert!(alice.confirmed_delivery_job(&ids).is_err());
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let prove = alice
        .confirmed_delivery_job(&[ids[0], ids[0], ids[1]])
        .unwrap();
    let later = alice
        .pay_deferred(vec![recipient(&first, Some(1), None)])
        .await
        .unwrap()
        .ids[0];
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    assert!(alice.confirmed_delivery_job(&[ids[0], later]).is_err());

    for n in 0..CourierLimits::default().mailbox_cap {
        courier
            .post(&full.mailbox(), &[n as u8; 32], unix_now())
            .unwrap();
    }
    let outcomes = tokio::task::spawn_blocking(prove)
        .await
        .unwrap()
        .unwrap()
        .post()
        .await;
    let failed: Vec<_> = outcomes.failures().collect();
    assert!(matches!(&failed[..], [(id, e)] if *id == ids[1] && e.is_mailbox_full()));
    assert!(matches!(
        bob.record_courier_outcomes(&outcomes).await,
        Err(Error::ForeignDelivery)
    ));
    alice.record_courier_outcomes(&outcomes).await.unwrap();
    assert!(alice.history()[ids[0] as usize].proof_delivered);
    assert!(!alice.history()[ids[1] as usize].proof_delivered);
    assert!(alice.mailbox_full(ids[1]));
    assert!(!alice.history()[later as usize].proof_delivered);
    assert_eq!(courier.list(&first.mailbox(), unix_now()).unwrap().len(), 1);
    for entry in courier.list(&full.mailbox(), unix_now()).unwrap() {
        courier
            .delete(&full.mailbox(), &entry.id, unix_now())
            .unwrap();
    }
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(bob.balance(), Value(2));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A group shares one keyfile revision. Only the acknowledged recipients
/// advance, and a refused recipient remains eligible after its backoff.
#[tokio::test]
async fn grouped_delivery_commits_mixed_outcomes_in_one_revision() {
    use glass_wallet::service::DeliveryBatch;
    use std::sync::atomic::{AtomicU64, Ordering};

    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    nodes.network.courier = Some(url);
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    let first = bob.new_request(None, None).await.unwrap();
    let full = bob.new_request(None, None).await.unwrap();
    let last = bob.new_request(None, None).await.unwrap();
    alice.mint(Value(10)).await.unwrap();
    let paid = alice
        .pay_deferred(vec![
            recipient(&first, Some(2), None),
            recipient(&full, Some(3), None),
            recipient(&last, Some(4), None),
        ])
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    for n in 0..CourierLimits::default().mailbox_cap {
        courier
            .post(&full.mailbox(), &[n as u8; 32], unix_now())
            .unwrap();
    }
    let ahead = Arc::new(AtomicU64::new(0));
    let clock = ahead.clone();
    alice.set_clock(Box::new(move || unix_now() + clock.load(Ordering::SeqCst)));
    let revision = alice.wallet().revision();
    let ids = paid.ids;
    let alice = Mutex::new(alice);
    let mut batch = DeliveryBatch::new(ids.iter().copied());
    let failures = WalletService::deliver_grouped_while(|| alice.lock(), &mut batch, || true).await;
    assert!(
        matches!(&failures[..], [(id, Error::Courier(e))] if *id == ids[1] && e.is_mailbox_full())
    );
    {
        let wallet = alice.lock().await;
        assert_eq!(wallet.wallet().revision(), revision + 1);
        assert!(wallet.history()[ids[0] as usize].proof_delivered);
        assert_eq!(
            wallet.history()[ids[1] as usize].status,
            Status::DeliveryFailed
        );
        assert!(wallet.history()[ids[2] as usize].proof_delivered);
    }
    for entry in courier.list(&full.mailbox(), unix_now()).unwrap() {
        courier
            .delete(&full.mailbox(), &entry.id, unix_now())
            .unwrap();
    }
    ahead.store(15, Ordering::SeqCst);
    assert!(
        WalletService::deliver_grouped_while(|| alice.lock(), &mut batch, || true)
            .await
            .is_empty()
    );
    assert!(batch.is_empty());
    for request in [&first, &full, &last] {
        assert_eq!(
            courier.list(&request.mailbox(), unix_now()).unwrap().len(),
            1
        );
    }
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        3
    );
    assert_eq!(bob.balance(), Value(9));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_failed_delivery_save_leaves_the_event_retryable() {
    use glass_wallet::storage::StorageError;
    use glass_wallet::transport::BoxFuture;
    use std::sync::atomic::{AtomicBool, Ordering};
    #[derive(Clone)]
    struct FailNextSave {
        inner: Arc<MemoryStorage>,
        fail: Arc<AtomicBool>,
        pause: Arc<AtomicBool>,
    }
    impl Storage for FailNextSave {
        fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
            self.inner.load()
        }
        fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
            Box::pin(async move {
                if self.fail.swap(false, Ordering::SeqCst) {
                    return Err(std::io::Error::other("controlled delivery save failure").into());
                }
                if self.pause.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                self.inner.save(bytes).await
            })
        }
        fn describe(&self) -> String {
            "controlled delivery storage".into()
        }
    }
    let mut nodes = Nodes::start().await;
    let (url, _, dir) = nodes.courier_url().await;
    nodes.network.courier = Some(url);
    let (mut bob, _) = nodes.wallet().await;
    let request = bob.new_request(None, None).await.unwrap();
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(5)).await.unwrap();
    let to = signed_request(&alice, None, None);
    alice
        .pay_deferred(vec![
            recipient(&to, Some(2), Some(Destination::FileDownload)),
            recipient(&request, Some(1), None),
            recipient(&request, Some(1), None),
        ])
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let store = FailNextSave {
        inner: Arc::new(MemoryStorage::new()),
        fail: Arc::new(AtomicBool::new(false)),
        pause: Arc::new(AtomicBool::new(false)),
    };
    store.save(&alice.wallet().to_keyfile()).await.unwrap();
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(store.clone()),
    )
    .await
    .unwrap();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = events.clone();
    alice.subscribe(Box::new(move |event| {
        sink.lock().unwrap().push(event.clone())
    }));
    store.fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        alice.record_delivery(0, true).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(alice.history()[0].status, Status::Confirmed);
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, Event::PaymentDelivered(_)))
    );
    store.pause.store(true, Ordering::SeqCst);
    assert!(
        tokio::time::timeout(Duration::from_millis(1), alice.record_delivery(0, true))
            .await
            .is_err()
    );
    assert_eq!(
        alice.history()[0].status,
        Status::Confirmed,
        "cancelling a save must not leave an unsaved Delivered acknowledgement"
    );
    assert!(!alice.history()[0].proof_delivered);
    store.pause.store(false, Ordering::SeqCst);
    alice.record_delivery(0, true).await.unwrap();
    assert!(alice.history()[0].proof_delivered);
    // Re-acknowledgement is a no-op even when storage would reject a save.
    store.fail.store(true, Ordering::SeqCst);
    alice.record_delivery(0, true).await.unwrap();
    alice.record_delivery(0, false).await.unwrap();
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| matches!(event, Event::PaymentDelivered(t) if t.id == 0))
            .count(),
        1
    );
    assert!(
        store.fail.load(Ordering::SeqCst),
        "no save attempted for an unchanged Delivered transfer"
    );
    // The armed failure now rejects the single save for two acknowledged
    // uploads. Both stay retryable and neither emits a delivery event.
    let alice = Mutex::new(alice);
    let mut batch = glass_wallet::service::DeliveryBatch::new([1, 2]);
    let failed = WalletService::deliver_grouped_while(|| alice.lock(), &mut batch, || true).await;
    assert!(matches!(&failed[..], [(_, Error::Storage(_))]));
    assert!(!batch.is_empty());
    {
        let wallet = alice.lock().await;
        assert!(wallet.history()[1..3].iter().all(|t| !t.proof_delivered));
    }
    let group_events = || {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| matches!(event, Event::PaymentDelivered(t) if [1, 2].contains(&t.id)))
            .count()
    };
    assert_eq!(group_events(), 0);
    assert!(
        WalletService::deliver_grouped_while(|| alice.lock(), &mut batch, || true)
            .await
            .is_empty()
    );
    assert!(batch.is_empty());
    assert_eq!(group_events(), 2);
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        2
    );
    assert_eq!(bob.balance(), Value(2));
    let reopened = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(store),
    )
    .await
    .unwrap();
    assert!(
        reopened.history()[..3]
            .iter()
            .all(|t| t.proof_delivered && t.status == Status::Delivered)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// CLI pay uses this ordinary service path: a zero wait for the new payment
/// must still hand over earlier payments when their sigil has landed.
#[tokio::test]
async fn zero_timeout_pay_still_delivers_earlier_courier_payments() {
    let mut nodes = Nodes::start().await;
    let (url, _, dir) = nodes.courier_url().await;
    nodes.network.courier = Some(url);
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = bob.new_request(None, None).await.unwrap();
    let first = alice
        .pay_deferred(vec![recipient(&to, Some(3), None)])
        .await
        .unwrap();
    nodes.flush_and_scan().await;
    let later = alice
        .pay(
            vec![recipient(&to, Some(2), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let earlier_delivery = later
        .deliveries
        .iter()
        .find(|(id, _)| *id == first.ids[0])
        .unwrap();
    assert!(matches!(earlier_delivery.1, Ok(Delivered::Courier)));
    assert_eq!(alice.history()[0].status, Status::Delivered);
    assert!(later.ratcheted.is_none());
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(bob.balance(), Value(3));
    std::fs::remove_dir_all(dir).unwrap();
}

/// Under validator sequencing the validator signs the receipt, and a payment
/// confirms as soon as the validator sequences its block: the wallet ratchets
/// on a validator-signed root before any batch reaches the DA layer. The
/// batch is posted afterwards.
#[tokio::test]
async fn pays_under_validator_sequencing_before_anything_is_posted() {
    use glass_core::ledger::{Archival, Ledger, LedgerConfig, share};
    use glass_core::parameters::Sequencing;
    use glass_core::vrpc::FullVrpc;

    let consensus = CONSENSUS.with_sequencing(Sequencing::Validator);
    let da = MemoryDa::default();
    let validator = Arc::new(glass_core::testing::validator_key(5));
    let publisher_key = PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap());
    // One node: publisher, vRPC, archive and validator over one ledger.
    let ledger = share(Ledger::<Archival>::new(LedgerConfig {
        consensus,
        publisher: Some(publisher_key.public()),
        validator: Some(validator.service_key()),
        ..LedgerConfig::unbounded_retention(B)
    }));
    let publisher = Arc::new(Mutex::new(
        Publisher::with_ledger(
            da.clone(),
            PublisherConfig {
                max_bundle_size: 4,
                uniqueness_window: B,
                max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
                max_queue: 10_000,
            },
            None,
            ledger.clone(),
        )
        .sequencing_with(validator.clone()),
    ));
    let node = Arc::new(Mutex::new(FullVrpc::with_ledger(
        VrpcConfig {
            uniqueness_window: B,
            max_anchor_age: glass_core::parameters::MAX_ANCHOR_AGE,
            retention: B,
        },
        ledger.clone(),
    )));
    let index = PublicationIndex::default();
    let validators_ledger = ValidatorLedger::Full(ledger.clone());
    let attestations = || Attestations::local(validator.clone(), validators_ledger.clone());
    let network = Network {
        publisher: spawn_router(glass_node::publisher::server::router(publisher.clone())).await,
        vrpc: Some(
            spawn_router(glass_node::vrpc::router(
                node.clone(),
                index.clone(),
                attestations(),
            ))
            .await,
        ),
        archive: Some(
            spawn_router(glass_node::archive::router(
                node.clone(),
                index.clone(),
                attestations(),
            ))
            .await,
        ),
        courier: None,
        backup: None,
        chain: Chain::Local,
        validator: Some(validator.service_key()),
        // Nothing the publisher signs is needed under validator sequencing.
        publisher_key: None,
        validator_url: Some(
            spawn_router(glass_node::validator::router(
                validator.clone(),
                validators_ledger.clone(),
            ))
            .await,
        ),
        consensus,
        marker: String::new(),
        unbound_for_testing: true,
        explorer: None,
        withdraw: None,
        names: None,
    };
    let wallet = || async {
        WalletService::create(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap()
        .0
    };
    let mut alice = wallet().await;
    let mut bob = wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = bob.new_request(None, None).await.unwrap();

    // Published: the validator's receipt preconfirms it.
    alice.create_outgoing_coin(&to, Value(3)).await.unwrap();
    alice.publish().await.unwrap();
    assert!(alice.holds_receipt());
    assert_eq!(alice.history()[0].status, Status::Published);

    // Each wait is one tick of the validator's sequencing loop.
    let sequencer = publisher.clone();
    let paid = alice
        .pay(
            vec![recipient(&to, Some(2), Some(Destination::FileDownload))],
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
    // The first payment's sigil and then this one's, each ratcheted on.
    assert_eq!(paid.ratcheted.as_ref().unwrap().confirmed.len(), 1);
    assert!(
        alice
            .history()
            .iter()
            .all(|t| matches!(t.status, Status::Confirmed | Status::Delivered))
    );
    assert_eq!(
        da.tip_height().await.unwrap(),
        None,
        "confirmed on L2 with nothing posted to the DA layer"
    );
    let Some((_, Ok(Delivered::Download(handoff)))) = paid.deliveries.into_iter().next() else {
        panic!("the payment's coin is handed back");
    };
    // Pending when handed back; the sequenced block is signed by now.
    let receipts = bob.receive(Origin::Direct(handoff)).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(bob.balance(), Value(2));

    // The blocks go to the DA layer afterwards, in one batch.
    assert_eq!(publisher.lock().await.flush().await.unwrap().len(), 1);
    assert!(da.tip_height().await.unwrap().is_some());
}

/// Faucet preparation must keep every upload outside the wallet mutex, even
/// though an ordinary zero-timeout payment can hand its coin over immediately.
#[tokio::test]
async fn deferred_pay_keeps_receipt_backed_handoffs_and_earlier_proofs_off_the_network() {
    use glass_core::claim::coin::CoinHandoff;
    use glass_wallet::service::DeliveryBatch;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    let uploads = Arc::new(AtomicUsize::new(0));
    let observed = uploads.clone();
    nodes.network.courier = Some(
        glass_node::testing::spawn_courier_with(courier, |router| {
            router.layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let observed = observed.clone();
                    async move {
                        if req.method() == axum::http::Method::POST && req.uri().path() != "/list" {
                            observed.fetch_add(1, Ordering::SeqCst);
                        }
                        next.run(req).await
                    }
                },
            ))
        })
        .await,
    );
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let request = bob.new_request(None, None).await.unwrap();
    let first = alice
        .pay_deferred(vec![recipient(&request, Some(3), None)])
        .await
        .unwrap();
    assert!(first.deliveries.is_empty());
    assert!(alice.holds_receipt());
    assert!(matches!(
        alice.handoff_for(first.ids[0]).await.unwrap(),
        CoinHandoff::Pending(_)
    ));
    assert_eq!(uploads.load(Ordering::SeqCst), 0);

    nodes.flush_and_scan().await;
    let later = alice
        .pay_deferred(vec![recipient(&request, Some(2), None)])
        .await
        .unwrap();
    assert!(later.deliveries.is_empty());
    assert!(alice.holds_receipt());
    assert_eq!(alice.history()[0].status, Status::Confirmed);
    assert_eq!(alice.history()[1].status, Status::Published);
    assert_eq!(uploads.load(Ordering::SeqCst), 0);

    // Explicit shared delivery runs after releasing the preparation lock.
    let alice = Mutex::new(alice);
    let mut batch = DeliveryBatch::new(first.ids);
    assert!(
        WalletService::deliver_shared(|| alice.lock(), &mut batch)
            .await
            .is_empty()
    );
    assert!(batch.is_empty());
    assert_eq!(uploads.load(Ordering::SeqCst), 1);
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(bob.balance(), Value(3));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A courier acknowledgement is not a locally committed delivery until the
/// status is saved. Retry must retain the signed pending state and emit once.
#[tokio::test]
async fn pending_delivery_save_failure_keeps_confirmation_and_event_retryable() {
    use glass_wallet::storage::StorageError;
    use glass_wallet::transport::BoxFuture;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Clone)]
    struct FailDeliverySave {
        inner: Arc<MemoryStorage>,
        fail: Arc<AtomicBool>,
    }
    impl Storage for FailDeliverySave {
        fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
            self.inner.load()
        }
        fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
            Box::pin(async move {
                if self.fail.swap(false, Ordering::SeqCst) {
                    return Err(std::io::Error::other("controlled delivery save failure").into());
                }
                self.inner.save(bytes).await
            })
        }
        fn describe(&self) -> String {
            "controlled pending delivery storage".into()
        }
    }

    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    nodes.network.courier = Some(url.clone());
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    alice.mint(Value(5)).await.unwrap();
    let request = bob.new_request(None, None).await.unwrap();
    let paid = alice
        .pay_deferred(vec![recipient(&request, Some(2), None)])
        .await
        .unwrap();
    let store = FailDeliverySave {
        inner: Arc::new(MemoryStorage::new()),
        fail: Arc::new(AtomicBool::new(false)),
    };
    store.save(&alice.wallet().to_keyfile()).await.unwrap();
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(store.clone()),
    )
    .await
    .unwrap();
    let sigil = *alice.wallet().pending_sigil().unwrap();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = events.clone();
    alice.subscribe(Box::new(move |event| {
        observed.lock().unwrap().push(event.clone());
    }));
    store.fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        alice
            .deliver(paid.ids[0], Destination::Courier(url.clone()))
            .await,
        Err(Error::Storage(_))
    ));
    assert_eq!(alice.history()[0].status, Status::Published);
    assert_eq!(
        alice.history()[0].confirmation,
        glass_wallet::Confirmation::Published
    );
    assert_eq!(alice.wallet().pending_sigil(), Some(&sigil));
    assert!(events.lock().unwrap().is_empty());
    assert_eq!(courier.list(&request.mailbox(), 0).unwrap().len(), 1);

    assert!(matches!(
        alice.deliver(paid.ids[0], Destination::Courier(url)).await,
        Ok(Delivered::Courier)
    ));
    assert_eq!(alice.history()[0].status, Status::Delivered);
    assert_eq!(
        alice.history()[0].confirmation,
        glass_wallet::Confirmation::Published
    );
    assert_eq!(alice.wallet().pending_sigil(), Some(&sigil));
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| matches!(event, Event::PaymentDelivered(_)))
            .count(),
        1
    );
    let reopened = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(store),
    )
    .await
    .unwrap();
    assert_eq!(reopened.history()[0].status, Status::Delivered);
    assert_eq!(
        reopened.history()[0].confirmation,
        glass_wallet::Confirmation::Published
    );
    nodes.flush_and_scan().await;
    std::fs::remove_dir_all(dir).unwrap();
}

/// A P2WPKH output script: `OP_0 <20 bytes>`.
fn p2wpkh(byte: u8) -> Vec<u8> {
    let mut script = vec![0x00, 0x14];
    script.extend_from_slice(&[byte; 20]);
    script
}

/// A withdrawal end to end: the wallet checks the bridge's policy, pays a
/// coin to a withdrawal commitment, publishes, and hands the bridge the
/// claim pending the sigil; the bridge completes the proof itself once the
/// sigil lands and records the payout once the block has depth; the wallet
/// learns the outcome from the bridge and keeps it in its keyfile.
#[tokio::test]
async fn a_withdrawal_is_claimed_and_the_bridge_records_its_payout() {
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy, verify_acknowledgement};
    use glass_node::bridge::{Bridge, BridgeConfig, ClaimState};
    use glass_wallet::WithdrawalOutcome;

    let mut nodes = Nodes::start().await;
    let bridge_key = BridgeKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap());
    let bridge = Arc::new(
        Bridge::open(
            BridgeConfig {
                lightning: LIGHTNING_URL.into(),
                key: bridge_key.clone(),
                // L1 sequencing: the publisher signs receipts.
                receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
                ),
                depth: 1,
                policy: WithdrawalPolicy::default(),
            },
            nodes.vrpc.clone(),
            nodes.index.clone(),
            None,
        )
        .await
        .unwrap(),
    );
    nodes.network.withdraw = Some(spawn_router(glass_node::bridge::router(bridge.clone())).await);

    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10_000)).await.unwrap();

    // Refused by the bridge's policy before any coin is made: a legacy
    // script, and an amount below the minimum.
    let p2pkh = [&[0x76, 0xa9, 0x14][..], &[1u8; 20], &[0x88, 0xac]].concat();
    assert!(matches!(
        alice
            .withdraw(p2pkh, Value(5_000), Duration::ZERO, |_| async {})
            .await,
        Err(Error::Policy(_))
    ));
    assert!(matches!(
        alice
            .withdraw(p2wpkh(1), Value(500), Duration::ZERO, |_| async {})
            .await,
        Err(Error::Policy(_))
    ));
    assert!(alice.history().is_empty());
    assert_eq!(alice.balance(), Value(10_000));

    // Withdrawn: published, and claimed pending the sigil since the receipt
    // is held. The wallet could go offline here.
    let withdrawn = alice
        .withdraw(p2wpkh(1), Value(5_000), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert_eq!(withdrawn.id, 0);
    assert_eq!(withdrawn.script, p2wpkh(1));
    assert!(withdrawn.ratcheted.is_none());
    let acknowledged = withdrawn.acknowledged.expect("claimed with the receipt");
    assert!(acknowledged.new);
    assert_eq!(acknowledged.key, withdrawn.key);
    assert!(verify_acknowledgement(
        &bridge_key.public(),
        &withdrawn.key,
        &acknowledged.acknowledgement
    ));
    assert_eq!(alice.balance(), Value(5_000));
    assert_eq!(alice.history()[0].status, Status::Delivered);
    assert_eq!(
        alice.history()[0].counterparty,
        alice.withdrawals()[0].opening.commitment()
    );
    assert_eq!(alice.withdrawals()[0].payment, 0);
    assert!(alice.withdrawals()[0].claimed());
    assert_eq!(alice.withdrawals()[0].outcome, None);
    assert_eq!(alice.wallet().withdrawal_key(0), Some(withdrawn.key));
    let record = bridge.record(&withdrawn.key).unwrap();
    assert_eq!(record.state, ClaimState::Acknowledged);
    assert_eq!(record.claim.coin().amount, Value(5_000));

    // Not landed: the bridge waits. Landed and scanned: at depth 1 it
    // completes the proof from its own ledger and records the payout.
    assert_eq!(bridge.settle().await.unwrap().waiting, 1);
    nodes.flush_and_scan().await;
    let settled = bridge.settle().await.unwrap();
    assert_eq!(settled.recorded, vec![withdrawn.key]);
    let payouts = bridge.payouts();
    assert_eq!(payouts.len(), 1);
    assert_eq!(payouts[0].script, hex::encode(p2wpkh(1)));
    assert_eq!(payouts[0].value, 5_000);
    assert_eq!(payouts[0].height, 0);

    // The wallet learns the outcome from the bridge and keeps it; its own
    // ratchet is independent.
    let withdrawals = alice.refresh_withdrawals().await.unwrap();
    assert!(matches!(
        withdrawals[0].outcome,
        Some(WithdrawalOutcome::Recorded { .. })
    ));
    assert_eq!(withdrawals[0].state_name(), "payout_recorded");
    let RatchetOutcome::Landed(_) = alice.ratchet().await.unwrap() else {
        panic!("the sigil landed");
    };
    assert_eq!(alice.history()[0].status, Status::Delivered);

    // A proof retry of the coin returns its stored acknowledgement and
    // outcome; it neither replaces the claim nor produces another payout.
    let duplicate = alice.claim_withdrawal(0).await.unwrap();
    assert!(!duplicate.new);
    assert!(matches!(
        duplicate.state,
        glass_wallet::bridge::ClaimState::PayoutRecorded { .. }
    ));
    assert_eq!(bridge.payouts().len(), 1);

    // The opening and outcome survive the keyfile.
    let storage = MemoryStorage::new();
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let reopened = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    assert_eq!(reopened.withdrawals(), alice.withdrawals());

    // A withdrawal belongs to the bridge its coin was made for: that
    // bridge's address and the key its status gave are kept with it. A wallet
    // pointed at another bridge later hands that bridge neither the claim,
    // nor its opening or token, and asks the first bridge after it.
    let second = alice
        .withdraw(p2wpkh(2), Value(2_000), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert!(second.acknowledged.is_some());
    assert_eq!(alice.withdrawals()[1].bridge_key, bridge_key.public());
    assert_eq!(
        Some(&alice.withdrawals()[1].bridge),
        nodes.network.withdraw.as_ref()
    );
    let other_key = BridgeKey::new(SecretKey::from_slice(&[4u8; 32]).unwrap());
    let other_bridge = Arc::new(
        Bridge::open(
            BridgeConfig {
                lightning: LIGHTNING_URL.into(),
                key: other_key.clone(),
                receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
                ),
                depth: 1,
                policy: WithdrawalPolicy::default(),
            },
            nodes.vrpc.clone(),
            nodes.index.clone(),
            None,
        )
        .await
        .unwrap(),
    );
    let storage = MemoryStorage::new();
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let mut moved = WalletService::open(
        Network {
            withdraw: Some(spawn_router(glass_node::bridge::router(other_bridge.clone())).await),
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    assert_eq!(
        moved.bridge_status().await.unwrap().bridge,
        other_key.public()
    );
    let again = moved.claim_withdrawal(second.id).await.unwrap();
    assert!(!again.new, "the first bridge already held the claim");
    assert!(
        other_bridge.record(&second.key).is_none(),
        "the other bridge was handed nothing of it"
    );
    moved.refresh_withdrawals().await.unwrap();
    assert_eq!(moved.withdrawals(), alice.withdrawals());
    // A withdrawal made at that bridge is checked against its key.
    nodes.flush_and_scan().await;
    let third = moved
        .withdraw(p2wpkh(4), Value(1_000), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert!(third.acknowledged.is_some());
    assert_eq!(moved.withdrawals()[2].bridge_key, other_key.public());
    assert_eq!(
        Some(&moved.withdrawals()[2].bridge),
        moved.network().withdraw.as_ref()
    );

    // A wallet with nowhere to withdraw configured cannot withdraw at all.
    let (dave, _) = nodes.wallet().await;
    let storage = MemoryStorage::new();
    storage.save(&dave.wallet().to_keyfile()).await.unwrap();
    let mut dave = WalletService::open(
        Network {
            withdraw: None,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    assert!(matches!(
        dave.withdraw(p2wpkh(3), Value(5_000), Duration::ZERO, |_| async {})
            .await,
        Err(Error::MissingConfig(_))
    ));
}

/// Outside the bridge's withdrawal window the wallet makes no coin: the
/// bridge would refuse its claim. Within it, from the first day to the last
/// inclusive, a withdrawal is made and claimed as ever.
#[tokio::test]
async fn a_withdrawal_outside_the_bridges_window_makes_no_coin() {
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy, WithdrawalWindow};
    use glass_core::date::{DAY_SECS, parse_date};
    use glass_node::bridge::{Bridge, BridgeConfig};
    use std::sync::atomic::{AtomicU64, Ordering};

    let day = |date| u64::from(parse_date(date).unwrap()) * DAY_SECS;
    let clock = Arc::new(AtomicU64::new(day("2026-12-25") - 1));
    let mut nodes = Nodes::start().await;
    let time = clock.clone();
    let bridge = Arc::new(
        Bridge::open(
            BridgeConfig {
                lightning: LIGHTNING_URL.into(),
                key: BridgeKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap()),
                receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
                ),
                depth: 1,
                policy: WithdrawalPolicy::default(),
            },
            nodes.vrpc.clone(),
            nodes.index.clone(),
            None,
        )
        .await
        .unwrap()
        .with_window(WithdrawalWindow::parse(Some("2026-12-25"), Some("2026-12-31")).unwrap())
        .with_clock(move || time.load(Ordering::SeqCst)),
    );
    nodes.network.withdraw = Some(spawn_router(glass_node::bridge::router(bridge.clone())).await);

    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10_000)).await.unwrap();
    let time = clock.clone();
    alice.set_clock(Box::new(move || time.load(Ordering::SeqCst)));

    let refused = alice
        .withdraw(p2wpkh(1), Value(2_000), Duration::ZERO, |_| async {})
        .await
        .unwrap_err();
    assert!(matches!(refused, Error::WithdrawalsShut(_)));
    assert_eq!(
        refused.to_string(),
        "withdrawals open on 2026-12-25 (UTC); no coin was made"
    );
    assert!(alice.history().is_empty());
    assert_eq!(alice.balance(), Value(10_000));

    // The first second of the first day, and the last of the last.
    for (script, at) in [(1, day("2026-12-25")), (2, day("2027-01-01") - 1)] {
        clock.store(at, Ordering::SeqCst);
        let withdrawn = alice
            .withdraw(p2wpkh(script), Value(2_000), Duration::ZERO, |_| async {})
            .await
            .unwrap();
        assert!(withdrawn.acknowledged.expect("claimed").new);
        nodes.flush_and_scan().await;
        alice.ratchet().await.unwrap();
    }
    assert_eq!(alice.balance(), Value(6_000));

    clock.store(day("2027-01-01"), Ordering::SeqCst);
    let refused = alice
        .withdraw(p2wpkh(3), Value(2_000), Duration::ZERO, |_| async {})
        .await
        .unwrap_err();
    assert_eq!(
        refused.to_string(),
        "withdrawals closed on 2026-12-31 (UTC); no coin was made"
    );
    assert_eq!(alice.history().len(), 2);
    assert_eq!(alice.balance(), Value(6_000));
}

/// A claim the bridge cannot judge yet, its closing point due and not
/// pinned (`503`), leaves the withdrawal unclaimed: the wallet keeps it to
/// claim again, and the claim is admitted once the point is pinned.
#[tokio::test]
async fn a_claim_put_off_by_an_unpinned_closing_point_is_made_again() {
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy, WithdrawalWindow};
    use glass_core::date::{DAY_SECS, parse_date};
    use glass_node::bridge::{Bridge, BridgeConfig, CLAIM_GRACE_SECS};

    let due = u64::from(parse_date("2027-01-01").unwrap()) * DAY_SECS + CLAIM_GRACE_SECS;
    let mut nodes = Nodes::start().await;
    // A scan feeds the bridge's ledger and has not caught up: no point yet.
    nodes.index.track_scan(false);
    let bridge = Arc::new(
        Bridge::open(
            BridgeConfig {
                lightning: LIGHTNING_URL.into(),
                key: BridgeKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap()),
                receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
                ),
                depth: 1,
                policy: WithdrawalPolicy::default(),
            },
            nodes.vrpc.clone(),
            nodes.index.clone(),
            None,
        )
        .await
        .unwrap()
        .with_window(WithdrawalWindow::parse(None, Some("2026-12-31")).unwrap())
        .with_clock(move || due + 60),
    );
    nodes.network.withdraw = Some(spawn_router(glass_node::bridge::router(bridge.clone())).await);

    // A wallet whose clock is still on the last day makes its coin; the
    // bridge, past the due time, cannot judge the claim yet.
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10_000)).await.unwrap();
    alice.set_clock(Box::new(move || due - CLAIM_GRACE_SECS - 1));
    let withdrawn = alice
        .withdraw(p2wpkh(1), Value(2_000), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert!(withdrawn.acknowledged.is_none());
    let error = withdrawn.claim_error.expect("put off");
    assert!(error.contains("503"), "{error}");
    assert!(error.contains("cannot yet tell"), "{error}");
    assert!(!alice.withdrawals()[0].claimed());
    assert_eq!(alice.withdrawals_to_claim(&[]), vec![withdrawn.id]);

    // Its sigil lands, the scan catches up and the point is pinned: the
    // claim made again is admitted.
    nodes.flush_and_scan().await;
    nodes.index.mark_caught_up(due + 30);
    assert!(bridge.closing_point().await.unwrap().is_some());
    let acknowledged = alice.claim_withdrawal(withdrawn.id).await.unwrap();
    assert!(acknowledged.new);
    assert!(alice.withdrawals()[0].claimed());
}

/// `wallet withdrawals` with withdrawals at two bridges, the first out of
/// reach: its claimed withdrawal cannot be asked after, nor is it claimed
/// again, and the second bridge's unclaimed one is still handed over there.
/// The first bridge's polling error is returned after, and its withdrawal
/// is left as it was.
#[tokio::test]
async fn an_offline_bridge_does_not_hold_up_claims_at_another() {
    use axum::response::IntoResponse;
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig, ClaimState};
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut nodes = Nodes::start().await;
    // A bridge behind a switch: `down` refuses every request with 503,
    // `refuse_claims` only the claims handed to it.
    async fn switched(router: axum::Router) -> (String, Arc<AtomicBool>, Arc<AtomicBool>) {
        let down = Arc::new(AtomicBool::new(false));
        let refuse_claims = Arc::new(AtomicBool::new(false));
        let (d, r) = (down.clone(), refuse_claims.clone());
        let url = spawn_router(router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let refused = d.load(Ordering::SeqCst)
                    || (r.load(Ordering::SeqCst) && request.method() == axum::http::Method::POST);
                async move {
                    if refused {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        next.run(request).await
                    }
                }
            },
        )))
        .await;
        (url, down, refuse_claims)
    }
    let open = |seed: u8| {
        let (vrpc, index) = (nodes.vrpc.clone(), nodes.index.clone());
        async move {
            Arc::new(
                Bridge::open(
                    BridgeConfig {
                        lightning: LIGHTNING_URL.into(),
                        key: BridgeKey::new(SecretKey::from_slice(&[seed; 32]).unwrap()),
                        receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                            PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
                        ),
                        depth: 1,
                        policy: WithdrawalPolicy::default(),
                    },
                    vrpc,
                    index,
                    None,
                )
                .await
                .unwrap(),
            )
        }
    };
    let (first_bridge, second_bridge) = (open(3).await, open(4).await);
    let (first_url, first_down, _) =
        switched(glass_node::bridge::router(first_bridge.clone())).await;
    let (second_url, _, second_refuses_claims) =
        switched(glass_node::bridge::router(second_bridge.clone())).await;

    // Withdrawn and acknowledged at the first bridge, and landed.
    nodes.network.withdraw = Some(first_url);
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10_000)).await.unwrap();
    let first = alice
        .withdraw(p2wpkh(1), Value(3_000), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert!(first.acknowledged.is_some());
    nodes.flush_and_scan().await;
    let RatchetOutcome::Landed(_) = alice.ratchet().await.unwrap() else {
        panic!("the sigil landed");
    };

    // Moved to the second bridge, a withdrawal there whose claim it did not
    // take: spent and published, unclaimed.
    let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let mut moved = WalletService::open(
        Network {
            withdraw: Some(second_url),
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    second_refuses_claims.store(true, Ordering::SeqCst);
    let second = moved
        .withdraw(p2wpkh(2), Value(2_000), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert!(second.acknowledged.is_none() && second.claim_error.is_some());
    assert!(!moved.withdrawals()[1].claimed());
    assert!(second_bridge.record(&second.key).is_none());

    // The first bridge goes down and the second takes claims again: the
    // second's withdrawal is claimed there, and the first's polling error
    // is still the result.
    first_down.store(true, Ordering::SeqCst);
    second_refuses_claims.store(false, Ordering::SeqCst);
    let before = moved.withdrawals()[0].clone();
    let error = glass_cli::wallet::claim_withdrawals(&mut moved, None, Some(second.id))
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Error>(),
        Some(Error::Bridge(_))
    ));
    assert_eq!(
        second_bridge.record(&second.key).unwrap().state,
        ClaimState::Acknowledged
    );
    assert!(moved.withdrawals()[1].claimed());
    assert_eq!(moved.withdrawals()[0], before);
    assert!(second_bridge.record(&first.key).is_none());
    assert_eq!(first_bridge.records().len(), 1);
    // The second's acknowledgement is saved.
    drop(moved);
    let reopened = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    assert!(reopened.withdrawals()[1].claimed());
    assert_eq!(reopened.balance(), Value(5_000));
}

/// A bridge at depth 1 with the default policy, its key from `seed`, and
/// the post `gate` when given (its claim log kept in `dir`), served behind
/// a switch that, while set, answers `503` to every claim handed to it
/// (`POST /claims` and `/gated-claims`) and passes all else through.
async fn bridge_refusing_claims(
    nodes: &Nodes,
    seed: u8,
    gate: Option<(glass_node::gate::Gate, &std::path::Path)>,
) -> (
    Arc<glass_node::bridge::Bridge<glass_core::ledger::Pruned>>,
    String,
    Arc<std::sync::atomic::AtomicBool>,
) {
    use axum::response::IntoResponse;
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig};
    use std::sync::atomic::{AtomicBool, Ordering};

    let config = BridgeConfig {
        lightning: LIGHTNING_URL.into(),
        key: BridgeKey::new(SecretKey::from_slice(&[seed; 32]).unwrap()),
        receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
            PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
        ),
        depth: 1,
        policy: WithdrawalPolicy::default(),
    };
    let (vrpc, index) = (nodes.vrpc.clone(), nodes.index.clone());
    let bridge = Arc::new(match gate {
        Some((gate, dir)) => Bridge::open(config, vrpc, index, Some(dir))
            .await
            .unwrap()
            .with_gate(gate)
            .unwrap(),
        None => Bridge::open(config, vrpc, index, None).await.unwrap(),
    });
    let refuse = Arc::new(AtomicBool::new(false));
    let switch = refuse.clone();
    let url = spawn_router(glass_node::bridge::router(bridge.clone()).layer(
        axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let refused = switch.load(Ordering::SeqCst)
                    && request.method() == axum::http::Method::POST
                    && matches!(request.uri().path(), "/claims" | "/gated-claims");
                async move {
                    if refused {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        next.run(request).await
                    }
                }
            },
        ),
    ))
    .await;
    (bridge, url, refuse)
}

/// `wallet withdrawals` with one withdrawal, unacknowledged, whose bridge
/// answers `503` to its claim: polling has nothing to ask after, and the
/// claim's failure is the result, not a success; once the bridge takes
/// claims again the same command claims it.
#[tokio::test]
async fn a_claim_the_bridge_does_not_take_fails_the_command() {
    use std::sync::atomic::Ordering;

    let mut nodes = Nodes::start().await;
    let (bridge, url, refuse) = bridge_refusing_claims(&nodes, 3, None).await;
    nodes.network.withdraw = Some(url);
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10_000)).await.unwrap();
    refuse.store(true, Ordering::SeqCst);
    let withdrawn = alice
        .withdraw(p2wpkh(1), Value(3_000), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert!(withdrawn.acknowledged.is_none() && withdrawn.claim_error.is_some());

    let error = glass_cli::wallet::claim_withdrawals(&mut alice, None, None)
        .await
        .unwrap_err();
    assert!(
        matches!(error.downcast_ref::<Error>(), Some(Error::Bridge(_))),
        "{error:#}"
    );
    assert!(
        format!("{error:#}").contains(&format!(
            "withdrawal {}: claim not handed over",
            withdrawn.id
        )),
        "{error:#}"
    );
    assert!(!alice.withdrawals()[0].claimed());
    assert!(bridge.records().is_empty());

    refuse.store(false, Ordering::SeqCst);
    glass_cli::wallet::claim_withdrawals(&mut alice, None, None)
        .await
        .unwrap();
    assert!(alice.withdrawals()[0].claimed());
    assert!(bridge.record(&withdrawn.key).is_some());
}

/// The recovery the browser makes (`GlassWallet.withdrawals`), as the CLI's
/// `wallet withdrawals` does: poll, then claim what
/// `withdrawals_to_claim` names. A bridge that answers for an acknowledged
/// claim as for one it never held has its claim handed over again, and the
/// acknowledgement is kept meanwhile; a claim the poll found held stands,
/// and one whose poll failed is not sent again.
#[tokio::test]
async fn a_claim_the_bridge_no_longer_holds_is_handed_over_again() {
    use axum::response::IntoResponse;
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig};
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

    // How the bridge answers a claim's status: as it is (0), as for a
    // claim it holds none of (1), or out of service (2).
    const HELD: u8 = 0;
    const UNHELD: u8 = 1;
    const DOWN: u8 = 2;
    let mut nodes = Nodes::start().await;
    let config = BridgeConfig {
        lightning: LIGHTNING_URL.into(),
        key: BridgeKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap()),
        receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
            PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
        ),
        depth: 1,
        policy: WithdrawalPolicy::default(),
    };
    let bridge = Arc::new(
        Bridge::open(config, nodes.vrpc.clone(), nodes.index.clone(), None)
            .await
            .unwrap(),
    );
    let mode = Arc::new(AtomicU8::new(HELD));
    let claims = Arc::new(AtomicUsize::new(0));
    let (status, sent) = (mode.clone(), claims.clone());
    let url = spawn_router(glass_node::bridge::router(bridge.clone()).layer(
        axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let asked = request.method() == axum::http::Method::GET
                    && request.uri().path().starts_with("/claims/");
                if request.method() == axum::http::Method::POST
                    && matches!(request.uri().path(), "/claims" | "/gated-claims")
                {
                    sent.fetch_add(1, Ordering::SeqCst);
                }
                let mode = status.load(Ordering::SeqCst);
                async move {
                    match mode {
                        UNHELD if asked => axum::http::StatusCode::NOT_FOUND.into_response(),
                        DOWN if asked => {
                            axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                        }
                        _ => next.run(request).await,
                    }
                }
            },
        ),
    ))
    .await;
    nodes.network.withdraw = Some(url);
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10_000)).await.unwrap();
    let withdrawn = alice
        .withdraw(p2wpkh(1), Value(3_000), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert!(withdrawn.acknowledged.is_some());
    assert_eq!(claims.load(Ordering::SeqCst), 1);

    // Held: the claim stands, and is named held.
    let (unheld, polled) = alice.poll_withdrawals().await.unwrap();
    polled.unwrap();
    assert!(unheld.is_empty());
    assert!(alice.withdrawals_to_claim(&unheld).is_empty());
    let (unheld, held, polled) = alice.poll_withdrawals_held().await.unwrap();
    polled.unwrap();
    assert!(unheld.is_empty());
    assert_eq!(held, vec![withdrawn.id]);

    // The bridge's answer fails: nothing is learnt, and nothing sent again.
    mode.store(DOWN, Ordering::SeqCst);
    let (unheld, polled) = alice.poll_withdrawals().await.unwrap();
    assert!(polled.is_err());
    assert!(unheld.is_empty());
    assert!(alice.withdrawals_to_claim(&unheld).is_empty());
    let (unheld, held, polled) = alice.poll_withdrawals_held().await.unwrap();
    assert!(polled.is_err());
    assert!(unheld.is_empty() && held.is_empty());

    // Lost: the acknowledgement is kept, and the claim handed over again.
    mode.store(UNHELD, Ordering::SeqCst);
    let (unheld, held, polled) = alice.poll_withdrawals_held().await.unwrap();
    polled.unwrap();
    assert!(held.is_empty());
    assert_eq!(unheld, vec![withdrawn.id]);
    assert_eq!(alice.withdrawals()[0].state_name(), "acknowledged");
    let open = alice.withdrawals_to_claim(&unheld);
    assert_eq!(open, vec![withdrawn.id]);
    for payment in open {
        alice.claim_withdrawal(payment).await.unwrap();
    }
    assert_eq!(claims.load(Ordering::SeqCst), 2);

    // Held again: nothing more to send.
    mode.store(HELD, Ordering::SeqCst);
    let (unheld, polled) = alice.poll_withdrawals().await.unwrap();
    polled.unwrap();
    assert!(unheld.is_empty());
    assert!(alice.withdrawals_to_claim(&unheld).is_empty());
    assert!(bridge.record(&withdrawn.key).is_some());
    assert!(alice.withdrawals()[0].claimed());
}

/// X's oEmbed endpoint, standing in, at the returned URL (`{url}/oembed`):
/// posts by number, each by Alice with the text it was given by the
/// returned function.
async fn x_stand_in() -> (String, impl Fn(&str, String)) {
    use axum::extract::{Query, State};
    use axum::response::IntoResponse;
    use std::collections::HashMap;

    type Posts = Arc<std::sync::Mutex<HashMap<String, (String, String)>>>;
    async fn oembed(
        State(posts): State<Posts>,
        Query(query): Query<HashMap<String, String>>,
    ) -> axum::response::Response {
        let id = query["url"].rsplit('/').next().unwrap().to_owned();
        match posts.lock().unwrap().get(&id) {
            Some((author, text)) => axum::Json(serde_json::json!({
                "author_url": format!("https://x.com/{author}"),
                "html": format!(
                    "<blockquote class=\"twitter-tweet\"><p lang=\"en\">{text}</p>&mdash; {author}</blockquote>"
                ),
            }))
            .into_response(),
            None => axum::http::StatusCode::NOT_FOUND.into_response(),
        }
    }
    let posts = Posts::default();
    let x = spawn_router(
        axum::Router::new()
            .route("/oembed", axum::routing::get(oembed))
            .with_state(posts.clone()),
    )
    .await;
    let post = move |id: &str, text: String| {
        posts
            .lock()
            .unwrap()
            .insert(id.into(), ("Alice".into(), text));
    };
    (x, post)
}

/// Replacement tokens and the withdrawals they are for, at two gated
/// bridges. Tokens asked for with a withdrawal named come from the gate of
/// the bridge it was made at, not the one `withdraw` names now. A `--token`
/// with no withdrawal named is refused before any claim and saved with
/// none, both while the only unacknowledged withdrawal is at a bridge
/// `withdraw` no longer names and while unacknowledged ones are at both
/// bridges; with one named it goes to that one alone, the other claimed
/// with its own token.
#[tokio::test]
async fn a_replacement_token_is_bound_to_its_withdrawals_bridge() {
    use glass_node::gate::{Gate, GateConfig};
    use std::sync::atomic::Ordering;

    let (x, post) = x_stand_in().await;

    let mut nodes = Nodes::start().await;
    let root = std::env::temp_dir().join(format!("glass-token-bridges-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let gated = |name: &str| {
        let dir = root.join(name);
        let gate = Gate::open(
            GateConfig {
                issuer: format!("https://{name}.example"),
                epoch: format!("{name}-epoch"),
                tokens: 2,
                require: Vec::new(),
                oembed: format!("{x}/oembed"),
            },
            &dir,
        )
        .unwrap();
        (gate, dir)
    };
    let (gate_a, dir_a) = gated("a");
    let (gate_b, dir_b) = gated("b");
    let (bridge_a, url_a, refuse_a) =
        bridge_refusing_claims(&nodes, 3, Some((gate_a, &dir_a))).await;
    let (bridge_b, url_b, refuse_b) =
        bridge_refusing_claims(&nodes, 4, Some((gate_b, &dir_b))).await;

    // A withdrawal at the first bridge, with one of its tokens, whose claim
    // it did not take; landed.
    nodes.network.withdraw = Some(url_a.clone());
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10_000)).await.unwrap();
    let gate = alice.withdrawal_gate().await.unwrap().expect("gated");
    post("1", alice.withdrawal_post_code(&gate));
    let post_a = "https://x.com/alice/status/1";
    let tokens_a = glass_cli::wallet::withdrawal_tokens(&alice, post_a, None)
        .await
        .unwrap();
    assert_eq!(tokens_a.len(), 2);
    refuse_a.store(true, Ordering::SeqCst);
    let first = alice
        .withdraw_with(
            p2wpkh(1),
            Value(3_000),
            Some(tokens_a[0].clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(first.acknowledged.is_none());
    nodes.flush_and_scan().await;
    let RatchetOutcome::Landed(_) = alice.ratchet().await.unwrap() else {
        panic!("the sigil landed");
    };

    // Moved to the second bridge.
    let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let mut moved = WalletService::open(
        Network {
            withdraw: Some(url_b.clone()),
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    // Named, the first withdrawal's tokens come from its own bridge's gate:
    // the post carrying that gate's code earns the same tokens there. Not
    // named, the post is claimed at the second bridge, whose code it lacks.
    assert_eq!(
        glass_cli::wallet::withdrawal_tokens(&moved, post_a, Some(first.id))
            .await
            .unwrap(),
        tokens_a
    );
    assert!(
        glass_cli::wallet::withdrawal_tokens(&moved, post_a, None)
            .await
            .is_err()
    );
    let gate = moved.withdrawal_gate().await.unwrap().expect("gated");
    post("2", moved.withdrawal_post_code(&gate));
    let tokens_b =
        glass_cli::wallet::withdrawal_tokens(&moved, "https://x.com/alice/status/2", None)
            .await
            .unwrap();
    assert!(tokens_b.iter().all(|token| !tokens_a.contains(token)));

    // The only unacknowledged withdrawal is at the first bridge, and the
    // wallet names the second: a token with no withdrawal named, as one
    // got there with none named is, is refused before any claim, naming
    // the withdrawal, its bridge and both commands, and saved with none.
    // The first bridge takes claims, so one sent would be recorded.
    refuse_a.store(false, Ordering::SeqCst);
    let before = moved.withdrawals().to_vec();
    let error = glass_cli::wallet::claim_withdrawals(&mut moved, Some(tokens_b[1].clone()), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(&format!("withdrawal {}", first.id)),
        "{error}"
    );
    assert!(error.contains(&url_a) && error.contains(&url_b), "{error}");
    assert!(
        error.contains(&format!(
            "wallet withdrawal-tokens <post address> --payment {}",
            first.id
        )) && error.contains(&format!(
            "wallet withdrawals --token <hex> --payment {}",
            first.id
        )),
        "{error}"
    );
    assert_eq!(moved.withdrawals(), &before[..]);
    assert!(!moved.wallet().used_withdrawal_token(&tokens_b[1]));
    assert!(bridge_a.records().is_empty() && bridge_b.records().is_empty());
    refuse_a.store(true, Ordering::SeqCst);

    // A withdrawal at the second bridge, unclaimed there too.
    refuse_b.store(true, Ordering::SeqCst);
    let second = moved
        .withdraw_with(
            p2wpkh(2),
            Value(2_000),
            Some(tokens_b[0].clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(second.acknowledged.is_none());
    assert!(moved.withdrawals().iter().all(|w| !w.claimed()));

    // Both bridges take claims, but a token with no withdrawal named is
    // refused before any is made, naming both, and saved with neither.
    refuse_a.store(false, Ordering::SeqCst);
    refuse_b.store(false, Ordering::SeqCst);
    let before = moved.withdrawals().to_vec();
    let error = glass_cli::wallet::claim_withdrawals(&mut moved, Some(tokens_a[1].clone()), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(&format!("withdrawal {} at {url_a}", first.id)),
        "{error}"
    );
    assert!(
        error.contains(&format!("withdrawal {} at {url_b}", second.id)),
        "{error}"
    );
    assert!(error.contains("--payment"), "{error}");
    assert_eq!(moved.withdrawals(), &before[..]);
    assert!(!moved.wallet().used_withdrawal_token(&tokens_a[1]));
    assert!(bridge_a.records().is_empty() && bridge_b.records().is_empty());

    // Named: the token goes to the first withdrawal alone, which its bridge
    // takes; the second is claimed with the token it was made with.
    glass_cli::wallet::claim_withdrawals(&mut moved, Some(tokens_a[1].clone()), Some(first.id))
        .await
        .unwrap();
    assert!(moved.withdrawals().iter().all(|w| w.claimed()));
    assert!(moved.wallet().used_withdrawal_token(&tokens_a[1]));
    assert_eq!(moved.withdrawals()[0].token_ids.len(), 2);
    assert_eq!(moved.withdrawals()[1].token_ids.len(), 1);
    assert!(bridge_a.record(&first.key).is_some());
    assert!(bridge_a.record(&second.key).is_none());
    assert!(bridge_b.record(&second.key).is_some());
    let _ = std::fs::remove_dir_all(&root);
}

/// A wallet that no longer names a bridge still recovers a withdrawal it
/// made at a gated one: with the withdrawal named, the replacement token
/// comes from that bridge's gate and the claim goes there, under the saved
/// address and key, and is acknowledged. Tokens for a new withdrawal, and a
/// token with no withdrawal named, are refused for the want of a bridge.
#[tokio::test]
async fn a_withdrawal_is_recovered_with_no_bridge_named() {
    use glass_node::gate::{Gate, GateConfig};
    use std::sync::atomic::Ordering;

    let (x, post) = x_stand_in().await;
    let mut nodes = Nodes::start().await;
    let dir = std::env::temp_dir().join(format!("glass-token-unset-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let gate = Gate::open(
        GateConfig {
            issuer: "https://a.example".into(),
            epoch: "a-epoch".into(),
            tokens: 2,
            require: Vec::new(),
            oembed: format!("{x}/oembed"),
        },
        &dir,
    )
    .unwrap();
    let (bridge, url, refuse) = bridge_refusing_claims(&nodes, 3, Some((gate, &dir))).await;

    // A withdrawal made with one of the bridge's tokens, whose claim it did
    // not take; landed.
    nodes.network.withdraw = Some(url.clone());
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10_000)).await.unwrap();
    let gate = alice.withdrawal_gate().await.unwrap().expect("gated");
    post("1", alice.withdrawal_post_code(&gate));
    let post_1 = "https://x.com/alice/status/1";
    let tokens = glass_cli::wallet::withdrawal_tokens(&alice, post_1, None)
        .await
        .unwrap();
    refuse.store(true, Ordering::SeqCst);
    let withdrawn = alice
        .withdraw_with(
            p2wpkh(1),
            Value(3_000),
            Some(tokens[0].clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(withdrawn.acknowledged.is_none());
    nodes.flush_and_scan().await;
    let RatchetOutcome::Landed(_) = alice.ratchet().await.unwrap() else {
        panic!("the sigil landed");
    };

    // Reopened with no bridge named.
    let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let mut unset = WalletService::open(
        Network {
            withdraw: None,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    refuse.store(false, Ordering::SeqCst);
    assert!(
        glass_cli::wallet::withdrawal_tokens(&unset, post_1, None)
            .await
            .is_err()
    );
    let error = glass_cli::wallet::claim_withdrawals(&mut unset, Some(tokens[1].clone()), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(&format!("withdrawal {} ", withdrawn.id)) && error.contains("none is set"),
        "{error}"
    );
    assert!(!unset.wallet().used_withdrawal_token(&tokens[1]));
    assert!(bridge.records().is_empty());

    // Named: the tokens come from the saved bridge, and the claim with the
    // replacement reaches it and is acknowledged.
    assert_eq!(
        glass_cli::wallet::withdrawal_tokens(&unset, post_1, Some(withdrawn.id))
            .await
            .unwrap(),
        tokens
    );
    glass_cli::wallet::claim_withdrawals(&mut unset, Some(tokens[1].clone()), Some(withdrawn.id))
        .await
        .unwrap();
    assert!(unset.withdrawals()[0].claimed());
    assert!(unset.wallet().used_withdrawal_token(&tokens[1]));
    assert!(bridge.record(&withdrawn.key).is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `403` from a firewall in front of a gated bridge is not the bridge
/// refusing the token. Token checks answered so make no coin and use no
/// token, and the withdrawal is made once they reach the bridge; a claim
/// answered so leaves its withdrawal to be claimed again with the token it
/// has, asking for no other, and it is taken once claims reach the bridge.
/// The bridge holds every token unspent but the ones its claims took.
#[tokio::test]
async fn a_403_in_front_of_the_bridge_spends_no_token() {
    use axum::response::IntoResponse;
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig, SubmitError};
    use glass_node::gate::{Gate, GateConfig};
    use glass_wallet::bridge::ClientError;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (x, post) = x_stand_in().await;
    let mut nodes = Nodes::start().await;
    let dir = std::env::temp_dir().join(format!("glass-token-firewall-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let gate = Gate::open(
        GateConfig {
            issuer: "https://a.example".into(),
            epoch: "a-epoch".into(),
            tokens: 3,
            require: Vec::new(),
            oembed: format!("{x}/oembed"),
        },
        &dir,
    )
    .unwrap();
    let bridge = Arc::new(
        Bridge::open(
            BridgeConfig {
                lightning: LIGHTNING_URL.into(),
                key: BridgeKey::new(SecretKey::from_slice(&[3; 32]).unwrap()),
                receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
                ),
                depth: 1,
                policy: WithdrawalPolicy::default(),
            },
            nodes.vrpc.clone(),
            nodes.index.clone(),
            Some(&dir),
        )
        .await
        .unwrap()
        .with_gate(gate)
        .unwrap(),
    );
    // The firewall: while a switch is set, it answers the token checks or
    // the gated claims itself, with a page of its own.
    let (block_checks, block_claims) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (checks, claims) = (block_checks.clone(), block_claims.clone());
    nodes.network.withdraw = Some(
        spawn_router(
            glass_node::bridge::router(bridge.clone()).layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let blocked = match request.uri().path() {
                        "/tokens/check" => checks.load(Ordering::SeqCst),
                        "/gated-claims" => claims.load(Ordering::SeqCst),
                        _ => false,
                    };
                    async move {
                        if blocked {
                            (
                                axum::http::StatusCode::FORBIDDEN,
                                "<html><body><h1>403 Forbidden</h1>Request blocked.</body></html>",
                            )
                                .into_response()
                        } else {
                            next.run(request).await
                        }
                    }
                },
            )),
        )
        .await,
    );

    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(20_000)).await.unwrap();
    let gate = alice.withdrawal_gate().await.unwrap().expect("gated");
    post("1", alice.withdrawal_post_code(&gate));
    let tokens = alice
        .withdrawal_tokens(&gate, "https://x.com/alice/status/1")
        .await
        .unwrap();
    assert_eq!(tokens.len(), 3);
    let unspent_at_bridge = |from: usize| {
        let (bridge, tokens) = (bridge.clone(), tokens.clone());
        async move {
            for token in &tokens[from..] {
                assert_eq!(bridge.check_token(token).await, Ok(()));
            }
        }
    };

    // The token check is answered by the firewall: nothing is made, and
    // the failure is not a refusal for the token.
    block_checks.store(true, Ordering::SeqCst);
    let error = alice
        .withdraw_with(
            p2wpkh(1),
            Value(5_000),
            Some(tokens[0].clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            Error::Bridge(ClientError::Rejected { status: 403, .. })
        ),
        "{error:?}"
    );
    assert_eq!(error.payment_outcome(), PaymentOutcome::NotMade);
    assert!(alice.history().is_empty());
    assert!(
        tokens
            .iter()
            .all(|t| !alice.wallet().used_withdrawal_token(t))
    );
    unspent_at_bridge(0).await;
    // Past the firewall the same token makes the withdrawal.
    block_checks.store(false, Ordering::SeqCst);
    let first = alice
        .withdraw_with(
            p2wpkh(1),
            Value(5_000),
            Some(tokens[0].clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(first.acknowledged.expect("admitted").new);
    assert_eq!(
        bridge.check_token(&tokens[0]).await,
        Err(SubmitError::TokenSpent)
    );
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();

    // The claim is answered by the firewall: the coin is made, and its
    // withdrawal keeps its token, wanting no other.
    block_claims.store(true, Ordering::SeqCst);
    let second = alice
        .withdraw_with(
            p2wpkh(2),
            Value(5_000),
            Some(tokens[1].clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(second.acknowledged.is_none() && second.claim_error.is_some());
    assert!(!second.claim_token_refused);
    // A recovery pass, the CLI's and the service's: the claim is not taken,
    // and is not taken for a refusal of its token.
    assert!(
        glass_cli::wallet::claim_withdrawals(&mut alice, None, None)
            .await
            .is_err()
    );
    assert!(matches!(
        alice.claim_withdrawal(second.id).await,
        Err(Error::Bridge(ClientError::Rejected { status: 403, .. }))
    ));
    let withdrawal = &alice.withdrawals()[1];
    assert_eq!(withdrawal.payment, second.id);
    assert_eq!(withdrawal.token, Some(tokens[1].clone()));
    assert_eq!(withdrawal.token_ids.len(), 1);
    assert!(!alice.wallet().used_withdrawal_token(&tokens[2]));
    unspent_at_bridge(1).await;
    // Past the firewall the same claim, with its own token, is taken.
    block_claims.store(false, Ordering::SeqCst);
    assert!(alice.claim_withdrawal(second.id).await.unwrap().new);
    assert_eq!(
        bridge.check_token(&tokens[1]).await,
        Err(SubmitError::TokenSpent)
    );
    unspent_at_bridge(2).await;
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();

    // The token left makes the next withdrawal.
    let third = alice
        .withdraw_with(
            p2wpkh(3),
            Value(5_000),
            Some(tokens[2].clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(third.acknowledged.expect("admitted").new);
    assert_eq!(bridge.records().len(), 3);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A gated bridge whose address comes to report another key: a
/// replacement token for a withdrawal made under the old key, named or not,
/// is refused before any claim, unused and saved with none, and no claim
/// is handed to the bridge; once the address reports the kept key again,
/// the same token claims it.
#[tokio::test]
async fn a_replacement_token_is_refused_after_the_bridge_key_changes() {
    use axum::response::IntoResponse;
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig};
    use glass_node::gate::{Gate, GateConfig};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let (x, post) = x_stand_in().await;
    let mut nodes = Nodes::start().await;
    let dir = std::env::temp_dir().join(format!("glass-token-rotated-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let gate = Gate::open(
        GateConfig {
            issuer: "https://a.example".into(),
            epoch: "a-epoch".into(),
            tokens: 2,
            require: Vec::new(),
            oembed: format!("{x}/oembed"),
        },
        &dir,
    )
    .unwrap();
    let config = |seed: u8| BridgeConfig {
        lightning: LIGHTNING_URL.into(),
        key: BridgeKey::new(SecretKey::from_slice(&[seed; 32]).unwrap()),
        receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
            PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
        ),
        depth: 1,
        policy: WithdrawalPolicy::default(),
    };
    let bridge = Arc::new(
        Bridge::open(
            config(3),
            nodes.vrpc.clone(),
            nodes.index.clone(),
            Some(&dir),
        )
        .await
        .unwrap()
        .with_gate(gate)
        .unwrap(),
    );
    // Another bridge, under another key: its status stands in for the
    // first's while `rotated` is set.
    let rotated_bridge = Arc::new(
        Bridge::open(config(5), nodes.vrpc.clone(), nodes.index.clone(), None)
            .await
            .unwrap(),
    );
    let rotated_url = spawn_router(glass_node::bridge::router(rotated_bridge)).await;
    let (refuse, rotated, claims) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let (r, k, c) = (refuse.clone(), rotated.clone(), claims.clone());
    let url = spawn_router(glass_node::bridge::router(bridge.clone()).layer(
        axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let claim = request.method() == axum::http::Method::POST
                    && matches!(request.uri().path(), "/claims" | "/gated-claims");
                if claim {
                    c.fetch_add(1, Ordering::SeqCst);
                }
                let refused = claim && r.load(Ordering::SeqCst);
                let status = (k.load(Ordering::SeqCst) && request.uri().path() == "/status")
                    .then(|| format!("{rotated_url}/status"));
                async move {
                    if let Some(status) = status {
                        let body = reqwest::get(status).await.unwrap().text().await.unwrap();
                        (
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            body,
                        )
                            .into_response()
                    } else if refused {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        next.run(request).await
                    }
                }
            },
        ),
    ))
    .await;

    // A withdrawal made with one of the bridge's tokens, whose claim it did
    // not take; landed.
    nodes.network.withdraw = Some(url.clone());
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10_000)).await.unwrap();
    let gate = alice.withdrawal_gate().await.unwrap().expect("gated");
    post("1", alice.withdrawal_post_code(&gate));
    let tokens = glass_cli::wallet::withdrawal_tokens(&alice, "https://x.com/alice/status/1", None)
        .await
        .unwrap();
    refuse.store(true, Ordering::SeqCst);
    let withdrawn = alice
        .withdraw_with(
            p2wpkh(1),
            Value(3_000),
            Some(tokens[0].clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(withdrawn.acknowledged.is_none());
    nodes.flush_and_scan().await;
    let RatchetOutcome::Landed(_) = alice.ratchet().await.unwrap() else {
        panic!("the sigil landed");
    };

    // The address now reports another key, and would take claims.
    refuse.store(false, Ordering::SeqCst);
    rotated.store(true, Ordering::SeqCst);
    claims.store(0, Ordering::SeqCst);
    let before = alice.withdrawals().to_vec();
    for payment in [None, Some(withdrawn.id)] {
        let error =
            glass_cli::wallet::claim_withdrawals(&mut alice, Some(tokens[1].clone()), payment)
                .await
                .unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<Error>(),
                Some(Error::Bridge(glass_wallet::bridge::ClientError::KeyChanged))
            ),
            "{error:#}"
        );
        let message = error.to_string();
        assert!(
            message.contains(&url)
                && message.contains(&format!("withdrawal {}", withdrawn.id))
                && message.contains("kept unspent"),
            "{message}"
        );
        assert_eq!(alice.withdrawals(), &before[..]);
        assert!(!alice.wallet().used_withdrawal_token(&tokens[1]));
        assert_eq!(claims.load(Ordering::SeqCst), 0, "no claim was handed over");
        assert!(bridge.records().is_empty());
    }

    // The kept key again: the same token claims it.
    rotated.store(false, Ordering::SeqCst);
    glass_cli::wallet::claim_withdrawals(&mut alice, Some(tokens[1].clone()), Some(withdrawn.id))
        .await
        .unwrap();
    assert!(alice.withdrawals()[0].claimed());
    assert!(alice.wallet().used_withdrawal_token(&tokens[1]));
    assert!(bridge.record(&withdrawn.key).is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

/// `wallet withdrawals` with one withdrawal acknowledged, its payout
/// pending, at a bridge that then answers `503` to every claim but still
/// answers where a claim stands: the poll finds the claim held, so it is
/// not handed over again, and the command succeeds.
#[tokio::test]
async fn an_acknowledged_claim_is_not_sent_again() {
    use glass_node::bridge::ClaimState;
    use std::sync::atomic::Ordering;

    let mut nodes = Nodes::start().await;
    let (bridge, url, refuse) = bridge_refusing_claims(&nodes, 3, None).await;
    nodes.network.withdraw = Some(url);
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10_000)).await.unwrap();
    let withdrawn = alice
        .withdraw(p2wpkh(1), Value(3_000), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert!(withdrawn.acknowledged.is_some());

    refuse.store(true, Ordering::SeqCst);
    glass_cli::wallet::claim_withdrawals(&mut alice, None, None)
        .await
        .unwrap();
    let withdrawal = &alice.withdrawals()[0];
    assert!(withdrawal.claimed() && withdrawal.outcome.is_none());
    assert_eq!(
        bridge.record(&withdrawn.key).unwrap().state,
        ClaimState::Acknowledged
    );
}

/// Withdrawing offers Bitcoin and Lightning or neither: the wallet learns
/// the bridge's key and the Lightning payout service from one answer of the
/// bridge at `withdraw`, and an answer without either is refused for both,
/// before anything is spent or recorded.
#[tokio::test]
async fn a_bridge_status_missing_a_rail_is_refused_for_both() {
    use glass_core::claim::withdrawal::BridgeKey;
    use glass_wallet::bridge::ClientError;

    let nodes = Nodes::start().await;
    let key = hex::encode(
        BridgeKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap())
            .public()
            .to_bytes(),
    );
    let full = serde_json::json!({
        "bridge": key,
        "lightning": LIGHTNING_URL,
        "depth": 1,
        "scripts": ["p2wpkh", "p2wsh", "p2tr"],
        "min_value": 1000,
    });
    for (missing, named) in [
        ("lightning", "Lightning payout service"),
        ("bridge", "bridge key"),
    ] {
        let mut status = full.clone();
        status.as_object_mut().unwrap().remove(missing);
        let url = spawn_router(axum::Router::new().route(
            "/status",
            axum::routing::get(move || {
                let status = status.clone();
                async move { axum::Json(status) }
            }),
        ))
        .await;
        let mut alice = WalletService::create(
            Network {
                withdraw: Some(url),
                ..nodes.network.clone()
            },
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap()
        .0;
        alice.mint(Value(10_000)).await.unwrap();
        let incomplete = |error: Error| match error {
            Error::Bridge(ClientError::Incomplete(what)) => assert_eq!(what, named),
            other => panic!("{missing}: {other}"),
        };
        incomplete(
            alice
                .withdraw(p2wpkh(1), Value(5_000), Duration::ZERO, |_| async {})
                .await
                .unwrap_err(),
        );
        incomplete(
            alice
                .pay_lightning(
                    "bob@pay.test",
                    Value(1_000),
                    None,
                    None,
                    Duration::ZERO,
                    |_| async {},
                )
                .await
                .unwrap_err(),
        );
        incomplete(alice.lightning_terms().await.unwrap_err());
        incomplete(alice.bridge_status().await.unwrap_err());
        assert!(alice.history().is_empty(), "{missing}");
        assert!(alice.withdrawals().is_empty(), "{missing}");
        assert!(alice.lightning_payments().is_empty(), "{missing}");
        assert_eq!(alice.balance(), Value(10_000), "{missing}");
    }
}

/// A script the wallet has withdrawn to is refused for a second withdrawal
/// before anything is spent, across a reload too, since a payout is public
/// on L1 and two to one script are linked there. A fresh script goes
/// through, and the explicit override withdraws to the used one.
#[tokio::test]
async fn a_withdrawal_script_is_not_reused_without_the_explicit_override() {
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig};

    let mut nodes = Nodes::start().await;
    let bridge_key = BridgeKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap());
    let bridge = Arc::new(
        Bridge::open(
            BridgeConfig {
                lightning: LIGHTNING_URL.into(),
                key: bridge_key.clone(),
                receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
                ),
                depth: 1,
                policy: WithdrawalPolicy::default(),
            },
            nodes.vrpc.clone(),
            nodes.index.clone(),
            None,
        )
        .await
        .unwrap(),
    );
    nodes.network.withdraw = Some(spawn_router(glass_node::bridge::router(bridge.clone())).await);

    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10_000)).await.unwrap();
    let first = alice
        .withdraw(p2wpkh(1), Value(2_000), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert_eq!(alice.wallet().withdrawn_to(&p2wpkh(1)), Some(first.id));
    assert_eq!(alice.wallet().withdrawn_to(&p2wpkh(2)), None);

    // Refused while the first is still pending, and nothing is made.
    let refused = alice
        .withdraw(p2wpkh(1), Value(2_000), Duration::ZERO, |_| async {})
        .await;
    assert!(
        matches!(refused, Err(Error::WithdrawalScriptReused { payment }) if payment == first.id),
        "{refused:?}"
    );
    assert_eq!(alice.history().len(), 1);
    assert_eq!(alice.withdrawals().len(), 1);
    assert_eq!(alice.balance(), Value(8_000));

    // The record is the keyfile's: a reloaded wallet refuses too, with a
    // token or without, and once the first payout is recorded.
    nodes.flush_and_scan().await;
    assert_eq!(bridge.settle().await.unwrap().recorded, vec![first.key]);
    let storage = MemoryStorage::new();
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    assert_eq!(
        alice.refresh_withdrawals().await.unwrap()[0].state_name(),
        "payout_recorded"
    );
    assert!(matches!(
        alice
            .withdraw_with(
                p2wpkh(1),
                Value(2_000),
                Some(vec![7; 8]),
                Duration::ZERO,
                |_| async {}
            )
            .await,
        Err(Error::WithdrawalScriptReused { payment }) if payment == first.id
    ));
    assert_eq!(alice.history().len(), 1);
    assert_eq!(alice.balance(), Value(8_000));
    let RatchetOutcome::Landed(_) = alice.ratchet().await.unwrap() else {
        panic!("the sigil landed");
    };

    // A fresh script is withdrawn to as before.
    let fresh = alice
        .withdraw(p2wpkh(2), Value(2_000), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert_eq!(fresh.script, p2wpkh(2));
    nodes.flush_and_scan().await;
    let RatchetOutcome::Landed(_) = alice.ratchet().await.unwrap() else {
        panic!("the sigil landed");
    };

    // The override withdraws to the used script: another coin, another
    // salt and commitment, another withdrawal key.
    let again = alice
        .withdraw_reusing_script(p2wpkh(1), Value(2_000), None, Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert_eq!(again.script, p2wpkh(1));
    assert_ne!(again.key, first.key);
    assert!(again.acknowledged.is_some());
    assert_eq!(alice.withdrawals().len(), 3);
    assert_ne!(
        alice.withdrawals()[0].opening.commitment(),
        alice.withdrawals()[2].opening.commitment()
    );
    assert_eq!(alice.balance(), Value(4_000));
    // The earliest withdrawal to the script is the one named.
    assert_eq!(alice.wallet().withdrawn_to(&p2wpkh(1)), Some(first.id));
}

#[derive(Clone)]
struct SavedPendingStorage(Arc<MemoryStorage>);
impl Storage for SavedPendingStorage {
    fn load(
        &self,
    ) -> glass_wallet::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
    > {
        self.0.load()
    }
    fn save<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
    {
        self.0.save(bytes)
    }
    fn describe(&self) -> String {
        self.0.describe()
    }
}

// Corrupt proof-service responses after opening a wallet, without touching
// the sender's authenticated handoff or the receiver's saved state.
struct PendingProofFault {
    inner: ReqwestTransport,
    mode: String,
    active: std::sync::atomic::AtomicBool,
    /// The URLs fetched so far, for the modes that fault a repeat, and the
    /// URLs `no-inclusion:` put out.
    seen: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl glass_wallet::transport::Transport for PendingProofFault {
    fn request<'a>(
        &'a self,
        method: &'static str,
        url: &'a str,
        authorization: Option<String>,
        body: Vec<u8>,
        cap: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        glass_wallet::transport::Transport::request(
            &self.inner,
            method,
            url,
            authorization,
            body,
            cap,
        )
    }
    fn get<'a>(
        &'a self,
        url: &'a str,
        cap: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        Box::pin(async move {
            use glass_core::validator::AttestedResponse;
            use glass_core::vrpc::{
                CandidateExpiryResponse, NonInclusionResponse, RangeNonInclusionResponse,
                RootConsistencyResponse,
            };
            let mut response =
                glass_wallet::transport::Transport::get(&self.inner, url, cap).await?;
            if !self.active.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(response);
            }
            let consistency = url.contains("/consistency-roots/");
            let bounded = consistency && url.contains("max_leaves=");
            if self.mode == "unbounded" && consistency && !bounded {
                // Stands in for a proof too long for a response to hold.
                response.status = 500;
                response.body.clear();
                return Ok(response);
            }
            if let Some(base) = self.mode.strip_prefix("refuse:")
                && bounded
                && url.starts_with(base)
            {
                response.status = 422;
                response.body.clear();
                return Ok(response);
            }
            // One service is out for its landing lookups: the landing,
            // inclusion, list and window routes.
            if let Some(base) = self.mode.strip_prefix("no-inclusion:")
                && url.starts_with(base)
                && ["/landing/", "/inclusion/", "/list/", "/window/"]
                    .iter()
                    .any(|route| url.contains(route))
            {
                self.seen.lock().unwrap().insert(url.to_string());
                response.status = 503;
                response.body.clear();
                return Ok(response);
            }
            if let Some(bases) = self.mode.strip_prefix("down:")
                && bases.split('|').any(|base| url.starts_with(base))
            {
                response.status = 503;
                response.body.clear();
                return Ok(response);
            }
            // A request with one of these parts is answered once; the same
            // request again is out (`once:`) or never answered
            // (`stall-repeat:`).
            // These modes may be joined to another with `;`.
            let part_of_mode = |prefix: &str| {
                self.mode
                    .split(';')
                    .find_map(|mode| mode.strip_prefix(prefix))
            };
            for (prefix, stalls) in [("once:", false), ("stall-repeat:", true)] {
                if let Some(parts) = part_of_mode(prefix)
                    && parts.split('|').any(|part| url.contains(part))
                    && !self.seen.lock().unwrap().insert(url.to_string())
                {
                    if stalls {
                        std::future::pending::<()>().await;
                    }
                    response.status = 503;
                    response.body.clear();
                    return Ok(response);
                }
            }
            // One service answers range requests with bytes that decode
            // as nothing.
            if let Some(base) = part_of_mode("garble-ranges:")
                && url.starts_with(base)
                && url.contains("/non-inclusion-range/")
            {
                response.body = vec![0xff; 7];
                return Ok(response);
            }
            // One service answers a range request for one nullifier (hex)
            // with its range for the reserved one: well formed, attested,
            // and proof of nothing asked.
            if let Some((base, nullifier)) =
                part_of_mode("other-nullifier-ranges:").and_then(|mode| mode.split_once('|'))
                && url.starts_with(base)
                && url.contains("/non-inclusion-range/")
                && url.contains(nullifier)
            {
                let other = url.replace(nullifier, &hex::encode(Nullifier::RESERVED.0));
                return glass_wallet::transport::Transport::get(&self.inner, &other, cap).await;
            }
            // One service answers consistency requests with a proof that
            // connects no two different roots.
            if let Some(base) = part_of_mode("wrong-consistency:")
                && url.starts_with(base)
                && consistency
                && response.status == 200
            {
                let mut proof: RootConsistencyResponse =
                    wire::decode_exact(&response.body).unwrap();
                proof.proof = glass_core::testing::unchained();
                response.body = wire::encode(&proof);
                return Ok(response);
            }
            // Every request whose URL has one of these parts finds nothing.
            if let Some(parts) = part_of_mode("unknown-paths:")
                && parts.split('|').any(|part| url.contains(part))
            {
                response.status = 404;
                response.body.clear();
                return Ok(response);
            }
            // Every request whose URL has one of these parts is out.
            if let Some(parts) = part_of_mode("no-paths:")
                && parts.split('|').any(|part| url.contains(part))
            {
                response.status = 503;
                response.body.clear();
                return Ok(response);
            }
            if let Some(base) = part_of_mode("no-ranges:")
                && url.starts_with(base)
                && url.contains("/non-inclusion-range/")
            {
                response.status = 503;
                response.body.clear();
                return Ok(response);
            }
            if let Some(base) = part_of_mode("no-consistency:")
                && url.starts_with(base)
                && consistency
            {
                response.status = 503;
                response.body.clear();
                return Ok(response);
            }
            if let Some(base) = self.mode.strip_prefix("no-deadline:")
                && url.starts_with(base)
                && url.ends_with("/deadline")
            {
                response.status = 503;
                response.body.clear();
                return Ok(response);
            }
            // The vRPC refuses and every other service is out.
            if let Some(base) = self.mode.strip_prefix("outage:")
                && bounded
            {
                response.status = if url.starts_with(base) { 422 } else { 503 };
                response.body.clear();
                return Ok(response);
            }
            if (self.mode == "hidden" && url.contains("/landing/"))
                || (self.mode == "missing" && url.contains("/non-inclusion-range/"))
            {
                response.status = 404;
                response.body.clear();
            } else if self.mode == "ordinal" && url.contains("/non-inclusion/") {
                let mut proof: AttestedResponse<NonInclusionResponse> =
                    wire::decode_exact(&response.body).unwrap();
                proof.response.proof.block.ordinal = u64::MAX;
                response.body = wire::encode(&proof);
            } else if url.contains("/non-inclusion-range/")
                && url.ends_with("/deadline")
                && response.status == 200
            {
                let mut proof: AttestedResponse<CandidateExpiryResponse> =
                    wire::decode_exact(&response.body).unwrap();
                if self.mode == "ordinal" {
                    proof.response.window.block.ordinal = u64::MAX;
                } else if self.mode == "root" {
                    proof.response.root = StateRoot([42; 32]);
                    proof.attestation = None;
                }
                response.body = wire::encode(&proof);
            } else if url.contains("/non-inclusion-range/") && response.status == 200 {
                let mut proof: AttestedResponse<RangeNonInclusionResponse> =
                    wire::decode_exact(&response.body).unwrap();
                if self.mode == "ordinal" {
                    proof.response.range.tiles.last_mut().unwrap().block.ordinal = u64::MAX;
                } else if self.mode == "root" {
                    proof.response.root = StateRoot([42; 32]);
                    proof.attestation = None;
                }
                response.body = wire::encode(&proof);
            } else if self.mode.starts_with("/consistency-roots/") && url.contains(&self.mode) {
                let mut proof: RootConsistencyResponse =
                    wire::decode_exact(&response.body).unwrap();
                proof.proof = glass_core::testing::unchained();
                response.body = wire::encode(&proof);
            }
            Ok(response)
        })
    }
    fn post<'a>(
        &'a self,
        url: &'a str,
        ty: &'static str,
        body: Vec<u8>,
        cap: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        glass_wallet::transport::Transport::post(&self.inner, url, ty, body, cap)
    }
    fn put<'a>(
        &'a self,
        url: &'a str,
        ty: &'static str,
        body: Vec<u8>,
        cap: usize,
    ) -> glass_wallet::transport::BoxFuture<
        'a,
        Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
    > {
        glass_wallet::transport::Transport::put(&self.inner, url, ty, body, cap)
    }
}

/// At its deadline a pending coin expires only on authenticated evidence
/// that its sigil did not land, and a landed sigil is not expired when its
/// landing is hidden.
#[tokio::test]
async fn pending_expiry_requires_authenticated_historical_absence() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for landed in [false, true] {
        let mut nodes = Nodes::start().await;
        // Locating the landing at the deadline takes the window at the
        // landing block, `A - 1` blocks back: the vRPC retains `A + B`.
        let max_age = glass_core::parameters::MAX_ANCHOR_AGE;
        *nodes.vrpc.lock().await = Vrpc::new(VrpcConfig {
            uniqueness_window: B,
            max_anchor_age: max_age,
            retention: max_age + B,
        });
        let (mut alice, _) = nodes.wallet().await;
        let (mut bob, _) = nodes.wallet().await;
        alice.mint(Value(10)).await.unwrap();
        let to = signed_request(&bob, None, None);
        alice.create_outgoing_coin(&to, Value(5)).await.unwrap();
        alice.publish().await.unwrap();
        let pending: Handoff = alice
            .handoff_for(alice.history().last().unwrap().id)
            .await
            .unwrap()
            .to_string()
            .parse()
            .unwrap();
        bob.receive(Origin::Handoff(pending)).await.unwrap();
        let saved = bob.wallet().to_keyfile();
        // The tip reaches the sigil's deadline, `A` blocks after its
        // anchor, landed or not: before it there is no expiry evidence.
        let mut fillers = max_age;
        if landed {
            nodes.flush_and_scan().await;
            fillers -= 1;
        }
        for height in 1..=fillers {
            let root = vrpc_tip(&nodes).await;
            let payload = glass_core::testing::bundle(&[glass_core::testing::sigil_anchored(
                80_000 + u128::from(height),
                root,
            )]);
            nodes
                .vrpc
                .lock()
                .await
                .commit_block(height + 10, [0; 32], [payload.clone()])
                .unwrap();
            nodes
                .archive
                .lock()
                .await
                .commit_block(height + 10, [0; 32], [payload])
                .unwrap();
        }
        // A forged ordinal, an unsigned root and missing evidence must each
        // preserve the coin; so must a hidden landing, whose honest evidence
        // lists the sigil.
        let modes: &[&str] = if landed {
            &["hidden"]
        } else {
            &["ordinal", "root", "missing"]
        };
        for &mode in modes {
            let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
            storage.save(&saved).await.unwrap();
            let fault = Arc::new(PendingProofFault {
                inner: ReqwestTransport::new(),
                mode: mode.into(),
                active: AtomicBool::new(false),
                seen: Default::default(),
            });
            let mut receiver = WalletService::open(
                nodes.network.clone(),
                fault.clone(),
                Box::new(storage.clone()),
            )
            .await
            .unwrap();
            fault.active.store(true, Ordering::SeqCst);
            let result = receiver.complete_incoming().await;
            if mode == "ordinal" {
                assert!(matches!(result, Err(Error::InvalidProof(_))), "{result:?}");
            }
            if mode == "root" {
                assert!(
                    matches!(result, Ok(ref receipts) if receipts.deferred == 1 && receipts.rejected == 0),
                    "{result:?}"
                );
            }
            assert_eq!(receiver.incoming().count(), 1, "{mode}: {result:?}");
            assert_eq!(receiver.balance(), Value(0));
            fault.active.store(false, Ordering::SeqCst);
            // Reopening must retain the handoff even after the rejected proof.
            let reopened = WalletService::open(
                nodes.network.clone(),
                ReqwestTransport::shared(),
                Box::new(storage),
            )
            .await
            .unwrap();
            assert_eq!(reopened.incoming().count(), 1);
        }
        let mut receiver = WalletService::open(
            nodes.network.clone(),
            ReqwestTransport::shared(),
            Box::new({
                let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
                storage.save(&saved).await.unwrap();
                storage
            }),
        )
        .await
        .unwrap();
        let receipts = receiver.complete_incoming().await.unwrap();
        // Honest evidence expires the unlanded coin; the landed one is
        // credited.
        assert_eq!(receipts.received.len(), usize::from(landed), "{receipts:?}");
        assert_eq!(receiver.incoming().count(), 0);
        assert_eq!(receiver.balance(), Value(if landed { 5 } else { 0 }));
    }
}

#[tokio::test]
async fn a_pruned_handoff_waits_for_its_original_publication_after_the_nullifier_recurs() {
    use glass_core::claim::sigil::AccountStateCommitment;
    use glass_core::resource::id::IDSeed;
    use glass_core::testing::{bundle, sigil_anchored};

    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&bob, None, None);
    alice.create_outgoing_coin(&to, Value(5)).await.unwrap();
    alice.publish().await.unwrap();
    let candidate = *alice.wallet().pending_sigil().unwrap();
    let handoff = alice.handoff_for(alice.history()[0].id).await.unwrap();
    bob.receive(Origin::Handoff(handoff.to_string().parse().unwrap()))
        .await
        .unwrap();
    nodes.flush_and_scan().await;

    let nullifier = candidate.nullifier();
    let original = nodes.vrpc.lock().await.inclusion(nullifier).unwrap();
    assert!(original.matches_sigil(&candidate));
    // Publish a different transition under Alice's genesis key at the first
    // block where consensus allows the nullifier to recur.
    let mnemonic = alice.wallet().mnemonic().unwrap();
    let seed = IDSeed(mnemonic.to_seed("")[..32].try_into().unwrap());
    let key = seed.genesis_privkey(&StateRoot::genesis().digest());
    let recurrence_height = original.inclusion.block.height + B;
    let mut root = nodes
        .archive
        .lock()
        .await
        .ledger()
        .ledger_ref_of(&original.root)
        .unwrap();
    for height in original.inclusion.block.height + 1..=recurrence_height {
        let sigil = if height == recurrence_height {
            let sigil = key.sign_account_state(&AccountStateCommitment([7; 32]), &root, [0; 16]);
            assert_eq!(sigil.nullifier(), nullifier);
            sigil
        } else {
            sigil_anchored(81_000 + u128::from(height), root)
        };
        let payload = bundle(&[sigil]);
        assert_eq!(
            nodes
                .vrpc
                .lock()
                .await
                .ingest_block(height, [&payload])
                .accepted,
            1
        );
        let mut archive = nodes.archive.lock().await;
        assert_eq!(archive.ingest_block(height, [&payload]).accepted, 1);
        root = archive.ledger().tip();
    }
    {
        let vrpc = nodes.vrpc.lock().await;
        let recent = vrpc.inclusion(nullifier).unwrap();
        assert_eq!(
            recent.inclusion.block.ordinal,
            original.inclusion.block.ordinal + u64::from(B)
        );
        assert!(!recent.matches_sigil(&candidate));
        assert!(
            vrpc.ledger().lock().unwrap().first_retained_ordinal()
                > original.inclusion.block.ordinal
        );
    }

    let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
    storage.save(&bob.wallet().to_keyfile()).await.unwrap();
    let pruned_only = Network {
        archive: None,
        ..nodes.network.clone()
    };
    for _ in 0..2 {
        let mut receiver = WalletService::open(
            pruned_only.clone(),
            ReqwestTransport::shared(),
            Box::new(storage.clone()),
        )
        .await
        .unwrap();
        let receipts = receiver.complete_incoming().await.unwrap();
        assert_eq!(
            (receipts.pending, receipts.deferred, receipts.rejected),
            (1, 1, 0)
        );
        assert!(receipts.received.is_empty());
        assert_eq!(receiver.balance(), Value(0));
    }

    let mut receiver = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    let receipts = receiver.complete_incoming().await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (0, 0));
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(receipts.received[0].transfer.anchor, Some(original.root));
    assert_eq!(receiver.balance(), Value(5));
    assert!(
        receiver
            .complete_incoming()
            .await
            .unwrap()
            .received
            .is_empty()
    );
}

#[tokio::test]
async fn pending_node_consistency_failures_survive_retry_and_reload() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&bob, None, None);
    alice.create_outgoing_coin(&to, Value(5)).await.unwrap();
    alice.publish().await.unwrap();
    let pending: Handoff = alice
        .handoff_for(alice.history().last().unwrap().id)
        .await
        .unwrap()
        .to_string()
        .parse()
        .unwrap();
    bob.receive(Origin::Handoff(pending)).await.unwrap();
    let saved = bob.wallet().to_keyfile();
    let end = root_at(&nodes, alice.wallet().pending_sigil().unwrap().anchor).await;
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let publication = alice.wallet().anchor();
    // Completion and the receiver's own history each take a consistency
    // proof. The tip advances once more, so that neither is a proof to the
    // tip: the publication root's attestation is carried into crediting,
    // and the receiver advances onto that root.
    alice.create_outgoing_coin(&to, Value(1)).await.unwrap();
    alice.publish().await.unwrap();
    nodes.flush_and_scan().await;
    // The landing's prefix runs from the excluded anchor its prepare proof
    // states, here the sigil's anchor; `next` bounds the gap once it is
    // fetched.
    for (from, to, bound) in [
        (end, publication, ""),
        (StateRoot::genesis(), publication, ""),
    ] {
        let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
        storage.save(&saved).await.unwrap();
        let fault = Arc::new(PendingProofFault {
            inner: ReqwestTransport::new(),
            mode: format!(
                "/consistency-roots/{}/{}{bound}",
                hex::encode(from.digest()),
                hex::encode(to.digest())
            ),
            active: AtomicBool::new(false),
            seen: Default::default(),
        });
        let mut receiver = WalletService::open(
            nodes.network.clone(),
            fault.clone(),
            Box::new(storage.clone()),
        )
        .await
        .unwrap();
        fault.active.store(true, Ordering::SeqCst);
        let first = receiver.complete_incoming().await;
        assert!(
            first.is_err(),
            "bad node proof must be retryable: {first:?}"
        );
        assert_eq!(receiver.incoming().count(), 1);
        assert_eq!(receiver.balance(), Value(0));
        fault.active.store(false, Ordering::SeqCst);
        let mut reopened = WalletService::open(
            nodes.network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage),
        )
        .await
        .unwrap();
        assert_eq!(reopened.incoming().count(), 1);
        assert_eq!(
            reopened.complete_incoming().await.unwrap().received.len(),
            1
        );
        assert_eq!(reopened.balance(), Value(5));
        assert_eq!(
            receiver.complete_incoming().await.unwrap().received.len(),
            1
        );
        assert!(
            receiver
                .complete_incoming()
                .await
                .unwrap()
                .received
                .is_empty()
        );
    }
}

/// The vRPC's refusal of a bounded consistency proof does not settle a
/// candidate's publication: the archive's proof is asked for and used. Nor
/// does the vRPC being out: the archive locates the landing.
#[tokio::test]
async fn a_vrpc_refusal_leaves_the_archive_to_qualify_a_publication() {
    use std::sync::atomic::AtomicBool;
    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&bob, None, None);
    alice.create_outgoing_coin(&to, Value(5)).await.unwrap();
    alice.publish().await.unwrap();
    let pending: Handoff = alice
        .handoff_for(alice.history().last().unwrap().id)
        .await
        .unwrap()
        .to_string()
        .parse()
        .unwrap();
    bob.receive(Origin::Handoff(pending)).await.unwrap();
    nodes.flush_and_scan().await;
    // Nor does the vRPC being out for landing lookups or consistency
    // proofs, or answering with a consistency proof that does not connect
    // the roots.
    let vrpc = nodes.network.vrpc.as_deref().unwrap();
    let receiver = async |mode: String| {
        let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
        storage.save(&bob.wallet().to_keyfile()).await.unwrap();
        let fault = Arc::new(PendingProofFault {
            inner: ReqwestTransport::new(),
            mode,
            active: AtomicBool::new(true),
            seen: Default::default(),
        });
        let opened = WalletService::open(nodes.network.clone(), fault.clone(), Box::new(storage))
            .await
            .unwrap();
        (opened, fault)
    };
    for mode in [
        "refuse",
        "no-consistency",
        "wrong-consistency",
        "no-inclusion",
    ] {
        let (mut receiver, fault) = receiver(format!("{mode}:{vrpc}")).await;
        assert_eq!(
            receiver.complete_incoming().await.unwrap().received.len(),
            1,
            "{mode}"
        );
        assert_eq!(receiver.balance(), Value(5), "{mode}");
        if mode == "no-inclusion" {
            assert!(
                !fault.seen.lock().unwrap().is_empty(),
                "a landing lookup was put out"
            );
        }
    }
    // With the vRPC out, and with the validator's own endpoint out as well,
    // the archive locates the landing, and the coin is credited at once.
    // With the validator out, the root is attested by the signature the
    // archive relays with the landing.
    let validator = nodes.network.validator_url.as_deref().unwrap();
    for down in [vrpc.to_string(), format!("{vrpc}|{validator}")] {
        let (mut receiver, _) = receiver(format!("down:{down}")).await;
        let receipts = receiver.complete_incoming().await.unwrap();
        assert_eq!(receipts.received.len(), 1, "{down}");
        assert_eq!(receipts.deferred, 0, "{down}");
        assert_eq!(receiver.wallet().incoming().len(), 0, "{down}");
        assert_eq!(receiver.balance(), Value(5), "{down}");
    }
}

/// Paying needs no particular proof service. With the vRPC out for every
/// request, the archive supplies the account's range proof, the tip and the
/// consistency proofs and the landing's list and window leaf, and each is
/// verified as the vRPC's would be: the ratchet finds the sigil not landed,
/// keeping it, and then landed.
#[tokio::test]
async fn a_sender_pays_and_ratchets_through_a_vrpc_outage() {
    use std::sync::atomic::AtomicBool;
    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&bob, None, None);
    let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: format!("down:{}", nodes.network.vrpc.as_deref().unwrap()),
        active: AtomicBool::new(true),
        seen: Default::default(),
    });
    let mut alice = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
        .await
        .unwrap();
    alice.create_outgoing_coin(&to, Value(4)).await.unwrap();
    let published = alice.publish().await.unwrap();
    assert_eq!(published.checks.unwrap().via, Source::Archive);
    let sigil = *alice.wallet().pending_sigil().unwrap();
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        RatchetOutcome::NotLanded { blocks_until_stale }
            if blocks_until_stale == u64::from(glass_core::parameters::MAX_ANCHOR_AGE)
    ));
    assert_eq!(alice.wallet().pending_sigil(), Some(&sigil));
    assert_eq!(alice.history()[0].status, Status::Published);
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        RatchetOutcome::Landed(_)
    ));
    assert_eq!(alice.history()[0].status, Status::Confirmed);
    let tip = nodes.archive.lock().await.ledger().root();
    alice.update_ledger_state().await.unwrap();
    assert_eq!(alice.wallet().ledger_state(), tip);
}

/// A vRPC may lag behind the root a wallet already holds, which it took from
/// the archive. The tip it names is then not one the wallet can move onto,
/// so the archive's is used: syncing, crediting a completed coin anchored
/// before the vRPC's tip, and publishing all go on.
#[tokio::test]
async fn a_wallet_ahead_of_its_vrpc_syncs_receives_and_publishes() {
    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&bob, None, None);
    alice.create_outgoing_coin(&to, Value(5)).await.unwrap();
    alice.publish().await.unwrap();
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        RatchetOutcome::Landed(_)
    ));
    let handoff = alice
        .handoff_for(alice.history().last().unwrap().id)
        .await
        .unwrap();
    let CoinHandoff::Coin(ref proof) = handoff else {
        panic!("completed handoff");
    };
    let anchor = StateRoot::of(&proof.time().unwrap());
    // One more block reaches the archive, and the validator with it, but
    // not the vRPC.
    let lagging = vrpc_tip(&nodes).await;
    let payload =
        glass_core::testing::bundle(&[glass_core::testing::sigil_anchored(80_000, lagging)]);
    nodes
        .archive
        .lock()
        .await
        .commit_block(nodes.scanned, [0; 32], [payload.clone()])
        .unwrap();
    nodes
        .publisher
        .lock()
        .await
        .commit_block(nodes.scanned, [0; 32], [payload])
        .unwrap();
    // Bob takes the archive's root while the vRPC is out. The archive names
    // its tip outright: no range from the root Bob holds is asked for, which
    // would grow with that root's age.
    let storage = MemoryStorage::new();
    storage.save(&bob.wallet().to_keyfile()).await.unwrap();
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: format!(
            "no-paths:{}|/non-inclusion-range/{}",
            nodes.network.vrpc.as_deref().unwrap(),
            hex::encode(Nullifier::RESERVED.0)
        ),
        active: std::sync::atomic::AtomicBool::new(true),
        seen: Default::default(),
    });
    let mut ahead = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
        .await
        .unwrap();
    ahead.update_ledger_state().await.unwrap();
    let held = ahead.wallet().ledger_state();
    assert!(held != StateRoot::of(&lagging) && held != anchor);

    // The root Bob holds already extends the coin's anchor, which a
    // consistency proof shows: the coin is credited with no service naming
    // a tip and the validator not answering for the anchor. The proof that
    // shows it is the one the coin is credited by: each service answers a
    // consistency request once, and the same one again is out.
    let storage = MemoryStorage::new();
    storage.save(&ahead.wallet().to_keyfile()).await.unwrap();
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: format!(
            "no-paths:/non-inclusion/|/tip|/root/{};once:/consistency-roots/",
            hex::encode(anchor.digest())
        ),
        active: std::sync::atomic::AtomicBool::new(true),
        seen: Default::default(),
    });
    let mut cut_off = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
        .await
        .unwrap();
    let received = cut_off
        .receive(Origin::Handoff(handoff.to_string().parse().unwrap()))
        .await
        .unwrap();
    assert_eq!(received.received.len(), 1);
    assert_eq!(cut_off.wallet().ledger_state(), held);

    // The vRPC is back, and behind.
    let mut bob = open_saved_wallet(nodes.network.clone(), &ahead.wallet().to_keyfile()).await;
    assert_eq!(
        bob.update_ledger_state().await.unwrap(),
        LedgerStateAdvance::Unchanged
    );
    let received = bob
        .receive(Origin::Handoff(handoff.to_string().parse().unwrap()))
        .await
        .unwrap();
    assert_eq!(received.received.len(), 1);
    assert_eq!(bob.balance(), Value(5));
    assert_eq!(bob.wallet().ledger_state(), held);
    // Bob's lifetime range ends at a root he can sign over: the archive's.
    let back = signed_request(&alice, None, None);
    bob.create_outgoing_coin(&back, Value(1)).await.unwrap();
    let finalised = bob.publish().await.unwrap();
    assert_eq!(finalised.checks.unwrap().via, Source::Archive);
    assert_eq!(bob.wallet().ledger_state(), held);
}

/// A vRPC may be a block ahead of the validator, and no archive stands in
/// for it. Its tip is then not attested, but a completed coin's anchor,
/// which the validator has had for longer, is: the coin is credited on the
/// validator's attestation of the anchor itself.
#[tokio::test]
async fn a_completed_handoff_is_credited_under_a_vrpc_ahead_of_the_validator() {
    let mut nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&bob, None, None);
    alice.create_outgoing_coin(&to, Value(5)).await.unwrap();
    alice.publish().await.unwrap();
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await.unwrap(),
        RatchetOutcome::Landed(_)
    ));
    let handoff = alice
        .handoff_for(alice.history().last().unwrap().id)
        .await
        .unwrap();
    let CoinHandoff::Coin(ref proof) = handoff else {
        panic!("completed handoff");
    };
    let anchor = StateRoot::of(&proof.time().unwrap());
    // One more block reaches the vRPC before the validator, which attests
    // from the archive's ledger.
    let payload = glass_core::testing::bundle(&[glass_core::testing::sigil_anchored(
        81_000,
        proof.time().unwrap(),
    )]);
    nodes
        .vrpc
        .lock()
        .await
        .commit_block(nodes.scanned, [0; 32], [payload])
        .unwrap();
    let alone = Network {
        archive: None,
        ..nodes.network.clone()
    };
    let mut bob = open_saved_wallet(alone, &bob.wallet().to_keyfile()).await;
    assert!(matches!(
        bob.update_ledger_state().await,
        Err(Error::Unattested)
    ));
    let received = bob
        .receive(Origin::Handoff(handoff.to_string().parse().unwrap()))
        .await
        .unwrap();
    assert_eq!(received.received.len(), 1);
    assert_eq!(bob.balance(), Value(5));
    assert_eq!(bob.wallet().ledger_state(), anchor);
}

/// An archive is optional, and its being out says nothing about a sigil the
/// vRPC has not seen. A payment waiting on a sigil the publisher may never
/// have taken sends that same sigil again all the same and keeps the
/// receipt, then waits out the outage for its confirmation; an outage that
/// outlasts the wait is the error, with the receipt kept.
#[tokio::test]
async fn a_saved_sigil_is_sent_again_through_an_archive_outage() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&alice, None, None);
    alice.create_outgoing_coin(&to, Value(1)).await.unwrap();
    let reopen = async |network: Network, fault: Arc<PendingProofFault>, keyfile: Vec<u8>| {
        let storage = MemoryStorage::new();
        storage.save(&keyfile).await.unwrap();
        WalletService::open(network, fault, Box::new(storage))
            .await
            .unwrap()
    };
    let outage = || {
        Arc::new(PendingProofFault {
            inner: ReqwestTransport::new(),
            mode: format!("down:{}", nodes.network.archive.as_deref().unwrap()),
            active: AtomicBool::new(true),
            seen: Default::default(),
        })
    };
    let fault = outage();
    fault.active.store(false, Ordering::SeqCst);
    let mut unsent = reopen(
        Network {
            publisher: deaf_publisher().await,
            ..nodes.network.clone()
        },
        fault,
        alice.wallet().to_keyfile(),
    )
    .await;
    assert!(matches!(unsent.publish().await, Err(Error::Publisher(_))));
    let sigil = *unsent.wallet().pending_sigil().unwrap();
    assert!(unsent.wallet().pending_receipt().is_none());
    let unsent = unsent.wallet().to_keyfile();

    // The archive stays out for as long as the caller waits.
    let mut alice = reopen(nodes.network.clone(), outage(), unsent.clone()).await;
    let paid = alice
        .pay(Vec::new(), Duration::from_millis(1), |_| async {})
        .await;
    assert!(matches!(paid, Err(Error::Rpc(_))), "{:?}", paid.err());
    assert_eq!(*alice.wallet().pending_sigil().unwrap(), sigil);
    assert!(alice.wallet().pending_receipt().is_some());
    let saved = open_saved_wallet(nodes.network.clone(), &alice.wallet().to_keyfile()).await;
    assert!(saved.wallet().pending_receipt().is_some());
    drop((alice, saved));

    // The archive comes back, and the sigil lands, while the caller waits.
    let fault = outage();
    let nodes = Arc::new(Mutex::new(nodes));
    let network = nodes.lock().await.network.clone();
    let mut alice = reopen(network, fault.clone(), unsent).await;
    alice
        .pay(Vec::new(), Duration::from_secs(60), |_| {
            let (nodes, fault) = (nodes.clone(), fault.clone());
            async move {
                fault.active.store(false, Ordering::SeqCst);
                nodes.lock().await.flush_and_scan().await;
            }
        })
        .await
        .unwrap();
    assert!(!alice.ratchet_pending());
    assert_eq!(alice.history()[0].status, Status::Confirmed);
}

/// The sender's countdown to a stale anchor asks for a proof of at most `A`
/// blocks, so a tip any distance past the anchor cannot fail it, and it
/// reads a refusal as an anchor already stale.
#[tokio::test]
async fn the_stale_anchor_countdown_asks_only_for_a_bounded_proof() {
    use std::sync::atomic::AtomicBool;
    let nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&bob, None, None);
    alice.create_outgoing_coin(&to, Value(5)).await.unwrap();
    alice.publish().await.unwrap();
    // Alice's sigil stays unflushed while one unrelated block lands.
    let root = vrpc_tip(&nodes).await;
    let payload = glass_core::testing::bundle(&[glass_core::testing::sigil_anchored(60_000, root)]);
    nodes
        .vrpc
        .lock()
        .await
        .commit_block(1, [0; 32], [payload.clone()])
        .unwrap();
    nodes
        .archive
        .lock()
        .await
        .commit_block(1, [0; 32], [payload])
        .unwrap();
    let a = u64::from(glass_core::parameters::MAX_ANCHOR_AGE);
    let outage = format!("outage:{}", nodes.network.vrpc.as_deref().unwrap());
    for (mode, left) in [
        ("unbounded".to_string(), a - 1),
        ("refuse:".to_string(), 0),
        (outage, 0),
    ] {
        let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
        storage.save(&alice.wallet().to_keyfile()).await.unwrap();
        let fault = Arc::new(PendingProofFault {
            inner: ReqwestTransport::new(),
            mode,
            active: AtomicBool::new(true),
            seen: Default::default(),
        });
        let mut sender = WalletService::open(nodes.network.clone(), fault, Box::new(storage))
            .await
            .unwrap();
        let outcome = sender.ratchet().await.unwrap();
        assert!(
            matches!(outcome, RatchetOutcome::NotLanded { blocks_until_stale } if blocks_until_stale == left),
            "{outcome:?}"
        );
    }
}

#[tokio::test]
async fn a_pending_coin_expires_only_after_a_verified_absence_range() {
    let nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&bob, None, None);
    alice.create_outgoing_coin(&to, Value(5)).await.unwrap();
    alice.publish().await.unwrap();
    let pending = alice
        .handoff_for(alice.history().last().unwrap().id)
        .await
        .unwrap();
    bob.receive(Origin::Handoff(pending.to_string().parse().unwrap()))
        .await
        .unwrap();
    // Leave Alice's admitted sigil unflushed, while unrelated publications
    // age its anchor out. The expiry boundary matches sender recovery.
    let a = glass_core::parameters::MAX_ANCHOR_AGE;
    for height in 1..=a {
        let root = vrpc_tip(&nodes).await;
        let payload = glass_core::testing::bundle(&[glass_core::testing::sigil_anchored(
            70_000 + u128::from(height),
            root,
        )]);
        nodes
            .vrpc
            .lock()
            .await
            .commit_block(height, [0; 32], [payload.clone()])
            .unwrap();
        nodes
            .archive
            .lock()
            .await
            .commit_block(height, [0; 32], [payload])
            .unwrap();
        if height == a - 1 {
            assert_eq!(bob.complete_incoming().await.unwrap().pending, 1);
        }
    }
    // One service being out does not keep the other's proof from expiring
    // the coin: neither the archive's landing lookup nor the vRPC's
    // deadline proof.
    for mode in [
        format!("no-inclusion:{}", nodes.network.archive.as_deref().unwrap()),
        format!("no-inclusion:{}", nodes.network.vrpc.as_deref().unwrap()),
        // Every landing lookup is out; the deadline proof is not.
        "no-inclusion:".to_string(),
        format!("no-deadline:{}", nodes.network.vrpc.as_deref().unwrap()),
    ] {
        let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
        storage.save(&bob.wallet().to_keyfile()).await.unwrap();
        let fault = Arc::new(PendingProofFault {
            inner: ReqwestTransport::new(),
            mode: mode.clone(),
            active: std::sync::atomic::AtomicBool::new(true),
            seen: Default::default(),
        });
        let mut receiver =
            WalletService::open(nodes.network.clone(), fault.clone(), Box::new(storage))
                .await
                .unwrap();
        let result = receiver.complete_incoming().await.unwrap();
        assert_eq!((result.rejected, result.pending), (1, 0), "{mode}");
        assert!(
            mode.starts_with("no-deadline:") || !fault.seen.lock().unwrap().is_empty(),
            "{mode}: a landing lookup was put out"
        );
    }
    let result = bob.complete_incoming().await.unwrap();
    assert_eq!(result.rejected, 1);
    assert_eq!(result.pending, 0);
    assert_eq!(bob.balance(), Value(0));
}

#[tokio::test]
async fn an_expired_withdrawal_reclaims_after_failure_and_reload_without_another_debit() {
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig};
    use glass_wallet::WithdrawalOutcome;
    let mut nodes = Nodes::start().await;
    let key = BridgeKey::new(SecretKey::from_slice(&[3; 32]).unwrap());
    let bridge = Arc::new(
        Bridge::open(
            BridgeConfig {
                lightning: LIGHTNING_URL.into(),
                key: key.clone(),
                receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                    PublisherKey::new(SecretKey::from_slice(&[9; 32]).unwrap()).public(),
                ),
                depth: 1,
                policy: WithdrawalPolicy::default(),
            },
            nodes.vrpc.clone(),
            nodes.index.clone(),
            None,
        )
        .await
        .unwrap(),
    );
    // The bridge, behind a switch that makes it answer nothing useful.
    let down = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let router = glass_node::bridge::router(bridge.clone()).layer(axum::middleware::from_fn({
        let down = down.clone();
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let down = down.load(std::sync::atomic::Ordering::SeqCst);
            async move {
                if down {
                    axum::response::IntoResponse::into_response(
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    )
                } else {
                    next.run(request).await
                }
            }
        }
    }));
    nodes.network.withdraw = Some(spawn_router(router).await);
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10_000)).await.unwrap();
    let withdrawn = alice
        .withdraw(p2wpkh(23), Value(5_000), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    let old = *alice.wallet().pending_sigil().unwrap();
    // Deliberately model a publisher losing its accepted queue. Honest
    // admission alone does not promise expiry; authenticated history must
    // establish it before this wallet replaces its signed candidate.
    {
        let mut publisher = nodes.publisher.lock().await;
        *publisher = Publisher::with_ledger(
            nodes.da.clone(),
            *publisher.config(),
            PublisherKey::new(SecretKey::from_slice(&[9; 32]).unwrap()),
            publisher.validator().clone(),
        );
    }
    // At the deadline the pruned bridge still holds the whole interval.
    // One block later, the first admissible block is outside retention.
    for height in 0..glass_core::parameters::MAX_ANCHOR_AGE {
        let root = vrpc_tip(&nodes).await;
        nodes
            .publisher
            .lock()
            .await
            .submit(glass_core::testing::sigil_anchored(
                95_000 + u128::from(height),
                root,
            ))
            .unwrap();
        nodes.flush_and_scan().await;
    }
    assert_eq!(bridge.settle().await.unwrap().expired, vec![withdrawn.key]);
    assert!(matches!(
        alice.refresh_withdrawals().await.unwrap()[0].outcome,
        Some(WithdrawalOutcome::Expired)
    ));
    let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
    storage.save(&alice.wallet().to_keyfile()).await.unwrap();
    // The claim goes to the bridge the withdrawal was made for, which is
    // out for now.
    down.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut retry = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    assert!(matches!(
        retry.claim_withdrawal(withdrawn.id).await,
        Err(Error::Bridge(_))
    ));
    let replacement = *retry.wallet().pending_sigil().unwrap();
    assert_ne!(replacement.anchor, old.anchor);
    assert_eq!(replacement.nullifier(), old.nullifier());
    assert!(matches!(
        retry.withdrawals()[0].outcome,
        Some(WithdrawalOutcome::Expired)
    ));
    assert_eq!(retry.balance(), Value(5_000));
    drop(retry);
    down.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut retry = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    assert_eq!(retry.wallet().pending_sigil(), Some(&replacement));
    assert!(retry.claim_withdrawal(withdrawn.id).await.unwrap().new);
    assert_eq!(retry.withdrawals()[0].outcome, None);
    assert_eq!(retry.balance(), Value(5_000));
    assert_eq!(retry.history().len(), 1);
    drop(retry);
    let mut retry = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    assert_eq!(retry.withdrawals()[0].outcome, None);
    assert!(!retry.claim_withdrawal(withdrawn.id).await.unwrap().new);
    nodes.flush_and_scan().await;
    assert_eq!(bridge.settle().await.unwrap().recorded, vec![withdrawn.key]);
    assert!(matches!(
        retry.refresh_withdrawals().await.unwrap()[0].outcome,
        Some(WithdrawalOutcome::Recorded { .. })
    ));
    retry.ratchet().await.unwrap();
    assert_eq!(retry.balance(), Value(5_000));
    assert_eq!(bridge.records().len(), 1);
    assert_eq!(bridge.payouts().len(), 1);
    assert!(bridge.settle().await.unwrap().recorded.is_empty());
}

/// Claim delivery failures must not turn a published withdrawal into an
/// anonymous error or prevent ratcheting. Authentication failures stay hard,
/// with the already-spent payment's recovery handle attached.
#[tokio::test]
async fn withdrawal_claim_failures_preserve_the_result_and_ratchet() {
    use axum::{
        body::{Body, to_bytes},
        extract::Request,
        middleware::{self, Next},
        response::IntoResponse,
    };
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig};
    use std::sync::atomic::{AtomicUsize, Ordering};

    for mode in ["offline", "offline-zero", "once", "bad-ack", "wrong-key"] {
        let mut nodes = Nodes::start().await;
        let bridge_key = BridgeKey::new(SecretKey::from_slice(&[3; 32]).unwrap());
        let bridge = Arc::new(
            Bridge::open(
                BridgeConfig {
                    lightning: LIGHTNING_URL.into(),
                    key: bridge_key.clone(),
                    receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                        PublisherKey::new(SecretKey::from_slice(&[9; 32]).unwrap()).public(),
                    ),
                    depth: 1,
                    policy: WithdrawalPolicy::default(),
                },
                nodes.vrpc.clone(),
                nodes.index.clone(),
                None,
            )
            .await
            .unwrap(),
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let router = glass_node::bridge::router(bridge.clone()).layer(middleware::from_fn(
            move |request: Request, next: Next| {
                let count = count.clone();
                async move {
                    if request.uri().path() != "/claims" {
                        return next.run(request).await;
                    }
                    let attempt = count.fetch_add(1, Ordering::SeqCst);
                    if mode.starts_with("offline") || (mode == "once" && attempt == 0) {
                        return (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            "bridge unavailable",
                        )
                            .into_response();
                    }
                    let response = next.run(request).await;
                    if mode == "once" {
                        return response;
                    }
                    let (parts, body) = response.into_parts();
                    let bytes = to_bytes(body, 64 * 1024).await.unwrap();
                    let mut json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    if mode == "wrong-key" {
                        json["key"] = hex::encode([0; 32]).into();
                    } else {
                        let wrong = BridgeKey::new(SecretKey::from_slice(&[4; 32]).unwrap());
                        json["acknowledgement"] =
                            hex::encode(wrong.acknowledge(&[0; 32]).0.serialize()).into();
                    }
                    axum::response::Response::from_parts(
                        parts,
                        Body::from(serde_json::to_vec(&json).unwrap()),
                    )
                }
            },
        ));
        nodes.network.withdraw = Some(spawn_router(router).await);
        let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
        let (mut alice, _) = WalletService::create(
            nodes.network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage.clone()),
        )
        .await
        .unwrap();
        alice.mint(Value(10_000)).await.unwrap();
        let network = nodes.network.clone();
        let nodes = Arc::new(Mutex::new(nodes));
        let result = alice
            .withdraw(
                p2wpkh(29),
                Value(5_000),
                Duration::from_secs(if mode == "offline-zero" { 0 } else { 5 }),
                |_| {
                    let nodes = nodes.clone();
                    async move {
                        nodes.lock().await.flush_and_scan().await;
                    }
                },
            )
            .await;
        let id = 0;
        let key = alice.wallet().withdrawal_key(id).unwrap();
        match mode {
            "offline" | "offline-zero" | "once" => {
                let withdrawn = result.unwrap();
                assert_eq!(withdrawn.id, id);
                assert_eq!(withdrawn.key, key);
                assert_eq!(
                    withdrawn.ratcheted.is_some(),
                    mode != "offline-zero",
                    "claim failure skipped ratcheting"
                );
                assert_eq!(withdrawn.acknowledged.is_some(), mode == "once");
                assert_eq!(withdrawn.claim_error.is_some(), mode.starts_with("offline"));
                assert_eq!(
                    attempts.load(Ordering::SeqCst),
                    if mode == "offline-zero" { 1 } else { 2 }
                );
            }
            _ => {
                let error = result.unwrap_err();
                let message = error.to_string();
                assert!(message.contains("already recorded"));
                assert!(message.contains(&hex::encode(key)));
                assert!(message.contains("do not repeat withdraw"));
                let Error::WithdrawalAfterSpend {
                    id: saved_id,
                    key: saved_key,
                    cause,
                } = error
                else {
                    panic!("missing post-spend context");
                };
                assert_eq!(saved_id, id);
                assert_eq!(saved_key, key);
                assert!(matches!(
                    (mode, *cause),
                    ("bad-ack", Error::BadAcknowledgement) | ("wrong-key", Error::WrongClaim)
                ));
            }
        }
        assert_eq!(alice.wallet().ratchet_pending(), mode == "offline-zero");
        assert_eq!(alice.balance(), Value(5_000));
        assert_eq!(alice.history().len(), 1);
        drop(alice);
        let mut reopened =
            WalletService::open(network, ReqwestTransport::shared(), Box::new(storage))
                .await
                .unwrap();
        assert_eq!(reopened.balance(), Value(5_000));
        assert_eq!(reopened.wallet().withdrawal_key(id), Some(key));
        assert_eq!(reopened.wallet().ratchet_pending(), mode == "offline-zero");
        if mode.starts_with("offline") {
            assert!(matches!(
                reopened.claim_withdrawal(id).await,
                Err(Error::Bridge(_))
            ));
            assert_eq!(reopened.history().len(), 1);
        }
    }
}

async fn open_saved_wallet(network: Network, keyfile: &[u8]) -> WalletService {
    let storage = MemoryStorage::new();
    storage.save(keyfile).await.unwrap();
    WalletService::open(network, ReqwestTransport::shared(), Box::new(storage))
        .await
        .unwrap()
}

#[tokio::test]
async fn replacement_handoffs_complete_in_session_and_after_reopen() {
    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url.clone()),
        ..nodes.network.clone()
    };
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    let mut bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    let request = bob.new_request(None, None).await.unwrap();
    alice.mint(Value(10)).await.unwrap();
    alice
        .create_outgoing_coin(&request, Value(3))
        .await
        .unwrap();
    // Model an issuer that signed a receipt but lost/withheld the admitted
    // sigil. The normal publisher deliberately never receives this candidate.
    let mut alice = open_saved_wallet(
        Network {
            publisher: deaf_publisher().await,
            ..network.clone()
        },
        &alice.wallet().to_keyfile(),
    )
    .await;
    assert!(alice.publish().await.is_err());
    let old = *alice.wallet().pending_sigil().unwrap();
    let mut saved = glass_wallet::Wallet::from_keyfile(&alice.wallet().to_keyfile()).unwrap();
    saved.mark_published(&old.nullifier());
    saved.set_receipt(glass_core::claim::sigil::Receipt::L1(
        PublisherKey::new(SecretKey::from_slice(&[9; 32]).unwrap()).receipt(&old),
    ));
    let mut alice = open_saved_wallet(network.clone(), &saved.to_keyfile()).await;
    alice.deliver_pending().await;
    assert_eq!(alice.history()[0].status, Status::Delivered);
    // A pull deletes what it consumes, so the entries are kept to be posted
    // again for a fresh session below.
    let mailbox = request.mailbox();
    let envelopes = || -> Vec<Vec<u8>> {
        courier
            .list(&mailbox, 0)
            .unwrap()
            .iter()
            .map(|entry| courier.fetch(&mailbox, &entry.id, 0).unwrap().unwrap())
            .collect()
    };
    let mut held = envelopes();
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().pending, 1);
    let before_replacement = bob.wallet().to_keyfile();

    for height in 0..glass_core::parameters::MAX_ANCHOR_AGE {
        let root = vrpc_tip(&nodes).await;
        nodes
            .publisher
            .lock()
            .await
            .submit(glass_core::testing::sigil_anchored(
                90_000 + u128::from(height),
                root,
            ))
            .unwrap();
        nodes.flush_and_scan().await;
    }
    assert!(alice.publish().await.unwrap().resigned);
    let new = *alice.wallet().pending_sigil().unwrap();
    assert_eq!(old.nullifier(), new.nullifier());
    assert_ne!(old.anchor, new.anchor);
    alice.deliver_pending().await;
    assert_eq!(courier.list(&mailbox, 0).unwrap().len(), 1);
    held.extend(envelopes());
    // Expiring the old candidate must preserve the replacement.
    let before_landing = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(before_landing.rejected, 1);
    assert_eq!(before_landing.pending, 1);
    assert_eq!(bob.wallet().incoming()[0].pending.sigil, new);
    nodes.flush_and_scan().await;
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(bob.balance(), Value(3));

    // A fresh session fetches the stale mailbox entry first, then the live
    // replacement. Rejection of the wrong sigil must not consume the live coin.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for (age, envelope) in held.iter().enumerate() {
        courier
            .post(&mailbox, envelope, now - (held.len() - age) as u64)
            .unwrap();
    }
    let mut reopened = open_saved_wallet(network, &before_replacement).await;
    let received = reopened.receive(Origin::Courier).await.unwrap();
    assert_eq!(received.received.len(), 1);
    assert_eq!(received.rejected, 1);
    assert_eq!(reopened.balance(), Value(3));
    assert_eq!(
        reopened
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .len(),
        0
    );
    assert!(
        alice.ratchet_pending(),
        "the payer need never ratchet to finish receipt"
    );
    assert_eq!(alice.history()[0].status, Status::Delivered);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An uncontested payment: the sender pays through the courier and is
/// dropped. The receiver completes from the landing the nodes serve, and
/// nothing is posted to the sender's mailbox
/// (docs/shielded-csv-sigil-mac.md §5).
#[tokio::test]
async fn an_uncontested_payment_completes_at_the_receiver_without_the_sender() {
    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url.clone()),
        ..nodes.network.clone()
    };
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    let mut bob = open_saved_wallet(network, &bob.wallet().to_keyfile()).await;
    alice.mint(Value(10)).await.unwrap();
    let request = signed_request(&bob, Some(url), None);
    let paid = alice
        .pay(
            vec![recipient(&request, Some(3), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(matches!(paid.deliveries[..], [(0, Ok(_))]));
    let sender = alice.opening().mailbox();
    drop(alice);

    nodes.flush_and_scan().await;
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!((receipts.pending, receipts.rejected), (0, 0));
    assert_eq!(bob.balance(), Value(3));
    assert!(bob.wallet().incoming().is_empty());
    assert!(courier.list(&sender, 0).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn failed_pending_delivery_retries_after_reopen_without_a_ratchet() {
    use axum::{
        extract::Request,
        http::StatusCode,
        middleware::{Next, from_fn},
        response::IntoResponse,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    let refusing = Arc::new(AtomicBool::new(true));
    let flag = refusing.clone();
    let url = glass_node::testing::spawn_courier_with(courier.clone(), |router| {
        router.layer(from_fn(move |request: Request, next: Next| {
            let flag = flag.clone();
            async move {
                if flag.load(Ordering::SeqCst) {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                next.run(request).await
            }
        }))
    })
    .await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let request = signed_request(&bob, Some(url.clone()), None);
    let paid = alice
        .pay(
            vec![recipient(&request, Some(3), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(matches!(paid.deliveries[..], [(0, Err(Error::Courier(_)))]));
    assert_eq!(alice.history()[0].status, Status::DeliveryFailed);
    let mut alice = open_saved_wallet(nodes.network.clone(), &alice.wallet().to_keyfile()).await;
    refusing.store(false, Ordering::SeqCst);
    alice.deliver_pending().await;
    assert_eq!(alice.history()[0].status, Status::Delivered);
    assert_eq!(
        alice.history()[0].confirmation,
        glass_wallet::Confirmation::Published
    );
    assert!(alice.ratchet_pending());
    assert_eq!(courier.list(&bob.opening().mailbox(), 0).unwrap().len(), 1);
    let network = Network {
        courier: Some(url),
        ..nodes.network.clone()
    };
    let mut bob = open_saved_wallet(network, &bob.wallet().to_keyfile()).await;
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().pending, 1);
    nodes.flush_and_scan().await;
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    // Delivery status stays put while independent confirmation progresses.
    assert!(alice.ratchet().await.is_ok());
    assert_eq!(
        alice.history()[0].confirmation,
        glass_wallet::Confirmation::Confirmed
    );
    assert_eq!(alice.history()[0].status, Status::Delivered);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn unknown_pending_endpoints_are_not_persisted_or_marked_seen() {
    let nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&bob, None, None);
    alice.create_outgoing_coin(&to, Value(3)).await.unwrap();
    alice.publish().await.unwrap();
    let CoinHandoff::Pending(mut unknown) = alice.handoff_for(0).await.unwrap() else {
        panic!("pending");
    };
    // The current recursive stub permits this crafted statement. Even a
    // correctly signed receipt must not allow its unknown root into storage.
    if let glass_core::relations::prepare::PrepareStatement::Sigil { sigil_anchor, .. } =
        &mut unknown.coin.prepared.statement
    {
        sigil_anchor.root = [42; 32];
        unknown.sigil.anchor = sigil_anchor.n;
    }
    unknown.coin.prepared.proof =
        glass_core::relations::prepare::PrepareProof(unknown.coin.prepared.statement.digest());
    unknown.receipt = glass_core::claim::sigil::Receipt::L1(
        PublisherKey::new(SecretKey::from_slice(&[9; 32]).unwrap()).receipt(&unknown.sigil),
    );
    courier
        .post(
            &bob.opening().mailbox(),
            &sealed(&bob.opening(), CoinHandoff::Pending(unknown)),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
    let mut bob = open_saved_wallet(
        Network {
            courier: Some(url),
            ..nodes.network.clone()
        },
        &bob.wallet().to_keyfile(),
    )
    .await;
    for _ in 0..2 {
        let result = bob.receive(Origin::Courier).await.unwrap();
        assert_eq!(result.deferred, 1);
        assert_eq!(result.pending, 0);
        assert_eq!(bob.wallet().incoming().len(), 0);
        assert_eq!(
            glass_wallet::Wallet::from_keyfile(&bob.wallet().to_keyfile())
                .unwrap()
                .incoming()
                .len(),
            0
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_full_incoming_queue_defers_overflow_without_losing_it() {
    let mut nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    let mut bob = open_saved_wallet(
        Network {
            courier: Some(url.clone()),
            ..nodes.network.clone()
        },
        &bob.wallet().to_keyfile(),
    )
    .await;
    alice
        .mint(Value((glass_wallet::INCOMING_KEPT + 1) as u64))
        .await
        .unwrap();
    let request = signed_request(&bob, None, None);
    for _ in 0..=glass_wallet::INCOMING_KEPT {
        alice
            .create_outgoing_coin(&request, Value(1))
            .await
            .unwrap();
    }
    alice.publish().await.unwrap();
    for id in 0..=glass_wallet::INCOMING_KEPT as u64 {
        alice
            .deliver(id, Destination::Courier(url.clone()))
            .await
            .unwrap();
    }
    assert_eq!(
        courier.list(&bob.opening().mailbox(), 0).unwrap().len(),
        glass_wallet::INCOMING_KEPT + 1
    );
    let first = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(first.pending, glass_wallet::INCOMING_KEPT);
    // The overflowed coin, and the sigil the kept ones wait on before its
    // deadline.
    assert_eq!(first.deferred, 2);
    nodes.flush_and_scan().await;
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        glass_wallet::INCOMING_KEPT + 1
    );
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        0
    );
    assert_eq!(
        bob.balance(),
        Value((glass_wallet::INCOMING_KEPT + 1) as u64)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn landed_handoffs_bypass_a_full_unrelated_incoming_queue() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let network = Network {
        courier: Some(url.clone()),
        ..nodes.network.clone()
    };
    let (bob, _) = nodes.wallet().await;
    let mut bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;
    let request = signed_request(&bob, None, None);
    let (mut spammer, _) = nodes.wallet().await;
    spammer
        .mint(Value(glass_wallet::INCOMING_KEPT as u64))
        .await
        .unwrap();
    for _ in 0..glass_wallet::INCOMING_KEPT {
        spammer
            .create_outgoing_coin(&request, Value(1))
            .await
            .unwrap();
    }
    spammer.publish().await.unwrap();
    for id in 0..glass_wallet::INCOMING_KEPT as u64 {
        spammer
            .deliver(id, Destination::Courier(url.clone()))
            .await
            .unwrap();
    }
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().pending,
        glass_wallet::INCOMING_KEPT
    );
    let full = bob.wallet().to_keyfile();

    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let paid = alice
        .pay(
            vec![recipient(
                &signed_request(&bob, Some(url), None),
                Some(3),
                None,
            )],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(matches!(paid.deliveries[..], [(0, Ok(Delivered::Courier))]));
    let handoff = alice.handoff_for(0).await.unwrap();
    let sigil = *alice.wallet().pending_sigil().unwrap();
    // The issuer withholds the queue-filling sigil, but lands Alice's. All
    // retained candidates stay live and uncredited throughout this test.
    let payload = glass_core::testing::bundle(&[sigil]);
    nodes
        .publisher
        .lock()
        .await
        .commit_block(1, [0; 32], [payload.clone()])
        .unwrap();
    nodes
        .vrpc
        .lock()
        .await
        .commit_block(1, [0; 32], [payload.clone()])
        .unwrap();
    nodes
        .archive
        .lock()
        .await
        .commit_block(1, [0; 32], [payload])
        .unwrap();
    let published_at = nodes
        .vrpc
        .lock()
        .await
        .inclusion(sigil.nullifier())
        .unwrap()
        .root;
    let CoinHandoff::Pending(ref pending) = handoff else {
        panic!("pending handoff");
    };
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: format!(
            "/consistency-roots/{}/{}",
            hex::encode(root_at(&nodes, pending.sigil.anchor).await.digest()),
            hex::encode(published_at.digest())
        ),
        active: AtomicBool::new(true),
        seen: Default::default(),
    });
    let storage = MemoryStorage::new();
    storage.save(&full).await.unwrap();
    let mut courier_receiver =
        WalletService::open(network.clone(), fault.clone(), Box::new(storage))
            .await
            .unwrap();
    // A faulty node proof must not mark the landed handoff seen or evict
    // anything. Retrying it in the same session succeeds after repair.
    assert!(matches!(
        courier_receiver.receive(Origin::Courier).await,
        Err(Error::InvalidProof(_))
    ));
    assert_eq!(courier_receiver.balance(), Value(0));
    assert_eq!(
        courier_receiver.incoming().count(),
        glass_wallet::INCOMING_KEPT
    );
    fault.active.store(false, Ordering::SeqCst);
    let received = courier_receiver.receive(Origin::Courier).await.unwrap();
    assert_eq!(received.received.len(), 1);
    assert_eq!(received.pending, glass_wallet::INCOMING_KEPT);
    assert_eq!(courier_receiver.balance(), Value(3));
    assert_eq!(
        courier_receiver
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .len(),
        0
    );
    let reopened =
        open_saved_wallet(network.clone(), &courier_receiver.wallet().to_keyfile()).await;
    assert_eq!(reopened.balance(), Value(3));
    assert_eq!(reopened.incoming().count(), glass_wallet::INCOMING_KEPT);

    // The publication's root was attested when the archive served it, so
    // crediting past the full queue asks nothing more about that root: no
    // service names a tip, and the validator does not answer for it.
    let fault = Arc::new(PendingProofFault {
        inner: ReqwestTransport::new(),
        mode: format!(
            "no-paths:/non-inclusion/|/tip|/root/{}",
            hex::encode(published_at.digest())
        ),
        active: AtomicBool::new(true),
        seen: Default::default(),
    });
    let storage = MemoryStorage::new();
    storage.save(&full).await.unwrap();
    let mut cut_off = WalletService::open(network.clone(), fault, Box::new(storage))
        .await
        .unwrap();
    let received = cut_off
        .receive(Origin::Handoff(handoff.to_string().parse().unwrap()))
        .await
        .unwrap();
    assert_eq!(received.received.len(), 1);
    assert_eq!(cut_off.balance(), Value(3));

    let mut manual_receiver = open_saved_wallet(network.clone(), &full).await;
    let received = manual_receiver
        .receive(Origin::Handoff(handoff.to_string().parse().unwrap()))
        .await
        .unwrap();
    assert_eq!(received.received.len(), 1);
    assert_eq!(received.pending, glass_wallet::INCOMING_KEPT);
    assert_eq!(manual_receiver.balance(), Value(3));
    assert!(alice.ratchet_pending());
    assert_eq!(alice.history()[0].status, Status::Delivered);
    assert_eq!(spammer.history()[0].status, Status::Delivered);

    // While the receiver's own signed state is frozen, defer both the landed
    // pending handoff and its whole proof without stopping later mailbox work.
    alice.ratchet().await.unwrap();
    alice
        .deliver(0, Destination::Courier(network.courier.clone().unwrap()))
        .await
        .unwrap();
    // The pulls above deleted the pending handoff: it is posted again.
    courier
        .post(
            &bob.opening().mailbox(),
            &sealed(&bob.opening(), handoff.clone()),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
    let mut busy = open_saved_wallet(network.clone(), &full).await;
    let other = busy.public_card().await.unwrap();
    alice.set_courier(network.courier.clone()).unwrap();
    courier
        .post(
            &other.mailbox(),
            &sealed_introduction(&alice, 0, &other.opening),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
    busy.publish().await.unwrap();
    let frozen = busy.wallet().pending_transaction().unwrap();
    for _ in 0..2 {
        let receipts = busy.receive(Origin::Courier).await.unwrap();
        assert_eq!(receipts.deferred, 2);
        assert!(receipts.received.is_empty());
        assert_eq!(receipts.pending, glass_wallet::INCOMING_KEPT);
        assert_eq!(
            busy.introductions().len(),
            1,
            "later mailbox messages are still processed"
        );
        assert_eq!(busy.wallet().pending_transaction(), Some(frozen.clone()));
    }
    // The same entries survive reopening and become receivable after ratchet.
    let mut busy = open_saved_wallet(network, &busy.wallet().to_keyfile()).await;
    let payload = glass_core::testing::bundle(&[frozen.sigil]);
    nodes
        .publisher
        .lock()
        .await
        .commit_block(2, [0; 32], [payload.clone()])
        .unwrap();
    nodes
        .vrpc
        .lock()
        .await
        .commit_block(2, [0; 32], [payload.clone()])
        .unwrap();
    nodes
        .archive
        .lock()
        .await
        .commit_block(2, [0; 32], [payload])
        .unwrap();
    busy.ratchet().await.unwrap();
    let receipts = busy.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(receipts.pending, glass_wallet::INCOMING_KEPT);
    assert_eq!(busy.balance(), Value(3));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn rejected_pending_receipts_name_the_pinned_key_and_are_consumed() {
    let nodes = Nodes::start().await;
    let (url, courier, dir) = nodes.courier_url().await;
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(3)).await.unwrap();
    alice
        .create_outgoing_coin(&signed_request(&bob, None, None), Value(3))
        .await
        .unwrap();
    alice.publish().await.unwrap();
    let CoinHandoff::Pending(mut pending) = alice.handoff_for(0).await.unwrap() else {
        panic!("pending");
    };
    pending.receipt = glass_core::claim::sigil::Receipt::L1(
        PublisherKey::new(SecretKey::from_slice(&[0x44; 32]).unwrap()).receipt(&pending.sigil),
    );
    let handoff = CoinHandoff::Pending(pending);
    let mut bob = open_saved_wallet(
        Network {
            courier: Some(url),
            ..nodes.network.clone()
        },
        &bob.wallet().to_keyfile(),
    )
    .await;
    let error = bob
        .receive(Origin::Handoff(handoff.to_string().parse().unwrap()))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::PendingReceiptRejected));
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("receipt"));
    assert!(diagnostic.contains("publisher_key"));
    assert!(diagnostic.contains("validator"));
    courier
        .post(
            &bob.opening().mailbox(),
            &sealed(&bob.opening(), handoff.clone()),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().rejected, 1);
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().rejected, 0);
    assert_eq!(bob.incoming().count(), 0);
    assert_eq!(bob.balance(), Value(0));
    std::fs::remove_dir_all(dir).unwrap();
}

/// The receiver stays offline until both handoffs are at its courier.
#[tokio::test]
async fn completed_proof_follows_pending_delivery_and_retries_after_reload() {
    use axum::{
        extract::Request,
        http::StatusCode,
        middleware::{Next, from_fn},
        response::IntoResponse,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    let refuse = Arc::new(AtomicBool::new(false));
    let flag = refuse.clone();
    let url = glass_node::testing::spawn_courier_with(courier.clone(), |router| {
        router.layer(from_fn(move |request: Request, next: Next| {
            let flag = flag.clone();
            async move {
                if request.method() == axum::http::Method::POST
                    && request.uri().path() != "/list"
                    && flag.load(Ordering::SeqCst)
                {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                next.run(request).await
            }
        }))
    })
    .await;
    nodes.network.courier = Some(url.clone());
    let (mut alice, _) = nodes.wallet().await;
    let (mut bob, _) = nodes.wallet().await;
    let notifications = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let subscribe = |alice: &mut WalletService| {
        let notifications = notifications.clone();
        alice.subscribe(Box::new(move |event| {
            if matches!(event, Event::PaymentDelivered(_)) {
                notifications.fetch_add(1, Ordering::SeqCst);
            }
        }));
    };
    subscribe(&mut alice);
    alice.mint(Value(10)).await.unwrap();
    let request = signed_request(&bob, Some(url), None);
    alice
        .pay(
            vec![recipient(&request, Some(3), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert_eq!(alice.history()[0].status, Status::Delivered);
    assert!(!alice.history()[0].proof_delivered);
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    assert_eq!(alice.wallet().undelivered_payments().count(), 1);
    refuse.store(true, Ordering::SeqCst);
    assert!(alice.deliver_completed().await[0].1.is_err());
    assert!(!alice.history()[0].proof_delivered);
    alice = open_saved_wallet(nodes.network.clone(), &alice.wallet().to_keyfile()).await;
    assert!(alice.history()[0].handoff_delivered);
    subscribe(&mut alice);
    refuse.store(false, Ordering::SeqCst);
    assert!(alice.deliver_completed().await[0].1.is_ok());
    assert!(alice.history()[0].proof_delivered);
    alice = open_saved_wallet(nodes.network.clone(), &alice.wallet().to_keyfile()).await;
    assert!(alice.deliver_completed().await.is_empty());
    assert_eq!(courier.list(&bob.opening().mailbox(), 0).unwrap().len(), 2);
    // A finished proof can be received without fetching publication evidence.
    let proof = alice.coin_proof_for(0).await.unwrap().proof;
    assert_eq!(
        bob.receive(Origin::Handoff(Handoff::Proof(Box::new(proof))))
            .await
            .unwrap()
            .received
            .len(),
        1
    );
    assert!(
        bob.receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .is_empty()
    );
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(notifications.load(Ordering::SeqCst), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn sweep_reports_success_when_completed_delivery_recovers_a_failed_pending_upload() {
    use axum::{
        extract::Request,
        http::StatusCode,
        middleware::{Next, from_fn},
        response::IntoResponse,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut nodes = Nodes::start().await;
    let (_, courier, dir) = nodes.courier_url().await;
    let first = Arc::new(AtomicBool::new(true));
    let flag = first.clone();
    let url = glass_node::testing::spawn_courier_with(courier, |router| {
        router.layer(from_fn(move |req: Request, next: Next| {
            let flag = flag.clone();
            async move {
                if req.method() == axum::http::Method::POST
                    && req.uri().path() != "/list"
                    && flag.swap(false, Ordering::SeqCst)
                {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                next.run(req).await
            }
        }))
    })
    .await;
    nodes.network.courier = Some(url.clone());
    let (mut alice, _) = nodes.wallet().await;
    let (bob, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let to = signed_request(&bob, Some(url), None);
    let nodes = Arc::new(Mutex::new(nodes));
    let lander = nodes.clone();
    let result = alice
        .sweep(&to, Duration::from_secs(60), move |_| {
            let nodes = lander.clone();
            async move { nodes.lock().await.flush_and_scan().await }
        })
        .await
        .unwrap();
    assert!(alice.history()[0].proof_delivered);
    assert!(result.delivered);
    alice = open_saved_wallet(
        nodes.lock().await.network.clone(),
        &alice.wallet().to_keyfile(),
    )
    .await;
    assert!(
        alice
            .sweep(&to, Duration::ZERO, |_| async {})
            .await
            .unwrap()
            .delivered
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A rejected submission and a lost response after acceptance both leave one
/// persisted withdrawal. Recover its exact signed state instead of spending again.
#[tokio::test]
async fn withdrawal_publication_errors_keep_the_existing_payment_recoverable() {
    use axum::{
        extract::Request,
        middleware::{self, Next},
        response::IntoResponse,
    };
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig};
    use std::sync::atomic::{AtomicBool, Ordering};

    for (accepted, status) in [(false, 502), (true, 502), (false, 429), (false, 503)] {
        let mut nodes = Nodes::start().await;
        let fail = Arc::new(AtomicBool::new(true));
        nodes.network.publisher = spawn_router(
            glass_node::publisher::server::router(nodes.publisher.clone()).layer(
                middleware::from_fn(move |request: Request, next: Next| {
                    let fail = fail.clone();
                    async move {
                        if request.uri().path() == "/tx" && fail.swap(false, Ordering::SeqCst) {
                            if accepted {
                                next.run(request).await;
                            }
                            return (
                                axum::http::StatusCode::from_u16(status).unwrap(),
                                "submit response unavailable",
                            )
                                .into_response();
                        }
                        next.run(request).await
                    }
                }),
            ),
        )
        .await;
        let key = BridgeKey::new(SecretKey::from_slice(&[3; 32]).unwrap());
        let bridge = Arc::new(
            Bridge::open(
                BridgeConfig {
                    lightning: LIGHTNING_URL.into(),
                    key: key.clone(),
                    receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                        PublisherKey::new(SecretKey::from_slice(&[9; 32]).unwrap()).public(),
                    ),
                    depth: 1,
                    policy: WithdrawalPolicy::default(),
                },
                nodes.vrpc.clone(),
                nodes.index.clone(),
                None,
            )
            .await
            .unwrap(),
        );
        nodes.network.withdraw =
            Some(spawn_router(glass_node::bridge::router(bridge.clone())).await);
        let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
        let (mut alice, _) = WalletService::create(
            nodes.network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage.clone()),
        )
        .await
        .unwrap();
        alice.mint(Value(10_000)).await.unwrap();
        let error = alice
            .withdraw(p2wpkh(30), Value(5_000), Duration::ZERO, |_| async {})
            .await
            .unwrap_err();
        let withdrawal_key = alice.wallet().withdrawal_key(0).unwrap();
        let message = error.to_string();
        assert!(
            message.contains("already recorded"),
            "missing post-spend context"
        );
        assert!(message.contains(&hex::encode(withdrawal_key)));
        assert!(message.contains("do not repeat withdraw"));
        assert!(message.contains("wallet publish"));
        let Error::WithdrawalAfterSpend { id, key, cause } = error else {
            panic!("publication failure omitted the existing withdrawal's recovery handle");
        };
        assert_eq!(id, 0);
        assert_eq!(key, withdrawal_key);
        assert!(matches!(
            (status, *cause),
            (502, Error::Publisher(_))
                | (429, Error::PublisherBacklogged)
                | (503, Error::PublisherBehind)
        ));
        let pending = *alice.wallet().pending_sigil().unwrap();
        drop(alice);

        let mut retry = WalletService::open(
            nodes.network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage),
        )
        .await
        .unwrap();
        assert_eq!(retry.balance(), Value(5_000));
        assert_eq!(retry.history().len(), 1);
        assert_eq!(retry.wallet().withdrawal_key(id), Some(key));
        assert_eq!(retry.wallet().pending_sigil(), Some(&pending));
        // No receipt, not ratcheted on: the claim has no handoff yet, which
        // `wallet withdrawals` waits out rather than failing on.
        glass_cli::wallet::claim_withdrawals(&mut retry, None, None)
            .await
            .unwrap();
        assert!(!retry.withdrawals()[0].claimed());
        assert!(bridge.records().is_empty());
        assert!(retry.publish().await.unwrap().resubmitted);
        assert_eq!(retry.wallet().pending_sigil(), Some(&pending));
        nodes.flush_and_scan().await;
        assert!(matches!(
            retry.ratchet().await.unwrap(),
            RatchetOutcome::Landed(_)
        ));
        retry.claim_withdrawal(id).await.unwrap();
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![key]);
        retry.refresh_withdrawals().await.unwrap();
        assert_eq!(retry.balance(), Value(5_000));
        assert_eq!(retry.history().len(), 1);
        assert_eq!(bridge.payouts().len(), 1);
        assert_eq!(bridge.payouts()[0].value, 5_000);
    }
}

/// The bridge records a payout after accepting a claim whose acknowledgement
/// was lost. Pending and completed retries must recover the outcome after reload.
#[tokio::test]
async fn a_recorded_withdrawal_recovers_after_a_lost_acknowledgement_and_reload() {
    use axum::{
        extract::Request,
        middleware::{self, Next},
        response::IntoResponse,
    };
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig};
    use glass_wallet::WithdrawalOutcome;
    use std::sync::atomic::{AtomicBool, Ordering};

    // A failed persistence attempt must not consume the delivery notification.
    #[derive(Clone)]
    struct FailNextSave {
        inner: SavedPendingStorage,
        fail: Arc<AtomicBool>,
    }
    impl Storage for FailNextSave {
        fn load(
            &self,
        ) -> glass_wallet::transport::BoxFuture<
            '_,
            Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
        > {
            self.inner.load()
        }
        fn save<'a>(
            &'a self,
            bytes: &'a [u8],
        ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
        {
            Box::pin(async move {
                if self.fail.swap(false, Ordering::SeqCst) {
                    return Err(
                        std::io::Error::other("controlled bridge claim save failure").into(),
                    );
                }
                self.inner.save(bytes).await
            })
        }
        fn describe(&self) -> String {
            "controlled bridge claim storage".into()
        }
    }

    for completed in [false, true] {
        let mut nodes = Nodes::start().await;
        let notifications = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let subscribe = |wallet: &mut WalletService| {
            let notifications = notifications.clone();
            wallet.subscribe(Box::new(move |event| {
                if matches!(event, Event::PaymentDelivered(_)) {
                    notifications.fetch_add(1, Ordering::SeqCst);
                }
            }));
        };
        let key = BridgeKey::new(SecretKey::from_slice(&[3; 32]).unwrap());
        let bridge = Arc::new(
            Bridge::open(
                BridgeConfig {
                    lightning: LIGHTNING_URL.into(),
                    key: key.clone(),
                    receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                        PublisherKey::new(SecretKey::from_slice(&[9; 32]).unwrap()).public(),
                    ),
                    depth: 1,
                    policy: WithdrawalPolicy::default(),
                },
                nodes.vrpc.clone(),
                nodes.index.clone(),
                None,
            )
            .await
            .unwrap(),
        );
        let lose_ack = Arc::new(AtomicBool::new(true));
        let tampered_field = Arc::new(std::sync::Mutex::new(None::<&str>));
        let tamper = tampered_field.clone();
        let router = glass_node::bridge::router(bridge.clone()).layer(middleware::from_fn(
            move |request: Request, next: Next| {
                let lose_ack = lose_ack.clone();
                let tamper = tamper.clone();
                async move {
                    let is_claim = request.uri().path() == "/claims";
                    let response = next.run(request).await;
                    if is_claim
                        && response.status().is_success()
                        && lose_ack.swap(false, Ordering::SeqCst)
                    {
                        return (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            "lost acknowledgement",
                        )
                            .into_response();
                    }
                    let field = *tamper.lock().unwrap();
                    if is_claim
                        && response.status().is_success()
                        && let Some(field) = field
                    {
                        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                            .await
                            .unwrap();
                        let mut body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        body["payout"][field] = match field {
                            "key" => hex::encode([42u8; 32]).into(),
                            "script" => hex::encode(p2wpkh(42)).into(),
                            "value" => 1.into(),
                            _ => unreachable!(),
                        };
                        return axum::Json(body).into_response();
                    }
                    response
                }
            },
        ));
        nodes.network.withdraw = Some(spawn_router(router).await);
        let storage = FailNextSave {
            inner: SavedPendingStorage(Arc::new(MemoryStorage::new())),
            fail: Arc::new(AtomicBool::new(false)),
        };
        let (mut alice, _) = WalletService::create(
            nodes.network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage.clone()),
        )
        .await
        .unwrap();
        subscribe(&mut alice);
        alice.mint(Value(10_000)).await.unwrap();
        let result = alice
            .withdraw(p2wpkh(31), Value(5_000), Duration::ZERO, |_| async {})
            .await
            .unwrap();
        assert!(result.acknowledged.is_none());
        assert!(result.claim_error.is_some());
        assert!(!alice.withdrawals()[0].claimed());
        nodes.flush_and_scan().await;
        assert_eq!(bridge.settle().await.unwrap().recorded, vec![result.key]);
        let payout_record = bridge.record(&result.key).unwrap();
        if completed {
            alice.ratchet().await.unwrap();
        }
        drop(alice);

        let mut retry = WalletService::open(
            nodes.network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage.clone()),
        )
        .await
        .unwrap();
        subscribe(&mut retry);
        assert_eq!(notifications.load(Ordering::SeqCst), 0);
        assert!(!retry.withdrawals()[0].claimed());
        let before = storage.load().await.unwrap();
        for field in ["key", "script", "value"] {
            *tampered_field.lock().unwrap() = Some(field);
            assert!(matches!(
                retry.claim_withdrawal(result.id).await,
                Err(Error::WrongPayout)
            ));
            assert!(!retry.withdrawals()[0].claimed());
            assert_eq!(retry.withdrawals()[0].outcome, None);
            assert_eq!(storage.load().await.unwrap(), before);
            assert_eq!(bridge.payouts().len(), 1);
        }
        assert_eq!(notifications.load(Ordering::SeqCst), 0);
        *tampered_field.lock().unwrap() = None;
        storage.fail.store(true, Ordering::SeqCst);
        assert!(matches!(
            retry.claim_withdrawal(result.id).await,
            Err(Error::Storage(_))
        ));
        assert!(!retry.history()[0].handoff_delivered);
        assert_eq!(storage.load().await.unwrap(), before);
        assert_eq!(notifications.load(Ordering::SeqCst), 0);
        let recovered = retry.claim_withdrawal(result.id).await.unwrap();
        assert!(!recovered.new);
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        assert_eq!(recovered.key, result.key);
        assert_eq!(recovered.acknowledgement, payout_record.acknowledgement);
        assert!(matches!(
            recovered.state,
            glass_wallet::bridge::ClaimState::PayoutRecorded { .. }
        ));
        assert!(retry.withdrawals()[0].claimed());
        assert!(matches!(
            retry.withdrawals()[0].outcome,
            Some(WithdrawalOutcome::Recorded { .. })
        ));
        assert_eq!(retry.balance(), Value(5_000));
        assert_eq!(retry.history().len(), 1);
        assert_eq!(bridge.record(&result.key).unwrap(), payout_record);
        assert!(bridge.settle().await.unwrap().recorded.is_empty());
        assert_eq!(bridge.payouts().len(), 1);
        assert!(!retry.claim_withdrawal(result.id).await.unwrap().new);
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        drop(retry);
        let mut reopened = WalletService::open(
            nodes.network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage),
        )
        .await
        .unwrap();
        assert!(reopened.withdrawals()[0].claimed());
        assert!(matches!(
            reopened.withdrawals()[0].outcome,
            Some(WithdrawalOutcome::Recorded { .. })
        ));
        assert_eq!(reopened.balance(), Value(5_000));
        subscribe(&mut reopened);
        assert!(!reopened.claim_withdrawal(result.id).await.unwrap().new);
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
    }
}

/// A bad reply must leave only its own withdrawal retryable, while valid
/// outcomes before and after it are saved even though refresh returns an error.
#[tokio::test]
async fn withdrawal_polling_isolates_invalid_replies_and_checks_payouts() {
    use axum::{extract::Path, http::StatusCode, response::IntoResponse};
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalOpening};
    use glass_wallet::WithdrawalOutcome;

    let mut nodes = Nodes::start().await;
    let bridge_key = BridgeKey::new(SecretKey::from_slice(&[3; 32]).unwrap());
    let other_key = BridgeKey::new(SecretKey::from_slice(&[4; 32]).unwrap());
    let mut alice = glass_wallet::Wallet::generate_at_with_window(
        &mut rand::make_rng(),
        glass_core::ledger::LedgerRef::genesis(),
        B,
    );
    alice.mint(Value(30_000)).unwrap();
    // The bridge the withdrawals are made for, and so the one asked after
    // them.
    let responses = Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
        String,
        serde_json::Value,
    >::new()));
    let served = responses.clone();
    nodes.network.withdraw = Some(
        spawn_router(axum::Router::new().route(
            "/claims/{key}",
            axum::routing::get(move |Path(key): Path<String>| {
                let response = served.lock().unwrap()[&key].clone();
                async move {
                    if response.is_null() {
                        StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        axum::Json(response).into_response()
                    }
                }
            }),
        ))
        .await,
    );
    let mut valid = std::collections::HashMap::new();
    for payment in 0..3 {
        let script = p2wpkh(payment + 1);
        let amount = 5_000 + u64::from(payment);
        alice
            .withdraw(
                WithdrawalOpening::Onchain {
                    script: script.clone(),
                    salt: [payment; 32],
                },
                Value(amount),
                nodes.network.withdraw.clone().unwrap(),
                bridge_key.public(),
            )
            .unwrap();
        let key = alice.withdrawal_key(u64::from(payment)).unwrap();
        let acknowledgement = bridge_key.acknowledge(&key);
        alice.mark_claimed(u64::from(payment), acknowledgement);
        valid.insert(
            hex::encode(key),
            serde_json::json!({
                "key": hex::encode(key),
                "acknowledgement": hex::encode(acknowledgement.0.serialize()),
                "received_at": 0, "state": "payout_recorded",
                "payout": {"key": hex::encode(key), "script": hex::encode(script),
                    "value": amount, "recorded_at": 0}
            }),
        );
    }
    *responses.lock().unwrap() = valid.clone();
    let original = alice.to_keyfile();
    for mode in [
        "wrong-key",
        "bad-ack",
        "payout-state",
        "payout-key",
        "payout-script",
        "payout-value",
        "unavailable",
        "malformed",
    ] {
        for failed in 0..3 {
            let expected = alice.withdrawal_key(failed).unwrap();
            let key = hex::encode(expected);
            let mut invalid = valid[&key].clone();
            match mode {
                "wrong-key" => {
                    invalid["key"] = hex::encode([42u8; 32]).into();
                    invalid["acknowledgement"] =
                        hex::encode(bridge_key.acknowledge(&[42u8; 32]).0.serialize()).into();
                }
                "bad-ack" => {
                    invalid["acknowledgement"] =
                        hex::encode(other_key.acknowledge(&expected).0.serialize()).into()
                }
                "payout-state" => invalid["state"] = "paid".into(),
                "payout-key" => invalid["payout"]["key"] = hex::encode([42u8; 32]).into(),
                "payout-script" => invalid["payout"]["script"] = hex::encode(p2wpkh(42)).into(),
                "payout-value" => invalid["payout"]["value"] = 1.into(),
                "unavailable" => invalid = serde_json::Value::Null,
                "malformed" => invalid = serde_json::json!({}),
                _ => unreachable!(),
            }
            *responses.lock().unwrap() = valid.clone();
            responses.lock().unwrap().insert(key, invalid);
            let storage = SavedPendingStorage(Arc::new(MemoryStorage::new()));
            storage.save(&original).await.unwrap();
            let mut wallet = WalletService::open(
                nodes.network.clone(),
                ReqwestTransport::shared(),
                Box::new(storage.clone()),
            )
            .await
            .unwrap();
            let error = wallet.refresh_withdrawals().await.unwrap_err();
            assert!(matches!(
                (mode, error),
                ("wrong-key", Error::WrongClaim)
                    | ("bad-ack", Error::BadAcknowledgement)
                    | ("payout-key" | "payout-script" | "payout-value", Error::WrongPayout)
                    // `paid` was the retired Lightning state: no state a
                    // bridge reports any more, so the reply is malformed.
                    | ("payout-state" | "unavailable" | "malformed", Error::Bridge(_))
            ));
            for row in wallet.withdrawals() {
                assert_eq!(
                    row.outcome.is_none(),
                    row.payment == failed,
                    "{mode}, {failed}"
                );
            }
            drop(wallet);
            let mut reopened = WalletService::open(
                nodes.network.clone(),
                ReqwestTransport::shared(),
                Box::new(storage.clone()),
            )
            .await
            .unwrap();
            for row in reopened.withdrawals() {
                assert_eq!(
                    row.outcome.is_none(),
                    row.payment == failed,
                    "saved: {mode}, {failed}"
                );
            }
            // Repair the reply; the failed withdrawal still polls after reload.
            *responses.lock().unwrap() = valid.clone();
            let rows = reopened.refresh_withdrawals().await.unwrap();
            assert!(
                rows.iter()
                    .all(|row| matches!(row.outcome, Some(WithdrawalOutcome::Recorded { .. })))
            );
            assert_eq!(reopened.balance(), Value(14_997));
        }
    }
}

/// The post gate end to end: a gated bridge refuses a withdrawal with no
/// token before any coin is made; a public post carrying the wallet's code
/// and the required text earns tokens, once per account; each token admits
/// one coin, and the spent ones survive the bridge restarting.
#[tokio::test]
async fn a_gated_bridge_admits_one_withdrawal_per_token_from_a_post() {
    use axum::extract::{Query, State};
    use axum::response::IntoResponse;
    use glass_core::claim::withdrawal::{BridgeKey, PolicyError, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig};
    use glass_node::gate::{Gate, GateConfig};
    use glass_wallet::bridge::ClientError;
    use std::collections::HashMap;

    // X's oEmbed endpoint, standing in: posts by number, each with its
    // author and text.
    type Posts = Arc<std::sync::Mutex<HashMap<String, (String, String)>>>;
    static LOOKUPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    async fn oembed(
        State(posts): State<Posts>,
        Query(query): Query<HashMap<String, String>>,
    ) -> axum::response::Response {
        LOOKUPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // As slow as a real lookup, so claims made together overlap.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let id = query["url"].rsplit('/').next().unwrap().to_owned();
        match posts.lock().unwrap().get(&id) {
            Some((author, text)) => axum::Json(serde_json::json!({
                "author_url": format!("https://x.com/{author}"),
                "html": format!(
                    "<blockquote class=\"twitter-tweet\"><p lang=\"en\">{text}</p>&mdash; {author}</blockquote>"
                ),
            }))
            .into_response(),
            None => axum::http::StatusCode::NOT_FOUND.into_response(),
        }
    }
    let posts = Posts::default();
    let x = spawn_router(
        axum::Router::new()
            .route("/oembed", axum::routing::get(oembed))
            .with_state(posts.clone()),
    )
    .await;
    let post = |id: &str, author: &str, text: String| {
        posts
            .lock()
            .unwrap()
            .insert(id.into(), (author.into(), text));
    };

    let mut nodes = Nodes::start().await;
    let dir = std::env::temp_dir().join(format!("glass-gated-bridge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let bridge_key = BridgeKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap());
    let bridge = {
        let gate = Gate::open(
            GateConfig {
                issuer: "https://bridge.example".into(),
                epoch: "test-epoch".into(),
                tokens: 2,
                require: vec!["@ShieldedCSV".into()],
                oembed: format!("{x}/oembed"),
            },
            &dir,
        )
        .unwrap();
        Arc::new(
            Bridge::open(
                BridgeConfig {
                    lightning: LIGHTNING_URL.into(),
                    key: bridge_key.clone(),
                    receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                        PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
                    ),
                    depth: 1,
                    policy: WithdrawalPolicy {
                        max_value: Some(Value(6_000)),
                        ..WithdrawalPolicy::default()
                    },
                },
                nodes.vrpc.clone(),
                nodes.index.clone(),
                Some(&dir),
            )
            .await
            .unwrap()
            .with_gate(gate)
            .unwrap(),
        )
    };
    nodes.network.withdraw = Some(spawn_router(glass_node::bridge::router(bridge.clone())).await);

    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(20_000)).await.unwrap();
    let (bob, _) = nodes.wallet().await;

    // No token: refused before any coin is made.
    assert!(matches!(
        alice
            .withdraw(p2wpkh(1), Value(5_000), Duration::ZERO, |_| async {})
            .await,
        Err(Error::TokenRequired)
    ));
    assert!(alice.history().is_empty());

    let gate = alice.withdrawal_gate().await.unwrap().expect("gated");
    assert_eq!(gate.tokens, 2);
    assert_eq!(gate.require, vec!["@ShieldedCSV".to_string()]);
    let code = alice.withdrawal_post_code(&gate);
    assert_ne!(code, bob.withdrawal_post_code(&gate));
    let refused = |result: Result<Vec<Vec<u8>>, Error>| match result {
        Err(Error::Bridge(ClientError::Post(reason))) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    };

    // No such post; a post without the code; one without the required text.
    let reason = refused(
        alice
            .withdrawal_tokens(&gate, "https://x.com/alice/status/9")
            .await,
    );
    assert!(reason.contains("no public post"), "{reason}");
    // That answer is remembered for a while: asking again does not ask X.
    let asked = LOOKUPS.load(std::sync::atomic::Ordering::SeqCst);
    refused(
        alice
            .withdrawal_tokens(&gate, "https://x.com/alice/status/9")
            .await,
    );
    assert_eq!(LOOKUPS.load(std::sync::atomic::Ordering::SeqCst), asked);
    let reason = refused(
        alice
            .withdrawal_tokens(&gate, "https://example.com/alice/status/1")
            .await,
    );
    assert!(reason.contains("not the address of a post"), "{reason}");
    post("1", "Alice", "I withdrew from @shieldedcsv".into());
    let message = refused(
        alice
            .withdrawal_tokens(&gate, "https://x.com/alice/status/1")
            .await,
    );
    assert!(message.contains("code"), "{message}");
    post("2", "Alice", format!("I withdrew {code}"));
    let message = refused(
        alice
            .withdrawal_tokens(&gate, "https://x.com/alice/status/2")
            .await,
    );
    assert!(message.contains("@ShieldedCSV"), "{message}");

    // Claims that arrive together for a post X has not been asked about
    // share one lookup: the bridge asks once, and takes one from its budget.
    post("5", "Mallory", "nothing of anyone's".into());
    let asked = LOOKUPS.load(std::sync::atomic::Ordering::SeqCst);
    let (one, two, three) = tokio::join!(
        alice.withdrawal_tokens(&gate, "https://x.com/mallory/status/5"),
        bob.withdrawal_tokens(&gate, "https://x.com/mallory/status/5"),
        alice.withdrawal_tokens(&gate, "https://x.com/mallory/status/5"),
    );
    for result in [one, two, three] {
        assert!(refused(result).contains("code"));
    }
    assert_eq!(LOOKUPS.load(std::sync::atomic::Ordering::SeqCst), asked + 1);

    // The post earns its tokens, the same ones however often it is claimed;
    // the handle in the address is not what names the author.
    post("3", "Alice", format!("I withdrew from @shieldedcsv {code}"));
    let tokens = alice
        .withdrawal_tokens(&gate, "https://x.com/someone_else/status/3")
        .await
        .unwrap();
    assert_eq!(tokens.len(), 2);
    assert_ne!(tokens[0], tokens[1]);
    let lookups = LOOKUPS.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        alice
            .withdrawal_tokens(&gate, "https://twitter.com/alice/status/3?s=20")
            .await
            .unwrap(),
        tokens
    );
    // X was asked about the post once: claiming it again, by anyone, asks
    // nothing more.
    assert_eq!(LOOKUPS.load(std::sync::atomic::Ordering::SeqCst), lookups);
    // Bob cannot claim Alice's post, and the account has had its batch: a
    // second post of hers with Bob's code earns him nothing.
    let message = refused(
        bob.withdrawal_tokens(&gate, "https://x.com/alice/status/3")
            .await,
    );
    assert!(message.contains("code"), "{message}");
    post(
        "4",
        "ALICE",
        format!("@shieldedcsv {}", bob.withdrawal_post_code(&gate)),
    );
    let message = refused(
        bob.withdrawal_tokens(&gate, "https://x.com/alice/status/4")
            .await,
    );
    assert!(message.contains("another wallet"), "{message}");

    // The ceiling is checked before any coin is made, token or not.
    assert!(matches!(
        alice
            .withdraw_with(
                p2wpkh(1),
                Value(6_001),
                Some(tokens[0].clone()),
                Duration::ZERO,
                |_| async {}
            )
            .await,
        Err(Error::Policy(PolicyError::AboveMaximum { .. }))
    ));
    assert!(alice.history().is_empty());

    // One token, one coin.
    let first = alice
        .withdraw_with(
            p2wpkh(1),
            Value(5_000),
            Some(tokens[0].clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(first.acknowledged.expect("admitted").new);
    assert_eq!(alice.withdrawals()[0].token, None);
    // The wallet remembers the token went with a withdrawal after the claim
    // is acknowledged and the token itself dropped, and across a keyfile.
    assert!(alice.wallet().used_withdrawal_token(&tokens[0]));
    assert!(!alice.wallet().used_withdrawal_token(&tokens[1]));
    let reloaded = glass_wallet::Wallet::from_keyfile(&alice.wallet().to_keyfile()).unwrap();
    assert!(reloaded.used_withdrawal_token(&tokens[0]));
    assert!(!reloaded.used_withdrawal_token(&tokens[1]));
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();

    // The same token again: the bridge is asked before any coin is made, so
    // nothing is spent. A token of nobody's is refused the same way.
    for token in [tokens[0].clone(), vec![0; 146]] {
        assert!(matches!(
            alice
                .withdraw_with(
                    p2wpkh(2),
                    Value(5_000),
                    Some(token),
                    Duration::ZERO,
                    |_| async {}
                )
                .await,
            Err(Error::TokenRefused(_))
        ));
    }
    assert_eq!(alice.history().len(), 1);
    assert_eq!(alice.balance(), Value(15_000));

    // The bridge's yes reserves nothing: a token another coin took between
    // the asking and the claim is refused at the claim, with the coin made.
    // Carol's wallet is told yes whatever the token, as if she had asked
    // just before Alice's first withdrawal landed.
    struct ToldYes(glass_wallet::transport::SharedTransport);
    impl glass_wallet::transport::Transport for ToldYes {
        fn request<'a>(
            &'a self,
            method: &'static str,
            url: &'a str,
            authorization: Option<String>,
            body: Vec<u8>,
            cap: usize,
        ) -> glass_wallet::transport::BoxFuture<
            'a,
            Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
        > {
            self.0.request(method, url, authorization, body, cap)
        }
        fn get<'a>(
            &'a self,
            url: &'a str,
            cap: usize,
        ) -> glass_wallet::transport::BoxFuture<
            'a,
            Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
        > {
            self.0.get(url, cap)
        }
        fn post<'a>(
            &'a self,
            url: &'a str,
            ty: &'static str,
            body: Vec<u8>,
            cap: usize,
        ) -> glass_wallet::transport::BoxFuture<
            'a,
            Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
        > {
            if url.ends_with("/tokens/check") {
                return Box::pin(async {
                    Ok(glass_wallet::transport::Response {
                        status: 204,
                        date: None,
                        body: Vec::new(),
                    })
                });
            }
            self.0.post(url, ty, body, cap)
        }
        fn put<'a>(
            &'a self,
            url: &'a str,
            ty: &'static str,
            body: Vec<u8>,
            cap: usize,
        ) -> glass_wallet::transport::BoxFuture<
            'a,
            Result<glass_wallet::transport::Response, glass_wallet::transport::TransportError>,
        > {
            self.0.put(url, ty, body, cap)
        }
    }
    let (mut carol, _) = WalletService::create(
        nodes.network.clone(),
        Arc::new(ToldYes(ReqwestTransport::shared())),
        Box::new(MemoryStorage::new()),
    )
    .await
    .map(|(service, created)| (service, created.binding))
    .unwrap();
    carol.mint(Value(10_000)).await.unwrap();
    let second = carol
        .withdraw_with(
            p2wpkh(2),
            Value(5_000),
            Some(tokens[0].clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(second.acknowledged.is_none());
    assert!(
        second.claim_error.as_deref().unwrap().contains("spent"),
        "{:?}",
        second.claim_error
    );
    assert!(second.claim_token_refused);
    assert_eq!(carol.withdrawals()[0].token, Some(tokens[0].clone()));
    // A token of nobody's is no better; the unspent one admits the coin.
    assert!(matches!(
        carol.claim_withdrawal_with(second.id, vec![0; 146]).await,
        Err(Error::Bridge(ClientError::Token(_)))
    ));
    let admitted = carol
        .claim_withdrawal_with(second.id, tokens[1].clone())
        .await
        .unwrap();
    assert!(admitted.new);
    assert_eq!(admitted.key, second.key);
    // A held claim's retry needs no token.
    assert!(!carol.claim_withdrawal(second.id).await.unwrap().new);
    // Every token a withdrawal was given counts as used, the refused ones
    // too.
    assert!(carol.wallet().used_withdrawal_token(&tokens[0]));
    assert!(carol.wallet().used_withdrawal_token(&tokens[1]));
    assert!(carol.wallet().used_withdrawal_token(&[0; 146]));
    nodes.flush_and_scan().await;
    carol.ratchet().await.unwrap();

    // Each admission wrote its token's nonce in the claim's own log record,
    // which is what a restarted bridge reads its spent tokens from.
    let log = std::fs::read_to_string(dir.join(glass_node::bridge::LOG_FILE)).unwrap();
    assert_eq!(log.matches("\"token\":").count(), 2, "{log}");
    assert_eq!(bridge.records().len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

// Fails the next save: before anything is written, or (`written`) after
// the keyfile is replaced, as a file store does when the write lands and
// making it durable then fails.
#[derive(Clone, Default)]
struct FailNextSave {
    inner: Arc<MemoryStorage>,
    fail: Arc<std::sync::atomic::AtomicBool>,
    written: Arc<std::sync::atomic::AtomicBool>,
    /// Saves to let through before the one that fails.
    skip: Arc<std::sync::atomic::AtomicUsize>,
    /// Whether storage cannot be read once a save has failed.
    blind: Arc<std::sync::atomic::AtomicBool>,
    unreadable: Arc<std::sync::atomic::AtomicBool>,
    /// Saves asked for, failed ones included.
    saves: Arc<std::sync::atomic::AtomicUsize>,
}
impl Storage for FailNextSave {
    fn load(
        &self,
    ) -> glass_wallet::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
    > {
        if self.unreadable.load(std::sync::atomic::Ordering::SeqCst) {
            return Box::pin(async {
                Err(std::io::Error::other("controlled read failure").into())
            });
        }
        self.inner.load()
    }
    fn save<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
    {
        Box::pin(async move {
            use std::sync::atomic::Ordering::SeqCst;
            self.saves.fetch_add(1, SeqCst);
            let skip = self.skip.load(SeqCst);
            if self.fail.load(SeqCst) && skip > 0 {
                self.skip.store(skip - 1, SeqCst);
                return self.inner.save(bytes).await;
            }
            if self.fail.load(SeqCst) && self.blind.load(SeqCst) {
                self.unreadable.store(true, SeqCst);
            }
            if self.fail.swap(false, std::sync::atomic::Ordering::SeqCst) {
                if self.written.load(std::sync::atomic::Ordering::SeqCst) {
                    self.inner.save(bytes).await?;
                }
                return Err(std::io::Error::other("controlled save failure").into());
            }
            self.inner.save(bytes).await
        })
    }
    fn describe(&self) -> String {
        "controlled storage".into()
    }
}

/// A payment that fails before anything is signed is unmade, so paying
/// again pays once. Left in the wallet, its coin would be finalised by the
/// same sigil as the retry's.
#[tokio::test]
async fn a_payment_that_fails_before_signing_is_unmade_and_can_be_made_again() {
    let mut nodes = Nodes::start().await;
    let storage = FailNextSave::default();
    let (mut alice, _) = WalletService::create(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    let unpaid = alice.wallet().to_keyfile();
    drop(alice);

    // The proof services are out of reach, the archive that would stand in
    // for the vRPC included: the next key cannot be proven unspent, so
    // nothing is signed.
    let mut alice = WalletService::open(
        Network {
            vrpc: Some("http://127.0.0.1:1".into()),
            archive: Some("http://127.0.0.1:1".into()),
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    // A caller with no time to wait keeps the coin for its background
    // publishing, and is told which payment it is.
    let kept = alice
        .pay(
            vec![recipient(&to, Some(3), Some(Destination::FileDownload))],
            Duration::ZERO,
            |_| async {},
        )
        .await;
    assert!(
        matches!(&kept, Err(Error::PaymentAfterSpend { ids, .. }) if ids == &[0]),
        "{:?}",
        kept.err()
    );
    assert_eq!(alice.history().len(), 1);
    assert!(!alice.ratchet_pending());
    drop(alice);
    storage.inner.save(&unpaid).await.unwrap();
    let mut alice = WalletService::open(
        Network {
            vrpc: Some("http://127.0.0.1:1".into()),
            archive: Some("http://127.0.0.1:1".into()),
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();

    // One with time to wait has it unmade.
    let failed = alice
        .pay(
            vec![recipient(&to, Some(3), Some(Destination::FileDownload))],
            Duration::from_secs(1),
            |_| async {},
        )
        .await;
    assert!(
        matches!(&failed, Err(e) if !matches!(e, Error::PaymentAfterSpend { .. })),
        "{:?}",
        failed.err()
    );
    assert!(alice.history().is_empty());
    assert_eq!(alice.balance(), Value(10));
    assert!(!alice.ratchet_pending());
    let saved =
        glass_wallet::Wallet::from_keyfile(&storage.inner.load().await.unwrap().unwrap()).unwrap();
    assert_eq!(&saved, alice.wallet());
    assert!(saved.history().is_empty());
    drop(alice);

    // Paid again with the vRPC back: one coin, one payment.
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    let paid = alice
        .pay(
            vec![recipient(&to, Some(3), Some(Destination::FileDownload))],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert_eq!(paid.ids.len(), 1);
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    assert_eq!(alice.history().len(), 1);
    assert_eq!(alice.balance(), Value(7));
}

/// Unmaking a payment is itself a save. Where that save fails and storage
/// cannot be read back, storage may still hold the payment: the wallet
/// keeps it and the failure names it, so it is not made a second time.
#[tokio::test]
async fn a_payment_not_known_to_be_unmade_is_still_named() {
    use std::sync::atomic::Ordering;

    let nodes = Nodes::start().await;
    let storage = FailNextSave::default();
    let (mut alice, _) = WalletService::create(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    drop(alice);
    let mut alice = WalletService::open(
        Network {
            vrpc: Some("http://127.0.0.1:1".into()),
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();

    // The coin's save goes through; the save that unmakes it fails, and
    // storage cannot then be read.
    storage.skip.store(1, Ordering::SeqCst);
    storage.blind.store(true, Ordering::SeqCst);
    storage.fail.store(true, Ordering::SeqCst);
    let failed = alice
        .pay(
            vec![recipient(&to, Some(3), Some(Destination::FileDownload))],
            Duration::from_secs(1),
            |_| async {},
        )
        .await;
    assert!(
        matches!(&failed, Err(Error::PaymentAfterSpend { ids, .. }) if ids == &[0]),
        "{:?}",
        failed.err()
    );
    assert_eq!(alice.history().len(), 1);
    assert_eq!(alice.balance(), Value(7));
    // Storage does hold it: a reload finds what the wallet says.
    storage.unreadable.store(false, Ordering::SeqCst);
    let saved =
        glass_wallet::Wallet::from_keyfile(&storage.inner.load().await.unwrap().unwrap()).unwrap();
    assert_eq!(saved.history().len(), 1);
}

/// The save that unmakes a payment reports an error after storage took it:
/// storage reads back the wallet without the payment, so the payment is
/// unmade, and that is what the backup uploads, not the keyfile the
/// payment's own save wrote. The next session opens the keyfile and uploads
/// over the backup, and a wallet restored from it has no payment.
#[tokio::test]
async fn a_payment_unmade_by_a_save_that_failed_is_not_backed_up() {
    use std::sync::atomic::Ordering;

    let nodes = Nodes::start().await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let network = Network {
        backup: Some(url),
        ..nodes.network.clone()
    };
    let storage = FailNextSave::default();
    let (mut alice, _) = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    let words = alice.wallet().mnemonic().unwrap().to_string();
    alice.mint(Value(10)).await.unwrap();
    alice.back_up().await.unwrap();
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    drop(alice);
    let mut alice = WalletService::open(
        Network {
            vrpc: Some("http://127.0.0.1:1".into()),
            archive: Some("http://127.0.0.1:1".into()),
            ..network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();

    // The coin's save goes through; the save that unmakes it writes the
    // keyfile and then fails.
    storage.skip.store(1, Ordering::SeqCst);
    storage.written.store(true, Ordering::SeqCst);
    storage.fail.store(true, Ordering::SeqCst);
    let failed = alice
        .pay(
            vec![recipient(&to, Some(3), Some(Destination::FileDownload))],
            Duration::from_secs(1),
            |_| async {},
        )
        .await;
    assert!(
        matches!(&failed, Err(e) if !matches!(e, Error::PaymentAfterSpend { .. })),
        "{:?}",
        failed.err()
    );
    assert!(alice.history().is_empty());
    assert_eq!(alice.balance(), Value(10));
    alice.back_up().await.unwrap();

    // A fresh session opens what storage holds, with no payment, and
    // uploads over the backup.
    let mut next = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    assert!(next.history().is_empty());
    next.back_up().await.unwrap();
    // The backup has no payment to bring back.
    let restored = WalletService::restore(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
    )
    .await
    .unwrap();
    assert!(restored.history().is_empty());
    assert_eq!(restored.balance(), Value(10));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A payment that fails once it is signed stays in the wallet, and its
/// failure names it. A later `pay` with time to wait sends the same sigil
/// again, which waiting on the ratchet alone never would, and pays once the
/// first has landed.
#[tokio::test]
async fn a_signed_payment_names_itself_on_failure_and_a_later_pay_resends_it() {
    let mut nodes = Nodes::start().await;
    let storage = FailNextSave::default();
    let (mut alice, _) = WalletService::create(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    drop(alice);

    let mut alice = WalletService::open(
        Network {
            publisher: deaf_publisher().await,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    let failed = alice
        .pay(
            vec![recipient(&to, Some(3), Some(Destination::FileDownload))],
            Duration::ZERO,
            |_| async {},
        )
        .await;
    assert!(
        matches!(
            &failed,
            Err(Error::PaymentAfterSpend { ids, cause })
                if ids == &[0] && matches!(**cause, Error::Publisher(_))
        ),
        "{:?}",
        failed.err()
    );
    assert!(alice.ratchet_pending());
    assert_eq!(alice.history().len(), 1);
    let signed = *alice.wallet().pending_sigil().unwrap();
    drop(alice);

    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    let next = || vec![recipient(&to, Some(2), Some(Destination::FileDownload))];
    // With no time to wait nothing is sent: such a caller publishes in its
    // own background work.
    assert!(matches!(
        alice.pay(next(), Duration::ZERO, |_| async {}).await,
        Err(Error::Wallet(WalletError::PublicationPending))
    ));
    assert_eq!(nodes.publisher.lock().await.pending(), 0);
    // With time, the pending sigil goes to the publisher, unchanged.
    assert!(matches!(
        alice
            .pay(next(), Duration::from_secs(1), |_| async {})
            .await,
        Err(Error::Wallet(WalletError::PublicationPending))
    ));
    assert_eq!(nodes.publisher.lock().await.pending(), 1);
    assert!(alice.holds_receipt());
    assert_eq!(alice.wallet().pending_sigil(), Some(&signed));
    assert_eq!(alice.history().len(), 1);

    nodes.flush_and_scan().await;
    alice
        .pay(next(), Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert_eq!(alice.history().len(), 2);
    assert_eq!(alice.balance(), Value(5));
}

#[tokio::test]
async fn a_foreign_or_modified_request_cannot_mutate_the_payer() {
    use glass_wallet::request::RequestError;

    let nodes = Nodes::start().await;
    let storage = FailNextSave::default();
    let (mut payer, _) = WalletService::create(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    payer.mint(Value(10)).await.unwrap();
    let (payee, _) = nodes.wallet().await;
    let local = signed_request(&payee, None, None);

    let foreign_network = Network {
        marker: "5c06".into(),
        unbound_for_testing: false,
        vrpc: None,
        archive: None,
        validator_url: None,
        ..nodes.network.clone()
    };
    let (foreign_payee, _) = WalletService::create(
        foreign_network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap();
    let foreign = signed_request(&foreign_payee, None, None);
    assert_eq!(local.chain, foreign.chain);
    assert_eq!(foreign.network, foreign_network.id());
    assert_ne!(local.network, foreign.network);
    assert!(matches!(
        payer.parse_request(&foreign.encode().unwrap()),
        Err(Error::Request(RequestError::WrongDeployment { .. }))
    ));

    let before = storage.load().await.unwrap();
    assert!(matches!(
        payer.create_outgoing_coin(&foreign, Value(2)).await,
        Err(Error::Request(RequestError::WrongDeployment { .. }))
    ));
    let edited = PaymentRequest {
        network: local.network,
        ..foreign.clone()
    };
    assert!(matches!(
        payer.create_outgoing_coin(&edited, Value(2)).await,
        Err(Error::Request(RequestError::BadSignature))
    ));
    let unsigned = PaymentRequest {
        signature: None,
        ..local.clone()
    };
    assert!(matches!(
        payer.create_outgoing_coin(&unsigned, Value(2)).await,
        Err(Error::Request(RequestError::BadSignature))
    ));
    assert!(payer.history().is_empty());
    assert_eq!(payer.balance(), Value(10));
    assert_eq!(storage.load().await.unwrap(), before);
    assert_eq!(nodes.publisher.lock().await.pending(), 0);

    let batch = || {
        let file = Some(Destination::FileDownload);
        vec![
            recipient(&local, Some(2), file.clone()),
            recipient(&foreign, Some(3), file),
        ]
    };
    assert!(matches!(
        payer.pay_deferred(batch()).await,
        Err(Error::Request(RequestError::WrongDeployment { .. }))
    ));
    assert_eq!(storage.load().await.unwrap(), before);

    payer.create_outgoing_coin(&local, Value(2)).await.unwrap();
    payer.publish().await.unwrap();
    let pending = payer.wallet().pending_transaction().unwrap().to_bytes();
    let before = storage.load().await.unwrap();
    assert!(matches!(
        payer
            .pay(batch(), Duration::from_secs(1), |_| async {})
            .await,
        Err(Error::Request(RequestError::WrongDeployment { .. }))
    ));
    assert_eq!(
        payer.wallet().pending_transaction().unwrap().to_bytes(),
        pending
    );
    assert_eq!(storage.load().await.unwrap(), before);
    assert_eq!(payer.balance(), Value(8));
    assert_eq!(payer.history().len(), 1);
    assert_eq!(nodes.publisher.lock().await.pending(), 1);
}

#[tokio::test]
async fn a_known_optional_record_in_unknown_is_rejected_before_debit() {
    use glass_wallet::request::RequestError;

    let nodes = Nodes::start().await;
    let storage = FailNextSave::default();
    let (mut payer, _) = WalletService::create(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    payer.mint(Value(10)).await.unwrap();
    let (payee, _) = nodes.wallet().await;
    let signed = signed_request(&payee, None, Some(Value(5)));
    let mut edited = signed.clone();
    let amount = edited.amount.take().unwrap();
    edited.unknown.push((5, amount.0.to_be_bytes().to_vec()));
    let batch = || {
        let file = Some(Destination::FileDownload);
        vec![
            recipient(&signed, None, file.clone()),
            recipient(&edited, Some(2), file),
        ]
    };

    let before = storage.load().await.unwrap();
    assert!(matches!(
        payer.create_outgoing_coin(&edited, Value(2)).await,
        Err(Error::Request(RequestError::Malformed(_)))
    ));
    assert!(matches!(
        payer.pay_deferred(batch()).await,
        Err(Error::Request(RequestError::Malformed(_)))
    ));
    assert!(matches!(
        payer.pay(batch(), Duration::ZERO, |_| async {}).await,
        Err(Error::Request(RequestError::Malformed(_)))
    ));
    assert_eq!(payer.balance(), Value(10));
    assert!(payer.history().is_empty());
    assert!(
        storage.load().await.unwrap() == before,
        "rejected requests changed the persisted wallet"
    );
    assert_eq!(nodes.publisher.lock().await.pending(), 0);
}

/// A request that names its amount is paid that amount by a coin made on its
/// own, as by `pay`: the check is the service's, so the CLI and the browser
/// binding share it.
#[tokio::test]
async fn a_coin_is_not_made_for_another_amount_than_the_request_names() {
    let nodes = Nodes::start().await;
    let (mut alice, _) = nodes.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    let asked = signed_request(&alice, None, Some(Value(5)));
    assert!(matches!(
        alice.create_outgoing_coin(&asked, Value(3)).await,
        Err(Error::Request(
            glass_wallet::request::RequestError::AmountMismatch { .. }
        ))
    ));
    assert!(alice.history().is_empty());
    assert_eq!(alice.balance(), Value(10));
    alice.create_outgoing_coin(&asked, Value(5)).await.unwrap();
    assert_eq!(alice.balance(), Value(5));
}

/// A mint, a coin or a payment whose save fails is undone in memory too:
/// the wallet goes on from what a reload would find, and a retry makes the
/// change once. A save that fails after the keyfile was replaced did save
/// it, so it is kept.
#[tokio::test]
async fn a_change_that_cannot_be_saved_is_undone() {
    use std::sync::atomic::Ordering;

    let nodes = Nodes::start().await;
    let storage = FailNextSave::default();
    let (mut alice, _) = WalletService::create(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    let stored = async || {
        glass_wallet::Wallet::from_keyfile(&storage.inner.load().await.unwrap().unwrap()).unwrap()
    };

    storage.fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        alice.mint(Value(10)).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(alice.balance(), Value(0));
    assert_eq!(alice.mint(Value(10)).await.unwrap(), Value(10));

    let to = signed_request(&alice, None, None);
    storage.fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        alice.create_outgoing_coin(&to, Value(3)).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(alice.balance(), Value(10));
    assert!(alice.history().is_empty());

    storage.fail.store(true, Ordering::SeqCst);
    let paid = alice
        .pay(
            vec![recipient(&to, Some(3), Some(Destination::FileDownload))],
            Duration::ZERO,
            |_| async {},
        )
        .await;
    assert!(matches!(paid, Err(Error::Storage(_))), "{:?}", paid.err());
    assert_eq!(alice.balance(), Value(10));
    assert!(alice.history().is_empty());
    assert!(!alice.ratchet_pending());
    assert_eq!(alice.wallet(), &stored().await);
    assert_eq!(nodes.publisher.lock().await.pending(), 0);

    // Replaced, then failed: storage has the coin, and so does the wallet.
    storage.fail.store(true, Ordering::SeqCst);
    storage.written.store(true, Ordering::SeqCst);
    assert!(matches!(
        alice.create_outgoing_coin(&to, Value(3)).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(alice.balance(), Value(7));
    assert_eq!(alice.history().len(), 1);
    assert_eq!(alice.wallet(), &stored().await);
}

/// A withdrawal whose coin was not saved makes nothing: the wallet is as it
/// was, the token is not counted as used, and the same token then
/// withdraws. One whose save failed after the keyfile was replaced is kept:
/// what the wallet holds is what a reload would find.
#[tokio::test]
async fn a_withdrawal_that_cannot_be_saved_makes_no_coin_and_keeps_its_token() {
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig};
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut nodes = Nodes::start().await;
    let bridge_key = BridgeKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap());
    let bridge = Arc::new(
        Bridge::open(
            BridgeConfig {
                lightning: LIGHTNING_URL.into(),
                key: bridge_key.clone(),
                receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
                ),
                depth: 1,
                policy: WithdrawalPolicy::default(),
            },
            nodes.vrpc.clone(),
            nodes.index.clone(),
            None,
        )
        .await
        .unwrap(),
    );
    nodes.network.withdraw = Some(spawn_router(glass_node::bridge::router(bridge.clone())).await);

    let fail = Arc::new(AtomicBool::new(false));
    let written = Arc::new(AtomicBool::new(false));
    let storage = FailNextSave {
        inner: Arc::new(MemoryStorage::new()),
        fail: fail.clone(),
        written: written.clone(),
        ..Default::default()
    };
    let (mut alice, _) = WalletService::create(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    alice.mint(Value(10_000)).await.unwrap();
    let token = vec![7u8; 146];

    fail.store(true, Ordering::SeqCst);
    let failed = alice
        .withdraw_with(
            p2wpkh(1),
            Value(5_000),
            Some(token.clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await;
    // An ordinary failure, not one that names a payment.
    assert!(
        matches!(&failed, Err(e) if !matches!(e, Error::WithdrawalAfterSpend { .. })),
        "{failed:?}"
    );
    assert!(alice.history().is_empty());
    assert!(alice.withdrawals().is_empty());
    assert_eq!(alice.balance(), Value(10_000));
    assert!(!alice.wallet().used_withdrawal_token(&token));
    assert!(bridge.records().is_empty());
    // What was saved before is what a reload finds.
    let saved =
        glass_wallet::Wallet::from_keyfile(&storage.inner.load().await.unwrap().unwrap()).unwrap();
    assert_eq!(saved.balance(), Value(10_000));
    assert!(saved.withdrawals().is_empty());

    // The same token then goes with a withdrawal that is saved.
    let withdrawn = alice
        .withdraw_with(
            p2wpkh(1),
            Value(5_000),
            Some(token.clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(withdrawn.acknowledged.is_some());
    assert!(alice.wallet().used_withdrawal_token(&token));
    assert_eq!(alice.balance(), Value(5_000));
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();

    // A save that fails after the keyfile was replaced did save the coin: a
    // reload finds it, so the wallet keeps it, the token counts as used, and
    // the failure names the payment. Memory and storage agree.
    let other = vec![8u8; 146];
    fail.store(true, Ordering::SeqCst);
    written.store(true, Ordering::SeqCst);
    let failed = alice
        .withdraw_with(
            p2wpkh(2),
            Value(2_000),
            Some(other.clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await;
    let Err(Error::WithdrawalAfterSpend { id, .. }) = failed else {
        panic!("expected a failure naming the payment, got {failed:?}");
    };
    assert_eq!(alice.balance(), Value(3_000));
    assert_eq!(alice.withdrawals().len(), 2);
    assert_eq!(alice.withdrawals()[1].payment, id);
    assert!(alice.wallet().used_withdrawal_token(&other));
    let saved =
        glass_wallet::Wallet::from_keyfile(&storage.inner.load().await.unwrap().unwrap()).unwrap();
    assert_eq!(saved.balance(), Value(3_000));
    assert_eq!(saved.withdrawals().len(), 2);
    assert!(saved.used_withdrawal_token(&other));
}

/// A keyfile and a backup outlive the network they were written under. After
/// a network's identity changes, the stored account still loads: the format is the same.
/// It is refused before it is used, since its roots are the old network's
/// and an address it issued would take payments it could never spend.
#[tokio::test]
async fn a_wallet_made_on_another_network_is_not_opened() {
    let offline = |marker: &str, publisher: u8| Network {
        publisher: "http://127.0.0.1:1".into(),
        vrpc: None,
        archive: None,
        courier: None,
        backup: None,
        chain: Chain::Local,
        validator: None,
        publisher_key: Some(
            PublisherKey::new(SecretKey::from_slice(&[publisher; 32]).unwrap())
                .public()
                .0,
        ),
        validator_url: None,
        consensus: CONSENSUS,
        marker: marker.into(),
        unbound_for_testing: false,
        explorer: None,
        withdraw: None,
        names: None,
    };
    let first = offline("5c05", 9);
    let (made, created) = WalletService::create(
        first.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap();
    assert!(matches!(created.binding, Binding::Offline { .. }));
    assert_eq!(made.wallet().network(), first.id());
    assert_eq!(made.wallet().anchor(), StateRoot::of(&first.genesis()));
    let keyfile = made.wallet().to_keyfile();

    // The same network opens it, as before.
    let reopened = open_saved_wallet(first.clone(), &keyfile).await;
    assert_eq!(reopened.wallet().address(), made.wallet().address());

    // A different marker, publisher or window changes the network identity.
    // The unbound fixture identity is separate as well.
    let others = [
        offline("", 9),
        Network {
            marker: "5c06".into(),
            ..first.clone()
        },
        offline("5c05", 8),
        Network {
            consensus: Consensus::new(CONSENSUS.max_anchor_age, CONSENSUS.uniqueness_window + 1),
            ..first.clone()
        },
        Network {
            unbound_for_testing: true,
            ..first.clone()
        },
    ];
    for other in others {
        assert_ne!(other.id(), first.id());
        let storage = MemoryStorage::new();
        storage.save(&keyfile).await.unwrap();
        let refused =
            WalletService::open(other.clone(), ReqwestTransport::shared(), Box::new(storage)).await;
        match refused {
            Err(Error::OtherNetwork { wallet, configured }) => {
                assert_eq!((wallet, configured), (first.id(), other.id()));
            }
            Err(e) => panic!("refused for another reason: {e}"),
            Ok(_) => panic!("opened a wallet of another network"),
        }
        // A backup carries the same record, and is checked the same way.
        let mnemonic = made.wallet().mnemonic().unwrap();
        let backup = made.wallet().seal_backup(&mut rand::make_rng());
        let restored = glass_wallet::Wallet::from_backup(&mnemonic, &backup).unwrap();
        assert!(first.check(&restored).is_ok());
        assert!(matches!(
            other.check(&restored),
            Err(Error::OtherNetwork { .. })
        ));
        // Windows out of bounds are the settings' error, not the wallet's:
        // no network runs under them, and the wallet is not called another
        // network's, which would offer it for removal.
        let mut unbounded = first.clone();
        unbounded.consensus.max_anchor_age = 0;
        assert_ne!(unbounded.id(), first.id());
        assert!(matches!(
            unbounded.check(&restored),
            Err(Error::WindowBounds(_))
        ));
    }
}

/// Every node pins a publisher, and under validator sequencing a validator,
/// which is also the publisher, and the network identity covers both. A
/// wallet configured for a network without one of them would be made on a
/// network no node runs, saved, and then refused as another network's once
/// the key is supplied. It is refused first, with nothing made or stored, as
/// is one under validator sequencing naming a publisher key, which names no
/// key there.
#[tokio::test]
async fn a_wallet_is_not_made_without_the_keys_its_network_identity_covers() {
    use glass_core::parameters::Sequencing;
    let publisher = PublisherKey::new(SecretKey::from_slice(&[9; 32]).unwrap())
        .public()
        .0;
    let validator = glass_core::testing::validator_key(5).service_key();
    let network = |sequencing, publisher_key, validator| Network {
        publisher: "http://127.0.0.1:1".into(),
        vrpc: None,
        archive: None,
        courier: None,
        backup: None,
        chain: Chain::Local,
        validator,
        publisher_key,
        validator_url: None,
        consensus: CONSENSUS.with_sequencing(sequencing),
        marker: "5c05".into(),
        unbound_for_testing: false,
        explorer: None,
        withdraw: None,
        names: None,
    };
    for incomplete in [
        network(Sequencing::L1, None, None),
        network(Sequencing::L1, None, Some(validator)),
        network(Sequencing::Validator, Some(publisher), None),
        network(Sequencing::Validator, None, None),
        // Under validator sequencing the validator is the publisher: a
        // separate publisher key is a configuration error.
        network(Sequencing::Validator, Some(publisher), Some(validator)),
    ] {
        let storage = Arc::new(MemoryStorage::new());
        let made = WalletService::create(
            incomplete.clone(),
            ReqwestTransport::shared(),
            Box::new(SharedStorage(storage.clone())),
        )
        .await;
        assert!(
            matches!(made, Err(Error::MissingConfig(_))),
            "made a wallet"
        );
        assert!(storage.load().await.unwrap().is_none(), "stored a wallet");
        assert!(matches!(
            incomplete.require_identity(),
            Err(Error::MissingConfig(_))
        ));
    }
    // Nor under a DA marker no node could run: the DA backend takes whole
    // bytes of hex, at most the 32 of a txid. Made under `5c0`, the wallet
    // would be refused as another network's once the marker is corrected to
    // `5c05`.
    let too_long = "5c".repeat(33);
    for marker in ["5c0", "5c0g", "0x5c05", " 5c05", too_long.as_str()] {
        let invalid = Network {
            marker: marker.into(),
            ..network(Sequencing::L1, Some(publisher), None)
        };
        let storage = Arc::new(MemoryStorage::new());
        let made = WalletService::create(
            invalid.clone(),
            ReqwestTransport::shared(),
            Box::new(SharedStorage(storage.clone())),
        )
        .await;
        assert!(
            matches!(made, Err(Error::MissingConfig(_))),
            "made a wallet under the marker {marker:?}"
        );
        assert!(storage.load().await.unwrap().is_none(), "stored a wallet");
    }
    // A valid marker keeps the case it is configured in, which the identity
    // hashes; the empty marker is valid too.
    let cased = |marker: &str| Network {
        marker: marker.into(),
        ..network(Sequencing::L1, Some(publisher), None)
    };
    let txid_long = "5c".repeat(32);
    for marker in ["", "5C05", "5c05", txid_long.as_str()] {
        assert!(cased(marker).require_identity().is_ok(), "{marker:?}");
    }
    assert_ne!(cased("5C05").id(), cased("5c05").id());
    // With its keys each network makes a wallet, and the validator a wallet
    // names is part of the identity only under validator sequencing.
    let l1 = network(Sequencing::L1, Some(publisher), None);
    let l2 = network(Sequencing::Validator, None, Some(validator));
    // One publisher key per network, resolved from the configuration: the
    // publisher's under L1 sequencing, the validator's service key under
    // validator sequencing.
    use glass_core::claim::sigil::ReceiptKey;
    let l1_receipts = Some(ReceiptKey::L1(glass_core::resource::id::PublicKey(
        publisher,
    )));
    assert_eq!(l1.pinned_publisher(), l1_receipts);
    assert_eq!(
        network(Sequencing::L1, Some(publisher), Some(validator)).pinned_publisher(),
        l1_receipts
    );
    assert_eq!(
        l2.pinned_publisher(),
        Some(ReceiptKey::Validator(validator))
    );
    WalletService::create(
        l1.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap();
    // Under validator sequencing the validator key is needed for the
    // identity alone: with no proof service configured the wallet is made
    // offline, at its network's genesis root. A proof endpoint without its
    // partner is still a configuration error.
    let (made, created) = WalletService::create(
        l2.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap();
    assert!(matches!(created.binding, Binding::Offline { .. }));
    assert_eq!(made.wallet().anchor(), StateRoot::of(&l2.genesis()));
    let partial = Network {
        vrpc: Some("http://127.0.0.1:1".into()),
        ..l2.clone()
    };
    assert!(matches!(
        WalletService::create(
            partial,
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new())
        )
        .await,
        Err(Error::MissingConfig(_))
    ));
    let other = glass_core::testing::validator_key(6).service_key();
    assert_eq!(
        network(Sequencing::L1, Some(publisher), Some(other)).id(),
        l1.id()
    );
    assert_ne!(
        network(Sequencing::Validator, None, Some(other)).id(),
        l2.id()
    );
}

/// A storage a test keeps a handle to after giving it to a wallet.
struct SharedStorage(Arc<MemoryStorage>);

impl Storage for SharedStorage {
    fn load(
        &self,
    ) -> glass_wallet::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
    > {
        self.0.load()
    }

    fn save<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
    {
        self.0.save(bytes)
    }

    fn describe(&self) -> String {
        self.0.describe()
    }
}

#[tokio::test]
async fn a_payment_keeps_attribution_when_it_arrives_before_the_rotation() {
    let (mut nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    alice.mint(Value(10)).await.unwrap();
    let (alice_id, bob_id) = befriend(&mut alice, &mut bob).await;
    alice.receive(Origin::Courier).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let bob_card = alice.contact_card(alice_id).unwrap();
    let old_alice_card = bob.contact_card(bob_id).unwrap();

    alice.new_contact_card(alice_id).await.unwrap();
    let [rotation] = &courier.list(&bob_card.mailbox(), 0).unwrap()[..] else {
        panic!("one rotation update");
    };
    courier
        .delete(&bob_card.mailbox(), &rotation.id, 0)
        .unwrap();

    alice
        .pay(vec![tell(&bob_card, Some(1))], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    // Only the completed proof reaches Bob, ahead of the rotation.
    for entry in courier.list(&bob_card.mailbox(), 0).unwrap() {
        courier.delete(&bob_card.mailbox(), &entry.id, 0).unwrap();
    }
    nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    alice
        .deliver(0, Destination::Courier(network.courier.clone().unwrap()))
        .await
        .unwrap();

    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(receipts.received[0].from, Some(bob_id));
    assert_eq!(bob.contact_card(bob_id).unwrap(), old_alice_card);
    assert_eq!(bob.balance(), Value(1));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn restored_lookahead_keeps_saved_contact_routes_across_reopen() {
    let (mut nodes, _default_store, dir, mut network) = contact_fixture().await;
    network.backup = network.courier.clone();
    let (contact_courier, courier_store, contact_dir) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    bob.mint(Value(10)).await.unwrap();
    let words = alice.wallet().mnemonic().unwrap().to_string();
    let (alice_id, _) = befriend(&mut alice, &mut bob).await;
    alice
        .set_contacts_courier(Some(alice_id), Some(contact_courier.clone()))
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    let ordinary = alice.new_request(None, None).await.unwrap();
    alice.back_up().await.unwrap();

    let request = alice
        .send_contact_request(alice_id, Some(Value(1)), None)
        .await
        .unwrap();
    assert_eq!(request.courier.as_deref(), Some(contact_courier.as_str()));
    bob.receive(Origin::Courier).await.unwrap();
    bob.pay(vec![tell(&request, None)], Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert_eq!(courier_store.list(&request.mailbox(), 0).unwrap().len(), 1);
    // A pre-backup ordinary address is never swept at the contact courier.
    courier_store
        .post(&ordinary.mailbox(), b"unread mailbox", unix_now())
        .unwrap();

    let mut restored = WalletService::restore(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
    )
    .await
    .unwrap();
    // Changing the contact route before the first pull leaves the saved
    // lookahead route intact. Reopen to test the persisted route snapshot.
    restored
        .set_contacts_courier(Some(alice_id), network.courier.clone())
        .await
        .unwrap();
    let mut restored = open_saved_wallet(network, &restored.wallet().to_keyfile()).await;
    let receipts = restored.receive(Origin::Courier).await.unwrap();
    assert_eq!((receipts.pending, receipts.rejected), (1, 0));
    assert!(
        courier_store
            .list(&request.mailbox(), 0)
            .unwrap()
            .is_empty()
    );
    assert_eq!(courier_store.list(&ordinary.mailbox(), 0).unwrap().len(), 1);
    nodes.flush_and_scan().await;
    assert_eq!(
        restored
            .receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .len(),
        1
    );
    assert_eq!(restored.balance(), Value(1));

    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(contact_dir).unwrap();
}

/// Start a courier whose HTTP service can be switched off after contact setup.
async fn rotation_outage_courier(
    nodes: &Nodes,
) -> (
    String,
    std::path::PathBuf,
    Arc<std::sync::atomic::AtomicBool>,
) {
    let (url, _, dir, down) = switchable_courier(nodes).await;
    (url, dir, down)
}

/// Start a courier whose HTTP service answers `503` while the flag returned
/// is set, with its store.
async fn switchable_courier(
    nodes: &Nodes,
) -> (
    String,
    Arc<CourierStore>,
    std::path::PathBuf,
    Arc<std::sync::atomic::AtomicBool>,
) {
    use axum::{
        extract::Request,
        http::StatusCode,
        middleware::{Next, from_fn},
        response::IntoResponse,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    let (_, store, dir) = nodes.courier_url().await;
    let down = Arc::new(AtomicBool::new(false));
    let flag = down.clone();
    let url = glass_node::testing::spawn_courier_with(store.clone(), |router| {
        router.layer(from_fn(move |request: Request, next: Next| {
            let flag = flag.clone();
            async move {
                if flag.load(Ordering::SeqCst) {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                next.run(request).await
            }
        }))
    })
    .await;
    (url, store, dir, down)
}

#[tokio::test]
async fn failed_rotation_keeps_collecting_the_still_advertised_courier() {
    use std::sync::atomic::Ordering;

    let (nodes, old_store, old_dir, network) = contact_fixture().await;
    let old_url = network.courier.clone();
    let (bob_url, bob_dir, bob_down) = rotation_outage_courier(&nodes).await;
    let (new_url, _, new_dir) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&Network {
        courier: Some(bob_url),
        ..network
    })
    .await;
    let (alice_id, bob_id) = befriend(&mut alice, &mut bob).await;
    bob_down.store(true, Ordering::SeqCst);

    alice
        .set_contacts_courier(Some(alice_id), Some(new_url))
        .await
        .unwrap();
    assert_eq!(alice.contact(alice_id).unwrap().told, old_url);
    assert!(matches!(
        alice.new_contact_card(alice_id).await,
        Err(Error::Courier(_))
    ));
    assert_eq!(alice.contact(alice_id).unwrap().told, old_url);

    let card = bob.contact_card(bob_id).unwrap();
    assert_eq!(card.courier, old_url);
    bob.mint(Value(10)).await.unwrap();
    let paid = bob
        .pay(
            vec![recipient(&card, Some(1), None)],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(paid.deliveries[0].1.is_ok());
    assert_eq!(old_store.list(&card.mailbox(), 0).unwrap().len(), 1);
    assert_eq!(alice.receive(Origin::Courier).await.unwrap().pending, 1);
    assert!(old_store.list(&card.mailbox(), 0).unwrap().is_empty());

    for dir in [old_dir, bob_dir, new_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn replace_a_down_acknowledgement_courier_and_confirm_via_a_request() {
    use std::sync::atomic::Ordering;

    let (nodes, _, bob_dir, network) = contact_fixture().await;
    let (old_url, old_dir, old_down) = rotation_outage_courier(&nodes).await;
    let (new_url, new_store, new_dir) = nodes.courier_url().await;
    let mut alice = fresh_wallet(&Network {
        courier: Some(old_url),
        ..network.clone()
    })
    .await;
    let mut bob = fresh_wallet(&network).await;
    let (alice_id, bob_id) = befriend(&mut alice, &mut bob).await;
    alice.new_contact_card(alice_id).await.unwrap();
    let index = alice.contact(alice_id).unwrap().my_card();
    let address = alice.opening_at(index).unwrap().mailbox();

    // Bob learns the new card but cannot post its acknowledgement.
    old_down.store(true, Ordering::SeqCst);
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.contact_card(bob_id).unwrap().mailbox(), address);
    alice
        .set_contacts_courier(Some(alice_id), Some(new_url.clone()))
        .await
        .unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.contact_card(bob_id).unwrap().courier, Some(new_url));

    // The exact replay can now elicit an ACK at the replacement courier.
    // Simulate that ACK being lost too, then use authenticated traffic.
    bob.receive(Origin::Courier).await.unwrap();
    let acks = new_store.list(&address, 0).unwrap();
    assert!(!acks.is_empty());
    for ack in acks {
        new_store.delete(&address, &ack.id, 0).unwrap();
    }
    bob.send_contact_request(bob_id, Some(Value(1)), None)
        .await
        .unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.requests().len(), 1);
    alice.new_contact_card(alice_id).await.unwrap();
    assert_ne!(alice.contact(alice_id).unwrap().my_card(), index);

    for dir in [old_dir, bob_dir, new_dir] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[derive(Clone, Default)]
struct RotationTestStorage {
    stored: Arc<MemoryStorage>,
    writes: Arc<std::sync::atomic::AtomicUsize>,
    fail_after_write: Arc<std::sync::atomic::AtomicUsize>,
}

impl Storage for RotationTestStorage {
    fn load(
        &self,
    ) -> glass_wallet::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
    > {
        self.stored.load()
    }

    fn save<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
    {
        use std::sync::atomic::Ordering;
        Box::pin(async move {
            self.stored.save(bytes).await?;
            let write = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_after_write.load(Ordering::SeqCst) == write {
                return Err(std::io::Error::other("controlled ambiguous storage write").into());
            }
            Ok(())
        })
    }

    fn describe(&self) -> String {
        self.stored.describe()
    }
}

#[tokio::test]
async fn rotation_reuses_the_staged_address_after_an_ambiguous_save() {
    use std::sync::atomic::Ordering;

    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alice_id, bob_id) = befriend(&mut alice, &mut bob).await;
    let bob_card = alice.contact_card(alice_id).unwrap();
    let storage = RotationTestStorage::default();
    storage
        .stored
        .save(&alice.wallet().to_keyfile())
        .await
        .unwrap();
    // Issuing the address saves first. Fail only after the rotation record
    // itself has been written.
    storage.fail_after_write.store(2, Ordering::SeqCst);
    let mut alice = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();

    assert!(matches!(
        alice.new_contact_card(alice_id).await,
        Err(Error::Storage(_))
    ));
    let durable = open_saved_wallet(network, &storage.load().await.unwrap().unwrap()).await;
    let index = durable.contact(alice_id).unwrap().my_card();
    assert_eq!(alice.contact(alice_id).unwrap().my_card(), index);
    assert!(courier.list(&bob_card.mailbox(), 0).unwrap().is_empty());

    alice.new_contact_card(alice_id).await.unwrap();
    assert_eq!(storage.writes.load(Ordering::SeqCst), 3);
    assert_eq!(alice.contact(alice_id).unwrap().my_card(), index);
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        bob.contact_card(bob_id).unwrap().mailbox(),
        alice.opening_at(index).unwrap().mailbox()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn replaying_a_durably_applied_rotation_does_not_write_the_wallet_again() {
    use std::sync::atomic::Ordering;

    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alice_id, _) = befriend(&mut alice, &mut bob).await;
    let storage = RotationTestStorage::default();
    storage
        .stored
        .save(&bob.wallet().to_keyfile())
        .await
        .unwrap();
    let mut bob = WalletService::open(
        network,
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    alice.new_contact_card(alice_id).await.unwrap();
    let address = alice
        .opening_at(alice.contact(alice_id).unwrap().my_card())
        .unwrap()
        .mailbox();
    bob.receive(Origin::Courier).await.unwrap();
    let saved = storage.writes.load(Ordering::SeqCst);
    assert_eq!(saved, 1);
    let [ack] = &courier.list(&address, 0).unwrap()[..] else {
        panic!("one acknowledgement");
    };
    courier.delete(&address, &ack.id, 0).unwrap();

    alice.new_contact_card(alice_id).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(courier.list(&address, 0).unwrap().len(), 1);
    assert_eq!(storage.writes.load(Ordering::SeqCst), saved);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn rotation_reopen_confirms_ambiguous_staging_before_post() {
    use std::sync::atomic::Ordering;

    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alice_id, _) = befriend(&mut alice, &mut bob).await;
    let bob_card = alice.contact_card(alice_id).unwrap();
    let storage = RotationTestStorage::default();
    storage
        .stored
        .save(&alice.wallet().to_keyfile())
        .await
        .unwrap();
    storage.fail_after_write.store(2, Ordering::SeqCst);

    let mut alice = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    assert!(matches!(
        alice.new_contact_card(alice_id).await,
        Err(Error::Storage(_))
    ));
    assert!(courier.list(&bob_card.mailbox(), 0).unwrap().is_empty());

    // The next process can read the renamed keyfile even though its final
    // directory sync failed.
    drop(alice);
    let mut alice = WalletService::open(
        network,
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    storage.fail_after_write.store(3, Ordering::SeqCst);
    assert!(matches!(
        alice.new_contact_card(alice_id).await,
        Err(Error::Storage(_))
    ));
    assert!(courier.list(&bob_card.mailbox(), 0).unwrap().is_empty());
    let revision = alice.wallet().revision();
    alice.new_contact_card(alice_id).await.unwrap();
    assert_eq!(alice.wallet().revision(), revision);
    assert_eq!(courier.list(&bob_card.mailbox(), 0).unwrap().len(), 1);
    assert_eq!(storage.writes.load(Ordering::SeqCst), 4);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn rotation_reopen_confirms_ambiguous_completion_before_consuming_the_ack() {
    use std::sync::atomic::Ordering;

    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alice_id, _) = befriend(&mut alice, &mut bob).await;
    alice.new_contact_card(alice_id).await.unwrap();
    let rotated = alice
        .opening_at(alice.contact(alice_id).unwrap().my_card())
        .unwrap()
        .mailbox();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(courier.list(&rotated, 0).unwrap().len(), 1);

    let storage = RotationTestStorage::default();
    storage
        .stored
        .save(&alice.wallet().to_keyfile())
        .await
        .unwrap();
    let open = || {
        WalletService::open(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage.clone()),
        )
    };
    let fail_next_write = || {
        let next = storage.writes.load(Ordering::SeqCst) + 1;
        storage.fail_after_write.store(next, Ordering::SeqCst);
    };

    // The save that completes the rotation is written but reports failure:
    // the acknowledgement stays at the courier.
    let mut alice = open().await.unwrap();
    fail_next_write();
    assert!(matches!(
        alice.receive(Origin::Courier).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(courier.list(&rotated, 0).unwrap().len(), 1);

    // The next process reads the completed rotation. It must not delete the
    // acknowledgement before a save of that state has succeeded.
    drop(alice);
    let mut alice = open().await.unwrap();
    fail_next_write();
    assert!(matches!(
        alice.receive(Origin::Courier).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(courier.list(&rotated, 0).unwrap().len(), 1);

    let revision = alice.wallet().revision();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.wallet().revision(), revision);
    assert!(courier.list(&rotated, 0).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A message to the card applied from a peer's rotation acts as an
/// acknowledgement there, so a reopened wallet confirms the applied state
/// before a cancellation goes out.
#[tokio::test]
async fn rotation_reopen_confirms_applied_state_before_a_cancellation() {
    use std::sync::atomic::Ordering;

    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alice_id, bob_id) = befriend(&mut alice, &mut bob).await;
    alice.new_contact_card(alice_id).await.unwrap();
    let rotated = alice
        .opening_at(alice.contact(alice_id).unwrap().my_card())
        .unwrap()
        .mailbox();
    bob.receive(Origin::Courier).await.unwrap();
    let request = bob
        .send_contact_request(bob_id, Some(Value(1)), None)
        .await
        .unwrap();
    let posted = courier.list(&rotated, 0).unwrap().len();

    let storage = RotationTestStorage::default();
    storage
        .stored
        .save(&bob.wallet().to_keyfile())
        .await
        .unwrap();
    let mut bob = WalletService::open(
        network,
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    storage.fail_after_write.store(1, Ordering::SeqCst);
    let hash = request.request_hash().unwrap();
    assert!(matches!(
        bob.cancel_contact_request(bob_id, hash).await,
        Err(Error::Storage(_))
    ));
    assert_eq!(courier.list(&rotated, 0).unwrap().len(), posted);

    let revision = bob.wallet().revision();
    bob.cancel_contact_request(bob_id, hash).await.unwrap();
    // Only the saved outcome of the cancelled request is new; the rotation
    // was confirmed by the failed attempt.
    assert_eq!(bob.wallet().revision(), revision + 1);
    assert_eq!(storage.writes.load(Ordering::SeqCst), 3);
    assert_eq!(courier.list(&rotated, 0).unwrap().len(), posted + 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A reopened wallet confirms loaded rotation state only where a step
/// depends on it: a completed rotation of its own card costs an ordinary
/// message no extra save.
#[tokio::test]
async fn a_completed_rotation_costs_no_extra_save_after_reopen() {
    use std::sync::atomic::Ordering;

    let (_nodes, _courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alice_id, _) = befriend(&mut alice, &mut bob).await;
    alice.new_contact_card(alice_id).await.unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();

    {
        let (wallet, id) = (&alice, alice_id);
        let storage = RotationTestStorage::default();
        storage
            .stored
            .save(&wallet.wallet().to_keyfile())
            .await
            .unwrap();
        let mut reopened = WalletService::open(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage.clone()),
        )
        .await
        .unwrap();
        let revision = reopened.wallet().revision();
        reopened
            .send_contact_request(id, Some(Value(1)), None)
            .await
            .unwrap();
        // Every write is a counted revision: none only re-confirms.
        assert_eq!(
            storage.writes.load(Ordering::SeqCst) as u64,
            reopened.wallet().revision() - revision
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn rotation_reopen_confirms_ambiguous_apply_before_ack() {
    use std::sync::atomic::Ordering;

    let (_nodes, courier, dir, network) = contact_fixture().await;
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alice_id, _) = befriend(&mut alice, &mut bob).await;
    let storage = RotationTestStorage::default();
    storage
        .stored
        .save(&bob.wallet().to_keyfile())
        .await
        .unwrap();
    storage.fail_after_write.store(1, Ordering::SeqCst);
    let mut bob = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    alice.new_contact_card(alice_id).await.unwrap();
    let rotated = alice
        .opening_at(alice.contact(alice_id).unwrap().my_card())
        .unwrap()
        .mailbox();

    assert!(matches!(
        bob.receive(Origin::Courier).await,
        Err(Error::Storage(_))
    ));
    assert!(courier.list(&rotated, 0).unwrap().is_empty());

    drop(bob);
    let mut bob = WalletService::open(
        network,
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    storage.fail_after_write.store(2, Ordering::SeqCst);
    assert!(matches!(
        bob.receive(Origin::Courier).await,
        Err(Error::Storage(_))
    ));
    assert!(courier.list(&rotated, 0).unwrap().is_empty());
    let revision = bob.wallet().revision();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(bob.wallet().revision(), revision);
    assert_eq!(courier.list(&rotated, 0).unwrap().len(), 1);
    assert_eq!(storage.writes.load(Ordering::SeqCst), 3);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_wallet_backup_does_not_lose_contact_rotations_to_a_stale_copy() {
    let (_nodes, _courier, dir, mut network) = contact_fixture().await;
    network.backup = network.courier.clone();
    let mut alice = fresh_wallet(&network).await;
    let mut bob = fresh_wallet(&network).await;
    let (alice_id, bob_id) = befriend(&mut alice, &mut bob).await;
    let mut stale_alice = open_saved_wallet(network.clone(), &alice.wallet().to_keyfile()).await;
    let mut stale_bob = open_saved_wallet(network.clone(), &bob.wallet().to_keyfile()).await;

    alice.new_contact_card(alice_id).await.unwrap();
    let rotated_index = alice.contact(alice_id).unwrap().my_card();
    let rotated_address = alice.address_at(rotated_index).unwrap();
    bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        bob.contact_card(bob_id).unwrap().opening.address(),
        rotated_address
    );
    alice.back_up().await.unwrap();
    bob.back_up().await.unwrap();

    // The stale copy issues the same deterministic address, but it has no
    // assignment for that address to Bob and no record of the rotation.
    assert_eq!(stale_alice.new_address().await.unwrap(), rotated_address);
    while stale_alice.wallet().revision() <= alice.wallet().revision() {
        stale_alice.new_address().await.unwrap();
    }
    assert!(matches!(
        stale_alice.back_up().await,
        Err(Error::BackupConflict)
    ));

    // The recipient's stale copy cannot discard the peer card it acknowledged.
    while stale_bob.wallet().revision() <= bob.wallet().revision() {
        stale_bob.new_address().await.unwrap();
    }
    assert!(matches!(
        stale_bob.back_up().await,
        Err(Error::BackupConflict)
    ));

    // An acknowledged copy and then a new rotation can advance the backup.
    let mut later = open_saved_wallet(network.clone(), &alice.wallet().to_keyfile()).await;
    later.receive(Origin::Courier).await.unwrap();
    assert!(alice.wallet().precedes(later.wallet()));
    later.back_up().await.unwrap();
    while alice.wallet().revision() <= later.wallet().revision() {
        alice.new_address().await.unwrap();
    }
    assert!(matches!(alice.back_up().await, Err(Error::BackupConflict)));

    let mut later = open_saved_wallet(network, &later.wallet().to_keyfile()).await;
    later.new_contact_card(alice_id).await.unwrap();
    assert_ne!(later.contact(alice_id).unwrap().my_card(), rotated_index);
    later.back_up().await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

/// A publisher on this consensus that never answers `hang`, one of
/// `/status` and `/tx`: a `pay` asking it waits until it is dropped, as a
/// process killed there stops.
async fn hanging_publisher(hang: &'static str) -> String {
    let status = async move || {
        if hang == "/status" {
            std::future::pending::<()>().await;
        }
        axum::Json(PublisherStatus {
            consensus_version: CONSENSUS.version,
            pending: 0,
            uniqueness_window: CONSENSUS.uniqueness_window,
            max_anchor_age: CONSENSUS.max_anchor_age,
            sequencing: CONSENSUS.sequencing,
            root: None,
        })
    };
    let router = axum::Router::new()
        .route("/status", axum::routing::get(status))
        .route(
            "/tx",
            axum::routing::post(async || std::future::pending::<()>().await),
        );
    spawn_router(router).await
}

/// Alice, holding 10 and kept in the returned storage, after a `pay` of 1
/// that was stopped while the publisher's `hang` (see [`hanging_publisher`])
/// went unanswered; and the recipients of that `pay`, to pay again.
async fn killed_pay(nodes: &Nodes, hang: &'static str) -> (Arc<MemoryStorage>, Vec<Recipient>) {
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10)).await.unwrap();
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    let recipients = vec![recipient(&to, Some(1), Some(Destination::FileDownload))];
    let stored = Arc::new(MemoryStorage::new());
    stored.save(&funded.wallet().to_keyfile()).await.unwrap();
    let mut alice = WalletService::open(
        Network {
            publisher: hanging_publisher(hang).await,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    let killed = tokio::time::timeout(
        Duration::from_millis(500),
        alice.pay(recipients.clone(), Duration::from_secs(60), |_| async {}),
    )
    .await;
    assert!(killed.is_err(), "the pay was still waiting when stopped");
    (stored, recipients)
}

/// The wallet as `stored` holds it.
async fn stored_wallet(stored: &MemoryStorage) -> glass_wallet::Wallet {
    glass_wallet::Wallet::from_keyfile(&stored.load().await.unwrap().unwrap()).unwrap()
}

/// Give `nodes` a bridge, at depth 1 and with the default policy.
async fn add_bridge(nodes: &mut Nodes) {
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig};

    let bridge_key = BridgeKey::new(SecretKey::from_slice(&[3u8; 32]).unwrap());
    let bridge = Arc::new(
        Bridge::open(
            BridgeConfig {
                lightning: LIGHTNING_URL.into(),
                key: bridge_key.clone(),
                receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
                ),
                depth: 1,
                policy: WithdrawalPolicy::default(),
            },
            nodes.vrpc.clone(),
            nodes.index.clone(),
            None,
        )
        .await
        .unwrap(),
    );
    nodes.network.withdraw = Some(spawn_router(glass_node::bridge::router(bridge)).await);
}

/// Alice, holding 10 000 and kept in the returned storage, after a
/// `withdraw` of 2 000 to `p2wpkh(1)` with a token, stopped while the
/// publisher's `hang` (see [`hanging_publisher`]) went unanswered. A bridge
/// is added to `nodes` for it.
async fn killed_withdraw(nodes: &mut Nodes, hang: &'static str) -> (Arc<MemoryStorage>, Vec<u8>) {
    add_bridge(nodes).await;
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10_000)).await.unwrap();
    let stored = Arc::new(MemoryStorage::new());
    stored.save(&funded.wallet().to_keyfile()).await.unwrap();
    let mut alice = WalletService::open(
        Network {
            publisher: hanging_publisher(hang).await,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    let token = vec![7u8; 146];
    let killed = tokio::time::timeout(
        Duration::from_millis(500),
        alice.withdraw_with(
            p2wpkh(1),
            Value(2_000),
            Some(token.clone()),
            Duration::from_secs(60),
            |_| async {},
        ),
    )
    .await;
    assert!(
        killed.is_err(),
        "the withdraw was still waiting when stopped"
    );
    (stored, token)
}

/// A `withdraw` killed after its coin was saved and before anything was
/// signed leaves a coin, with its opening, that no sigil covers. The next
/// open unmakes it with the opening and the token, so the same `withdraw`
/// made again is not a reused script and withdraws once.
#[tokio::test]
async fn a_withdraw_killed_before_signing_is_unmade_and_withdrawn_once_when_repeated() {
    let mut nodes = Nodes::start().await;
    let (stored, token) = killed_withdraw(&mut nodes, "/status").await;
    let left = stored_wallet(&stored).await;
    assert_eq!(left.interrupted_payment(), Some(&[0][..]));
    assert_eq!(left.sent_coins().len(), glass_core::parameters::SEND_SLOTS);
    assert_eq!(left.withdrawals().len(), 1);
    assert!(left.used_withdrawal_token(&token));
    assert!(!left.ratchet_pending());
    assert_eq!(left.balance(), Value(8_000));

    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    assert_eq!(alice.balance(), Value(10_000));
    assert!(alice.history().is_empty());
    assert!(alice.wallet().sent_coins().is_empty());
    assert!(alice.withdrawals().is_empty());
    assert_eq!(alice.wallet().withdrawn_to(&p2wpkh(1)), None);
    assert!(!alice.wallet().used_withdrawal_token(&token));

    let withdrawn = alice
        .withdraw_with(
            p2wpkh(1),
            Value(2_000),
            Some(token.clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert_eq!(withdrawn.id, 0);
    assert!(withdrawn.acknowledged.is_some());
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    // One coin was finalised, and the wallet as stored says the same.
    let after = stored_wallet(&stored).await;
    assert_eq!(after.sent_coins().len(), glass_core::parameters::SEND_SLOTS);
    assert_eq!(after.finalised_coins().count(), 1);
    assert_eq!(after.withdrawals().len(), 1);
    assert_eq!(after.balance(), Value(8_000));
    assert_eq!(after.interrupted_payment(), None);
}

/// A `withdraw` whose publication fails before anything is signed keeps its
/// coin and says so. If the save that drops the attempt's record then fails
/// too, storage still holds the record and a reopened wallet unmakes the
/// coin: the withdrawal is unmade here as well and the failure is an
/// ordinary one, so the caller is not told of a withdrawal a reload does
/// not have, and its token is not counted as used.
#[tokio::test]
async fn a_withdraw_whose_record_cannot_be_dropped_is_unmade_as_a_reopen_would() {
    use std::sync::atomic::{AtomicBool, Ordering};

    // Refuses, while armed, to save a withdrawal with no attempt recorded
    // and nothing signed: the save that drops the record.
    #[derive(Clone, Default)]
    struct KeepRecord {
        inner: Arc<MemoryStorage>,
        armed: Arc<AtomicBool>,
    }
    impl Storage for KeepRecord {
        fn load(
            &self,
        ) -> glass_wallet::transport::BoxFuture<
            '_,
            Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
        > {
            self.inner.load()
        }
        fn save<'a>(
            &'a self,
            bytes: &'a [u8],
        ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
        {
            Box::pin(async move {
                let wallet = glass_wallet::Wallet::from_keyfile(bytes).unwrap();
                if self.armed.load(Ordering::SeqCst)
                    && !wallet.withdrawals().is_empty()
                    && wallet.interrupted_payment().is_none()
                    && !wallet.ratchet_pending()
                {
                    return Err(std::io::Error::other("controlled save failure").into());
                }
                self.inner.save(bytes).await
            })
        }
        fn describe(&self) -> String {
            "controlled storage".into()
        }
    }

    let mut nodes = Nodes::start().await;
    add_bridge(&mut nodes).await;
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10_000)).await.unwrap();
    let storage = KeepRecord::default();
    storage
        .inner
        .save(&funded.wallet().to_keyfile())
        .await
        .unwrap();
    // A publisher that cannot say what consensus it runs: publication
    // fails before the wallet signs.
    let failing = spawn_router(axum::Router::new().route(
        "/status",
        axum::routing::get(async || axum::http::StatusCode::SERVICE_UNAVAILABLE),
    ))
    .await;
    let mut alice = WalletService::open(
        Network {
            publisher: failing,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    let token = vec![7u8; 146];
    let withdraw = async |alice: &mut WalletService| {
        alice
            .withdraw_with(
                p2wpkh(1),
                Value(2_000),
                Some(token.clone()),
                Duration::ZERO,
                |_| async {},
            )
            .await
    };

    // The record is dropped: the coin stays, unsigned, and is named.
    let kept = withdraw(&mut alice).await;
    assert!(
        matches!(kept, Err(Error::WithdrawalAfterSpend { id: 0, .. })),
        "{kept:?}"
    );
    assert_eq!(alice.withdrawals().len(), 1);
    assert!(!alice.ratchet_pending());
    let stored = stored_wallet(&storage.inner).await;
    assert_eq!(stored.withdrawals().len(), 1);
    assert_eq!(stored.interrupted_payment(), None);

    // The record cannot be dropped: unmade, and the failure names no
    // withdrawal. (The reuse override: the first withdrawal stands.)
    storage.armed.store(true, Ordering::SeqCst);
    let unmade = alice
        .withdraw_reusing_script(
            p2wpkh(1),
            Value(2_000),
            Some(vec![8u8; 146]),
            Duration::ZERO,
            |_| async {},
        )
        .await;
    assert!(
        matches!(&unmade, Err(e) if !matches!(e, Error::WithdrawalAfterSpend { .. })),
        "{unmade:?}"
    );
    assert_eq!(alice.withdrawals().len(), 1);
    assert_eq!(alice.history().len(), 1);
    assert_eq!(alice.balance(), Value(8_000));
    assert!(!alice.wallet().used_withdrawal_token(&[8u8; 146]));
    assert_eq!(alice.wallet().interrupted_payment(), None);
    // Storage holds the second coin with its record, and a reopened wallet
    // unmakes it too.
    let stored = stored_wallet(&storage.inner).await;
    assert_eq!(stored.withdrawals().len(), 2);
    assert_eq!(stored.interrupted_payment(), Some(&[1][..]));
    drop(alice);
    storage.armed.store(false, Ordering::SeqCst);
    let reopened = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    assert_eq!(reopened.withdrawals().len(), 1);
    assert_eq!(reopened.balance(), Value(8_000));
    assert!(!reopened.wallet().used_withdrawal_token(&[8u8; 146]));
}

/// A `withdraw` killed after its sigil was signed and saved stands: the
/// coin and its opening are never unmade, and the next `withdraw` is
/// refused once, naming it, so repeating the command does not withdraw a
/// second time unasked. The withdrawal made then is published and claimed.
#[tokio::test]
async fn a_withdraw_killed_after_signing_stands_and_is_not_repeated_silently() {
    let mut nodes = Nodes::start().await;
    let (stored, token) = killed_withdraw(&mut nodes, "/tx").await;
    let left = stored_wallet(&stored).await;
    assert_eq!(left.interrupted_payment(), Some(&[0][..]));
    let signed = *left
        .pending_sigil()
        .expect("signed and saved before submission");

    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    assert_eq!(alice.wallet().pending_sigil(), Some(&signed));
    assert_eq!(alice.withdrawals().len(), 1);
    assert!(alice.wallet().used_withdrawal_token(&token));
    // Refused whatever it is to: the interrupted one is named first. This
    // call made nothing; the interrupted payment stands, as its own.
    let refused = alice
        .withdraw(p2wpkh(2), Value(2_000), Duration::ZERO, |_| async {})
        .await;
    assert_eq!(
        refused.as_ref().err().map(Error::payment_outcome),
        Some(PaymentOutcome::NotMade)
    );
    assert!(matches!(
        refused,
        Err(Error::PaymentInterrupted { ids }) if ids == [0]
    ));
    assert_eq!(alice.history().len(), 1);
    assert_eq!(alice.wallet().pending_sigil(), Some(&signed));
    assert_eq!(stored_wallet(&stored).await.interrupted_payment(), None);
    // Told once; the same script again is then a reuse, and still made
    // nothing.
    assert!(matches!(
        alice
            .withdraw(p2wpkh(1), Value(2_000), Duration::ZERO, |_| async {})
            .await,
        Err(Error::WithdrawalScriptReused { payment: 0 })
    ));
    assert_eq!(alice.history().len(), 1);

    // The withdrawal made then is published, claimed and lands.
    let sent = alice.publish().await.unwrap();
    assert!(sent.resubmitted);
    assert_eq!(sent.nullifier, signed.nullifier());
    assert!(alice.claim_withdrawal(0).await.unwrap().new);
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    assert_eq!(alice.balance(), Value(8_000));
    assert_eq!(alice.wallet().finalised_coins().count(), 1);
    assert!(alice.withdrawals()[0].claimed());
}

/// Storage that fails every save of a wallet `when` picks out, writing it
/// first if `write_first`, and, if `unreadable_after`, every load after
/// such a failure.
#[derive(Clone)]
struct Faulty {
    inner: Arc<MemoryStorage>,
    when: fn(&glass_wallet::Wallet) -> bool,
    write_first: bool,
    unreadable_after: bool,
    tripped: Arc<std::sync::atomic::AtomicBool>,
}

impl Faulty {
    fn new(
        inner: Arc<MemoryStorage>,
        when: fn(&glass_wallet::Wallet) -> bool,
        write_first: bool,
        unreadable_after: bool,
    ) -> Self {
        Self {
            inner,
            when,
            write_first,
            unreadable_after,
            tripped: Arc::default(),
        }
    }
}

impl Storage for Faulty {
    fn load(
        &self,
    ) -> glass_wallet::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
    > {
        Box::pin(async move {
            if self.unreadable_after && self.tripped.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(std::io::Error::other("controlled read failure").into());
            }
            self.inner.load().await
        })
    }
    fn save<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
    {
        Box::pin(async move {
            if (self.when)(&glass_wallet::Wallet::from_keyfile(bytes).unwrap()) {
                self.tripped
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                if self.write_first {
                    self.inner.save(bytes).await?;
                }
                return Err(std::io::Error::other("controlled save failure").into());
            }
            self.inner.save(bytes).await
        })
    }
    fn describe(&self) -> String {
        "faulty storage".into()
    }
}

/// A withdraw refused because an earlier one was cut short after signing
/// says so even when the save that clears the earlier one's record reports
/// an error after writing it: the refusal made nothing, and the earlier
/// withdrawal stands, so the caller must not be offered a plain retry.
#[tokio::test]
async fn a_refusal_over_an_interrupted_withdrawal_survives_a_failed_save() {
    let mut nodes = Nodes::start().await;
    let (stored, _) = killed_withdraw(&mut nodes, "/tx").await;
    let storage = Faulty::new(
        stored.clone(),
        |w| w.ratchet_pending() && w.interrupted_payment().is_none(),
        true,
        false,
    );
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    assert!(matches!(
        alice
            .withdraw(p2wpkh(2), Value(2_000), Duration::ZERO, |_| async {})
            .await,
        Err(Error::PaymentInterrupted { ids }) if ids == [0]
    ));
    assert_eq!(alice.history().len(), 1);
    // The save that drops the record reported failure, so the running
    // wallet keeps it, though storage was written: the next call is refused
    // once more, still making nothing.
    assert_eq!(alice.wallet().interrupted_payment(), Some(&[0][..]));
}

/// A withdraw whose publication fails before signing, and whose record
/// cannot be dropped with storage then unreadable, does not say its coin was
/// made: a reload may unmake it. The outcome is uncertain, the coin is
/// unmade here as a reload with the record would, and its token is not
/// counted as used.
#[tokio::test]
async fn an_unsigned_withdraw_with_unreadable_storage_is_uncertain() {
    let mut nodes = Nodes::start().await;
    add_bridge(&mut nodes).await;
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10_000)).await.unwrap();
    let inner = Arc::new(MemoryStorage::new());
    inner.save(&funded.wallet().to_keyfile()).await.unwrap();
    let storage = Faulty::new(
        inner.clone(),
        |w| {
            !w.withdrawals().is_empty() && w.interrupted_payment().is_none() && !w.ratchet_pending()
        },
        false,
        true,
    );
    let failing = spawn_router(axum::Router::new().route(
        "/status",
        axum::routing::get(async || axum::http::StatusCode::SERVICE_UNAVAILABLE),
    ))
    .await;
    let mut alice = WalletService::open(
        Network {
            publisher: failing,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage),
    )
    .await
    .unwrap();
    let token = vec![7u8; 146];
    let outcome = alice
        .withdraw_with(
            p2wpkh(1),
            Value(2_000),
            Some(token.clone()),
            Duration::ZERO,
            |_| async {},
        )
        .await;
    assert!(
        matches!(outcome, Err(Error::PaymentOutcomeUncertain)),
        "{outcome:?}"
    );
    assert_eq!(
        outcome.as_ref().err().map(Error::payment_outcome),
        Some(PaymentOutcome::Unknown)
    );
    assert!(alice.withdrawals().is_empty());
    assert_eq!(alice.balance(), Value(10_000));
    assert!(!alice.wallet().used_withdrawal_token(&token));
    // Storage holds the coin with its record; a reopened wallet unmakes it.
    let reopened = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(inner)),
    )
    .await
    .unwrap();
    assert!(reopened.withdrawals().is_empty());
    assert!(!reopened.wallet().used_withdrawal_token(&token));
}

/// A withdraw whose last save wrote and then reported failure is uncertain,
/// and the withdrawal it unmade in the running wallet is saved so before
/// the balance is backed up: storage and the backup agree.
#[tokio::test]
async fn an_uncertain_withdraw_is_saved_unmade_before_a_backup() {
    let mut nodes = Nodes::start().await;
    add_bridge(&mut nodes).await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let network = Network {
        backup: Some(url),
        ..nodes.network.clone()
    };
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10_000)).await.unwrap();
    let storage = Stalling {
        inner: Arc::new(MemoryStorage::new()),
        when: |w| {
            !w.withdrawals().is_empty() && w.interrupted_payment().is_none() && !w.ratchet_pending()
        },
        on: OnSave::WriteThenFail,
        armed: Arc::new(true.into()),
        loads_stall: Arc::default(),
    };
    storage
        .inner
        .save(&funded.wallet().to_keyfile())
        .await
        .unwrap();
    let failing = spawn_router(axum::Router::new().route(
        "/status",
        axum::routing::get(async || axum::http::StatusCode::SERVICE_UNAVAILABLE),
    ))
    .await;
    let mut alice = WalletService::open(
        Network {
            publisher: failing,
            ..network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    let outcome = alice
        .withdraw(p2wpkh(1), Value(2_000), Duration::ZERO, |_| async {})
        .await;
    assert!(
        matches!(outcome, Err(Error::PaymentOutcomeUncertain)),
        "{outcome:?}"
    );
    assert!(alice.withdrawals().is_empty());
    storage
        .armed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    alice.back_up().await.unwrap();
    let reopened = open_saved_wallet(network, &storage.inner.load().await.unwrap().unwrap()).await;
    assert!(reopened.withdrawals().is_empty());
    assert_eq!(reopened.balance(), Value(10_000));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A caller that stops waiting on a `withdraw` after its coin is saved, and
/// goes on using the same service, has the unsigned withdrawal unmade first:
/// a later change is saved without it, and a reopen does not roll that
/// change back to the state before the withdrawal.
#[tokio::test]
async fn a_cancelled_withdraw_does_not_roll_back_a_later_change() {
    let mut nodes = Nodes::start().await;
    add_bridge(&mut nodes).await;
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10_000)).await.unwrap();
    let stored = Arc::new(MemoryStorage::new());
    stored.save(&funded.wallet().to_keyfile()).await.unwrap();
    let mut alice = WalletService::open(
        Network {
            publisher: hanging_publisher("/status").await,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    let cancelled = tokio::time::timeout(
        Duration::from_millis(500),
        alice.withdraw(
            p2wpkh(1),
            Value(2_000),
            Duration::from_secs(60),
            |_| async {},
        ),
    )
    .await;
    assert!(cancelled.is_err());
    assert!(alice.withdrawals().is_empty());
    assert_eq!(alice.balance(), Value(10_000));
    alice.mint(Value(5)).await.unwrap();
    let reopened = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored)),
    )
    .await
    .unwrap();
    assert_eq!(reopened.balance(), Value(10_005));
    assert!(reopened.withdrawals().is_empty());
}

/// A `pay` killed after its coins were saved and before anything was signed
/// leaves coins no sigil covers. The next open unmakes them, so the same
/// `pay` made again pays once, not both coins on one sigil.
#[tokio::test]
async fn a_pay_killed_before_signing_is_unmade_and_paid_once_when_repeated() {
    let mut nodes = Nodes::start().await;
    let (stored, recipients) = killed_pay(&nodes, "/status").await;
    let left = stored_wallet(&stored).await;
    assert_eq!(left.interrupted_payment(), Some(&[0][..]));
    assert_eq!(left.sent_coins().len(), glass_core::parameters::SEND_SLOTS);
    assert!(!left.ratchet_pending());
    assert_eq!(left.balance(), Value(9));

    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    assert_eq!(alice.balance(), Value(10));
    assert!(alice.history().is_empty());
    assert!(alice.wallet().sent_coins().is_empty());
    assert!(alice.wallet().revision() > left.revision());

    let paid = alice
        .pay(recipients, Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert_eq!(paid.ids, [0]);
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    // One coin was finalised, and the wallet as stored says the same.
    let after = stored_wallet(&stored).await;
    assert_eq!(after.sent_coins().len(), glass_core::parameters::SEND_SLOTS);
    assert_eq!(after.finalised_coins().count(), 1);
    assert_eq!(after.balance(), Value(9));
    assert_eq!(after.interrupted_payment(), None);
}

/// A `pay` killed before signing leaves its coin in the keyfile, and opening
/// unmakes it in memory only. The backup saves that first and uploads the
/// wallet without the coin: a restore has no payment, and once the session
/// has saved again, a fresh session opening the keyfile uploads over the
/// backup. (Uploading the keyfile as opened, a restore brought back the coin
/// and its debit, and the fresh session met `BackupConflict`.)
#[tokio::test]
async fn a_payment_unmade_on_opening_is_saved_before_it_is_backed_up() {
    let nodes = Nodes::start().await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let network = Network {
        backup: Some(url),
        ..nodes.network.clone()
    };
    let (stored, _) = killed_pay(&nodes, "/status").await;
    let left = stored_wallet(&stored).await;
    assert_eq!(left.interrupted_payment(), Some(&[0][..]));
    let words = left.mnemonic().unwrap().to_string();
    let open = || {
        WalletService::open(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(SavedPendingStorage(stored.clone())),
        )
    };
    let mut alice = open().await.unwrap();
    assert!(alice.history().is_empty());
    alice.back_up().await.unwrap();
    // Storage holds the wallet without the coin, and so does the backup.
    let saved = stored_wallet(&stored).await;
    assert_eq!(saved.interrupted_payment(), None);
    assert!(saved.sent_coins().is_empty());
    let restored = WalletService::restore(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
    )
    .await
    .unwrap();
    assert!(restored.history().is_empty());
    assert!(restored.wallet().sent_coins().is_empty());
    assert_eq!(restored.balance(), Value(10));
    // A later change, saved and not backed up: the next session reads the
    // backup and replaces it, an earlier state of what it opens.
    alice.set_app_data(b"later".to_vec()).await.unwrap();
    drop(alice);
    let mut next = open().await.unwrap();
    next.back_up().await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

/// A backup whose save of what memory holds fails uploads nothing: opened
/// with a `pay` killed before signing, the wallet has unmade the coin in
/// memory, and the backup's save of that fails, so the courier holds no
/// backup with the coin (uploaded from the keyfile as opened, a restore had
/// it). Once a save succeeds, the backup is the wallet without it.
#[tokio::test]
async fn a_backup_whose_save_fails_uploads_nothing() {
    let nodes = Nodes::start().await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let network = Network {
        backup: Some(url),
        ..nodes.network.clone()
    };
    let (stored, _) = killed_pay(&nodes, "/status").await;
    let words = stored_wallet(&stored).await.mnemonic().unwrap().to_string();
    let storage = FailNextSave {
        inner: stored.clone(),
        ..FailNextSave::default()
    };
    let mut alice = WalletService::open(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    storage
        .fail
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(alice.back_up().await, Err(Error::Storage(_))));
    let restore = || {
        WalletService::restore(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
            &words,
        )
    };
    assert!(matches!(restore().await, Err(Error::NoBackup)));
    alice.back_up().await.unwrap();
    let restored = restore().await.unwrap();
    assert!(restored.history().is_empty());
    assert_eq!(restored.balance(), Value(10));
    std::fs::remove_dir_all(dir).unwrap();
}

/// What [`Stalling`] does with a save it picks out.
#[derive(Clone, Copy)]
enum OnSave {
    /// Never finishes, having written nothing.
    Stall,
    /// Writes, then never finishes.
    WriteThenStall,
    /// Writes, then reports failure (as a keyfile renamed into place whose
    /// directory could not be synced).
    WriteThenFail,
}

/// Storage whose save of a wallet `when` picks out, while armed, does as
/// `on` says: a caller that stops waiting stops inside that save. While
/// `loads_stall` is set, every load never finishes.
#[derive(Clone)]
struct Stalling {
    inner: Arc<MemoryStorage>,
    when: fn(&glass_wallet::Wallet) -> bool,
    on: OnSave,
    armed: Arc<std::sync::atomic::AtomicBool>,
    loads_stall: Arc<std::sync::atomic::AtomicBool>,
}

impl Storage for Stalling {
    fn load(
        &self,
    ) -> glass_wallet::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
    > {
        Box::pin(async move {
            if self.loads_stall.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            self.inner.load().await
        })
    }
    fn save<'a>(
        &'a self,
        bytes: &'a [u8],
    ) -> glass_wallet::transport::BoxFuture<'a, Result<(), glass_wallet::storage::StorageError>>
    {
        Box::pin(async move {
            if self.armed.load(std::sync::atomic::Ordering::SeqCst)
                && (self.when)(&glass_wallet::Wallet::from_keyfile(bytes).unwrap())
            {
                if !matches!(self.on, OnSave::Stall) {
                    self.inner.save(bytes).await?;
                }
                if matches!(self.on, OnSave::WriteThenFail) {
                    return Err(std::io::Error::other("controlled sync failure").into());
                }
                std::future::pending::<()>().await;
            }
            self.inner.save(bytes).await
        })
    }
    fn describe(&self) -> String {
        "stalling storage".into()
    }
}

/// A caller that stops waiting on a `pay` while the save that drops its
/// record is still under way leaves the record on the running wallet:
/// an unsigned payment is unmade there, as a reopen of what storage holds
/// would, and is not published later by this service.
#[tokio::test]
async fn a_pay_stopped_inside_its_last_save_is_unmade_as_a_reopen_would() {
    let nodes = Nodes::start().await;
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10)).await.unwrap();
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    let inner = Arc::new(MemoryStorage::new());
    inner.save(&funded.wallet().to_keyfile()).await.unwrap();
    let storage = Stalling {
        inner: inner.clone(),
        when: |w| !w.sent_coins().is_empty() && w.interrupted_payment().is_none(),
        on: OnSave::Stall,
        armed: Arc::new(true.into()),
        loads_stall: Arc::default(),
    };
    // Publication fails before anything is signed.
    let failing = spawn_router(axum::Router::new().route(
        "/status",
        axum::routing::get(async || axum::http::StatusCode::SERVICE_UNAVAILABLE),
    ))
    .await;
    let mut alice = WalletService::open(
        Network {
            publisher: failing,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    let stopped = tokio::time::timeout(
        Duration::from_millis(500),
        alice.pay(
            vec![recipient(&to, Some(1), Some(Destination::FileDownload))],
            Duration::ZERO,
            |_| async {},
        ),
    )
    .await;
    assert!(stopped.is_err(), "stopped inside the last save");
    assert!(alice.history().is_empty());
    assert_eq!(alice.balance(), Value(10));
    // A later change is saved without the coin, and a reopen agrees.
    storage
        .armed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    alice.mint(Value(5)).await.unwrap();
    let reopened =
        open_saved_wallet(nodes.network.clone(), &inner.load().await.unwrap().unwrap()).await;
    assert!(reopened.history().is_empty());
    assert_eq!(reopened.balance(), Value(15));
}

/// A refusal over a `pay` cut short after it signed is not lost to a caller
/// that stops waiting while the save that records it is still under way:
/// the next `pay` is refused instead.
#[tokio::test]
async fn a_refusal_stopped_inside_its_save_is_made_again() {
    let nodes = Nodes::start().await;
    let (stored, recipients) = killed_pay(&nodes, "/tx").await;
    let storage = Stalling {
        inner: stored.clone(),
        when: |w| w.ratchet_pending() && w.interrupted_payment().is_none(),
        on: OnSave::Stall,
        armed: Arc::new(true.into()),
        loads_stall: Arc::default(),
    };
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    let stopped = tokio::time::timeout(
        Duration::from_millis(500),
        alice.pay(recipients.clone(), Duration::ZERO, |_| async {}),
    )
    .await;
    assert!(stopped.is_err(), "stopped inside the refusal's save");
    assert_eq!(alice.wallet().interrupted_payment(), Some(&[0][..]));
    storage
        .armed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        alice.pay(recipients, Duration::ZERO, |_| async {}).await,
        Err(Error::PaymentInterrupted { ids }) if ids == [0]
    ));
    assert_eq!(alice.history().len(), 1);
}

/// Alice, holding 10 and kept in `storage` over `inner`, with a publisher
/// that fails before anything is signed, and a request to pay.
async fn unsigned_failure(
    nodes: &Nodes,
    network: Network,
    on: OnSave,
) -> (WalletService, Stalling, PaymentRequest) {
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10)).await.unwrap();
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    let storage = Stalling {
        inner: Arc::new(MemoryStorage::new()),
        when: |w| !w.sent_coins().is_empty() && w.interrupted_payment().is_none(),
        on,
        armed: Arc::new(true.into()),
        loads_stall: Arc::default(),
    };
    storage
        .inner
        .save(&funded.wallet().to_keyfile())
        .await
        .unwrap();
    let failing = spawn_router(axum::Router::new().route(
        "/status",
        axum::routing::get(async || axum::http::StatusCode::SERVICE_UNAVAILABLE),
    ))
    .await;
    let alice = WalletService::open(
        Network {
            publisher: failing,
            ..network
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    (alice, storage, to)
}

/// A save that reports failure is never taken for a durable one, though
/// storage reads back what it wrote: a `pay` whose last save so failed is
/// uncertain, not a payment kept in the wallet.
#[tokio::test]
async fn a_pay_whose_last_save_is_not_confirmed_is_uncertain() {
    let nodes = Nodes::start().await;
    let (mut alice, _, to) =
        unsigned_failure(&nodes, nodes.network.clone(), OnSave::WriteThenFail).await;
    let paid = alice
        .pay(
            vec![recipient(&to, Some(1), Some(Destination::FileDownload))],
            Duration::ZERO,
            |_| async {},
        )
        .await;
    assert!(
        matches!(paid, Err(Error::PaymentOutcomeUncertain)),
        "{paid:?}"
    );
}

/// A caller that stops waiting on a `pay` after storage wrote the save that
/// drops its record, and before that save finished, has the payment unmade
/// in the running wallet, and saved so before the balance is backed up:
/// storage and the backup then agree with the running wallet.
#[tokio::test]
async fn a_pay_stopped_after_its_last_save_wrote_is_saved_unmade_before_a_backup() {
    let nodes = Nodes::start().await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let network = Network {
        backup: Some(url),
        ..nodes.network.clone()
    };
    let (mut alice, storage, to) =
        unsigned_failure(&nodes, network.clone(), OnSave::WriteThenStall).await;
    let stopped = tokio::time::timeout(
        Duration::from_millis(500),
        alice.pay(
            vec![recipient(&to, Some(1), Some(Destination::FileDownload))],
            Duration::ZERO,
            |_| async {},
        ),
    )
    .await;
    assert!(stopped.is_err(), "stopped inside the last save");
    assert!(alice.history().is_empty());
    // Storage holds the coin with no record, as written.
    let written = stored_wallet(&storage.inner).await;
    assert_eq!(written.history().len(), 1);
    assert_eq!(written.interrupted_payment(), None);
    storage
        .armed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    alice.back_up().await.unwrap();
    let reopened = open_saved_wallet(network, &storage.inner.load().await.unwrap().unwrap()).await;
    assert!(reopened.history().is_empty());
    assert_eq!(reopened.balance(), Value(10));
    std::fs::remove_dir_all(dir).unwrap();
}

/// Alice, holding 10, whose `pay` of 1 is stopped while the save of its
/// freshly signed sigil is under way, storage doing as `on` says; and her
/// storage, and the request she paid.
async fn pay_stopped_while_signing(
    nodes: &Nodes,
    on: OnSave,
) -> (WalletService, Stalling, PaymentRequest) {
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10)).await.unwrap();
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    let storage = Stalling {
        inner: Arc::new(MemoryStorage::new()),
        when: |w| w.ratchet_pending() && w.interrupted_payment().is_some(),
        on,
        armed: Arc::new(true.into()),
        loads_stall: Arc::default(),
    };
    storage
        .inner
        .save(&funded.wallet().to_keyfile())
        .await
        .unwrap();
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    let stopped = tokio::time::timeout(
        Duration::from_millis(500),
        alice.pay(
            vec![recipient(&to, Some(1), Some(Destination::FileDownload))],
            Duration::from_secs(60),
            |_| async {},
        ),
    )
    .await;
    assert!(stopped.is_err(), "stopped inside the signed sigil's save");
    assert_eq!(nodes.publisher.lock().await.pending(), 0);
    storage
        .armed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    (alice, storage, to)
}

/// A caller that stops waiting on a `pay` while the save of its freshly
/// signed sigil is under way leaves whether storage holds the sigil to be
/// read back by the next call. Not written, the sigil went nowhere: the
/// payment is unmade, and saved so, before that call goes on.
#[tokio::test]
async fn a_pay_stopped_before_its_sigil_was_written_is_unmade_by_the_next_call() {
    let nodes = Nodes::start().await;
    let (mut alice, storage, to) = pay_stopped_while_signing(&nodes, OnSave::Stall).await;
    // The next call: more than the balance, so it pays nothing itself.
    assert!(matches!(
        alice
            .pay(
                vec![recipient(&to, Some(100), Some(Destination::FileDownload))],
                Duration::ZERO,
                |_| async {},
            )
            .await,
        Err(Error::Balance(_))
    ));
    assert!(!alice.ratchet_pending());
    assert!(alice.history().is_empty());
    assert_eq!(alice.balance(), Value(10));
    let reopened = open_saved_wallet(
        nodes.network.clone(),
        &storage.inner.load().await.unwrap().unwrap(),
    )
    .await;
    assert!(reopened.history().is_empty());
    assert!(!reopened.ratchet_pending());
    assert_eq!(nodes.publisher.lock().await.pending(), 0);
}

/// A call that saves the wallet without paying settles a payment in doubt
/// first: issuing an address after a `pay` stopped before its sigil was
/// written unmakes the payment, and does not write the sigil itself.
#[tokio::test]
async fn an_address_issued_after_a_pay_stopped_before_its_sigil_was_written_unmakes_it() {
    let nodes = Nodes::start().await;
    let (mut alice, storage, _) = pay_stopped_while_signing(&nodes, OnSave::Stall).await;
    let issued = alice.wallet().addresses_issued();
    alice.new_address().await.unwrap();
    assert!(!alice.ratchet_pending());
    assert!(alice.history().is_empty());
    let stored = stored_wallet(&storage.inner).await;
    assert!(stored.pending_sigil().is_none());
    assert!(stored.history().is_empty());
    assert_eq!(stored.addresses_issued(), issued + 1);
    let _ = alice.publish().await;
    assert!(alice.history().is_empty());
    assert_eq!(alice.balance(), Value(10));
}

/// Contact settings settle a payment in doubt before they change: moving
/// the contacts' courier after a `pay` stopped before its sigil was written
/// unmakes the payment and saves the move, so the next request names the
/// courier storage holds.
#[tokio::test]
async fn a_courier_move_after_a_pay_stopped_before_its_sigil_was_written_unmakes_it() {
    let nodes = Nodes::start().await;
    let (mut alice, storage, _) = pay_stopped_while_signing(&nodes, OnSave::Stall).await;
    let (url, _courier, _dir) = nodes.courier_url().await;
    alice
        .set_contacts_courier(None, Some(url.clone()))
        .await
        .unwrap();
    assert!(alice.history().is_empty());
    let stored = stored_wallet(&storage.inner).await;
    assert!(stored.pending_sigil().is_none());
    assert!(stored.history().is_empty());
    assert_eq!(stored.contacts().courier(), Some(&url));
    let request = alice.new_request(None, None).await.unwrap();
    assert_eq!(request.courier.as_ref(), Some(&url));
}

/// A keyfile read back that does not decode does not say the sigil is
/// absent: the payment is left in doubt, not unmade, and the call fails
/// until storage can answer.
#[tokio::test]
async fn an_undecodable_read_back_leaves_a_stopped_pay_in_doubt() {
    let nodes = Nodes::start().await;
    let (mut alice, storage, _) = pay_stopped_while_signing(&nodes, OnSave::Stall).await;
    let held = storage.inner.load().await.unwrap().unwrap();
    storage.inner.save(b"not a keyfile").await.unwrap();
    assert!(matches!(
        alice.new_address().await,
        Err(Error::PaymentOutcomeUncertain)
    ));
    assert_eq!(alice.history().len(), 1);
    assert!(alice.ratchet_pending());
    storage.inner.save(&held).await.unwrap();
    alice.new_address().await.unwrap();
    assert!(alice.history().is_empty());
    assert!(
        stored_wallet(&storage.inner)
            .await
            .pending_sigil()
            .is_none()
    );
}

/// A caller that stops waiting while the next call reads storage back
/// leaves the question open: the call after settles it as the first would
/// have, and the sigil storage never held is not published.
#[tokio::test]
async fn a_settle_stopped_inside_its_read_is_settled_by_the_next_call() {
    let nodes = Nodes::start().await;
    let (mut alice, storage, _) = pay_stopped_while_signing(&nodes, OnSave::Stall).await;
    storage
        .loads_stall
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let stopped = tokio::time::timeout(Duration::from_millis(200), alice.publish()).await;
    assert!(stopped.is_err(), "stopped inside the read");
    storage
        .loads_stall
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let _ = alice.publish().await;
    assert!(alice.history().is_empty());
    assert_eq!(alice.balance(), Value(10));
    assert!(stored_wallet(&storage.inner).await.history().is_empty());
}

/// Written before the caller stopped, the sigil stands, as it would for a
/// reopened wallet: the next `pay` is refused once, naming the payment, and
/// `publish` sends that sigil.
#[tokio::test]
async fn a_pay_stopped_after_its_sigil_was_written_stands() {
    let nodes = Nodes::start().await;
    let (mut alice, storage, to) = pay_stopped_while_signing(&nodes, OnSave::WriteThenStall).await;
    let written = stored_wallet(&storage.inner).await;
    let signed = *written.pending_sigil().expect("written signed");
    assert!(matches!(
        alice
            .pay(
                vec![recipient(&to, Some(1), Some(Destination::FileDownload))],
                Duration::ZERO,
                |_| async {},
            )
            .await,
        Err(Error::PaymentInterrupted { ids }) if ids == [0]
    ));
    assert_eq!(alice.wallet().pending_sigil(), Some(&signed));
    assert_eq!(alice.history().len(), 1);
    let sent = alice.publish().await.unwrap();
    assert_eq!(sent.nullifier, signed.nullifier());
    assert_eq!(nodes.publisher.lock().await.pending(), 1);
    assert_eq!(
        stored_wallet(&storage.inner).await.pending_sigil(),
        Some(&signed)
    );
}

/// A wallet reopened with unsigned coins of a killed `pay` does not sign
/// for them when it is asked to publish, either.
#[tokio::test]
async fn publish_does_not_sign_for_a_pay_killed_before_signing() {
    let nodes = Nodes::start().await;
    let (stored, _) = killed_pay(&nodes, "/status").await;
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    alice.publish().await.unwrap();
    let after = stored_wallet(&stored).await;
    assert!(after.ratchet_pending());
    assert!(after.sent_coins().is_empty());
    assert_eq!(after.balance(), Value(10));
}

/// A `pay` killed after its sigil was signed and saved stands: its coins
/// are never unmade, and the next `pay` is refused once, naming them, so
/// repeating the command does not pay a second time unasked.
#[tokio::test]
async fn a_pay_killed_after_signing_stands_and_is_not_repeated_silently() {
    let mut nodes = Nodes::start().await;
    let (stored, recipients) = killed_pay(&nodes, "/tx").await;
    let left = stored_wallet(&stored).await;
    assert_eq!(left.interrupted_payment(), Some(&[0][..]));
    let signed = *left
        .pending_sigil()
        .expect("signed and saved before submission");

    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    assert_eq!(alice.wallet().pending_sigil(), Some(&signed));
    assert_eq!(alice.history().len(), 1);
    assert!(matches!(
        alice.pay(recipients.clone(), Duration::ZERO, |_| async {}).await,
        Err(Error::PaymentInterrupted { ids }) if ids == [0]
    ));
    // Nothing was made, the sigil is as it was signed, and it was told once.
    assert_eq!(alice.history().len(), 1);
    assert_eq!(alice.wallet().pending_sigil(), Some(&signed));
    assert_eq!(stored_wallet(&stored).await.interrupted_payment(), None);

    // The payment made then is published and lands as any other.
    let sent = alice.publish().await.unwrap();
    assert!(sent.resubmitted);
    assert_eq!(sent.nullifier, signed.nullifier());
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    assert_eq!(alice.balance(), Value(9));
    assert_eq!(alice.wallet().finalised_coins().count(), 1);

    // A `pay` asked for after that is a second payment, and goes ahead.
    alice
        .pay(recipients, Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert_eq!(alice.history().len(), 2);
}

/// `recipients`, each made under the intent beside it (none if `None`).
fn intended(recipients: &[Recipient], intents: &[Option<&str>]) -> Vec<Recipient> {
    recipients
        .iter()
        .zip(intents)
        .map(|(recipient, intent)| Recipient {
            intent: intent.map(str::to_string),
            note: None,
            ..recipient.clone()
        })
        .collect()
}

/// A payment made under an intent is not made again under it: a caller
/// that lost the answer and asks again is told what was paid, however many
/// payments were made since. An intent whose payment was unmade as
/// interrupted is free again, and pays once.
#[tokio::test]
async fn a_pay_asked_again_under_its_intent_is_not_made_twice() {
    let mut nodes = Nodes::start().await;
    let (stored, recipients) = killed_pay(&nodes, "/status").await;
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    let paid = alice
        .pay(
            intended(&recipients, &[Some("queued-1")]),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert_eq!(paid.ids, [0]);
    // Kept with the payment, as a reopened wallet shows.
    assert_eq!(
        stored_wallet(&stored).await.intent_payment("queued-1"),
        Some(0)
    );
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    // A batch naming it pays none of its recipients, and says which was paid.
    let batch = [recipients.clone(), recipients.clone()].concat();
    assert!(matches!(
        alice
            .pay(
                intended(&batch, &[Some("queued-2"), Some("queued-1")]),
                Duration::ZERO,
                |_| async {},
            )
            .await,
        Err(Error::IntentPaid { intents, ids }) if intents == ["queued-1"] && ids == [0]
    ));
    assert_eq!(alice.history().len(), 1);
    // Later payments under other intents do not free it.
    nodes.flush_and_scan().await;
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::Landed(_))
    ));
    let many: Vec<String> = (0..120).map(|i| format!("later-{i}")).collect();
    let many: Vec<Option<&str>> = many.iter().map(|id| Some(id.as_str())).collect();
    alice.mint(Value(200)).await.unwrap();
    for chunk in many.chunks(12) {
        let batch: Vec<Recipient> = (0..chunk.len()).flat_map(|_| recipients.clone()).collect();
        alice
            .pay(intended(&batch, chunk), Duration::ZERO, |_| async {})
            .await
            .unwrap();
        nodes.flush_and_scan().await;
        assert!(matches!(
            alice.ratchet().await,
            Ok(RatchetOutcome::Landed(_))
        ));
    }
    assert!(matches!(
        alice
            .pay(
                intended(&recipients, &[Some("queued-1")]),
                Duration::ZERO,
                |_| async {},
            )
            .await,
        Err(Error::IntentPaid { intents, .. }) if intents == ["queued-1"]
    ));
    // Another intent, or none, is another payment; an intent named twice,
    // or empty, is refused.
    let before = alice.history().len();
    alice
        .pay(
            intended(&recipients, &[Some("queued-2")]),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert_eq!(alice.history().len(), before + 1);
    for refused in [vec![Some("")], vec![Some("x"), Some("x")]] {
        let batch: Vec<Recipient> = refused.iter().flat_map(|_| recipients.clone()).collect();
        assert!(matches!(
            alice
                .pay(intended(&batch, &refused), Duration::ZERO, |_| async {})
                .await,
            Err(Error::InvalidIntent)
        ));
    }
}

/// A `pay` naming the intent of an earlier one cut short after it signed is
/// told the intent was paid; if its caller stops waiting while that is
/// saved, the record stays, and the next `pay` is refused instead.
#[tokio::test]
async fn an_intent_refusal_stopped_inside_its_save_is_made_again() {
    let nodes = Nodes::start().await;
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10)).await.unwrap();
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    let queued = intended(
        &[recipient(&to, Some(1), Some(Destination::FileDownload))],
        &[Some("queued-1")],
    );
    let storage = Stalling {
        inner: Arc::new(MemoryStorage::new()),
        when: |w| w.ratchet_pending() && w.interrupted_payment().is_none(),
        on: OnSave::Stall,
        armed: Arc::new(false.into()),
        loads_stall: Arc::default(),
    };
    storage
        .inner
        .save(&funded.wallet().to_keyfile())
        .await
        .unwrap();
    let mut alice = WalletService::open(
        Network {
            publisher: hanging_publisher("/tx").await,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    let killed = tokio::time::timeout(
        Duration::from_millis(500),
        alice.pay(queued.clone(), Duration::from_secs(60), |_| async {}),
    )
    .await;
    assert!(killed.is_err(), "cut short after signing");
    drop(alice);
    storage
        .armed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
    )
    .await
    .unwrap();
    let stopped = tokio::time::timeout(
        Duration::from_millis(500),
        alice.pay(queued, Duration::ZERO, |_| async {}),
    )
    .await;
    assert!(stopped.is_err(), "stopped inside the refusal's save");
    assert_eq!(alice.wallet().interrupted_payment(), Some(&[0][..]));
    storage
        .armed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        alice
            .pay(
                vec![recipient(&to, Some(1), Some(Destination::FileDownload))],
                Duration::ZERO,
                |_| async {},
            )
            .await,
        Err(Error::PaymentInterrupted { ids }) if ids == [0]
    ));
    assert_eq!(alice.history().len(), 1);
}

/// The intent of a `pay` killed before it signed goes with its coins.
#[tokio::test]
async fn an_unmade_payment_releases_its_intent() {
    let nodes = Nodes::start().await;
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10)).await.unwrap();
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    let recipients = intended(
        &[recipient(&to, Some(1), Some(Destination::FileDownload))],
        &[Some("queued-1")],
    );
    let stored = Arc::new(MemoryStorage::new());
    stored.save(&funded.wallet().to_keyfile()).await.unwrap();
    let mut alice = WalletService::open(
        Network {
            publisher: hanging_publisher("/status").await,
            ..nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    let killed = tokio::time::timeout(
        Duration::from_millis(500),
        alice.pay(recipients.clone(), Duration::from_secs(60), |_| async {}),
    )
    .await;
    assert!(killed.is_err());
    drop(alice);
    assert_eq!(
        stored_wallet(&stored).await.intent_payment("queued-1"),
        Some(0)
    );
    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    assert_eq!(alice.wallet().intent_payment("queued-1"), None);
    let paid = alice
        .pay(recipients, Duration::ZERO, |_| async {})
        .await
        .unwrap();
    assert_eq!(paid.ids, [0]);
    assert_eq!(alice.history().len(), 1);
}

/// A `pay` that returns, with a failure too, leaves no record of a payment
/// under way: its caller was told how the payment stands, so the coins a
/// zero-timeout `pay` keeps are still there, to be published, after a
/// reopen.
#[tokio::test]
async fn a_pay_that_returned_is_not_taken_for_an_interrupted_one() {
    let nodes = Nodes::start().await;
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10)).await.unwrap();
    let to = signed_request(&funded, None, None);
    let stored = Arc::new(MemoryStorage::new());
    stored.save(&funded.wallet().to_keyfile()).await.unwrap();
    let unreachable = Network {
        publisher: "http://127.0.0.1:1".into(),
        ..nodes.network.clone()
    };
    let mut alice = WalletService::open(
        unreachable,
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    let recipients = vec![recipient(&to, Some(1), Some(Destination::FileDownload))];
    assert!(matches!(
        alice.pay(recipients, Duration::ZERO, |_| async {}).await,
        Err(Error::PaymentAfterSpend { ids, .. }) if ids == [0]
    ));
    let left = stored_wallet(&stored).await;
    assert_eq!(left.interrupted_payment(), None);
    assert!(!left.ratchet_pending());

    let mut alice = WalletService::open(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
    )
    .await
    .unwrap();
    assert_eq!(alice.history().len(), 1);
    alice.publish().await.unwrap();
    assert_eq!(alice.history()[0].status, Status::Published);
}

/// A publisher on this consensus that signs a receipt for every sigil and
/// keeps none of them, counting the submissions. While `down` is set it
/// answers nothing but 503.
async fn forgetful_publisher() -> (
    String,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = hits.clone();
    let down = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (status_down, tx_down) = (down.clone(), down.clone());
    let router = axum::Router::new()
        .route(
            "/status",
            axum::routing::get(move || async move {
                if status_down.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
                }
                Ok(axum::Json(PublisherStatus {
                    consensus_version: CONSENSUS.version,
                    pending: 0,
                    uniqueness_window: CONSENSUS.uniqueness_window,
                    max_anchor_age: CONSENSUS.max_anchor_age,
                    sequencing: CONSENSUS.sequencing,
                    root: None,
                }))
            }),
        )
        .route(
            "/tx",
            axum::routing::post(move |body: axum::body::Bytes| {
                let counted = counted.clone();
                let down = tx_down.clone();
                async move {
                    if down.load(std::sync::atomic::Ordering::SeqCst) {
                        return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
                    }
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let tx = glass_core::transaction::Transaction::from_bytes(&body).unwrap();
                    Ok(
                        PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap())
                            .receipt(&tx.sigil)
                            .0
                            .serialize()
                            .to_vec(),
                    )
                }
            }),
        );
    (spawn_router(router).await, hits, down)
}

/// A publisher that gives its receipt and then loses the sigil leaves the
/// account pending on a sigil no block will take. With the receipt held
/// nothing sends it again, so `ratchet` itself replaces it once its anchor
/// is `A` blocks old: proven dead, signed again and submitted. While the
/// sigil can still land it is kept, and resent as the same bytes.
#[tokio::test]
async fn a_receipted_sigil_the_publisher_lost_is_replaced_by_the_ratchet() {
    let mut nodes = Nodes::start().await;
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10)).await.unwrap();
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    let (forgetful, hits, _) = forgetful_publisher().await;
    let mut alice = open_saved_wallet(
        Network {
            publisher: forgetful,
            ..nodes.network.clone()
        },
        &funded.wallet().to_keyfile(),
    )
    .await;
    alice
        .pay(
            vec![recipient(&to, Some(1), Some(Destination::FileDownload))],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(alice.holds_receipt());
    let lost = *alice.wallet().pending_sigil().unwrap();

    // One block short of `A` past its anchor, the sigil could still land:
    // it is kept, and sending it again sends the same signed bytes.
    let mut mined = 0u32;
    let mut mine = async |nodes: &mut Nodes, blocks: u32| {
        for _ in 0..blocks {
            let root = vrpc_tip(nodes).await;
            nodes
                .publisher
                .lock()
                .await
                .submit(glass_core::testing::sigil_anchored(
                    30_000 + u128::from(mined),
                    root,
                ))
                .unwrap();
            nodes.flush_and_scan().await;
            mined += 1;
        }
    };
    mine(&mut nodes, glass_core::parameters::MAX_ANCHOR_AGE - 1).await;
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::NotLanded {
            blocks_until_stale: 1
        })
    ));
    assert_eq!(alice.wallet().pending_sigil(), Some(&lost));
    let sent = hits.load(std::sync::atomic::Ordering::SeqCst);
    assert!(alice.publish().await.unwrap().resubmitted);
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), sent + 1);
    assert_eq!(alice.wallet().pending_sigil(), Some(&lost));
    assert!(matches!(
        alice.update_ledger_state().await,
        Err(Error::Wallet(WalletError::PublicationPending))
    ));

    // Past `A` blocks no block will take it. The ratchet replaces it with
    // the publisher that keeps what it is sent, and the payment lands.
    mine(&mut nodes, 2).await;
    let mut alice = open_saved_wallet(nodes.network.clone(), &alice.wallet().to_keyfile()).await;
    assert!(alice.holds_receipt());
    let outcome = alice.ratchet().await;
    assert!(
        matches!(
            outcome,
            Ok(RatchetOutcome::Replaced { nullifier }) if nullifier == lost.nullifier()
        ),
        "{outcome:?}"
    );
    let replacement = *alice.wallet().pending_sigil().unwrap();
    assert_eq!(replacement.nullifier(), lost.nullifier());
    assert_ne!(replacement.anchor, lost.anchor);
    assert!(alice.holds_receipt());
    assert_eq!(nodes.publisher.lock().await.pending(), 1);
    nodes.flush_and_scan().await;
    let RatchetOutcome::Landed(ratcheted) = alice.ratchet().await.unwrap() else {
        panic!("the replacement landed");
    };
    assert_eq!(ratcheted.confirmed.len(), 1);
    assert_eq!(alice.balance(), Value(9));
    alice.update_ledger_state().await.unwrap();
}

/// The publisher is asked afresh before a dead sigil is replaced, not
/// taken from an answer earlier in the session: one that has gone away
/// since leaves the signed sigil and its receipt as they were.
#[tokio::test]
async fn a_lost_sigil_is_kept_when_the_publisher_goes_away_in_the_same_session() {
    let mut nodes = Nodes::start().await;
    let (mut funded, _) = nodes.wallet().await;
    funded.mint(Value(10)).await.unwrap();
    let (bob, _) = nodes.wallet().await;
    let to = signed_request(&bob, None, None);
    let (forgetful, _, down) = forgetful_publisher().await;
    let mut alice = open_saved_wallet(
        Network {
            publisher: forgetful,
            ..nodes.network.clone()
        },
        &funded.wallet().to_keyfile(),
    )
    .await;
    alice
        .pay(
            vec![recipient(&to, Some(1), Some(Destination::FileDownload))],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(alice.holds_receipt());
    let lost = *alice.wallet().pending_sigil().unwrap();
    for mined in 0..=glass_core::parameters::MAX_ANCHOR_AGE {
        let root = vrpc_tip(&nodes).await;
        nodes
            .publisher
            .lock()
            .await
            .submit(glass_core::testing::sigil_anchored(
                40_000 + u128::from(mined),
                root,
            ))
            .unwrap();
        nodes.flush_and_scan().await;
    }
    down.store(true, std::sync::atomic::Ordering::SeqCst);
    let outcome = alice.ratchet().await;
    assert!(
        matches!(
            outcome,
            Ok(RatchetOutcome::NotLanded {
                blocks_until_stale: 0
            })
        ),
        "{outcome:?}"
    );
    assert_eq!(alice.wallet().pending_sigil(), Some(&lost));
    assert!(alice.holds_receipt());
}

/// A sigil is replaced only on the evidence that it is dead. With the
/// proof services out of reach the countdown cannot even be read, and with
/// the publisher out of reach nothing is dropped: the signed sigil stays.
#[tokio::test]
async fn a_lost_sigil_is_kept_while_its_replacement_cannot_be_submitted() {
    let (nodes, keyfile, stale, _) =
        stale_sigil_past_a_lagging_vrpc(glass_core::parameters::MAX_ANCHOR_AGE + 1, 0).await;
    let mut alice = open_saved_wallet(
        Network {
            publisher: "http://127.0.0.1:1".into(),
            ..nodes.network.clone()
        },
        &keyfile,
    )
    .await;
    assert!(matches!(
        alice.ratchet().await,
        Ok(RatchetOutcome::NotLanded {
            blocks_until_stale: 0
        })
    ));
    assert_eq!(alice.wallet().pending_sigil(), Some(&stale));
}

/// A wallet restored from its backup differs from it (two more addresses
/// count as issued), so it is a later revision of it. Opened again before
/// anything else changes it, as each CLI command opens it, it still backs
/// up over the backup it was restored from.
#[tokio::test]
async fn a_restored_wallet_backs_up_in_its_next_session() {
    let nodes = Nodes::start().await;
    let (url, _courier, dir) = nodes.courier_url().await;
    let network = Network {
        backup: Some(url),
        ..nodes.network.clone()
    };
    let (mut alice, _) = WalletService::create(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
    )
    .await
    .unwrap();
    alice.mint(Value(10)).await.unwrap();
    alice.back_up().await.unwrap();
    let words = alice.wallet().mnemonic().unwrap().to_string();

    let stored = Arc::new(MemoryStorage::new());
    let restored = WalletService::restore(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored.clone())),
        &words,
    )
    .await
    .unwrap();
    assert!(alice.wallet().precedes(restored.wallet()));
    drop(restored);

    let mut reopened = WalletService::open(
        network,
        ReqwestTransport::shared(),
        Box::new(SavedPendingStorage(stored)),
    )
    .await
    .unwrap();
    reopened.back_up().await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
