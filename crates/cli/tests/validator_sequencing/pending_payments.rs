//! L2 counterparts of the pending-payment failure regressions in wallet_service.
//! All clocks advance through signed L2 blocks, with no batch posted to DA.

use super::*;
use glass_core::claim::coin::CoinHandoff;
use glass_core::validator::AttestedResponse;
use glass_core::vrpc::{CandidateExpiryResponse, RootConsistencyResponse};
use glass_node::courier::{CourierLimits, CourierStore};
use glass_wallet::service::{Error, Handoff, Origin};
use glass_wallet::storage::{MemoryStorage, Storage};
use glass_wallet::transport::{BoxFuture, Response, SharedTransport, Transport, TransportError};
use glass_wallet::{Confirmation, Wallet};
use std::sync::atomic::AtomicUsize;

struct Payments {
    node: ValidatorNode,
    da: MemoryDa,
    dir: PathBuf,
    courier: Arc<CourierStore>,
    refuse_delivery: Arc<AtomicBool>,
}

impl Payments {
    async fn start(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("glass-l2-pending-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let da = MemoryDa::default();
        let mut node = ValidatorNode::start(&da, &dir).await;
        let courier =
            Arc::new(CourierStore::open(dir.join("courier"), CourierLimits::default()).unwrap());
        let refuse_delivery = Arc::new(AtomicBool::new(false));
        let refusal = refuse_delivery.clone();
        let (listener, router, url) = glass_node::testing::courier_router(courier.clone()).await;
        let router = router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let refusal = refusal.clone();
                async move {
                    if request.method() == axum::http::Method::POST
                        && request.uri().path() != "/list"
                        && refusal.load(Ordering::SeqCst)
                    {
                        return axum::response::IntoResponse::into_response(
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        );
                    }
                    next.run(request).await
                }
            },
        ));
        node.servers.push(tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap()
        }));
        node.network.courier = Some(url);
        assert_eq!(node.network.consensus.sequencing, Sequencing::Validator);
        assert!(node.network.publisher_key.is_none());
        assert_eq!(
            node.network.pinned_publisher(),
            Some(validator_key().public())
        );
        Self {
            node,
            da,
            dir,
            courier,
            refuse_delivery,
        }
    }

    async fn wallet(&self) -> WalletService {
        WalletService::create(
            self.node.network.clone(),
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap()
        .0
    }

    async fn open(&self, keyfile: &[u8], transport: SharedTransport) -> WalletService {
        let storage = MemoryStorage::new();
        storage.save(keyfile).await.unwrap();
        WalletService::open(self.node.network.clone(), transport, Box::new(storage))
            .await
            .unwrap()
    }

    fn request(&self, payee: &WalletService) -> PaymentRequest {
        payee
            .resign(&PaymentRequest {
                courier: self.node.network.courier.clone(),
                ..PaymentRequest::new(
                    Chain::Local,
                    self.node.network.id(),
                    payee.opening(),
                    [0; 16],
                )
            })
            .unwrap()
    }

    /// Issuer fault: sign a valid receipt but withhold its candidate. The
    /// ordinary publisher never queues this sigil, and can later accept its
    /// replacement. This is not behaviour an honest issuer is meant to allow.
    async fn withheld(&self, payee: &WalletService, amounts: &[u64]) -> WalletService {
        let mut network = self.node.network.clone();
        // On the wallet's consensus, so the sigil is signed for it, and
        // taking none.
        network.publisher = glass_node::testing::spawn_router(
            axum::Router::new()
                .route(
                    "/status",
                    axum::routing::get(|| async {
                        axum::Json(glass_wallet::publisher::PublisherStatus {
                            consensus_version: CONSENSUS.version,
                            pending: 0,
                            uniqueness_window: CONSENSUS.uniqueness_window,
                            max_anchor_age: CONSENSUS.max_anchor_age,
                            sequencing: CONSENSUS.sequencing,
                            root: None,
                        })
                    }),
                )
                .route(
                    "/tx",
                    axum::routing::post(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
                ),
        )
        .await;
        let mut sender = WalletService::create(
            network,
            ReqwestTransport::shared(),
            Box::new(MemoryStorage::new()),
        )
        .await
        .unwrap()
        .0;
        sender.mint(Value(amounts.iter().sum())).await.unwrap();
        for amount in amounts {
            sender
                .create_outgoing_coin(&self.request(payee), Value(*amount))
                .await
                .unwrap();
        }
        assert!(matches!(sender.publish().await, Err(Error::Publisher(_))));
        let mut saved = Wallet::from_keyfile(&sender.wallet().to_keyfile()).unwrap();
        let sigil = *saved.pending_sigil().unwrap();
        saved.mark_published(&sigil.nullifier());
        saved.set_receipt(validator_key().receipt(&sigil));
        self.open(&saved.to_keyfile(), ReqwestTransport::shared())
            .await
    }

    async fn sequence(&self) {
        assert!(self.node.publisher.lock().await.sequence().is_some());
    }

    async fn advance(&self, blocks: u32) {
        for _ in 0..blocks {
            let (root, count) = {
                let ledger = self.node.ledger.lock().unwrap();
                (ledger.root(), ledger.history_leaf_count())
            };
            self.node
                .publisher
                .lock()
                .await
                .submit(glass_core::testing::sigil_anchored(
                    900_000 + u128::from(count),
                    root,
                ))
                .unwrap();
            self.sequence().await;
        }
    }

    async fn finish(self) {
        assert_eq!(
            self.da.tip_height().await.unwrap(),
            None,
            "all outcomes precede Bitcoin batch posting"
        );
        self.node.stop().await;
        drop(self.courier);
        std::fs::remove_dir_all(self.dir).unwrap();
    }
}

async fn pending(sender: &WalletService, id: u64) -> Box<glass_core::claim::coin::PendingCoin> {
    let CoinHandoff::Pending(pending) = sender.handoff_for(id).await.unwrap() else {
        panic!("expected a pending handoff");
    };
    pending
}

#[derive(Clone, Copy)]
enum Fault {
    HideExpiry,
    ExpiryOrdinal,
    ExpiryRoot,
    Consistency,
}

struct ProofFault {
    inner: ReqwestTransport,
    fault: Fault,
    active: AtomicBool,
    hits: AtomicUsize,
}

impl ProofFault {
    fn new(fault: Fault) -> Arc<Self> {
        Arc::new(Self {
            inner: ReqwestTransport::new(),
            fault,
            active: AtomicBool::new(false),
            hits: AtomicUsize::new(0),
        })
    }
}

impl Transport for ProofFault {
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
            if !self.active.load(Ordering::SeqCst) || response.status != 200 {
                return Ok(response);
            }
            if url.contains("/non-inclusion-range/") && !matches!(self.fault, Fault::Consistency) {
                self.hits.fetch_add(1, Ordering::SeqCst);
                if matches!(self.fault, Fault::HideExpiry) {
                    return Ok(Response {
                        status: 404,
                        body: Vec::new(),
                        date: None,
                    });
                }
                let mut proof: AttestedResponse<CandidateExpiryResponse> =
                    glass_core::wire::decode_exact(&response.body).unwrap();
                match self.fault {
                    // Before a block lands after the candidate's root the
                    // response has no tile whose ordinal to forge, and
                    // then it answers for another nullifier.
                    Fault::ExpiryOrdinal => match proof.response.tiles.last_mut() {
                        Some(tile) => tile.block.ordinal = u64::MAX,
                        None => {
                            proof.response.nullifier = glass_core::claim::sigil::Nullifier::RESERVED
                        }
                    },
                    Fault::ExpiryRoot => {
                        proof.response.root = StateRoot([42; 32]);
                        proof.attestation = None;
                    }
                    _ => unreachable!(),
                }
                response.body = glass_core::wire::encode(&proof);
            } else if url.contains("/consistency-roots/")
                && matches!(self.fault, Fault::Consistency)
            {
                self.hits.fetch_add(1, Ordering::SeqCst);
                let mut proof: RootConsistencyResponse =
                    glass_core::wire::decode_exact(&response.body).unwrap();
                proof.proof = glass_core::testing::unchained();
                response.body = glass_core::wire::encode(&proof);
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

#[tokio::test]
async fn l2_replacement_handoffs_complete_in_session_and_after_reopen() {
    let fixture = Payments::start("replacement").await;
    let mut bob = fixture.wallet().await;
    let mut alice = fixture.withheld(&bob, &[3]).await;
    let old = pending(&alice, 0).await;
    // A publisher signature is not an L2 receipt, even for this exact sigil.
    let mut wrong_receipt = old.clone();
    wrong_receipt.receipt = publisher_key().receipt(&old.sigil);
    assert!(matches!(
        bob.receive(Origin::Handoff(Handoff::Pending(wrong_receipt)))
            .await,
        Err(Error::PendingReceiptRejected)
    ));
    alice.deliver_pending().await;
    assert_eq!(alice.history()[0].status, Status::Delivered);
    // A pull deletes what it consumes, so the entries are kept to be posted
    // again for a fresh session below.
    let mailbox = bob.opening().mailbox();
    let envelopes = || -> Vec<Vec<u8>> {
        fixture
            .courier
            .list(&mailbox, 0)
            .unwrap()
            .iter()
            .map(|entry| {
                fixture
                    .courier
                    .fetch(&mailbox, &entry.id, 0)
                    .unwrap()
                    .unwrap()
            })
            .collect()
    };
    let mut held = envelopes();
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().pending, 1);
    let saved = bob.wallet().to_keyfile();
    fixture.advance(CONSENSUS.max_anchor_age).await;
    assert!(alice.publish().await.unwrap().resigned);
    let replacement = pending(&alice, 0).await;
    assert_eq!(old.nullifier(), replacement.nullifier());
    assert_ne!(old.sigil, replacement.sigil);
    alice.deliver_pending().await;
    assert_eq!(
        fixture
            .courier
            .list(&bob.opening().mailbox(), 0)
            .unwrap()
            .len(),
        1
    );
    held.extend(envelopes());
    let before_landing = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(before_landing.rejected, 1);
    assert_eq!(before_landing.pending, 1);
    assert_eq!(bob.wallet().incoming()[0].pending.sigil, replacement.sigil);
    fixture.sequence().await;
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(bob.balance(), Value(3));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for (age, envelope) in held.iter().enumerate() {
        fixture
            .courier
            .post(
                &bob.opening().mailbox(),
                envelope,
                now - (held.len() - age) as u64,
            )
            .unwrap();
    }
    let mut reopened = fixture.open(&saved, ReqwestTransport::shared()).await;
    let received = reopened.receive(Origin::Courier).await.unwrap();
    assert_eq!(received.rejected, 1);
    assert_eq!(received.received.len(), 1);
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
        "recipient completion does not depend on the payer's ratchet"
    );
    assert_eq!(alice.history()[0].status, Status::Delivered);
    fixture.finish().await;
}

#[tokio::test]
async fn l2_a_full_mailbox_is_reported_and_backed_off_until_a_delivery_lands() {
    let fixture = Payments::start("mailbox-full").await;
    let mut alice = fixture.wallet().await;
    let bob = fixture.wallet().await;
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let ahead = Arc::new(AtomicU64::new(0));
    let clock = ahead.clone();
    alice.set_clock(Box::new(move || now() + clock.load(Ordering::SeqCst)));
    alice.mint(Value(10)).await.unwrap();
    let mailbox = bob.opening().mailbox();
    for n in 0..CourierLimits::default().mailbox_cap {
        fixture
            .courier
            .post(&mailbox, &[n as u8; 32], now())
            .unwrap();
    }
    let paid = alice
        .pay(
            vec![Recipient {
                to: fixture.request(&bob),
                amount: Some(Value(3)),
                destination: None,
                tell_sender: false,
                intent: None,
                attach_card: None,
                expect: None,
                require_unpaid: false,
                listed: None,
                note: None,
            }],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(matches!(&paid.deliveries[..], [(0, Err(Error::Courier(e)))] if e.is_mailbox_full()));
    assert_eq!(alice.history()[0].status, Status::DeliveryFailed);
    assert!(alice.mailbox_full(0));
    for entry in fixture.courier.list(&mailbox, now()).unwrap() {
        fixture.courier.delete(&mailbox, &entry.id, now()).unwrap();
    }
    // The automatic pass waits out the backoff, even though there is room.
    assert!(!alice.delivery_due(0));
    alice.deliver_pending().await;
    assert_eq!(alice.history()[0].status, Status::DeliveryFailed);
    ahead.store(15, Ordering::SeqCst);
    assert!(alice.delivery_due(0));
    alice.deliver_pending().await;
    assert_eq!(alice.history()[0].status, Status::Delivered);
    assert!(!alice.mailbox_full(0));
    fixture.finish().await;
}

#[tokio::test]
async fn l2_failed_pending_delivery_retries_after_reopen_before_ratchet() {
    let fixture = Payments::start("retry").await;
    let mut alice = fixture.wallet().await;
    let mut bob = fixture.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    fixture.refuse_delivery.store(true, Ordering::SeqCst);
    let paid = alice
        .pay(
            vec![Recipient {
                to: fixture.request(&bob),
                amount: Some(Value(3)),
                destination: None,
                tell_sender: false,
                intent: None,
                attach_card: None,
                expect: None,
                require_unpaid: false,
                listed: None,
                note: None,
            }],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert!(matches!(paid.deliveries[..], [(0, Err(Error::Courier(_)))]));
    assert_eq!(alice.history()[0].status, Status::DeliveryFailed);
    alice = fixture
        .open(&alice.wallet().to_keyfile(), ReqwestTransport::shared())
        .await;
    fixture.refuse_delivery.store(false, Ordering::SeqCst);
    alice.deliver_pending().await;
    assert_eq!(alice.history()[0].status, Status::Delivered);
    assert_eq!(alice.history()[0].confirmation, Confirmation::Published);
    assert!(alice.ratchet_pending());
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().pending, 1);
    bob = fixture
        .open(&bob.wallet().to_keyfile(), ReqwestTransport::shared())
        .await;
    fixture.sequence().await;
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(bob.balance(), Value(3));
    assert!(alice.ratchet_pending());
    alice.ratchet().await.unwrap();
    assert_eq!(alice.history()[0].confirmation, Confirmation::Confirmed);
    fixture.finish().await;
}

#[tokio::test]
async fn l2_expiry_requires_authenticated_absence_and_the_anchor_age_boundary() {
    let fixture = Payments::start("expiry").await;
    let mut bob = fixture.wallet().await;
    let mut alice = fixture.withheld(&bob, &[3]).await;
    alice.deliver_pending().await;
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().pending, 1);
    fixture.advance(CONSENSUS.max_anchor_age - 1).await;
    assert_eq!(bob.complete_incoming().await.unwrap().pending, 1);
    bob = fixture
        .open(&bob.wallet().to_keyfile(), ReqwestTransport::shared())
        .await;
    fixture.advance(1).await;
    let saved = bob.wallet().to_keyfile();
    for fault in [Fault::HideExpiry, Fault::ExpiryOrdinal, Fault::ExpiryRoot] {
        let transport = ProofFault::new(fault);
        let mut receiver = fixture.open(&saved, transport.clone()).await;
        transport.active.store(true, Ordering::SeqCst);
        let result = receiver.complete_incoming().await;
        if matches!(fault, Fault::ExpiryOrdinal) {
            assert!(matches!(result, Err(Error::InvalidProof(_))));
        } else {
            let receipts = result.unwrap();
            assert_eq!(receipts.deferred, 1);
            assert_eq!(receipts.rejected, 0);
        }
        assert!(
            transport.hits.load(Ordering::SeqCst) > 0,
            "the fault must affect served evidence"
        );
        assert_eq!(receiver.incoming().count(), 1);
        assert_eq!(receiver.balance(), Value(0));
        let mut reopened = fixture
            .open(&receiver.wallet().to_keyfile(), ReqwestTransport::shared())
            .await;
        let receipts = reopened.complete_incoming().await.unwrap();
        assert_eq!(receipts.rejected, 1);
        assert_eq!(receipts.pending, 0);
    }
    assert!(alice.ratchet_pending());
    fixture.finish().await;
}

#[tokio::test]
async fn l2_expiry_uses_archive_when_the_vrpc_is_behind_the_deadline() {
    use axum::response::IntoResponse;

    let mut fixture = Payments::start("lagged-expiry").await;
    let mut bob = fixture.wallet().await;
    let mut alice = fixture.withheld(&bob, &[3]).await;
    alice.deliver_pending().await;
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().pending, 1);
    let signed = *alice.wallet().pending_sigil().unwrap();
    let vrpc_url = fixture.node.network.vrpc.as_deref().unwrap();
    let expiry_url = format!(
        "{vrpc_url}/non-inclusion-range/{}/{}/deadline",
        signed.nullifier(),
        hex::encode(signed.anchor),
    );
    let short = ReqwestTransport::new()
        .get(&expiry_url, 1 << 20)
        .await
        .unwrap();
    assert_eq!(short.status, 200);
    // No block has landed since the candidate's root: nothing is covered.
    let proof: AttestedResponse<CandidateExpiryResponse> =
        glass_core::wire::decode_exact(&short.body).unwrap();
    let end = StateRoot(signed.anchor);
    assert_eq!(proof.response.root, end);
    assert_eq!(
        proof
            .response
            .verify(&signed.nullifier(), &end, CONSENSUS.uniqueness_window),
        Some(0)
    );

    fixture.advance(CONSENSUS.max_anchor_age).await;
    let end = bob.wallet().to_keyfile();
    let shadow = Arc::new(Mutex::new(FullVrpc::with_ledger(
        VrpcConfig {
            uniqueness_window: CONSENSUS.uniqueness_window,
            max_anchor_age: CONSENSUS.max_anchor_age,
            retention: B,
        },
        fixture.node.ledger.clone(),
    )));
    let (url, task) = serve(
        glass_node::vrpc::router(
            shadow,
            fixture.node.index.clone(),
            Attestations::local(
                validator_key(),
                ValidatorLedger::Full(fixture.node.ledger.clone()),
            ),
        )
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let short = short.body.clone();
                async move {
                    if request.uri().path().ends_with("/deadline") {
                        return short.into_response();
                    }
                    next.run(request).await
                }
            },
        )),
    )
    .await;
    fixture.node.servers.push(task);
    fixture.node.network.vrpc = Some(url);
    bob = fixture.open(&end, ReqwestTransport::shared()).await;
    let receipts = bob.complete_incoming().await.unwrap();
    assert_eq!(receipts.rejected, 1);
    assert_eq!(receipts.pending, 0);
    assert_eq!(bob.balance(), Value(0));
    fixture.finish().await;
}

#[tokio::test]
async fn l2_full_queue_overflow_is_retried_and_credited_once_after_landing() {
    let fixture = Payments::start("overflow").await;
    let mut alice = fixture.wallet().await;
    let mut bob = fixture.wallet().await;
    alice
        .mint(Value((glass_wallet::INCOMING_KEPT + 1) as u64))
        .await
        .unwrap();
    for _ in 0..=glass_wallet::INCOMING_KEPT {
        alice
            .create_outgoing_coin(&fixture.request(&bob), Value(1))
            .await
            .unwrap();
    }
    alice.publish().await.unwrap();
    alice.deliver_pending().await;
    assert!(
        alice
            .history()
            .iter()
            .all(|t| t.status == Status::Delivered)
    );
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.pending, glass_wallet::INCOMING_KEPT);
    assert_eq!(receipts.deferred, 1);
    bob = fixture
        .open(&bob.wallet().to_keyfile(), ReqwestTransport::shared())
        .await;
    assert_eq!(bob.receive(Origin::Courier).await.unwrap().deferred, 1);
    fixture.sequence().await;
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), glass_wallet::INCOMING_KEPT + 1);
    assert_eq!(receipts.pending, 0);
    assert_eq!(
        bob.balance(),
        Value((glass_wallet::INCOMING_KEPT + 1) as u64)
    );
    bob = fixture
        .open(&bob.wallet().to_keyfile(), ReqwestTransport::shared())
        .await;
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().received.len(),
        0
    );
    assert!(alice.ratchet_pending());
    fixture.finish().await;
}

#[tokio::test]
async fn l2_landed_handoffs_bypass_full_queues_and_bad_proofs_remain_retryable() {
    let fixture = Payments::start("full-live-queue").await;
    let mut bob = fixture.wallet().await;
    let mut spammer = fixture
        .withheld(&bob, &vec![1; glass_wallet::INCOMING_KEPT])
        .await;
    spammer.deliver_pending().await;
    assert_eq!(
        bob.receive(Origin::Courier).await.unwrap().pending,
        glass_wallet::INCOMING_KEPT
    );
    let saved = bob.wallet().to_keyfile();
    let mut alice = fixture.wallet().await;
    alice.mint(Value(3)).await.unwrap();
    alice
        .pay(
            vec![Recipient {
                to: fixture.request(&bob),
                amount: Some(Value(3)),
                destination: None,
                tell_sender: false,
                intent: None,
                attach_card: None,
                expect: None,
                require_unpaid: false,
                listed: None,
                note: None,
            }],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    let handoff = pending(&alice, 0).await;
    fixture.sequence().await;
    let transport = ProofFault::new(Fault::Consistency);
    let mut receiver = fixture.open(&saved, transport.clone()).await;
    transport.active.store(true, Ordering::SeqCst);
    assert!(matches!(
        receiver.receive(Origin::Courier).await,
        Err(Error::InvalidProof(_))
    ));
    assert!(transport.hits.load(Ordering::SeqCst) > 0);
    assert_eq!(receiver.balance(), Value(0));
    assert_eq!(receiver.incoming().count(), glass_wallet::INCOMING_KEPT);
    transport.active.store(false, Ordering::SeqCst);
    let receipts = receiver.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(receipts.pending, glass_wallet::INCOMING_KEPT);
    assert_eq!(receiver.balance(), Value(3));
    let mut reopened = fixture
        .open(&receiver.wallet().to_keyfile(), ReqwestTransport::shared())
        .await;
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
    let mut manual = fixture.open(&saved, ReqwestTransport::shared()).await;
    assert_eq!(
        manual
            .receive(Origin::Handoff(Handoff::Pending(handoff.clone())))
            .await
            .unwrap()
            .received
            .len(),
        1
    );
    assert_eq!(manual.incoming().count(), glass_wallet::INCOMING_KEPT);
    assert!(alice.ratchet_pending());
    // The pulls above deleted the pending handoff: it is posted again.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    fixture
        .courier
        .post(
            &bob.opening().mailbox(),
            &glass_wallet::message::seal_message(
                "rscsv",
                &bob.opening(),
                None,
                &glass_wallet::message::CourierMessage::Handoff {
                    handoff: glass_core::claim::coin::CoinHandoff::Pending(handoff),
                },
            )
            .unwrap(),
            now,
        )
        .unwrap();

    // Both pending handoffs and whole proofs remain retryable while the
    // receiver's own signed state is frozen; later mailbox messages proceed.
    alice.ratchet().await.unwrap();
    alice
        .deliver(
            0,
            Destination::Courier(fixture.node.network.courier.clone().unwrap()),
        )
        .await
        .unwrap();
    let mut busy = fixture.open(&saved, ReqwestTransport::shared()).await;
    let other = busy.public_card().await.unwrap();
    // An introduction from Alice's first address, as her wallet seals one:
    // behind an encapsulation to the card's ML-KEM key, under the key it
    // gives.
    let public = other.kem.as_deref().unwrap();
    let (ct, secret) =
        glass_core::courier::encapsulate(public, &mut rand::make_rng::<rand::rngs::StdRng>())
            .unwrap();
    let sender = glass_wallet::message::Sender {
        key: alice.wallet().mailbox_key(0),
        shared: Some(glass_core::courier::introduction_key(
            &other.mailbox(),
            public,
            &ct,
            &secret,
        )),
    };
    let introduction = glass_wallet::message::seal_message(
        "rscsv",
        &other.opening,
        Some(&sender),
        &glass_wallet::message::CourierMessage::Introduction {
            card: PaymentRequest {
                card: true,
                kem: Some(alice.wallet().contact_kem_key(0).public()),
                ..fixture.request(&alice)
            }
            .signed(&alice.wallet().mailbox_key(0))
            .unwrap(),
            request: None,
            attribution: Vec::new(),
        },
    )
    .unwrap();
    fixture
        .courier
        .post(
            &other.mailbox(),
            &glass_wallet::message::keyed(&ct, &introduction),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
    busy.publish().await.unwrap();
    let frozen = busy.wallet().pending_transaction().unwrap();
    let receipts = busy.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.deferred, 2);
    assert!(receipts.received.is_empty());
    assert_eq!(busy.introductions().len(), 1);
    assert_eq!(busy.wallet().pending_transaction(), Some(frozen));
    busy = fixture
        .open(&busy.wallet().to_keyfile(), ReqwestTransport::shared())
        .await;
    fixture.sequence().await;
    busy.ratchet().await.unwrap();
    assert_eq!(
        busy.receive(Origin::Courier).await.unwrap().received.len(),
        1
    );
    assert_eq!(busy.balance(), Value(3));
    assert_eq!(busy.incoming().count(), glass_wallet::INCOMING_KEPT);
    fixture.finish().await;
}

#[tokio::test]
async fn l2_completed_proof_follows_pending_delivery_for_an_offline_recipient() {
    let fixture = Payments::start("completed-delivery").await;
    let mut alice = fixture.wallet().await;
    let mut bob = fixture.wallet().await;
    alice.mint(Value(10)).await.unwrap();
    alice
        .pay(
            vec![Recipient {
                to: fixture.request(&bob),
                amount: Some(Value(3)),
                destination: None,
                tell_sender: false,
                intent: None,
                attach_card: None,
                expect: None,
                require_unpaid: false,
                listed: None,
                note: None,
            }],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert_eq!(alice.history()[0].status, Status::Delivered);
    assert!(!alice.history()[0].proof_delivered);
    fixture.sequence().await;
    alice.ratchet().await.unwrap();
    alice = fixture
        .open(&alice.wallet().to_keyfile(), ReqwestTransport::shared())
        .await;
    assert!(alice.deliver_completed().await[0].1.is_ok());
    assert!(alice.history()[0].proof_delivered);
    assert!(alice.deliver_completed().await.is_empty());
    assert_eq!(
        fixture
            .courier
            .list(&bob.opening().mailbox(), 0)
            .unwrap()
            .len(),
        2
    );
    let receipts = bob.receive(Origin::Courier).await.unwrap();
    assert_eq!(receipts.received.len(), 1);
    assert_eq!(bob.balance(), Value(3));
    assert_eq!(bob.incoming().count(), 0);
    assert!(
        bob.receive(Origin::Courier)
            .await
            .unwrap()
            .received
            .is_empty()
    );
    fixture.finish().await;
}
