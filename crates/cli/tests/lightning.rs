//! The Lightning payout service end to end, over a publisher, a vRPC, a validator and a
//! courier on local ports sharing one in-memory DA, with stand-ins for LND
//! and for Lightning addresses' services: a wallet pays the service's
//! standing request through the courier, with its payout instructions as
//! the coin's note, and is paid over Lightning once the service holds the
//! coin preconfirmed, or paid back when Lightning fails.

#[path = "../../../deploy/pr269-preview/lightning.rs"]
mod preview;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use bitcoin::hashes::{Hash, sha256};
use secp256k1::SecretKey;
use tokio::sync::Mutex;

use glass_cli::lightning::{
    AddressTerms, Addresses, Destination, LOG_FILE, Payments, Payouts, Policy, Tokens,
};
use glass_core::claim::sigil::PublisherKey;
use glass_core::claim::withdrawal::L1Network;
use glass_core::hash::Digest;
use glass_core::lightning::{lnurl_metadata_hash, parse_lightning_invoice};
use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE};
use glass_core::relations::Mock;
use glass_core::resource::id::Address;
use glass_core::resource::value::Value;
use glass_core::vrpc::{FullVrpc, VrpcConfig};
use glass_morps::network::NetworkProver;
use glass_node::courier::{CourierLimits, CourierStore};
use glass_node::da::memory::MemoryDa;
use glass_node::da::{NullifierDa, NullifierScanner};
use glass_node::lightning::{Listed, Listing, Payment, base64_std};
use glass_node::lnurl::AddressInvoice;
use glass_node::publisher::{Publisher, PublisherConfig, server as publisher_server};
use glass_node::spend::{Spend, SpendClient, SpendKey};
use glass_node::testing::spawn_router;
use glass_node::validator::{self as validator_server, ValidatorLedger};
use glass_wallet::lightning::Instructions;
use glass_wallet::request::{Chain, PaymentRequest};
use glass_wallet::service::{Origin, Recipient};
use glass_wallet::storage::MemoryStorage;
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{LightningDestination, LightningState, Network, WalletService};

const WINDOW: u32 = MAX_ANCHOR_AGE;
/// The prover of every network here: Mock, as `Consensus::new` names.
const PROVER: NetworkProver = NetworkProver::Mock(Mock {
    uniqueness_window: WINDOW,
});
/// The clock the service runs on, moved by hand.
const START: u64 = 1_800_000_000;

struct Nodes {
    da: MemoryDa,
    publisher: Arc<Mutex<Publisher<MemoryDa>>>,
    vrpc: Arc<Mutex<FullVrpc>>,
    /// The courier's store, for a test to post a handoff of its own making.
    courier: Arc<CourierStore>,
    network: Network,
    scanned: u32,
}

impl Nodes {
    async fn spawn(dir: &std::path::Path) -> Self {
        let da = MemoryDa::default();
        let validator = glass_core::testing::validator_key(5);
        let vrpc = Arc::new(Mutex::new(FullVrpc::new(VrpcConfig {
            uniqueness_window: WINDOW,
            max_anchor_age: MAX_ANCHOR_AGE,
            retention: 2 * WINDOW,
        })));
        let ledger = ValidatorLedger::Full(vrpc.lock().await.ledger().clone());
        let pinned = validator.service_key();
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
        let courier =
            Arc::new(CourierStore::open(dir.join("courier"), CourierLimits::default()).unwrap());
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
            courier: Some(glass_node::testing::spawn_courier(courier.clone()).await),
            chain: Chain::Local,
            validator: Some(pinned),
            publisher_key: Some(publisher_key.public().0),
            validator_url: Some(validator_url),
            consensus: Consensus::new(MAX_ANCHOR_AGE, WINDOW),
            marker: String::new(),
            unbound_for_testing: true,
            explorer: None,
            withdraw: None,
            names: None,
        };
        Self {
            da,
            publisher,
            vrpc,
            courier,
            network,
            scanned: 0,
        }
    }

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

async fn wallet(network: &Network) -> WalletService<NetworkProver> {
    WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap()
    .0
}

/// An invoice for `amount_msat` (or none), its hash that of `preimage`.
fn invoice(preimage: Digest, amount_msat: Option<u64>, expiry: u64) -> String {
    glass_core::testing::lightning_invoice(
        L1Network::Signet,
        preimage,
        START - 10,
        expiry,
        amount_msat,
    )
}

/// LND, as far as the service sees it: each hash's outcome is `script`'s
/// next answer to a send, or `Succeeded` with the preimage it knows.
#[derive(Default)]
struct Lnd {
    /// Its node identity.
    node: String,
    network: Option<L1Network>,
    /// Fee limits sends and lookups were made under.
    fee_limits: StdMutex<Vec<u64>>,
    preimages: StdMutex<HashMap<Digest, Digest>>,
    /// Answers to sends, in order; empty: success.
    script: StdMutex<Vec<Payment>>,
    outcomes: StdMutex<HashMap<Digest, Payment>>,
    /// The amount each hash was last sent at: LND keeps one payment per
    /// hash, which a new send replaces once the last one failed.
    amounts: StdMutex<HashMap<Digest, u64>>,
    /// Sends never reach LND (a stop between logging an attempt and
    /// sending it): an error, and nothing recorded.
    unreachable: std::sync::atomic::AtomicBool,
    /// Each payment sent, in LND's payment index order: its hash, invoice
    /// and payout tag (empty: none, a payment made outside the service).
    payments: StdMutex<Vec<(Digest, String, Vec<u8>)>>,
    sends: AtomicU64,
    /// Answers to sends are lost on the way back.
    lose_answers: std::sync::atomic::AtomicBool,
    /// The payment listing fails.
    unlisted: std::sync::atomic::AtomicBool,
    /// The routing fee a route estimate answers, in sats; `None`: no route
    /// can be estimated.
    estimate: StdMutex<Option<u64>>,
    /// What a route estimate to each of these nodes answers instead of
    /// `estimate`, in sats; `None`: no route to it.
    routes: StdMutex<HashMap<[u8; 33], Option<u64>>>,
}

impl Lnd {
    fn knows(&self, preimage: Digest) {
        let hash = sha256::Hash::hash(&preimage).to_byte_array();
        self.preimages.lock().unwrap().insert(hash, preimage);
    }
}

#[async_trait]
impl Payments for Lnd {
    fn network(&self) -> L1Network {
        self.network.unwrap_or(L1Network::Signet)
    }
    fn fee_limit_sats(&self) -> u64 {
        10
    }
    fn node_id(&self) -> &str {
        &self.node
    }
    async fn estimate_fee_msat(&self, dest: &[u8; 33], _: u64) -> anyhow::Result<u64> {
        let routed = self.routes.lock().unwrap().get(dest).copied();
        routed
            .unwrap_or(*self.estimate.lock().unwrap())
            .map(|sats| sats * 1_000)
            .ok_or_else(|| anyhow::anyhow!("no route to estimate"))
    }
    async fn send(
        &self,
        invoice: &str,
        hash: &Digest,
        amount: u64,
        fee: u64,
        tag: &[u8],
    ) -> anyhow::Result<Payment> {
        anyhow::ensure!(
            !self.unreachable.load(Ordering::SeqCst),
            "the connection was refused"
        );
        self.sends.fetch_add(1, Ordering::SeqCst);
        self.amounts.lock().unwrap().insert(*hash, amount);
        self.payments
            .lock()
            .unwrap()
            .push((*hash, invoice.to_owned(), tag.to_vec()));
        self.fee_limits.lock().unwrap().push(fee);
        let mut script = self.script.lock().unwrap();
        let outcome = if script.is_empty() {
            match self.preimages.lock().unwrap().get(hash) {
                Some(preimage) => Payment::Succeeded {
                    preimage: hex::encode(preimage),
                    fee_msat: fee.min(1) * 1000,
                },
                None => Payment::Failed("Unknown test invoice".into()),
            }
        } else {
            script.remove(0)
        };
        self.outcomes.lock().unwrap().insert(*hash, outcome.clone());
        if self.lose_answers.load(Ordering::SeqCst) {
            anyhow::bail!("the connection was reset");
        }
        Ok(outcome)
    }
    /// As LND's client answers: a payment sent at another amount is not
    /// the one looked up, and an error unless it failed, when LND knows
    /// none of this one.
    async fn lookup(&self, hash: &Digest, amount: u64, fee: u64) -> anyhow::Result<Payment> {
        self.fee_limits.lock().unwrap().push(fee);
        let outcome = self.outcomes.lock().unwrap().get(hash).cloned();
        let sent_at = self.amounts.lock().unwrap().get(hash).copied();
        Ok(match outcome {
            None => Payment::Missing,
            Some(outcome) if sent_at.is_none_or(|sent| sent == amount) => outcome,
            Some(Payment::Failed(_)) => Payment::Missing,
            Some(_) => anyhow::bail!("LND returned a different payment amount"),
        })
    }
    async fn holds(&self, hash: &Digest) -> anyhow::Result<bool> {
        Ok(matches!(
            self.outcomes.lock().unwrap().get(hash),
            Some(Payment::InFlight | Payment::Succeeded { .. })
        ))
    }
    async fn last_payment_index(&self) -> anyhow::Result<u64> {
        Ok(self.payments.lock().unwrap().len() as u64)
    }
    async fn record_of(&self, hash: &Digest) -> anyhow::Result<Option<String>> {
        let held = matches!(
            self.outcomes.lock().unwrap().get(hash),
            Some(Payment::InFlight | Payment::Succeeded { .. })
        );
        Ok(self
            .payments
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(sent, _, _)| sent == hash)
            .filter(|_| held)
            .and_then(|(_, _, tag)| (!tag.is_empty()).then(|| base64_std(tag))))
    }
    async fn payments_after(&self, index: u64, _: usize) -> anyhow::Result<Listing> {
        anyhow::ensure!(
            !self.unlisted.load(Ordering::SeqCst),
            "the payment listing failed"
        );
        let outcomes = self.outcomes.lock().unwrap();
        let payments: Vec<Listed> = self
            .payments
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .skip(index as usize)
            .map(|(i, (hash, invoice, tag))| Listed {
                index: i as u64 + 1,
                hash: *hash,
                invoice: invoice.clone(),
                status: match outcomes.get(hash) {
                    Some(Payment::Succeeded { .. }) => "SUCCEEDED",
                    Some(Payment::InFlight) => "IN_FLIGHT",
                    _ => "FAILED",
                }
                .into(),
                record: (!tag.is_empty()).then(|| base64_std(tag)),
            })
            .collect();
        Ok(Listing {
            next: payments.last().map_or(index, |p| p.index),
            payments,
            done: true,
        })
    }
}

/// A Lightning address `bob@pay.test` whose service hands out a fresh
/// invoice, with a fresh preimage LND knows, for each request; or fails.
struct Pay {
    lnd: Arc<Lnd>,
    issued: AtomicU64,
    down: std::sync::atomic::AtomicBool,
    /// Hands the last invoice out again, as a service may on a retry.
    repeat: std::sync::atomic::AtomicBool,
    /// The metadata it gives now: `METADATA` unless changed.
    metadata: StdMutex<String>,
    /// The service's clock, and how far it moves on once an invoice is
    /// handed out: as if the attempt then waited that long to send it.
    clock: Arc<AtomicU64>,
    age: AtomicU64,
}

const METADATA: &str = r#"[["text/identifier","bob@pay.test"]]"#;

#[async_trait]
impl Addresses for Pay {
    async fn terms(&self, address: &str) -> Result<AddressTerms, String> {
        // Lower-cased, as LNURL-pay's client does.
        let address = address.to_ascii_lowercase();
        if address != "bob@pay.test" {
            return Err(format!("Could not reach {address}"));
        }
        Ok(AddressTerms {
            address,
            min_msat: 1_000,
            max_msat: 1_000_000_000,
            metadata: self.metadata.lock().unwrap().clone(),
        })
    }
    async fn invoice(
        &self,
        _: &str,
        sats: u64,
        _: L1Network,
        _: u64,
    ) -> Result<AddressInvoice, String> {
        if self.down.load(Ordering::SeqCst) {
            return Err("Could not reach bob@pay.test".into());
        }
        let n = match self.issued.load(Ordering::SeqCst) {
            n if n > 0 && self.repeat.load(Ordering::SeqCst) => n - 1,
            _ => self.issued.fetch_add(1, Ordering::SeqCst),
        };
        let preimage = [n as u8 + 100; 32];
        self.lnd.knows(preimage);
        self.clock
            .fetch_add(self.age.load(Ordering::SeqCst), Ordering::SeqCst);
        Ok(AddressInvoice {
            invoice: invoice(preimage, Some(sats * 1_000), 600),
            metadata: self.metadata.lock().unwrap().clone(),
        })
    }
}

struct Setup {
    nodes: Nodes,
    payouts: Arc<Payouts>,
    lnd: Arc<Lnd>,
    pay: Arc<Pay>,
    clock: Arc<AtomicU64>,
    dir: PathBuf,
    /// The service wallet's storage, so the service can be reopened over
    /// the same wallet its payout log records the coins of.
    storage: Shared,
}

async fn setup(name: &str, policy: Policy) -> Setup {
    let dir = std::env::temp_dir().join(format!("glass-lightning-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let nodes = Nodes::spawn(&dir).await;
    let clock = Arc::new(AtomicU64::new(START));
    let lnd = Arc::new(Lnd {
        node: "node-a".into(),
        ..Lnd::default()
    });
    let pay = Arc::new(Pay {
        lnd: lnd.clone(),
        issued: AtomicU64::new(0),
        down: Default::default(),
        repeat: Default::default(),
        metadata: StdMutex::new(METADATA.into()),
        clock: clock.clone(),
        age: AtomicU64::new(0),
    });
    let storage = Shared::default();
    let receiving = WalletService::create_with_prover(
        nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    let payouts = open(&dir, &lnd, &pay, &clock, policy, receiving).await;
    Setup {
        nodes,
        payouts,
        lnd,
        pay,
        clock,
        dir,
        storage,
    }
}

/// The service's wallet as `storage` holds it now, on `network`.
async fn own_wallet(storage: &Shared, network: Network) -> WalletService<NetworkProver> {
    WalletService::open_with_prover(
        network,
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
}

async fn open(
    dir: &std::path::Path,
    lnd: &Arc<Lnd>,
    pay: &Arc<Pay>,
    clock: &Arc<AtomicU64>,
    policy: Policy,
    wallet: WalletService<NetworkProver>,
) -> Arc<Payouts> {
    let time = clock.clone();
    Arc::new(
        Payouts::new(
            wallet,
            Some(&dir.join(LOG_FILE)),
            lnd.clone(),
            pay.clone(),
            policy,
        )
        .await
        .unwrap()
        .with_clock(move || time.load(Ordering::SeqCst)),
    )
}

/// `wallet` pays `amount` to `payouts`'s standing request, with `note`, and
/// hands over the coin pending, as the app does.
async fn pay_with(
    payouts: &Payouts,
    wallet: &mut WalletService<NetworkProver>,
    amount: u64,
    note: Option<Vec<u8>>,
) {
    let request = wallet.parse_request(&payouts.status().request).unwrap();
    pay_request(wallet, request, amount, note).await;
}

/// `wallet` pays `amount` to `request`, with `note`, and hands over the
/// coin pending.
async fn pay_request(
    wallet: &mut WalletService<NetworkProver>,
    request: PaymentRequest,
    amount: u64,
    note: Option<Vec<u8>>,
) {
    wallet
        .pay(
            vec![Recipient {
                to: request,
                amount: Some(Value(amount)),
                destination: None,
                tell_sender: false,
                intent: None,
                attach_card: None,
                expect: None,
                require_unpaid: false,
                listed: None,
                note,
            }],
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
}

/// Instructions for a new withdrawal paying `to` `amount` sats, returned to
/// `refund`, on the service's Lightning network; an address's carry its
/// metadata's hash.
fn instructions(to: &str, amount: u64, refund: &str) -> Instructions {
    Instructions {
        fee_cap_sats: 0,
        withdrawal: hex::encode(rand::random::<[u8; 16]>()),
        to: to.into(),
        amount,
        network: "signet".into(),
        refund: refund.into(),
        metadata_hash: to
            .contains('@')
            .then(|| Instructions::metadata_hash(METADATA)),
        salt: Instructions::new_salt(),
        token: None,
    }
}

/// `wallet` withdraws `amount` sats to `to` through `payouts`: a coin to its
/// standing request with the instructions. Returns the withdrawal.
async fn withdraw(
    payouts: &Payouts,
    wallet: &mut WalletService<NetworkProver>,
    to: &str,
    amount: u64,
) -> String {
    let refund = refund_request(wallet).await;
    let instructions = instructions(to, amount, &refund);
    pay_with(payouts, wallet, amount, Some(instructions.encode())).await;
    instructions.withdrawal
}

/// The last payment of `wallet` lands, and it ratchets on it.
async fn land(nodes: &mut Nodes, wallet: &mut WalletService<NetworkProver>) {
    nodes.flush_and_scan().await;
    wallet.ratchet().await.unwrap();
}

/// One payout pass, as the service's loop makes it: LND's payments looked
/// through, then every attempt due.
async fn pay_out(payouts: &Arc<Payouts>) {
    payouts.reconcile().await;
    for task in payouts.pay_out() {
        task.await.unwrap();
    }
}

async fn refund_request(wallet: &mut WalletService<NetworkProver>) -> String {
    wallet
        .new_request(None, None)
        .await
        .unwrap()
        .encode()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_address_is_paid_once_the_coin_is_preconfirmed() {
    let mut s = setup("address", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();

    // Nothing is known of a withdrawal before its coin arrives.
    let refund = refund_request(&mut alice).await;
    let mut terms = instructions("Bob@Pay.test", 1_000, &refund);
    terms.fee_cap_sats = 3;
    pay_with(&s.payouts, &mut alice, 1_003, Some(terms.encode())).await;
    let id = terms.withdrawal;
    assert_eq!(alice.balance(), Value(48_997));
    assert!(s.payouts.payout(&id).is_none());
    pay_out(&s.payouts).await;
    assert_eq!(s.pay.issued.load(Ordering::SeqCst), 0);

    s.payouts.receive().await;
    let status = s.payouts.payout(&id).unwrap();
    assert_eq!(status.state, "sending");
    assert_eq!(
        status.destination,
        Some(Destination::Address {
            address: "bob@pay.test".into(),
            metadata_hash: Instructions::metadata_hash(METADATA)
        })
    );
    // Paid on preconfirmation: no block has been scanned.
    assert_eq!(s.nodes.scanned, 0);
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&id).unwrap();
    assert_eq!(status.state, "paid");
    let info = parse_lightning_invoice(status.invoice.as_deref().unwrap(), None, 0).unwrap();
    let mut preimage = [0; 32];
    hex::decode_to_slice(status.preimage.unwrap(), &mut preimage).unwrap();
    assert!(info.verifies_preimage(&preimage));
    assert_eq!(info.amount_msat, Some(1_000_000));
    assert_eq!(status.fee_msat, Some(1_000));

    // Paid once, however often the passes run, and after a restart.
    pay_out(&s.payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    drop(s.payouts);
    let reopened = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        own_wallet(&s.storage, s.nodes.network.clone()).await,
    )
    .await;
    assert_eq!(reopened.payout(&id).unwrap().state, "paid");
    pay_out(&reopened).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    s.nodes.flush_and_scan().await;
    reopened.receive().await;
    reopened.refund().await;
    s.nodes.flush_and_scan().await;
    reopened.refund().await;
    alice.ratchet().await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        alice.balance(),
        Value(48_999),
        "only one sat of the three reserved was used"
    );
    assert_eq!(reopened.payout(&id).unwrap().state, "paid");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_address_is_retried_with_fresh_invoices_then_paid_back() {
    let mut s = setup("refund", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let refund = refund_request(&mut alice).await;
    let mut terms = instructions("bob@pay.test", 2_000, &refund);
    terms.fee_cap_sats = 3;
    pay_with(&s.payouts, &mut alice, 2_003, Some(terms.encode())).await;
    let id = terms.withdrawal;
    s.payouts.receive().await;
    assert_eq!(alice.balance(), Value(47_997));

    // A routing failure, an unknown outcome, then failures.
    *s.lnd.script.lock().unwrap() = vec![
        Payment::Failed("FAILURE_REASON_NO_ROUTE".into()),
        Payment::InFlight,
    ];
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&id).unwrap();
    assert_eq!(status.state, "sending");
    assert_eq!(
        status.reason.as_deref(),
        Some("Lightning: FAILURE_REASON_NO_ROUTE")
    );
    // The next attempt waits for its gap.
    pay_out(&s.payouts).await;
    assert_eq!(s.pay.issued.load(Ordering::SeqCst), 1);
    s.clock.fetch_add(5, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    assert_eq!(s.pay.issued.load(Ordering::SeqCst), 2, "a fresh invoice");
    // In flight: looked up, never sent again, and never paid back, even
    // after the window.
    s.clock.fetch_add(10_000, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    s.payouts.refund().await;
    assert_eq!(s.payouts.payout(&id).unwrap().state, "sending");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2);
    assert_eq!(s.pay.issued.load(Ordering::SeqCst), 2);

    // LND says it failed after all: past the window, so the coin goes back
    // with no further attempt.
    let hash = {
        let outcomes = s.lnd.outcomes.lock().unwrap();
        *outcomes
            .iter()
            .find(|(_, outcome)| **outcome == Payment::InFlight)
            .unwrap()
            .0
    };
    s.lnd
        .outcomes
        .lock()
        .unwrap()
        .insert(hash, Payment::Failed("FAILURE_REASON_TIMEOUT".into()));
    pay_out(&s.payouts).await;
    // Due back, but still pending: it may yet never land, so it is not
    // reported coming back until it is credited.
    s.payouts.refund().await;
    let status = s.payouts.payout(&id).unwrap();
    assert_eq!(status.state, "sending");
    assert_eq!(
        status.reason.as_deref(),
        Some(
            "Lightning: FAILURE_REASON_TIMEOUT; the coin goes back once the payment to the \
             service lands"
        )
    );
    // The coin is credited once its sigil lands; the refund is paid from it.
    s.nodes.flush_and_scan().await;
    s.payouts.receive().await;
    assert_eq!(s.payouts.payout(&id).unwrap().state, "refunding");
    s.payouts.refund().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.pay.issued.load(Ordering::SeqCst), 2);
    assert_eq!(s.payouts.payout(&id).unwrap().state, "refunded");
    // The refund lands, and the service hands it over.
    s.nodes.flush_and_scan().await;
    s.payouts.refund().await;
    // As the app does in the background, the wallet ratchets on its own
    // payment before it takes coins anchored after it.
    alice.ratchet().await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(50_000));

    // Paid back once.
    s.payouts.refund().await;
    assert_eq!(s.payouts.payout(&id).unwrap().state, "refunded");
    assert_eq!(alice.balance(), Value(50_000));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn instructions_are_checked_on_receipt() {
    let policy = Policy {
        min_sats: 100,
        max_sats: 20_000,
        daily_sats: 25_000,
        retry_secs: 600,
        ..Policy::default()
    };
    let mut s = setup("instructions", policy).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(100_000)).await.unwrap();
    let refund = refund_request(&mut alice).await;
    // Pays `coin` sats with `instructions`; the coin is returned for
    // `reason`, or pays if none.
    let check = async |s: &mut Setup,
                       alice: &mut WalletService<NetworkProver>,
                       coin,
                       instructions: Instructions,
                       reason: Option<&str>| {
        pay_with(&s.payouts, alice, coin, Some(instructions.encode())).await;
        land(&mut s.nodes, alice).await;
        s.payouts.receive().await;
        let status = s.payouts.payout(&instructions.withdrawal).unwrap();
        match reason {
            Some(reason) => {
                assert_eq!(status.state, "refunding", "{status:?}");
                assert!(
                    status.reason.as_deref().unwrap().contains(reason),
                    "{status:?}"
                );
            }
            None => assert_eq!(status.state, "sending", "{status:?}"),
        }
    };
    check(
        &mut s,
        &mut alice,
        99,
        instructions("bob@pay.test", 99, &refund),
        Some("100 to 20000"),
    )
    .await;
    check(
        &mut s,
        &mut alice,
        1_000,
        instructions("bob@pay.test", 2_000, &refund),
        Some("not of the amount"),
    )
    .await;
    let mainnet =
        glass_core::testing::lightning_invoice(L1Network::Bitcoin, [4; 32], START, 3_600, None);
    check(
        &mut s,
        &mut alice,
        1_000,
        instructions(&mainnet, 1_000, &refund),
        Some("no Lightning destination"),
    )
    .await;
    let other_amount = invoice([2; 32], Some(5_000_000), 3_600);
    check(
        &mut s,
        &mut alice,
        1_000,
        instructions(&other_amount, 1_000, &refund),
        Some("no Lightning destination"),
    )
    .await;
    // An address must carry the hash of the metadata it is paid under.
    let mut bare = instructions("bob@pay.test", 1_000, &refund);
    bare.metadata_hash = None;
    check(
        &mut s,
        &mut alice,
        1_000,
        bare,
        Some("no Lightning destination"),
    )
    .await;
    // Paid on the Lightning network the payer took, or not at all.
    let mut elsewhere = instructions("bob@pay.test", 1_000, &refund);
    elsewhere.network = "regtest".into();
    check(
        &mut s,
        &mut alice,
        1_000,
        elsewhere,
        Some("pays on Lightning signet, not regtest"),
    )
    .await;

    // A pasted invoice is paid by one withdrawal at a time.
    s.lnd.knows([1; 32]);
    let pasted = invoice([1; 32], None, 3_600);
    let first = instructions(&pasted, 1_000, &refund);
    check(&mut s, &mut alice, 1_000, first.clone(), None).await;
    check(
        &mut s,
        &mut alice,
        1_000,
        instructions(&pasted, 1_000, &refund),
        Some("already being paid"),
    )
    .await;
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&first.withdrawal).unwrap().state, "paid");

    // The day's cap counts coins as they arrive.
    check(
        &mut s,
        &mut alice,
        20_000,
        instructions("bob@pay.test", 20_000, &refund),
        None,
    )
    .await;
    check(
        &mut s,
        &mut alice,
        5_000,
        instructions("bob@pay.test", 5_000, &refund),
        Some("paid all"),
    )
    .await;

    // A refund request it cannot pay keeps the coin, for the operator.
    let named = alice
        .new_request(Some(Value(5)), None)
        .await
        .unwrap()
        .encode()
        .unwrap();
    let kept = instructions("bob@pay.test", 1_000, &named);
    pay_with(&s.payouts, &mut alice, 1_000, Some(kept.encode())).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    assert_eq!(s.payouts.payout(&kept.withdrawal).unwrap().state, "kept");
    // So does one through another courier than the service's: the service
    // posts a refund to no place a payer names.
    let mut away = wallet(&Network {
        courier: Some("http://127.0.0.1:1".into()),
        ..s.nodes.network.clone()
    })
    .await;
    let foreign = refund_request(&mut away).await;
    let kept = instructions("bob@pay.test", 1_000, &foreign);
    pay_with(&s.payouts, &mut alice, 1_000, Some(kept.encode())).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    let status = s.payouts.payout(&kept.withdrawal).unwrap();
    assert_eq!(status.state, "kept", "{status:?}");
    assert!(status.reason.unwrap().contains("no refund request"));
    // Instructions it cannot read (an earlier build's, without the
    // network) that name a refund request it can pay send the coin back.
    let withdrawal = hex::encode([5; 16]);
    let earlier = serde_json::json!({
        "withdrawal": withdrawal,
        "to": "bob@pay.test",
        "amount": 1_000,
        "refund": refund,
        "metadata": METADATA,
    });
    pay_with(
        &s.payouts,
        &mut alice,
        1_000,
        Some(serde_json::to_vec(&earlier).unwrap()),
    )
    .await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    let status = s.payouts.payout(&withdrawal).unwrap();
    assert_eq!(status.state, "refunding", "{status:?}");
    assert!(status.reason.unwrap().contains("could not be read"));
}

/// A payout's answer, known or not yet, and the service's status are never
/// kept by a cache: an unknown payout's 404 would otherwise be served again
/// after its coin has arrived.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn payout_and_status_answers_are_not_cached() {
    let s = setup("no-store", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let id = withdraw(&s.payouts, &mut alice, "bob@pay.test", 1_000).await;
    s.payouts.receive().await;
    let url = spawn_router(glass_cli::lightning::router(s.payouts.clone())).await;
    for (path, status) in [
        (format!("payouts/{id}"), 200),
        ("payouts/unknown".to_owned(), 404),
        ("status".to_owned(), 200),
    ] {
        let response = reqwest::get(format!("{url}/{path}")).await.unwrap();
        assert_eq!(response.status().as_u16(), status, "{path}");
        assert_eq!(
            response.headers()[reqwest::header::CACHE_CONTROL],
            "no-store",
            "{path}"
        );
    }
}

/// A payout coin pays the address its instructions derive under the
/// service's identity, which its standing request carries, not the
/// request's own address; held preconfirmed, the service pays it out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payout_coin_pays_the_address_its_instructions_derive() {
    let s = setup("derived", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let request = alice.parse_request(&s.payouts.status().request).unwrap();
    let identity = request
        .identity
        .expect("the standing request carries the identity");
    let id = withdraw(&s.payouts, &mut alice, "bob@pay.test", 1_000).await;
    let sent = alice.history().last().unwrap().clone();
    let note = alice.wallet().note(&sent.coin).unwrap().to_vec();
    assert_eq!(Instructions::decode(&note).unwrap().withdrawal, id);
    assert_eq!(sent.counterparty, Address::of_note(&identity, &note));
    assert_eq!(sent.counterparty, request.address_for(Some(&note)));
    assert_ne!(sent.counterparty, request.opening.address());
    s.payouts.receive().await;
    assert_eq!(s.payouts.payout(&id).unwrap().state, "sending");
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&id).unwrap().state, "paid");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
}

/// A coin with payout instructions paid to the standing request's own
/// address, not the one its instructions derive, is no payout, whatever
/// they say: nothing binds them to it. It is returned to a refund request
/// the service can pay, with the reason, and kept otherwise; and it is
/// decided once, when first seen.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_coin_paid_to_the_standing_address_is_no_payout() {
    let mut s = setup("standing-address", Policy::default()).await;
    let (payouts, storage) = restorable(&s).await;
    s.payouts = payouts;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    // A plain request on the standing request's address, signed by the
    // service's wallet: it pays that address, whatever note comes with it.
    let plain = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .request_at(0, None, None)
    .unwrap();
    assert_eq!(plain.identity, None);
    let standing = alice.parse_request(&s.payouts.status().request).unwrap();
    assert_eq!(plain.opening, standing.opening);
    let refund = refund_request(&mut alice).await;
    let returned = instructions("bob@pay.test", 1_000, &refund);
    pay_request(&mut alice, plain.clone(), 1_000, Some(returned.encode())).await;
    assert_eq!(
        alice.history().last().unwrap().counterparty,
        plain.opening.address()
    );
    land(&mut s.nodes, &mut alice).await;
    let named = alice
        .new_request(Some(Value(5)), None)
        .await
        .unwrap()
        .encode()
        .unwrap();
    let kept = instructions("bob@pay.test", 1_000, &named);
    pay_request(&mut alice, plain, 1_000, Some(kept.encode())).await;
    s.payouts.receive().await;
    let status = s.payouts.payout(&returned.withdrawal).unwrap();
    assert_eq!(status.state, "refunding", "{status:?}");
    assert!(
        status
            .reason
            .as_deref()
            .unwrap()
            .contains("not paid to the address its payout instructions derive"),
        "{status:?}"
    );
    let status = s.payouts.payout(&kept.withdrawal).unwrap();
    assert_eq!(status.state, "kept", "{status:?}");
    assert!(
        status
            .reason
            .as_deref()
            .unwrap()
            .contains("not paid to the address its payout instructions derive"),
        "{status:?}"
    );
    pay_out(&s.payouts).await;
    assert_eq!(s.pay.issued.load(Ordering::SeqCst), 0);
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 0);
    // Credited, the returned one goes back to its refund request.
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    s.payouts.reconcile().await;
    s.payouts.refund().await;
    tokio::time::timeout(Duration::from_secs(20), s.nodes.flush_and_scan())
        .await
        .expect("the refund was published");
    s.payouts.refund().await;
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(49_000), "one coin came back");
    assert_eq!(
        s.payouts.payout(&returned.withdrawal).unwrap().state,
        "refunded"
    );
    assert_eq!(s.payouts.payout(&kept.withdrawal).unwrap().state, "kept");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 0);
}

/// Instructions without a salt are not read: a coin that carries them goes
/// back. The longest invoice paid through the service still fits in a
/// note with the rest of the instructions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn instructions_without_a_salt_are_not_read_and_the_longest_fit() {
    let s = setup("unsalted", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let refund = refund_request(&mut alice).await;
    let longest = Instructions {
        network: "regtest".into(),
        ..instructions(
            &"l".repeat(glass_wallet::lightning::MAX_INVOICE_CHARS),
            u64::MAX,
            &refund,
        )
    };
    assert!(
        longest.encode().len() <= glass_wallet::message::MAX_NOTE_BYTES,
        "{} bytes",
        longest.encode().len()
    );
    // With a withdrawal token, a fee cap and the refund request a wallet
    // makes, it fits too, with room for a courier's URL some 90 characters
    // longer than this one's (a request holds it in base64).
    let memoed = alice
        .new_request(None, Some("Lightning refund".into()))
        .await
        .unwrap()
        .encode()
        .unwrap();
    let with_token = Instructions {
        token: Some("f".repeat(2 * glass_wallet::withdrawal_tokens::TOKEN_LEN)),
        fee_cap_sats: 100,
        refund: memoed,
        ..longest
    };
    let bytes = with_token.encode().len();
    assert!(
        bytes + 120 <= glass_wallet::message::MAX_NOTE_BYTES,
        "{bytes} bytes"
    );
    let salted = instructions("bob@pay.test", 1_000, &refund);
    assert_eq!(Instructions::decode(&salted.encode()), Some(salted.clone()));
    let mut unsalted = serde_json::to_value(&salted).unwrap();
    unsalted.as_object_mut().unwrap().remove("salt");
    let unsalted = serde_json::to_vec(&unsalted).unwrap();
    assert_eq!(Instructions::decode(&unsalted), None);
    let short = Instructions {
        salt: "00".into(),
        ..salted.clone()
    };
    assert_eq!(Instructions::decode(&short.encode()), None);
    pay_with(&s.payouts, &mut alice, 1_000, Some(unsalted)).await;
    s.payouts.receive().await;
    // Returned, but still pending: reported coming back once it lands.
    let status = s.payouts.payout(&salted.withdrawal).unwrap();
    assert_eq!(status.state, "sending", "{status:?}");
    let reason = status.reason.unwrap();
    assert!(reason.contains("could not be read"), "{reason}");
    assert!(reason.contains("goes back once"), "{reason}");
}

/// Unreadable instructions whose withdrawal id is of the wrong type lose
/// the id, not the refund request: the coin goes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refund_is_read_apart_from_an_unreadable_withdrawal_id() {
    let mut s = setup("numeric-id", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let refund = refund_request(&mut alice).await;
    let note = serde_json::json!({ "withdrawal": 7, "refund": refund });
    pay_with(
        &s.payouts,
        &mut alice,
        1_000,
        Some(serde_json::to_vec(&note).unwrap()),
    )
    .await;
    assert_eq!(alice.balance(), Value(49_000));
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    s.payouts.reconcile().await;
    s.payouts.refund().await;
    // No refund made would leave nothing to land: bounded, so that fails.
    tokio::time::timeout(Duration::from_secs(20), s.nodes.flush_and_scan())
        .await
        .expect("the refund was published");
    s.payouts.refund().await;
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(50_000), "the coin came back");
}

/// A payout log restored from before a payout it made, beside the wallet
/// saved after it, refuses to start: replayed, it would pay that withdrawal
/// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_payout_log_than_its_wallet_refuses_to_start() {
    let s = setup("stale-log", Policy::default()).await;
    drop(s.payouts);
    let storage = s.storage.clone();
    let receiving = own_wallet(&s.storage, s.nodes.network.clone()).await;
    let payouts = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        receiving,
    )
    .await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let withdrawal = withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    payouts.receive().await;
    let log = s.dir.join(LOG_FILE);
    let received = std::fs::read(&log).unwrap();
    pay_out(&payouts).await;
    assert_eq!(payouts.payout(&withdrawal).unwrap().state, "paid");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    drop(payouts);

    // The log as it was before the payout, the wallet as it is now.
    std::fs::write(&log, &received).unwrap();
    let reopen = || async {
        WalletService::open_with_prover(
            s.nodes.network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage.clone()),
            PROVER,
        )
        .await
        .unwrap()
    };
    let refused = Payouts::new(
        reopen().await,
        Some(&log),
        s.lnd.clone(),
        s.pay.clone(),
        Policy::default(),
    )
    .await
    .err()
    .expect("refused");
    assert!(refused.to_string().contains("does not reach"), "{refused}");
    assert_eq!(
        std::fs::read(&log).unwrap(),
        received,
        "the log is left as it was"
    );
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
}

/// The service over its own wallet, and the storage the test can set that
/// wallet back by.
async fn restorable(s: &Setup) -> (Arc<Payouts>, Shared) {
    let storage = s.storage.clone();
    let receiving = own_wallet(&s.storage, s.nodes.network.clone()).await;
    let payouts = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        receiving,
    )
    .await;
    (payouts, storage)
}

/// The service over the wallet `storage` holds now.
async fn reopened(s: &Setup, storage: &Shared) -> Arc<Payouts> {
    let receiving = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap();
    open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        receiving,
    )
    .await
}

/// The service's wallet and payout log restored together, from a backup
/// taken before a payout: they agree, so they open, but LND holds the payout,
/// carrying the coin's tag, that the log no longer records. Payouts and
/// refunds pause until the operator settles it: the coin is not paid again,
/// nor returned once its window is over, nor is a coin received since paid;
/// `/status` and `/health` say why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_restored_from_a_backup_pauses_payouts_and_refunds() {
    use glass_wallet::storage::Storage;
    let mut s = setup("restored-backup", Policy::default()).await;
    let (payouts, storage) = restorable(&s).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let withdrawal = withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    let log = s.dir.join(LOG_FILE);
    let backup = (
        storage.0.load().await.unwrap().unwrap(),
        std::fs::read(&log).unwrap(),
    );
    pay_out(&payouts).await;
    assert_eq!(payouts.payout(&withdrawal).unwrap().state, "paid");
    assert_eq!(payouts.paused(), None);
    drop(payouts);

    storage.0.save(&backup.0).await.unwrap();
    std::fs::write(&log, &backup.1).unwrap();
    let payouts = reopened(&s, &storage).await;
    let url = spawn_router(glass_cli::lightning::router(payouts.clone())).await;
    let another = withdraw(&payouts, &mut alice, "bob@pay.test", 2_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    s.clock
        .fetch_add(Policy::default().retry_secs + 1, Ordering::SeqCst);
    for _ in 0..2 {
        pay_out(&payouts).await;
        payouts.refund().await;
    }
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1, "paid again");
    let paused = payouts.paused().expect("paused");
    assert!(paused.contains("does not record"), "{paused}");
    assert_eq!(payouts.status().paused, Some(paused));
    for id in [&withdrawal, &another] {
        assert_ne!(payouts.payout(id).unwrap().state, "refunded");
    }
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(47_000), "a coin came back");
    let health = reqwest::get(format!("{url}/health")).await.unwrap();
    assert_eq!(health.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
}

/// A service wallet restored from a backup taken before it was first paid,
/// its payout log lost: it holds no coin, so it starts over a new log, which
/// looks through LND's payments from the first. The coin's payout, tagged
/// with the coin, is there: the service pauses rather than pay it again
/// when the coin is handed over anew.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_early_wallet_without_its_log_pauses_on_the_payout_lnd_holds() {
    use glass_wallet::storage::Storage;
    let mut s = setup("early-wallet", Policy::default()).await;
    let (payouts, storage) = restorable(&s).await;
    let early = storage.0.load().await.unwrap().unwrap();
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    drop(payouts);

    storage.0.save(&early).await.unwrap();
    std::fs::remove_file(s.dir.join(LOG_FILE)).unwrap();
    let payouts = reopened(&s, &storage).await;
    land(&mut s.nodes, &mut alice).await;
    assert!(
        alice
            .deliver_completed()
            .await
            .iter()
            .any(|(_, result)| result.is_ok())
    );
    payouts.receive().await;
    pay_out(&payouts).await;
    pay_out(&payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1, "paid again");
    assert!(payouts.paused().is_some());
}

/// A proof service that serves nothing (a 404 to every request) proves
/// nothing: the wallet is not told current on the absence of a
/// publication under its next key, so the service holds and pays nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_not_proven_current_holds_payouts() {
    let s = setup("unproven-wallet", Policy::default()).await;
    let (payouts, storage) = restorable(&s).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    payouts.receive().await;
    drop(payouts);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let empty = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, axum::Router::new()).await });
    let mut network = s.nodes.network.clone();
    network.vrpc = Some(empty.clone());
    network.archive = Some(empty);
    let receiving = WalletService::open_with_prover(
        network,
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap();
    let payouts = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        receiving,
    )
    .await;
    pay_out(&payouts).await;
    pay_out(&payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 0, "paid unproven");
    let hold = payouts.hold().expect("held");
    assert!(hold.contains("current"), "{hold}");
    assert!(payouts.paused().is_none(), "a hold, not a pause");
    // `/health` answers 503 on a hold as on a pause, with the reason.
    let url = spawn_router(glass_cli::lightning::router(payouts.clone())).await;
    let health = reqwest::get(format!("{url}/health")).await.unwrap();
    assert_eq!(health.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let text = health.text().await.unwrap();
    assert!(text.contains(&hold), "{text}");
}

/// A coin returned to its payer, then the service's wallet and log restored
/// from before the coin arrived and the coin handed over again: LND holds no
/// payout of it, but the ledger holds the refund's sigil under the wallet's
/// next key, so the wallet is an older copy of its account and the service
/// pauses rather than pay out a coin it already gave back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_older_than_its_last_refund_pauses_payouts() {
    older_than_its_last_refund("refunded", Services::Current).await;
}

/// The same, with an archive that lags behind the vRPC: it proves the
/// wallet's next key unspent through a root before the refund, which is
/// valid, but the vRPC holds the refund, so the wallet is told stale all
/// the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lagging_proof_service_does_not_hide_a_later_refund() {
    older_than_its_last_refund("refunded-lagging", Services::LaggingArchive).await;
}

/// The same, with the refund also out of the vRPC's reach (pruned): no
/// service holds its publication, and the archive's range, valid but
/// ending before the vRPC's tip, proves nothing short of that tip, so the
/// service holds rather than pay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lagging_archive_behind_a_pruned_vrpc_holds_payouts() {
    older_than_its_last_refund("refunded-pruned", Services::PrunedVrpc).await;
}

/// The same, the other way round: the vRPC lags before the refund, and the
/// archive names no tip at all. A service that names none may be the one
/// that has seen the refund, so the vRPC's tip is not taken for the newest
/// and the service holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lagging_vrpc_beside_an_archive_without_a_tip_holds_payouts() {
    older_than_its_last_refund("refunded-tipless", Services::LaggingVrpc).await;
}

/// An archive behind the wallet (its tip a root the wallet's extends) holds
/// nothing up: the current vRPC's proof covers its tip, so a healthy
/// service pays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archive_behind_the_wallet_does_not_hold_payouts() {
    let mut s = setup("archive-behind", Policy::default()).await;
    let vrpc = s.nodes.network.vrpc.clone().unwrap();
    let archive = Lagging::default();
    let url = archive.spawn(vrpc.clone()).await;
    archive.freeze(&vrpc).await;
    let mut network = s.nodes.network.clone();
    network.archive = Some(url);
    // The ledger moves on past the archive's tip before the service's
    // wallet is made, on a payment to another service.
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    withdraw(&s.payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    let dir = s.dir.join("behind");
    std::fs::create_dir_all(&dir).unwrap();
    let receiving = WalletService::create_with_prover(
        network,
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    let payouts = open(&dir, &s.lnd, &s.pay, &s.clock, Policy::default(), receiving).await;
    let id = withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    assert_eq!(payouts.hold(), None);
    assert_eq!(payouts.payout(&id).unwrap().state, "paid");
}

/// A proof service that lags from a moment on: it forwards to `upstream`,
/// except that from [`Lagging::freeze`] its tip (an archive's `/tip`, a
/// vRPC's tip probe) and the range proofs it was asked for before are
/// answered as they were then, and it knows no publication at all.
/// [`Lagging::pruned`] is a vRPC that has pruned the history: its tip is
/// current, but it proves nothing from that far back.
#[derive(Clone, Default)]
struct Lagging {
    frozen: Arc<std::sync::atomic::AtomicBool>,
    /// Answers kept from before the freeze, by path.
    kept: Arc<StdMutex<HashMap<String, Vec<u8>>>>,
}

/// The path a vRPC's tip is asked at.
fn tip_probe() -> String {
    format!("non-inclusion/{}", hex::encode([0u8; 32]))
}

/// `upstream`'s tip, as an archive answers `/tip`.
async fn archive_tip(upstream: &str) -> Vec<u8> {
    use glass_core::validator::AttestedResponse;
    use glass_core::vrpc::{NonInclusionResponse, TipResponse};
    let probe = reqwest::get(format!("{upstream}/{}", tip_probe()))
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let probe: AttestedResponse<NonInclusionResponse> =
        glass_core::wire::decode_exact(&probe).unwrap();
    glass_core::wire::encode(&AttestedResponse {
        response: TipResponse {
            root: probe.response.root,
            tip_height: None,
        },
        consensus: probe.consensus,
        attestation: probe.attestation,
    })
}

impl Lagging {
    fn pruned() -> Self {
        let pruned = Self::default();
        pruned.frozen.store(true, Ordering::SeqCst);
        pruned
    }

    async fn spawn(&self, upstream: String) -> String {
        let lagging = self.clone();
        let router = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let lagging = lagging.clone();
            let upstream = upstream.clone();
            async move {
                use axum::response::IntoResponse;
                let path = uri.path().trim_start_matches('/').to_owned();
                let range = path.starts_with("non-inclusion-range/");
                if path.starts_with("inclusion/") || path.starts_with("publication") {
                    return axum::http::StatusCode::NOT_FOUND.into_response();
                }
                if lagging.frozen.load(Ordering::SeqCst) {
                    if let Some(body) = lagging.kept.lock().unwrap().get(&path) {
                        return body.clone().into_response();
                    }
                    if range {
                        return axum::http::StatusCode::NOT_FOUND.into_response();
                    }
                }
                if path == "tip" {
                    return archive_tip(&upstream).await.into_response();
                }
                let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
                let response = reqwest::get(format!("{upstream}/{path}{query}"))
                    .await
                    .unwrap();
                let status = axum::http::StatusCode::from_u16(response.status().as_u16()).unwrap();
                let body = response.bytes().await.unwrap().to_vec();
                if range && status.is_success() {
                    lagging.kept.lock().unwrap().insert(path, body.clone());
                }
                (status, body).into_response()
            }
        });
        spawn_router(router).await
    }

    /// Lag from here: `upstream`'s tip now is the one it goes on naming.
    async fn freeze(&self, upstream: &str) {
        let probe = reqwest::get(format!("{upstream}/{}", tip_probe()))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .to_vec();
        let tip = archive_tip(upstream).await;
        let mut kept = self.kept.lock().unwrap();
        kept.insert(tip_probe(), probe);
        kept.insert("tip".into(), tip);
        self.frozen.store(true, Ordering::SeqCst);
    }
}

/// Which proof services the restored service asks.
#[derive(Clone, Copy, PartialEq)]
enum Services {
    /// The vRPC alone, current.
    Current,
    /// A current vRPC and an archive lagging before the refund.
    LaggingArchive,
    /// That archive, and a vRPC that has pruned the refund.
    PrunedVrpc,
    /// A vRPC lagging before the refund and an archive that names no tip.
    LaggingVrpc,
}

async fn older_than_its_last_refund(name: &str, services: Services) {
    use glass_wallet::storage::Storage;
    // A short window, so the coin goes back before the address's invoices
    // expire.
    let policy = Policy {
        retry_secs: 2,
        ..Policy::default()
    };
    let mut s = setup(name, policy.clone()).await;
    let storage = s.storage.clone();
    let receiving = own_wallet(&s.storage, s.nodes.network.clone()).await;
    let payouts = open(&s.dir, &s.lnd, &s.pay, &s.clock, policy.clone(), receiving).await;
    let log = s.dir.join(LOG_FILE);
    let backup = (
        storage.0.load().await.unwrap().unwrap(),
        std::fs::read(&log).unwrap(),
    );
    // The lagging service's range for the backup's next key, read while
    // it is unspent; from then on it lags there.
    let vrpc = s.nodes.network.vrpc.clone().unwrap();
    let mut restored = s.nodes.network.clone();
    if services != Services::Current {
        let lagging = Lagging::default();
        let url = lagging.spawn(vrpc.clone()).await;
        let early = glass_wallet::Wallet::from_keyfile_with_prover(&backup.0, PROVER).unwrap();
        let path = format!(
            "{url}/non-inclusion-range/{}/{}",
            hex::encode(early.next_nullifier().0),
            hex::encode(early.anchor().digest())
        );
        assert!(reqwest::get(path).await.unwrap().status().is_success());
        lagging.freeze(&vrpc).await;
        if services == Services::LaggingVrpc {
            restored.vrpc = Some(url);
            restored.archive = Some(spawn_router(axum::Router::new()).await);
        } else {
            restored.archive = Some(url);
        }
    }
    if services == Services::PrunedVrpc {
        restored.vrpc = Some(Lagging::pruned().spawn(vrpc.clone()).await);
    }
    let held = matches!(services, Services::PrunedVrpc | Services::LaggingVrpc);
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    s.pay.down.store(true, Ordering::SeqCst);
    let withdrawal = withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    s.clock.fetch_add(3, Ordering::SeqCst);
    payouts.refund().await;
    s.nodes.flush_and_scan().await;
    payouts.refund().await;
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(50_000), "refunded");
    assert_eq!(payouts.payout(&withdrawal).unwrap().state, "refunded");
    drop(payouts);

    s.pay.down.store(false, Ordering::SeqCst);
    storage.0.save(&backup.0).await.unwrap();
    std::fs::write(&log, &backup.1).unwrap();
    let receiving = WalletService::open_with_prover(
        restored,
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap();
    let payouts = open(&s.dir, &s.lnd, &s.pay, &s.clock, policy, receiving).await;
    // Told at once, while the wallet still holds the backup's root.
    payouts.reconcile().await;
    if held {
        // Nothing shows the wallet stale, nor proves it current.
        let hold = payouts.hold().expect("held");
        assert!(hold.contains("current"), "{hold}");
    } else {
        let paused = payouts.paused().expect("paused");
        assert!(paused.contains("older copy"), "{paused}");
    }
    // The payer hands the refunded coin over again, from its own record.
    let coin = alice
        .history()
        .iter()
        .find(|t| t.direction == glass_wallet::Direction::Sent)
        .unwrap()
        .id;
    alice
        .deliver(
            coin,
            glass_wallet::service::Destination::Courier(s.nodes.network.courier.clone().unwrap()),
        )
        .await
        .unwrap();
    payouts.receive().await;
    pay_out(&payouts).await;
    pay_out(&payouts).await;
    assert_eq!(
        s.lnd.sends.load(Ordering::SeqCst),
        0,
        "paid out a refunded coin"
    );
    assert!(payouts.hold().is_some());
}

/// A pass whose look through LND's payments fails, after one that read them
/// to their end, leaves new attempts waiting: only a pass that reads them
/// whole lets one go out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_look_through_lnd_holds_new_attempts() {
    let mut s = setup("unlisted", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    pay_out(&s.payouts).await;
    s.lnd.unlisted.store(true, Ordering::SeqCst);
    let withdrawal = withdraw(&s.payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 0);
    // Held, and said so: a wallet pays nothing new meanwhile.
    let held = s.payouts.status().paused.expect("held");
    assert!(held.contains("not yet looked through"), "{held}");
    assert!(s.payouts.hold().is_some());
    let url = spawn_router(glass_cli::lightning::router(s.payouts.clone())).await;
    let health = reqwest::get(format!("{url}/health")).await.unwrap();
    assert_eq!(health.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert!(health.text().await.unwrap().contains(&held));
    s.lnd.unlisted.store(false, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&withdrawal).unwrap().state, "paid");
    let health = reqwest::get(format!("{url}/health")).await.unwrap();
    assert_eq!(health.status(), reqwest::StatusCode::OK);
}

/// A pasted invoice whose first attempt failed and whose retry paid, the
/// service then restored from before the retry: the log records the coin's
/// attempt at that hash as failed, and LND's listing, read from a cursor
/// past the hash's payment, shows nothing new. Before the coin goes back,
/// LND is asked about the hash: its payment carries the coin's tag, which
/// contradicts the log, and the service pauses rather than refund it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pasted_invoice_paid_after_a_restored_failure_pauses_its_refund() {
    use glass_wallet::storage::Storage;
    let mut s = setup("retried-invoice", Policy::default()).await;
    let (payouts, storage) = restorable(&s).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let preimage = [90; 32];
    s.lnd.knows(preimage);
    let pasted = invoice(preimage, None, 7_200);
    *s.lnd.script.lock().unwrap() = vec![Payment::Failed("FAILURE_REASON_NO_ROUTE".into())];
    let withdrawal = withdraw(&payouts, &mut alice, &pasted, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    let log = s.dir.join(LOG_FILE);
    let backup = (
        storage.0.load().await.unwrap().unwrap(),
        std::fs::read(&log).unwrap(),
    );
    s.clock.fetch_add(10, Ordering::SeqCst);
    pay_out(&payouts).await;
    assert_eq!(payouts.payout(&withdrawal).unwrap().state, "paid");
    drop(payouts);

    storage.0.save(&backup.0).await.unwrap();
    std::fs::write(&log, &backup.1).unwrap();
    let payouts = reopened(&s, &storage).await;
    s.clock
        .fetch_add(Policy::default().retry_secs + 1, Ordering::SeqCst);
    pay_out(&payouts).await;
    payouts.refund().await;
    let paused = payouts.paused().expect("paused");
    assert!(paused.contains("records as failed"), "{paused}");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2);
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        alice.balance(),
        Value(49_000),
        "refunded on top of the payout"
    );
    // Kept in the log: paused again on a restart, before any pass.
    drop(payouts);
    let payouts = reopened(&s, &storage).await;
    assert_eq!(payouts.paused(), Some(paused));
}

/// A payout in LND at a hash one coin's attempt failed at, carrying another
/// coin's tag: the log records no attempt of that coin at the hash, so the
/// hash's failed attempt by the first coin does not account for it, and the
/// service pauses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payout_at_a_hash_another_coin_failed_at_pauses_payouts() {
    let mut s = setup("other-coin-hash", Policy::default()).await;
    let (payouts, _storage) = restorable(&s).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let preimage = [91; 32];
    s.lnd.knows(preimage);
    let pasted = invoice(preimage, None, 7_200);
    *s.lnd.script.lock().unwrap() = vec![Payment::Failed("FAILURE_REASON_NO_ROUTE".into())];
    withdraw(&payouts, &mut alice, &pasted, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2);
    assert!(payouts.paused().is_none());

    // The pasted invoice's hash, paid under the second coin's tag.
    let hash = sha256::Hash::hash(&preimage).to_byte_array();
    let other = s.lnd.payments.lock().unwrap()[1].2.clone();
    s.lnd
        .payments
        .lock()
        .unwrap()
        .push((hash, pasted.clone(), other));
    s.lnd.outcomes.lock().unwrap().insert(
        hash,
        Payment::Succeeded {
            preimage: hex::encode(preimage),
            fee_msat: 1_000,
        },
    );
    pay_out(&payouts).await;
    assert!(payouts.paused().is_some());
}

/// An address that hands out the same invoice on a retry, which pays after
/// the first attempt failed, the service then restored from between the
/// two: the log records the coin's attempt at that hash as failed. Before
/// the coin goes back LND is asked about every hash it was attempted at,
/// and the payment carrying its tag pauses the service instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_address_paid_on_a_repeated_invoice_after_a_restore_pauses_its_refund() {
    use glass_wallet::storage::Storage;
    let mut s = setup("repeated-invoice", Policy::default()).await;
    let (payouts, storage) = restorable(&s).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    s.pay.repeat.store(true, Ordering::SeqCst);
    *s.lnd.script.lock().unwrap() = vec![Payment::Failed("FAILURE_REASON_NO_ROUTE".into())];
    let withdrawal = withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    let log = s.dir.join(LOG_FILE);
    let backup = (
        storage.0.load().await.unwrap().unwrap(),
        std::fs::read(&log).unwrap(),
    );
    s.clock.fetch_add(10, Ordering::SeqCst);
    pay_out(&payouts).await;
    assert_eq!(payouts.payout(&withdrawal).unwrap().state, "paid");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2);
    drop(payouts);

    storage.0.save(&backup.0).await.unwrap();
    std::fs::write(&log, &backup.1).unwrap();
    let payouts = reopened(&s, &storage).await;
    s.pay.down.store(true, Ordering::SeqCst);
    s.clock
        .fetch_add(Policy::default().retry_secs + 1, Ordering::SeqCst);
    pay_out(&payouts).await;
    payouts.refund().await;
    let paused = payouts.paused().expect("paused");
    assert!(paused.contains("records as failed"), "{paused}");
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        alice.balance(),
        Value(49_000),
        "refunded on top of the payout"
    );
}

/// The same, restored within the coin's retry window, the address now
/// handing out a fresh invoice: before the next attempt LND is asked about
/// the coin's earlier attempts, and the payment carrying its tag pauses the
/// service rather than pay the withdrawal a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retry_after_a_restore_checks_the_coins_earlier_attempts() {
    use glass_wallet::storage::Storage;
    let mut s = setup("earlier-attempts", Policy::default()).await;
    let (payouts, storage) = restorable(&s).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    s.pay.repeat.store(true, Ordering::SeqCst);
    *s.lnd.script.lock().unwrap() = vec![Payment::Failed("FAILURE_REASON_NO_ROUTE".into())];
    let withdrawal = withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    let log = s.dir.join(LOG_FILE);
    let backup = (
        storage.0.load().await.unwrap().unwrap(),
        std::fs::read(&log).unwrap(),
    );
    s.clock.fetch_add(10, Ordering::SeqCst);
    pay_out(&payouts).await;
    assert_eq!(payouts.payout(&withdrawal).unwrap().state, "paid");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2);
    drop(payouts);

    storage.0.save(&backup.0).await.unwrap();
    std::fs::write(&log, &backup.1).unwrap();
    let payouts = reopened(&s, &storage).await;
    s.pay.repeat.store(false, Ordering::SeqCst);
    s.clock.fetch_add(10, Ordering::SeqCst);
    pay_out(&payouts).await;
    pay_out(&payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2, "paid a second time");
    let paused = payouts.paused().expect("paused");
    assert!(paused.contains("records as failed"), "{paused}");
}

/// A service restored from before a refund that its newer state had sent
/// but that had not landed yet: at start the wallet is current as far as
/// the ledger shows, but the wallet is asked again each pass, and once the
/// refund lands the service pauses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refund_landing_after_a_restore_pauses_the_service() {
    use glass_wallet::storage::Storage;
    let policy = Policy {
        retry_secs: 2,
        ..Policy::default()
    };
    let mut s = setup("late-refund", policy.clone()).await;
    let storage = s.storage.clone();
    let receiving = own_wallet(&s.storage, s.nodes.network.clone()).await;
    let payouts = open(&s.dir, &s.lnd, &s.pay, &s.clock, policy.clone(), receiving).await;
    let log = s.dir.join(LOG_FILE);
    let backup = (
        storage.0.load().await.unwrap().unwrap(),
        std::fs::read(&log).unwrap(),
    );
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    s.pay.down.store(true, Ordering::SeqCst);
    withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    s.clock.fetch_add(3, Ordering::SeqCst);
    // The refund is published, not landed.
    payouts.refund().await;
    drop(payouts);

    storage.0.save(&backup.0).await.unwrap();
    std::fs::write(&log, &backup.1).unwrap();
    let receiving = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap();
    let payouts = open(&s.dir, &s.lnd, &s.pay, &s.clock, policy, receiving).await;
    pay_out(&payouts).await;
    assert_eq!(payouts.paused(), None, "current as far as the ledger shows");
    s.nodes.flush_and_scan().await;
    pay_out(&payouts).await;
    let paused = payouts.paused().expect("paused once the refund landed");
    assert!(paused.contains("older copy"), "{paused}");
    // Kept in the log: paused again on a restart, whatever the ledger
    // serves by then.
    drop(payouts);
    let receiving = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap();
    let payouts = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        receiving,
    )
    .await;
    assert_eq!(payouts.paused(), Some(paused));
}

/// A fresh wallet and log over the LND that paid an earlier wallet's
/// payouts: LND's history holds payouts with this service's tag that the
/// new log does not record, so it pauses, until the operator starts it with
/// `--skip-lnd-history`, its word that those are settled. That is refused
/// once the log holds a coin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_start_over_a_settled_lnd_goes_on_once_the_operator_says_so() {
    let mut s = setup("fresh-start", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    withdraw(&s.payouts, &mut alice, "bob@pay.test", 1_000).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    drop(s.payouts);
    std::fs::remove_file(s.dir.join(LOG_FILE)).unwrap();

    let fresh =
        async |wallet| open(&s.dir, &s.lnd, &s.pay, &s.clock, Policy::default(), wallet).await;
    let payouts = fresh(wallet(&s.nodes.network).await).await;
    pay_out(&payouts).await;
    assert!(
        payouts.paused().is_some(),
        "the earlier payout is no record of this log's"
    );
    // A log that has looked, and holds no coin, is paused on those payouts
    // alone: the operator's word settles them too.
    payouts.skip_lnd_history().await.unwrap();
    pay_out(&payouts).await;
    assert_eq!(payouts.hold(), None);
    drop(payouts);
    std::fs::remove_file(s.dir.join(LOG_FILE)).unwrap();

    let payouts = fresh(wallet(&s.nodes.network).await).await;
    payouts.skip_lnd_history().await.unwrap();
    pay_out(&payouts).await;
    assert_eq!(payouts.hold(), None);
    land(&mut s.nodes, &mut alice).await;
    let withdrawal = withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    assert_eq!(payouts.payout(&withdrawal).unwrap().state, "paid");
    assert!(
        payouts.skip_lnd_history().await.is_err(),
        "the log holds a coin"
    );
}

/// A payout log holding a credited coin not yet paid out, opened with
/// another Glass wallet on the same network and LND node (a fresh one, with
/// no checkpoint to hold the log to): refused before anything is signed or
/// sent, since that wallet holds none of the log's coins, which would go
/// from `sending` to `lost` and never back to their payers. The log is left
/// as it was; its own wallet goes on with it. A first line naming no wallet
/// is refused too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payout_log_is_refused_with_another_wallet() {
    let mut s = setup("other-wallet", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    s.pay.down.store(true, Ordering::SeqCst);
    let id = withdraw(&s.payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&id).unwrap().state, "sending");
    drop(s.payouts);
    s.pay.down.store(false, Ordering::SeqCst);

    let log = s.dir.join(LOG_FILE);
    let written = std::fs::read(&log).unwrap();
    let other = wallet(&s.nodes.network).await;
    let identity = |wallet: &WalletService<NetworkProver>| hex::encode(wallet.wallet().identity());
    let own = identity(&own_wallet(&s.storage, s.nodes.network.clone()).await);
    let mismatch = format!(
        "records the coins of Glass wallet {own}, not {}",
        identity(&other)
    );
    let refused = Payouts::new(
        other,
        Some(&log),
        s.lnd.clone(),
        s.pay.clone(),
        Policy::default(),
    )
    .await
    .err()
    .expect("refused with another wallet");
    assert!(refused.to_string().contains(&mismatch), "{refused}");
    assert_eq!(std::fs::read(&log).unwrap(), written, "left as it was");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 0);

    // Its own wallet goes on with it: the coin is paid.
    let payouts = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        own_wallet(&s.storage, s.nodes.network.clone()).await,
    )
    .await;
    assert_eq!(payouts.payout(&id).unwrap().state, "sending");
    s.clock.fetch_add(10, Ordering::SeqCst);
    pay_out(&payouts).await;
    assert_eq!(payouts.payout(&id).unwrap().state, "paid");
    drop(payouts);

    // A first line naming no wallet.
    let log_text = std::fs::read_to_string(&log).unwrap();
    let (header, rest) = log_text.split_once('\n').unwrap();
    let mut header: serde_json::Value = serde_json::from_str(header).unwrap();
    assert_eq!(header["wallet"], serde_json::Value::String(own));
    header.as_object_mut().unwrap().remove("wallet");
    let unbound = format!("{header}\n{rest}");
    std::fs::write(&log, &unbound).unwrap();
    let refused = Payouts::new(
        own_wallet(&s.storage, s.nodes.network.clone()).await,
        Some(&log),
        s.lnd.clone(),
        s.pay.clone(),
        Policy::default(),
    )
    .await
    .err()
    .expect("refused with no wallet named");
    assert!(
        refused.to_string().contains("names no Glass wallet"),
        "{refused}"
    );
    assert_eq!(std::fs::read_to_string(&log).unwrap(), unbound);
}

/// A service wallet that has been paid, opened over no payout log (a wallet
/// restored without it, or a log lost), refuses to start: its coins would be
/// taken for new ones and paid out again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paid_wallet_without_its_payout_log_refuses_to_start() {
    let s = setup("no-log", Policy::default()).await;
    drop(s.payouts);
    let storage = s.storage.clone();
    let receiving = own_wallet(&s.storage, s.nodes.network.clone()).await;
    let payouts = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        receiving,
    )
    .await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    drop(payouts);

    std::fs::remove_file(s.dir.join(LOG_FILE)).unwrap();
    let receiving = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
        PROVER,
    )
    .await
    .unwrap();
    let refused = Payouts::new(
        receiving,
        Some(&s.dir.join(LOG_FILE)),
        s.lnd.clone(),
        s.pay.clone(),
        Policy::default(),
    )
    .await
    .err()
    .expect("refused");
    assert!(
        refused.to_string().contains("restore the payout log"),
        "{refused}"
    );
    assert!(!s.dir.join(LOG_FILE).exists(), "no new log was started");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
}

/// An invoice naming no amount, its payment by one coin at 1,000 sats
/// failed in LND, and another coin's attempt at it, for 2,000, logged but
/// never sent (the service stopped, or LND was out of reach, in between).
/// LND answers the lookup of that attempt with the earlier coin's failed
/// payment, which is not this attempt's: LND knows none of it, so the
/// attempt is waited on for the submission grace period, then failed, and
/// the coin is tried again and paid, rather than left under way for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_earlier_failed_payment_of_the_invoice_is_not_a_later_attempts() {
    let mut s = setup("failed-other-amount", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let preimage = [44; 32];
    s.lnd.knows(preimage);
    let pasted = invoice(preimage, None, 7 * 86_400);

    // The first coin's payment fails, and the coin goes back.
    *s.lnd.script.lock().unwrap() = vec![Payment::Failed("FAILURE_REASON_NO_ROUTE".into())];
    let first = withdraw(&s.payouts, &mut alice, &pasted, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    s.clock
        .fetch_add(Policy::default().retry_secs + 1, Ordering::SeqCst);
    s.payouts.refund().await;
    assert_eq!(s.payouts.payout(&first).unwrap().state, "refunded");

    // The second coin's attempt is logged, and never reaches LND.
    s.lnd.unreachable.store(true, Ordering::SeqCst);
    let second = withdraw(&s.payouts, &mut alice, &pasted, 2_000).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&second).unwrap().state, "sending");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    s.lnd.unreachable.store(false, Ordering::SeqCst);

    // Within the grace period it is waited on.
    s.clock.fetch_add(30, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&second).unwrap();
    assert_eq!(status.state, "sending");
    assert_eq!(status.reason, None, "waited on, not failed");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    // After it, failed as never sent, and tried again after its gap: paid.
    s.clock.fetch_add(31, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&second).unwrap();
    assert_eq!(status.state, "sending");
    assert_eq!(
        status.reason.as_deref(),
        Some("the payment never reached the Lightning node")
    );
    s.clock.fetch_add(5, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&second).unwrap();
    assert_eq!(status.state, "paid", "{status:?}");
    assert_eq!(status.preimage, Some(hex::encode(preimage)));
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2);
}

/// The same, with the later coin's attempt for the amount the earlier one
/// failed at: LND's failed payment of the hash fits the attempt in every
/// field, and still may not be its own. It is waited on for the grace
/// period like no payment at all, so a send still on its way is not taken
/// for failed, and its coin not returned, on an earlier coin's failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_earlier_failure_at_the_same_amount_waits_out_the_grace_period() {
    let mut s = setup("failed-same-amount", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let preimage = [45; 32];
    s.lnd.knows(preimage);
    let pasted = invoice(preimage, None, 7 * 86_400);

    *s.lnd.script.lock().unwrap() = vec![Payment::Failed("FAILURE_REASON_NO_ROUTE".into())];
    let first = withdraw(&s.payouts, &mut alice, &pasted, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    s.clock
        .fetch_add(Policy::default().retry_secs + 1, Ordering::SeqCst);
    s.payouts.refund().await;
    assert_eq!(s.payouts.payout(&first).unwrap().state, "refunded");

    // The second coin's attempt, for the same amount, is logged, and has
    // not reached LND, which still holds the first coin's failure.
    s.lnd.unreachable.store(true, Ordering::SeqCst);
    let second = withdraw(&s.payouts, &mut alice, &pasted, 1_000).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&second).unwrap().state, "sending");
    s.lnd.unreachable.store(false, Ordering::SeqCst);

    s.clock.fetch_add(30, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&second).unwrap();
    assert_eq!(status.state, "sending");
    assert_eq!(status.reason, None, "waited on, not failed");
    // After the grace period the failure stands, and the coin is tried
    // again after its gap: paid.
    s.clock.fetch_add(31, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&second).unwrap();
    assert_eq!(status.state, "sending");
    assert!(status.reason.is_some(), "{status:?}");
    s.clock.fetch_add(5, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&second).unwrap();
    assert_eq!(status.state, "paid", "{status:?}");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_answer_is_looked_up_after_a_restart_and_never_sent_again() {
    let mut s = setup("lost", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let preimage = [42; 32];
    s.lnd.knows(preimage);
    let pasted = invoice(preimage, Some(3_000_000), 3_600);
    let id = withdraw(&s.payouts, &mut alice, &pasted, 3_000).await;
    s.payouts.receive().await;
    assert!(
        matches!(&s.payouts.payout(&id).unwrap().destination, Some(Destination::Invoice { invoice, .. }) if *invoice == pasted)
    );
    s.lnd.lose_answers.store(true, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&id).unwrap().state, "sending");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);

    // After a restart the attempt is looked up by its hash: paid, without
    // a second send, and never paid back.
    drop(s.payouts);
    let reopened = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        own_wallet(&s.storage, s.nodes.network.clone()).await,
    )
    .await;
    s.clock.fetch_add(10_000, Ordering::SeqCst);
    pay_out(&reopened).await;
    let status = reopened.payout(&id).unwrap();
    assert_eq!(status.state, "paid");
    assert_eq!(status.preimage, Some(hex::encode(preimage)));
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    s.nodes.flush_and_scan().await;
}

/// An attempt logged as under way whose answer was lost, its invoice then
/// paid through the same LND outside the service (no payout tag): LND's
/// payment of the hash is not the coin's, so the attempt is not settled as
/// paid on it, and stays under way for the operator.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_of_the_invoice_without_the_coins_tag_does_not_settle_it() {
    let s = setup("untagged", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let preimage = [43; 32];
    s.lnd.knows(preimage);
    let pasted = invoice(preimage, Some(3_000_000), 3_600);
    let id = withdraw(&s.payouts, &mut alice, &pasted, 3_000).await;
    s.payouts.receive().await;
    s.lnd.lose_answers.store(true, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&id).unwrap().state, "sending");
    // The payment LND holds of the hash is another client's.
    s.lnd.payments.lock().unwrap()[0].2.clear();
    s.lnd.lose_answers.store(false, Ordering::SeqCst);
    s.clock.fetch_add(10_000, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&id).unwrap().state, "sending");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
}

/// Serve `payouts`'s routes to wallets after one pass of its checks, as the
/// service's loop makes it before paying or returning anything: one that
/// has not looked yet holds wallets back (`/status`, `paused`).
async fn served(payouts: &Arc<Payouts>) -> String {
    payouts.reconcile().await;
    spawn_router(glass_cli::lightning::router(payouts.clone())).await
}

/// A wallet's `withdraw` setting for the payout service at `lightning`: a
/// bridge whose status names it, which is how a wallet finds the service.
async fn withdraw_at(lightning: &str) -> String {
    let status = serde_json::json!({
        "bridge": hex::encode(
            glass_core::claim::withdrawal::BridgeKey::new(
                secp256k1::SecretKey::from_slice(&[3; 32]).unwrap(),
            )
            .public()
            .to_bytes(),
        ),
        "lightning": lightning,
        "depth": 1,
        "scripts": ["p2wpkh", "p2wsh", "p2tr"],
        "min_value": 1000,
    });
    spawn_router(axum::Router::new().route(
        "/status",
        axum::routing::get(move || {
            let status = status.clone();
            async move { axum::Json(status) }
        }),
    ))
    .await
}

/// A payment whose instructions would not fit in a note is refused with
/// nothing kept: no record, and no refund address issued, whose mailbox
/// every later pull would ask the courier about.
#[tokio::test]
async fn a_payment_refused_as_too_long_issues_no_refund_address() {
    let s = setup("too-long", Policy::default()).await;
    // A service, and a wallet, on a courier with a long URL, and a long
    // invoice: each is within its own limit, but the refund request naming
    // the courier, with the invoice and the rest of the instructions, is
    // more than a note holds.
    let courier = s.nodes.network.courier.clone().unwrap();
    let long = Network {
        courier: Some(format!("{courier}/{}", "c".repeat(330))),
        ..s.nodes.network.clone()
    };
    let dir = s.dir.join("long-courier");
    std::fs::create_dir_all(&dir).unwrap();
    let receiving = wallet(&long).await;
    let payouts = open(&dir, &s.lnd, &s.pay, &s.clock, Policy::default(), receiving).await;
    let url = served(&payouts).await;
    let network = Network {
        withdraw: Some(withdraw_at(&url).await),
        ..long
    };
    let invoice = glass_core::testing::lightning_invoice_described(
        L1Network::Signet,
        [3; 32],
        START - 10,
        3_600,
        Some(1_000_000),
        &"d".repeat(460),
    );
    assert!(
        invoice.len() <= glass_wallet::lightning::MAX_INVOICE_CHARS,
        "{}",
        invoice.len()
    );
    let mut alice = wallet(&network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let issued = alice.wallet().addresses_issued();
    for _ in 0..2 {
        let refused = alice
            .pay_lightning(
                &invoice,
                Value(1_000),
                None,
                Some("order-1"),
                Duration::ZERO,
                |_| async {},
            )
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("too long"), "{refused}");
    }
    assert_eq!(alice.wallet().addresses_issued(), issued);
    assert!(alice.lightning_payments().is_empty());
    assert_eq!(alice.balance(), Value(50_000));
}

/// A coin to the standing address that comes first without its note is not
/// decided while it is pending: the note a later handoff of it brings, with
/// its refund request, is the one the service goes by, and the coin goes
/// back rather than being kept for the operator.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bare_pending_coin_waits_for_the_note_a_later_handoff_brings() {
    use glass_wallet::message::{CourierMessage, seal_message_for};
    let mut s = setup("late-note", Policy::default()).await;
    let (payouts, storage) = restorable(&s).await;
    s.payouts = payouts;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let plain = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .request_at(0, None, None)
    .unwrap();
    let refund = refund_request(&mut alice).await;
    let instructions = instructions("bob@pay.test", 1_000, &refund);
    let note = instructions.encode();
    alice
        .pay_deferred(vec![Recipient {
            to: plain.clone(),
            amount: Some(Value(1_000)),
            destination: None,
            tell_sender: false,
            intent: None,
            attach_card: None,
            expect: None,
            require_unpaid: false,
            listed: None,
            note: Some(note.clone()),
        }])
        .await
        .unwrap();
    let pending = alice.handoff_for(0).await.unwrap();
    let post = |message: CourierMessage<NetworkProver>| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let sealed = seal_message_for(Chain::Local.hrp(), &plain.opening, None, &message).unwrap();
        s.nodes
            .courier
            .post(&plain.mailbox(), &sealed, now)
            .unwrap();
    };
    // The coin's handoff alone, as a payer that lost the note would send it.
    post(CourierMessage::Handoff {
        handoff: pending.clone(),
    });
    s.payouts.receive().await;
    assert!(s.payouts.payout(&instructions.withdrawal).is_none());
    // Its note comes with a later handoff of the same pending coin.
    post(CourierMessage::NotedHandoff {
        handoff: pending,
        note,
    });
    s.payouts.receive().await;
    let status = s.payouts.payout(&instructions.withdrawal).unwrap();
    assert_eq!(status.state, "sending", "{status:?}");
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    let status = s.payouts.payout(&instructions.withdrawal).unwrap();
    assert_eq!(status.state, "refunding", "{status:?}");
    s.payouts.reconcile().await;
    s.payouts.refund().await;
    tokio::time::timeout(Duration::from_secs(20), s.nodes.flush_and_scan())
        .await
        .expect("the refund was published");
    s.payouts.refund().await;
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(50_000), "the coin came back");
}

/// A wallet pays nothing to a payout service whose request does not carry
/// its identity: the coin would not be bound to its instructions, and the
/// service would only send it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_pays_nothing_to_a_service_whose_request_binds_no_coin() {
    let s = setup("unbound-request", Policy::default()).await;
    let (payouts, storage) = restorable(&s).await;
    payouts.reconcile().await;
    let plain = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .request_at(0, None, None)
    .unwrap();
    let mut status = serde_json::to_value(payouts.status()).unwrap();
    assert!(status["paused"].is_null(), "{status}");
    status["request"] = plain.encode().unwrap().into();
    let url = spawn_router(axum::Router::new().route(
        "/status",
        axum::routing::get(move || {
            let status = status.clone();
            async move { axum::Json(status) }
        }),
    ))
    .await;
    let network = Network {
        withdraw: Some(withdraw_at(&url).await),
        ..s.nodes.network.clone()
    };
    let mut alice = wallet(&network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let refused = alice
        .pay_lightning(
            "bob@pay.test",
            Value(1_000),
            Some(METADATA),
            None,
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("does not bind"), "{refused}");
    assert_eq!(alice.balance(), Value(50_000));
    assert!(alice.lightning_payments().is_empty());
}

/// A wallet pays nothing to a payout service outside the withdrawal window
/// its status names: the coin would only come back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_pays_nothing_to_a_service_outside_its_window() {
    let s = setup("shut", Policy::default()).await;
    let (payouts, _) = restorable(&s).await;
    payouts.reconcile().await;
    for (window, refusal) in [
        (
            serde_json::json!({ "opens": "2999-01-01" }),
            "withdrawals open on 2999-01-01 (UTC); no coin was made",
        ),
        (
            serde_json::json!({ "opens": "1999-01-01", "closes": "2000-01-01" }),
            "withdrawals closed on 2000-01-01 (UTC); no coin was made",
        ),
    ] {
        let mut status = serde_json::to_value(payouts.status()).unwrap();
        status
            .as_object_mut()
            .unwrap()
            .extend(window.as_object().unwrap().clone());
        let url = spawn_router(axum::Router::new().route(
            "/status",
            axum::routing::get(move || {
                let status = status.clone();
                async move { axum::Json(status) }
            }),
        ))
        .await;
        let network = Network {
            withdraw: Some(withdraw_at(&url).await),
            ..s.nodes.network.clone()
        };
        let mut alice = wallet(&network).await;
        alice.mint(Value(50_000)).await.unwrap();
        let refused = alice
            .pay_lightning(
                "bob@pay.test",
                Value(1_000),
                Some(METADATA),
                None,
                Duration::ZERO,
                |_| async {},
            )
            .await
            .unwrap_err();
        assert_eq!(refused.to_string(), refusal);
        assert_eq!(alice.balance(), Value(50_000));
        assert!(alice.lightning_payments().is_empty());
    }
}

/// The terms a wallet takes for a Lightning address are those of the address
/// it asked about: an answer naming another address is refused, in whatever
/// letter case the address was asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_for_another_lightning_address_is_refused() {
    let s = setup("other-address", Policy::default()).await;
    let url = spawn_router(axum::Router::new().route(
        "/address/{address}",
        axum::routing::get(|| async {
            axum::Json(serde_json::json!({
                "address": "mallory@pay.test",
                "min_msat": 1_000,
                "max_msat": 1_000_000,
                "metadata": METADATA,
            }))
        }),
    ))
    .await;
    let network = Network {
        withdraw: Some(withdraw_at(&url).await),
        ..s.nodes.network.clone()
    };
    let alice = wallet(&network).await;
    assert!(alice.lightning_address("bob@pay.test").await.is_err());
    assert!(
        alice
            .lightning_address("lightning:bob@pay.test")
            .await
            .is_err()
    );
    // In whatever case, and with the prefix a payment takes.
    for asked in [
        "Mallory@pay.test",
        "lightning:Mallory@pay.test",
        " LIGHTNING:mallory@pay.test ",
    ] {
        assert_eq!(
            alice.lightning_address(asked).await.unwrap().address,
            "mallory@pay.test",
            "{asked}"
        );
    }
}

/// A wallet pays nothing new through a paused service: its terms say why,
/// and the payment is refused before anything is recorded or spent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_pays_nothing_through_a_paused_service() {
    let s = setup("paused", Policy::default()).await;
    let url = served(&s.payouts).await;
    let network = Network {
        withdraw: Some(withdraw_at(&url).await),
        ..s.nodes.network.clone()
    };
    // LND holds a payout carrying a tag of this service's the log does not
    // record, as after a restore.
    let preimage = [80; 32];
    s.lnd.knows(preimage);
    let hash = sha256::Hash::hash(&preimage).to_byte_array();
    s.lnd.outcomes.lock().unwrap().insert(
        hash,
        Payment::Succeeded {
            preimage: hex::encode(preimage),
            fee_msat: 0,
        },
    );
    s.lnd
        .payments
        .lock()
        .unwrap()
        .push((hash, invoice(preimage, None, 3_600), vec![1; 32]));
    pay_out(&s.payouts).await;
    assert!(s.payouts.status().paused.is_some());

    let mut alice = wallet(&network).await;
    alice.mint(Value(50_000)).await.unwrap();
    assert!(alice.lightning_terms().await.unwrap().paused.is_some());
    let refused = alice
        .pay_lightning(
            "bob@pay.test",
            Value(1_000),
            Some(METADATA),
            Some("paused"),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("paused"), "{refused}");
    assert_eq!(alice.balance(), Value(50_000));
    assert!(alice.lightning_payments().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_pays_an_address_through_the_service_and_checks_the_preimage() {
    let mut s = setup("wallet", Policy::default()).await;
    let url = served(&s.payouts).await;
    let network = Network {
        withdraw: Some(withdraw_at(&url).await),
        ..s.nodes.network.clone()
    };
    let mut alice = wallet(&network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let terms = alice.lightning_terms().await.unwrap();
    assert_eq!((terms.min_sats, terms.max_sats), (100, 20_000));
    assert_eq!(terms.request, s.payouts.status().request);
    assert_eq!(
        alice
            .lightning_address("Bob@pay.test")
            .await
            .unwrap()
            .metadata,
        METADATA
    );
    // An address that does not resolve: nothing is spent or kept.
    let refused = alice
        .pay_lightning(
            "carol@pay.test",
            Value(1_000),
            None,
            None,
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("Could not reach"), "{refused}");
    assert_eq!(alice.balance(), Value(50_000));
    assert!(alice.lightning_payments().is_empty());

    let paid = alice
        .pay_lightning(
            // The prefix in whatever case, as a URI scheme is.
            " Lightning:Bob@pay.test ",
            Value(1_000),
            Some(METADATA),
            Some("first"),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert_eq!(paid.state, LightningState::Sending);
    assert_eq!(paid.to.text(), "bob@pay.test");
    assert_eq!(alice.balance(), Value(49_000));
    // Asked again under the same intent: the payment made is the answer.
    let again = alice
        .pay_lightning(
            "LIGHTNING:bob@pay.test",
            Value(1_000),
            Some(METADATA),
            Some("first"),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert_eq!(again.payout, paid.payout);
    assert_eq!(alice.balance(), Value(49_000));
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let payments = alice.refresh_lightning().await.unwrap();
    let LightningState::Paid {
        invoice, preimage, ..
    } = &payments[0].state
    else {
        panic!("not paid: {:?}", payments[0]);
    };
    assert!(
        parse_lightning_invoice(invoice, None, 0)
            .unwrap()
            .verifies_preimage(preimage)
    );

    // One the service fails to pay comes back. The wallet's last payment
    // lands first.
    s.nodes.flush_and_scan().await;
    let failing = alice
        .pay_lightning(
            "bob@pay.test",
            Value(2_000),
            None,
            None,
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    s.pay.down.store(true, Ordering::SeqCst);
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let payments = alice.refresh_lightning().await.unwrap();
    assert_eq!(payments[1].state, LightningState::Sending);
    assert_eq!(
        payments[1].reason.as_deref(),
        Some("Could not reach bob@pay.test")
    );
    s.clock.fetch_add(600, Ordering::SeqCst);
    s.nodes.flush_and_scan().await;
    s.payouts.receive().await;
    s.payouts.refund().await;
    let payments = alice.refresh_lightning().await.unwrap();
    assert_eq!(payments[1].payout, failing.payout);
    assert_eq!(payments[1].state, LightningState::Refunded);
    s.nodes.flush_and_scan().await;
    s.payouts.refund().await;
    alice.ratchet().await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(49_000));
}

/// A copy of the wallet that still shows a Lightning payment sending, saved
/// more often than the copy that learnt it was paid, replaces that copy's
/// backup only after taking the paid state over, preimage and all: it keeps
/// it in its own keyfile, and a wallet restored from the words holds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_an_earlier_backup_keeps_its_lightning_payment_paid() {
    use glass_wallet::storage::Storage;
    let s = setup("takeover", Policy::default()).await;
    let url = served(&s.payouts).await;
    let network = Network {
        withdraw: Some(withdraw_at(&url).await),
        backup: s.nodes.network.courier.clone(),
        ..s.nodes.network.clone()
    };
    let mut alice = wallet(&network).await;
    alice.mint(Value(50_000)).await.unwrap();
    alice
        .pay_lightning(
            "bob@pay.test",
            Value(1_000),
            Some(METADATA),
            None,
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    alice.back_up().await.unwrap();
    let sending = alice.wallet().to_keyfile();
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let paid = alice.refresh_lightning().await.unwrap()[0].clone();
    assert!(
        matches!(paid.state, LightningState::Paid { .. }),
        "{paid:?}"
    );
    alice.back_up().await.unwrap();

    let storage = Shared::default();
    storage.save(&sending).await.unwrap();
    let open_copy = || {
        WalletService::open_with_prover(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(storage.clone()),
            PROVER,
        )
    };
    let mut copy = open_copy().await.unwrap();
    for _ in 0..4 {
        copy.new_address().await.unwrap();
    }
    assert_eq!(copy.lightning_payments()[0].state, LightningState::Sending);
    assert!(copy.wallet().revision() > alice.wallet().revision());
    copy.back_up().await.unwrap();
    assert_eq!(copy.lightning_payments()[0], paid);
    let words = copy.wallet().mnemonic().unwrap().to_string();
    drop(copy);
    // Saved before the upload: the keyfile holds it too.
    assert_eq!(open_copy().await.unwrap().lightning_payments()[0], paid);
    let restored = WalletService::restore_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(MemoryStorage::new()),
        &words,
        PROVER,
    )
    .await
    .unwrap();
    assert_eq!(restored.lightning_payments()[0], paid);
}

/// An address payment keeps its metadata's SHA-256, not the metadata, so
/// what the keyfile (and its backup) holds for it does not grow with the
/// metadata the address gives, which may be tens of kilobytes; retries are
/// matched by the digest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_address_payment_is_kept_at_a_size_independent_of_its_metadata() {
    let mut s = setup("metadata-size", Policy::default()).await;
    let url = served(&s.payouts).await;
    let network = Network {
        withdraw: Some(withdraw_at(&url).await),
        ..s.nodes.network.clone()
    };
    let mut alice = wallet(&network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let large = format!("[[\"text/plain\",\"{}\"]]", "x".repeat(32 * 1024));
    let mut sizes = Vec::new();
    for (intent, metadata) in [("small", METADATA), ("large", large.as_str())] {
        // The last payment lands before the next is made.
        if !sizes.is_empty() {
            s.nodes.flush_and_scan().await;
        }
        let paid = alice
            .pay_lightning(
                "bob@pay.test",
                Value(1_000),
                Some(metadata),
                Some(intent),
                Duration::ZERO,
                |_| async {},
            )
            .await
            .unwrap();
        assert_eq!(
            paid.to,
            LightningDestination::Address {
                address: "bob@pay.test".into(),
                metadata_hash: lnurl_metadata_hash(metadata),
            }
        );
        sizes.push(serde_json::to_vec(&paid).unwrap().len());
        // A retry is matched by the digest: the same metadata is the same
        // payment, other metadata a conflict.
        let again = alice
            .pay_lightning(
                "bob@pay.test",
                Value(1_000),
                Some(metadata),
                Some(intent),
                Duration::ZERO,
                |_| async {},
            )
            .await
            .unwrap();
        assert_eq!(again.payout, paid.payout);
        let other = alice
            .pay_lightning(
                "bob@pay.test",
                Value(1_000),
                Some("[[]]"),
                Some(intent),
                Duration::ZERO,
                |_| async {},
            )
            .await
            .unwrap_err();
        assert!(
            matches!(other, glass_wallet::service::Error::IntentConflict { .. }),
            "{other}"
        );
    }
    assert!(
        sizes[0].abs_diff(sizes[1]) < 64,
        "a record's size follows its metadata: {sizes:?}"
    );
    assert!(alice.wallet().to_keyfile().len() < large.len());
}

/// A Lightning payment whose wallet stopped after signing, before the
/// publisher's answer came (a process killed, the answer lost), holds a
/// signed sigil with no receipt, so its coin cannot be handed to the
/// service, which pays on it preconfirmed. Sending the sigil again
/// (`publish`, which `wallet withdrawals` does for a sigil without a
/// receipt) gets the receipt, and the coin is handed over and paid.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signed_payment_whose_answer_was_lost_is_sent_again_and_paid() {
    let s = setup("lost-publisher-answer", Policy::default()).await;
    let url = served(&s.payouts).await;
    let network = Network {
        withdraw: Some(withdraw_at(&url).await),
        ..s.nodes.network.clone()
    };
    // A publisher that takes the sigil and never answers.
    let upstream = network.publisher.clone();
    let silent = spawn_router(axum::Router::new().fallback(
        move |method: axum::http::Method, uri: axum::http::Uri, body: axum::body::Bytes| {
            let upstream = upstream.clone();
            async move {
                use axum::response::IntoResponse;
                let response = reqwest::Client::new()
                    .request(method, format!("{upstream}{uri}"))
                    .header("content-type", "application/octet-stream")
                    .body(body)
                    .send()
                    .await
                    .unwrap();
                if uri.path() == "/tx" {
                    std::future::pending::<()>().await;
                }
                let status = axum::http::StatusCode::from_u16(response.status().as_u16()).unwrap();
                (status, response.bytes().await.unwrap().to_vec()).into_response()
            }
        },
    ))
    .await;
    let storage = Shared::default();
    let mut alice = WalletService::create_with_prover(
        Network {
            publisher: silent,
            ..network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    alice.mint(Value(50_000)).await.unwrap();
    let stopped = tokio::time::timeout(
        Duration::from_secs(5),
        alice.pay_lightning(
            "bob@pay.test",
            Value(1_000),
            Some(METADATA),
            Some("lost"),
            Duration::ZERO,
            |_| async {},
        ),
    )
    .await;
    assert!(stopped.is_err(), "the payment was waiting on the publisher");
    drop(alice);

    // Reopened, as `wallet withdrawals` opens it: the sigil is signed and
    // stands, with no receipt, so nothing can be handed over yet.
    let mut alice = own_wallet(&storage, network).await;
    assert!(alice.ratchet_pending());
    assert!(!alice.holds_receipt());
    assert!(alice.wallet().interrupted_payment().is_some());
    alice.deliver_pending().await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let _ = alice.refresh_lightning().await;
    assert!(matches!(
        alice.lightning_payments()[0].state,
        LightningState::Recorded
    ));

    // Sent again, the sigil is confirmed, and the coin goes to the service,
    // which pays it.
    alice.publish().await.unwrap();
    assert!(alice.holds_receipt());
    alice.deliver_pending().await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let payments = alice.refresh_lightning().await.unwrap();
    assert!(
        matches!(payments[0].state, LightningState::Paid { .. }),
        "{:?}",
        payments[0]
    );
    assert_eq!(payments[0].intent.as_deref(), Some("lost"));
    assert!(payments[0].payment.is_some());
}

/// A payment is followed at the payout service it was made through: a
/// wallet whose configuration has since moved to another service, or names
/// none, still asks its own, and the other never hears of the withdrawal,
/// whose id alone is what its own service answers with where it pays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_is_refreshed_at_the_service_it_was_made_through_only() {
    let s = setup("own-service", Policy::default()).await;
    let a = served(&s.payouts).await;
    // Another payout service, which records what it is asked and knows no
    // withdrawal.
    let asked = Arc::new(StdMutex::new(Vec::<String>::new()));
    let log = asked.clone();
    let b = spawn_router(axum::Router::new().fallback(move |uri: axum::http::Uri| {
        log.lock().unwrap().push(uri.path().to_owned());
        async { axum::http::StatusCode::NOT_FOUND }
    }))
    .await;
    let at = |withdraw: Option<String>| Network {
        withdraw,
        ..s.nodes.network.clone()
    };
    let mut paid = Vec::new();
    let mut storages = Vec::new();
    for name in ["moved", "unset"] {
        let storage = Shared::default();
        let mut payer = WalletService::create_with_prover(
            at(Some(withdraw_at(&a).await)),
            ReqwestTransport::shared(),
            Box::new(storage.clone()),
            PROVER,
        )
        .await
        .unwrap()
        .0;
        payer.mint(Value(50_000)).await.unwrap();
        let payment = payer
            .pay_lightning(
                "bob@pay.test",
                Value(1_000),
                Some(METADATA),
                Some(name),
                Duration::ZERO,
                |_| async {},
            )
            .await
            .unwrap();
        assert_eq!(payment.service, a);
        paid.push(payment);
        storages.push(storage);
    }
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let reopen = async |storage: &Shared, withdraw| {
        WalletService::open_with_prover(
            at(withdraw),
            ReqwestTransport::shared(),
            Box::new(storage.clone()),
            PROVER,
        )
        .await
        .unwrap()
    };
    // Configured with B now: A is asked, B never.
    let mut moved = reopen(&storages[0], Some(withdraw_at(&b).await)).await;
    let payments = moved.refresh_lightning().await.unwrap();
    assert!(
        matches!(payments[0].state, LightningState::Paid { .. }),
        "{:?}",
        payments[0]
    );
    assert!(
        !asked
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.contains(&paid[0].payout)),
        "{:?}",
        asked.lock().unwrap()
    );
    // Configured with none: still refreshed, at A.
    let mut unset = reopen(&storages[1], None).await;
    let balance = unset.balance();
    let replay = unset
        .pay_lightning(
            "bob@pay.test",
            Value(1_000),
            Some(METADATA),
            Some("unset"),
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap();
    assert_eq!(replay, paid[1]);
    assert_eq!(unset.balance(), balance);
    let payments = unset.refresh_lightning().await.unwrap();
    assert!(
        matches!(payments[0].state, LightningState::Paid { .. }),
        "{:?}",
        payments[0]
    );
    assert!(
        asked.lock().unwrap().is_empty(),
        "{:?}",
        asked.lock().unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attempt_is_judged_by_its_own_node_and_lnds_own_payments_are_never_taken() {
    let mut s = setup("node", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let paid = |preimage: Digest| Payment::Succeeded {
        preimage: hex::encode(preimage),
        fee_msat: 0,
    };
    let hash = |preimage: Digest| sha256::Hash::hash(&preimage).to_byte_array();

    // An invoice LND has already paid, at another amount even, with no
    // payout tag of this withdrawal, is not this coin's and not paid again:
    // the coin goes back.
    let earlier = invoice([50; 32], None, 3_600);
    s.lnd
        .outcomes
        .lock()
        .unwrap()
        .insert(hash([50; 32]), paid([50; 32]));
    let id = withdraw(&s.payouts, &mut alice, &earlier, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&id).unwrap();
    assert!(status.reason.unwrap().contains("already paid"));
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 0);

    // An address's invoice LND already holds a payment of is not taken for
    // this withdrawal: the next attempt fetches another.
    s.lnd
        .outcomes
        .lock()
        .unwrap()
        .insert(hash([100; 32]), paid([100; 32]));
    let id = withdraw(&s.payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&id).unwrap();
    assert_eq!(status.state, "sending");
    assert!(status.reason.unwrap().contains("already paid"));
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 0);
    s.clock.fetch_add(5, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&id).unwrap();
    assert_eq!(status.state, "paid");
    assert_eq!(status.preimage, Some(hex::encode([101; 32])));

    // An address whose details changed since the payment is not paid.
    let id = withdraw(&s.payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    *s.pay.metadata.lock().unwrap() = "[]".into();
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&id).unwrap();
    assert!(
        status
            .reason
            .unwrap()
            .contains("changed its payment details")
    );
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);

    // A payment sent under node A, its answer lost, is looked up on node A
    // only, under the fee limit it was sent under: the log, bound to node A,
    // is not continued over node B, whose history says nothing of it.
    let preimage = [60; 32];
    s.lnd.knows(preimage);
    let pasted = invoice(preimage, None, 3_600);
    let lost = withdraw(&s.payouts, &mut alice, &pasted, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    s.lnd.lose_answers.store(true, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&lost).unwrap().state, "sending");
    drop(s.payouts);
    let other = Arc::new(Lnd {
        node: "node-b".into(),
        ..Lnd::default()
    });
    let refused = Payouts::new(
        own_wallet(&s.storage, s.nodes.network.clone()).await,
        Some(&s.dir.join(LOG_FILE)),
        other.clone(),
        s.pay.clone(),
        Policy::default(),
    )
    .await
    .err()
    .expect("refused over node B");
    assert!(
        refused
            .to_string()
            .contains("pays through Lightning node node-a, not node-b"),
        "{refused}"
    );
    assert!(other.fee_limits.lock().unwrap().is_empty(), "never asked");
    s.clock.fetch_add(10_000, Ordering::SeqCst);
    s.lnd.fee_limits.lock().unwrap().clear();
    let reopened = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        own_wallet(&s.storage, s.nodes.network.clone()).await,
    )
    .await;
    pay_out(&reopened).await;
    assert_eq!(reopened.payout(&lost).unwrap().state, "paid");
    assert_eq!(*s.lnd.fee_limits.lock().unwrap(), [0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coins_past_the_cap_or_extra_are_paid_back_without_lightning() {
    let policy = Policy {
        daily_sats: 3_000,
        ..Policy::default()
    };
    let mut s = setup("receipts", policy).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let refund = refund_request(&mut alice).await;
    let first = instructions("bob@pay.test", 2_000, &refund);
    pay_with(&s.payouts, &mut alice, 2_000, Some(first.encode())).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&first.withdrawal).unwrap().state, "paid");

    // Past the day's cap: paid back, never paid out.
    let second = withdraw(&s.payouts, &mut alice, "bob@pay.test", 2_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&second).unwrap();
    assert_eq!(status.state, "refunding");
    assert!(status.reason.unwrap().contains("paid all"));
    // A second coin under a withdrawal paid: paid back, the withdrawal
    // still paid.
    pay_with(&s.payouts, &mut alice, 2_000, Some(first.encode())).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    assert_eq!(s.payouts.payout(&first.withdrawal).unwrap().state, "paid");
    assert_eq!(alice.balance(), Value(44_000));

    // Each is paid back once, and called so only once handed over.
    s.payouts.refund().await;
    s.nodes.flush_and_scan().await;
    s.payouts.refund().await;
    assert_eq!(s.payouts.payout(&second).unwrap().state, "refunded");
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(48_000));
    s.payouts.refund().await;
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(48_000), "paid back once");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
}

/// The service keeps the bridge's withdrawal window: a coin received before
/// its first day or after its last goes back, and one received within it is
/// paid even once the window has closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coins_received_outside_the_withdrawal_window_are_paid_back() {
    use glass_core::claim::withdrawal::WithdrawalWindow;
    use glass_core::date::{DAY_SECS, date_of_day, day_of};
    // A window of one day, the day after the clock's start.
    let open = day_of(START) + 1;
    let date = date_of_day(open);
    let policy = Policy {
        window: WithdrawalWindow::parse(Some(&date), Some(&date)).unwrap(),
        // Long enough for a coin received on the day to be paid the next.
        retry_secs: 2 * DAY_SECS,
        ..Policy::default()
    };
    let mut s = setup("window", policy).await;
    let status = serde_json::to_value(s.payouts.status()).unwrap();
    assert_eq!(status["opens"], date.as_str());
    assert_eq!(status["closes"], date.as_str());
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    // Pasted invoices that outlast the days the clock is moved through.
    let pasted = |n: u8| {
        s.lnd.knows([n; 32]);
        invoice([n; 32], None, 4 * DAY_SECS)
    };
    let (early, within, late) = (pasted(71), pasted(72), pasted(73));

    // The last second before it opens: paid back, never paid out.
    s.clock
        .store(u64::from(open) * DAY_SECS - 1, Ordering::SeqCst);
    let early = withdraw(&s.payouts, &mut alice, &early, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&early).unwrap();
    assert_eq!(status.state, "refunding");
    assert_eq!(
        status.reason.as_deref(),
        Some(format!("withdrawals open on {date} (UTC)").as_str())
    );

    // On the day: received, and paid after the window closed.
    s.clock.store(u64::from(open) * DAY_SECS, Ordering::SeqCst);
    let within = withdraw(&s.payouts, &mut alice, &within, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    s.clock
        .store(u64::from(open + 1) * DAY_SECS, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&within).unwrap().state, "paid");

    // The day after: paid back.
    let late = withdraw(&s.payouts, &mut alice, &late, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&late).unwrap();
    assert_eq!(status.state, "refunding");
    assert_eq!(
        status.reason.as_deref(),
        Some(format!("withdrawals closed on {date} (UTC)").as_str())
    );
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);

    // The window does not hold refunds back.
    s.payouts.refund().await;
    s.nodes.flush_and_scan().await;
    s.payouts.refund().await;
    assert_eq!(s.payouts.payout(&early).unwrap().state, "refunded");
    assert_eq!(s.payouts.payout(&late).unwrap().state, "refunded");
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(49_000));
}

/// The window judges each coin at the time the service's wallet saved it,
/// logged before the coin is decided: of one pull that spans the close, the
/// coin saved before it is paid and the coin saved after it goes back, and
/// a coin whose time was logged before a restart is judged at that time,
/// however late after the close it is decided.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_coin_is_judged_by_the_window_when_it_was_taken_in() {
    use glass_core::claim::withdrawal::WithdrawalWindow;
    use glass_core::date::{DAY_SECS, date_of_day, day_of};
    // Open until the end of the clock's first day.
    let date = date_of_day(day_of(START));
    let close = (u64::from(day_of(START)) + 1) * DAY_SECS;
    let policy = Policy {
        window: WithdrawalWindow::parse(None, Some(&date)).unwrap(),
        retry_secs: 2 * DAY_SECS,
        ..Policy::default()
    };
    let mut s = setup("taken-in", policy.clone()).await;
    // The service over its own wallet, on a clock that moves on by `jump`
    // once read: as if the pull went on that long after the first coin.
    let jump = Arc::new(AtomicU64::new(0));
    let (storage, network, clock) = (s.storage.clone(), s.nodes.network.clone(), s.clock.clone());
    let (log, lnd, pay) = (s.dir.join(LOG_FILE), s.lnd.clone(), s.pay.clone());
    let service = |jump: Arc<AtomicU64>| {
        let (storage, network, time) = (storage.clone(), network.clone(), clock.clone());
        let (log, lnd, pay, policy) = (log.clone(), lnd.clone(), pay.clone(), policy.clone());
        async move {
            let receiving = own_wallet(&storage, network).await;
            Arc::new(
                Payouts::new(receiving, Some(&log), lnd, pay, policy)
                    .await
                    .unwrap()
                    .with_clock(move || {
                        let now = time.load(Ordering::SeqCst);
                        time.fetch_add(jump.swap(0, Ordering::SeqCst), Ordering::SeqCst);
                        now
                    }),
            )
        }
    };
    s.payouts = service(jump.clone()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let pasted = |n: u8| {
        s.lnd.knows([n; 32]);
        invoice([n; 32], None, 4 * DAY_SECS)
    };
    let (crossing, after, restarted) = (pasted(81), pasted(83), pasted(82));

    // Two coins sent before the close and pulled together: the first is
    // saved ten seconds before it, the second an hour after.
    s.clock.store(close - 10, Ordering::SeqCst);
    let crossing = withdraw(&s.payouts, &mut alice, &crossing, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    let taken = alice.history().last().unwrap().coin;
    let after = withdraw(&s.payouts, &mut alice, &after, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    jump.store(3_600, Ordering::SeqCst);
    s.payouts.receive().await;
    assert!(
        s.clock.load(Ordering::SeqCst) > close,
        "the pull ended after"
    );
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&crossing).unwrap();
    assert_eq!((status.state, status.reason), ("paid", None));
    let status = s.payouts.payout(&after).unwrap();
    assert_eq!(status.state, "refunding");
    assert_eq!(
        status.reason.as_deref(),
        Some(format!("withdrawals closed on {date} (UTC)").as_str())
    );
    let log = std::fs::read_to_string(s.dir.join(LOG_FILE)).unwrap();
    let arrived = |coin: &[u8; 32], at: u64| {
        format!(
            "{{\"event\":\"arrived\",\"coin\":\"{}\",\"at\":{at}}}",
            hex::encode(coin)
        )
    };
    assert!(log.contains(&arrived(&taken, close - 10)), "{log}");

    // A coin whose taking in, before the close, the log records, and whose
    // decision a restart cut off: decided after the close, by that time.
    s.clock.store(close - 5, Ordering::SeqCst);
    let restarted = withdraw(&s.payouts, &mut alice, &restarted, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    let coin = alice.history().last().unwrap().coin;
    let mut log = std::fs::OpenOptions::new()
        .append(true)
        .open(s.dir.join(LOG_FILE))
        .unwrap();
    std::io::Write::write_all(
        &mut log,
        format!("{}\n", arrived(&coin, close - 5)).as_bytes(),
    )
    .unwrap();
    s.payouts = service(jump.clone()).await;
    s.clock.store(close + 2 * 3_600, Ordering::SeqCst);
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&restarted).unwrap();
    assert_eq!((status.state, status.reason), ("paid", None));
    let log = std::fs::read_to_string(s.dir.join(LOG_FILE)).unwrap();
    assert_eq!(
        log.matches(&arrived(&coin, close - 5)).count(),
        1,
        "kept, not taken again"
    );
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2);
}

/// [`Shared`] storage whose saves fail while `failing` is set: a disk that
/// fails, or a process that stops, just as the wallet saves.
#[derive(Clone)]
struct Failing {
    inner: Shared,
    failing: Arc<std::sync::atomic::AtomicBool>,
}

impl glass_wallet::storage::Storage for Failing {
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
        if self.failing.load(Ordering::SeqCst) {
            return Box::pin(async { Err("the wallet's save stopped".into()) });
        }
        self.inner.save(bytes)
    }
    fn describe(&self) -> String {
        "storage that can fail".into()
    }
}

/// A coin's arrival is logged before the wallet first saves it: a save
/// that fails (as a crash between the two would) leaves the arrival line
/// of a coin never saved, which nothing acts on, and a service restarted
/// after the close that then takes the coin judges it by that time, before
/// the close: paid, not sent back as received after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_coin_is_timed_before_the_wallet_saves_it() {
    use glass_core::claim::withdrawal::WithdrawalWindow;
    use glass_core::date::{DAY_SECS, date_of_day, day_of};
    use std::sync::atomic::AtomicBool;
    let date = date_of_day(day_of(START));
    let close = (u64::from(day_of(START)) + 1) * DAY_SECS;
    let policy = Policy {
        window: WithdrawalWindow::parse(None, Some(&date)).unwrap(),
        retry_secs: 2 * DAY_SECS,
        ..Policy::default()
    };
    let mut s = setup("timed-before-saved", policy.clone()).await;
    let failing = Arc::new(AtomicBool::new(false));
    let storage = Failing {
        inner: s.storage.clone(),
        failing: failing.clone(),
    };
    let (network, clock) = (s.nodes.network.clone(), s.clock.clone());
    let (log, lnd, pay) = (s.dir.join(LOG_FILE), s.lnd.clone(), s.pay.clone());
    let service = || {
        let (storage, network, time) = (storage.clone(), network.clone(), clock.clone());
        let (log, lnd, pay, policy) = (log.clone(), lnd.clone(), pay.clone(), policy.clone());
        async move {
            let receiving = WalletService::open_with_prover(
                network,
                ReqwestTransport::shared(),
                Box::new(storage),
                PROVER,
            )
            .await
            .unwrap();
            Arc::new(
                Payouts::new(receiving, Some(&log), lnd, pay, policy)
                    .await
                    .unwrap()
                    .with_clock(move || time.load(Ordering::SeqCst)),
            )
        }
    };
    drop(std::mem::replace(&mut s.payouts, service().await));
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    s.lnd.knows([91; 32]);
    let pasted = invoice([91; 32], None, 4 * DAY_SECS);

    // Received ten seconds before the close; the wallet's save fails.
    s.clock.store(close - 10, Ordering::SeqCst);
    let id = withdraw(&s.payouts, &mut alice, &pasted, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    let coin = alice.history().last().unwrap().coin;
    failing.store(true, Ordering::SeqCst);
    s.payouts.receive().await;
    assert!(s.payouts.payout(&id).is_none(), "not taken");
    let arrived = format!(
        "{{\"event\":\"arrived\",\"coin\":\"{}\",\"at\":{}}}",
        hex::encode(coin),
        close - 10
    );
    let log = std::fs::read_to_string(s.dir.join(LOG_FILE)).unwrap();
    assert!(log.contains(&arrived), "logged before the save: {log}");

    // Restarted two hours after the close: the coin is taken now, and
    // judged by the time logged before its first save.
    failing.store(false, Ordering::SeqCst);
    drop(std::mem::replace(&mut s.payouts, service().await));
    s.clock.store(close + 2 * 3_600, Ordering::SeqCst);
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&id).unwrap();
    assert_eq!((status.state, status.reason), ("paid", None));
    let log = std::fs::read_to_string(s.dir.join(LOG_FILE)).unwrap();
    assert_eq!(log.matches("\"event\":\"arrived\"").count(), 1, "{log}");
    assert!(log.contains(&arrived), "its first time stands: {log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refund_waits_for_its_own_coin_and_the_earlier_coin_pays() {
    let policy = Policy {
        retry_secs: 10,
        ..Policy::default()
    };
    let mut s = setup("order", policy).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let refund = refund_request(&mut alice).await;

    // Two coins under one withdrawal, found by one pull: the first, credited
    // by then, pays; the later one, still pending, is the one returned, and
    // only once it lands: the service's balance could cover it before, but
    // it waits for the coin itself.
    let both = instructions("bob@pay.test", 1_000, &refund);
    pay_with(&s.payouts, &mut alice, 1_000, Some(both.encode())).await;
    land(&mut s.nodes, &mut alice).await;
    pay_with(&s.payouts, &mut alice, 1_000, Some(both.encode())).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&both.withdrawal).unwrap().state, "paid");
    s.payouts.refund().await;
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        alice.incoming().count(),
        0,
        "no refund before its coin lands"
    );
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    s.payouts.refund().await;
    s.nodes.flush_and_scan().await;
    s.payouts.refund().await;
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(49_000), "paid back once it landed");

    // A pasted invoice whose coin was returned can be paid by another
    // withdrawal.
    let pasted = invoice([70; 32], None, 7_200);
    *s.lnd.script.lock().unwrap() = vec![Payment::Failed("FAILURE_REASON_NO_ROUTE".into()); 8];
    let held = withdraw(&s.payouts, &mut alice, &pasted, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    s.clock.fetch_add(10, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    s.payouts.refund().await;
    assert_eq!(s.payouts.payout(&held).unwrap().state, "refunded");
    s.lnd.script.lock().unwrap().clear();
    s.lnd.knows([70; 32]);
    let again = withdraw(&s.payouts, &mut alice, &pasted, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&again).unwrap().state, "paid");
}

/// Storage that, once armed, stalls (after writing) or fails the save that
/// commits a Lightning payment: the first with no payment under way and
/// more Lightning records sending than when it was armed.
#[derive(Clone)]
struct Committing {
    inner: Arc<MemoryStorage>,
    /// 0: plain; 1: write, then never answer; 2: fail without writing; 3:
    /// write, then never answer any later save (4); 5: fail every save
    /// without writing; 6: fail every save and every read, so no save's
    /// outcome can be read back; 7: write every save, then fail it; 8: the
    /// same, and fail every read; 9: every read answers bytes that are no
    /// keyfile.
    mode: Arc<std::sync::atomic::AtomicU8>,
    /// Records sending when armed.
    sending: Arc<std::sync::atomic::AtomicUsize>,
}

impl Committing {
    fn arm(&self, mode: u8, sending: usize) {
        self.sending.store(sending, Ordering::SeqCst);
        self.mode.store(mode, Ordering::SeqCst);
    }
}

impl glass_wallet::storage::Storage for Committing {
    fn load(
        &self,
    ) -> glass_wallet::transport::BoxFuture<
        '_,
        Result<Option<Vec<u8>>, glass_wallet::storage::StorageError>,
    > {
        if self.mode.load(Ordering::SeqCst) == 9 {
            return Box::pin(async { Ok(Some(b"no keyfile".to_vec())) });
        }
        if matches!(self.mode.load(Ordering::SeqCst), 6 | 8) {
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
            if matches!(self.mode.load(Ordering::SeqCst), 7 | 8) {
                self.inner.save(bytes).await?;
                return Err(std::io::Error::other("controlled failure after writing").into());
            }
            if matches!(self.mode.load(Ordering::SeqCst), 5 | 6) {
                return Err(std::io::Error::other("controlled save failure").into());
            }
            if self.mode.load(Ordering::SeqCst) == 4 {
                std::future::pending::<()>().await;
            }
            let wallet = glass_wallet::Wallet::from_keyfile_with_prover(bytes, PROVER).unwrap();
            let committing = wallet.interrupted_payment().is_none()
                && wallet
                    .lightning_payments()
                    .iter()
                    .filter(|p| p.state == LightningState::Sending)
                    .count()
                    > self.sending.load(Ordering::SeqCst);
            if committing {
                match self.mode.swap(0, Ordering::SeqCst) {
                    1 => {
                        self.inner.save(bytes).await?;
                        std::future::pending::<()>().await;
                    }
                    2 => return Err(std::io::Error::other("controlled save failure").into()),
                    3 => self.mode.store(4, Ordering::SeqCst),
                    _ => {}
                }
            }
            self.inner.save(bytes).await
        })
    }
    fn describe(&self) -> String {
        "committing storage".into()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lightning_payment_cut_short_or_unsaved_is_never_paid_twice_or_left_unreadable() {
    let mut s = setup("interrupted", Policy::default()).await;
    let url = served(&s.payouts).await;
    let network = Network {
        withdraw: Some(withdraw_at(&url).await),
        ..s.nodes.network.clone()
    };
    let storage = Committing {
        inner: Arc::new(MemoryStorage::new()),
        mode: Arc::default(),
        sending: Arc::default(),
    };
    let mut alice = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    alice.mint(Value(50_000)).await.unwrap();
    let pay = async |alice: &mut WalletService<NetworkProver>| {
        alice
            .pay_lightning(
                "bob@pay.test",
                Value(1_000),
                Some(METADATA),
                None,
                Duration::ZERO,
                |_| async {},
            )
            .await
    };

    // Once the save committing the payment has returned, nothing more is
    // awaited: the answer comes back even if every later save would hang.
    storage.arm(3, 0);
    let paid = tokio::time::timeout(Duration::from_secs(5), pay(&mut alice))
        .await
        .expect("returned without another save")
        .unwrap();
    assert_eq!(paid.state, LightningState::Sending);
    storage.mode.store(0, Ordering::SeqCst);
    s.nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();

    // The caller stops waiting while the save committing the payment is
    // under way: the payment stands, and the next Lightning payment is
    // refused once rather than paid again under a new withdrawal.
    storage.arm(1, 1);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), pay(&mut alice))
            .await
            .is_err()
    );
    assert_eq!(alice.balance(), Value(48_000));
    let refused = pay(&mut alice).await.unwrap_err();
    assert!(
        matches!(
            refused,
            glass_wallet::service::Error::PaymentInterrupted { .. }
        ),
        "{refused}"
    );
    assert_eq!(alice.balance(), Value(48_000));

    // The save committing a payment fails: the running wallet keeps no
    // record that storage does not, and what it saves next reopens.
    s.nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    storage.arm(2, 2);
    assert!(pay(&mut alice).await.is_err());
    // Only the first two payments' records are sending: the unsaved one's is not
    // installed on the running wallet.
    assert_eq!(
        alice
            .lightning_payments()
            .iter()
            .filter(|p| p.state == LightningState::Sending)
            .count(),
        2
    );
    alice.new_request(None, None).await.unwrap();
    WalletService::open_with_prover(
        network,
        ReqwestTransport::shared(),
        Box::new(storage),
        PROVER,
    )
    .await
    .unwrap();
}

/// A payout's state the wallet could not save is not kept as if it were:
/// the running wallet takes it only once storage holds it, so a save that
/// fails, or that its caller stops waiting for, leaves the list and a retry
/// under the payment's intent as storage is known to hold them. One that
/// wrote all the same is taken from storage, at once if storage can be read
/// back and else before the next save of any kind, so no later save moves
/// storage back or reuses its revision, and a reopened wallet shows the
/// same state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payout_state_that_could_not_be_saved_is_not_kept() {
    use glass_wallet::lightning::PayoutStatus;
    let s = setup("unsaved-state", Policy::default()).await;
    let url = served(&s.payouts).await;
    let backups =
        Arc::new(CourierStore::open(s.dir.join("backups"), CourierLimits::default()).unwrap());
    let network = Network {
        withdraw: Some(withdraw_at(&url).await),
        backup: Some(glass_node::testing::spawn_courier(backups.clone()).await),
        ..s.nodes.network.clone()
    };
    let storage = Committing {
        inner: Arc::new(MemoryStorage::new()),
        mode: Arc::default(),
        sending: Arc::default(),
    };
    let mut alice = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    alice.mint(Value(50_000)).await.unwrap();
    let pay = async |alice: &mut WalletService<NetworkProver>| {
        alice
            .pay_lightning(
                "bob@pay.test",
                Value(1_000),
                Some(METADATA),
                Some("refresh"),
                Duration::ZERO,
                |_| async {},
            )
            .await
            .unwrap()
    };
    let paid = pay(&mut alice).await;
    let status_with = |state: &str, reason: Option<&str>| {
        vec![glass_wallet::service::LightningStatusAnswer {
            was_refunding: true,
            service: paid.service.clone(),
            id: paid.payout.clone(),
            status: Ok(Some(PayoutStatus {
                id: paid.payout.clone(),
                state: state.into(),
                amount: 1_000,
                destination: None,
                invoice: None,
                preimage: None,
                fee_msat: None,
                reason: reason.map(str::to_owned),
                refund: None,
            })),
        }]
    };
    let status = |state: &str| status_with(state, None);
    let state = |alice: &WalletService<NetworkProver>| alice.lightning_payments()[0].state.clone();
    let stored = async || {
        use glass_wallet::storage::Storage;
        glass_wallet::Wallet::from_keyfile_with_prover(
            &storage.inner.load().await.unwrap().unwrap(),
            PROVER,
        )
        .unwrap()
    };
    // A save that wrote, then failed, with storage unreadable after: its
    // outcome is not known, and nothing of it is shown. Before the next
    // save of any kind it is settled by what storage holds: the payment's
    // record whole (here a reason, at the stage it was at), which that save
    // keeps, as a later revision than the one left in storage.
    alice.back_up().await.unwrap();
    storage.arm(8, 0);
    assert!(
        alice
            .apply_lightning_statuses(status_with("sending", Some("slow")))
            .await
            .is_err()
    );
    assert_eq!(alice.lightning_payments()[0].reason, None);
    // A read that answers no keyfile settles nothing: the save it would
    // have let through is refused, and the question stays open.
    storage.arm(9, 0);
    assert!(alice.set_app_data(b"first".to_vec()).await.is_err());
    // Settled while storage reads but takes no save: the record is taken
    // from storage, and the backup falls due with it, though the save
    // that would have followed failed.
    storage.arm(5, 0);
    assert!(alice.set_app_data(b"first".to_vec()).await.is_err());
    storage.arm(0, 0);
    alice.back_up().await.unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let held = backups
        .backup(&alice.wallet().backup_key(), now)
        .unwrap()
        .unwrap();
    assert_eq!(
        alice
            .wallet()
            .open_backup(&held)
            .unwrap()
            .lightning_payments()[0]
            .reason
            .as_deref(),
        Some("slow"),
        "the backup holds the record before the one storage does"
    );
    let left = stored().await.revision();
    alice.set_app_data(b"first".to_vec()).await.unwrap();
    assert_eq!(
        alice.lightning_payments()[0].reason.as_deref(),
        Some("slow")
    );
    let kept = stored().await;
    assert_eq!(kept.lightning_payments()[0].reason.as_deref(), Some("slow"));
    assert!(kept.revision() > left);
    alice
        .apply_lightning_statuses(status("refunding"))
        .await
        .unwrap();
    assert_eq!(state(&alice), LightningState::Refunding);
    // A refresh whose caller stops waiting while storage hangs: nothing
    // of it is shown, as nothing of it is stored.
    storage.arm(4, 0);
    assert!(
        tokio::time::timeout(
            Duration::from_secs(1),
            alice.apply_lightning_statuses(status("refunded"))
        )
        .await
        .is_err()
    );
    assert_eq!(state(&alice), LightningState::Refunding);
    storage.arm(5, 0);
    for _ in 0..2 {
        assert!(
            alice
                .apply_lightning_statuses(status("refunded"))
                .await
                .is_err()
        );
        assert_eq!(state(&alice), LightningState::Refunding);
    }
    // A retry under the payment's intent answers what the list shows.
    assert_eq!(pay(&mut alice).await.state, LightningState::Refunding);
    // Storage out altogether, so no save's outcome can be read back: the
    // running wallet goes back all the same, as a reopen shows storage holds.
    storage.arm(6, 0);
    for _ in 0..2 {
        assert!(
            alice
                .apply_lightning_statuses(status("refunded"))
                .await
                .is_err()
        );
        assert_eq!(state(&alice), LightningState::Refunding);
    }
    storage.arm(0, 0);
    let reopened = WalletService::open_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap();
    assert_eq!(state(&reopened), LightningState::Refunding);
    drop(reopened);
    // A save that wrote, then failed, and is read back: storage holds the
    // state, so the running wallet takes it, though the refresh fails, the
    // state not being known durable. A save of something else then keeps
    // it, as a later revision.
    storage.arm(7, 0);
    assert!(
        alice
            .apply_lightning_statuses(status("refunded"))
            .await
            .is_err()
    );
    assert_eq!(state(&alice), LightningState::Refunded);
    let left = stored().await;
    assert_eq!(left.lightning_payments()[0].state, LightningState::Refunded);
    storage.arm(0, 0);
    alice.set_app_data(b"second".to_vec()).await.unwrap();
    let kept = stored().await;
    assert_eq!(kept.lightning_payments()[0].state, LightningState::Refunded);
    assert!(kept.revision() > left.revision());
    alice.apply_lightning_statuses(Vec::new()).await.unwrap();
    assert_eq!(state(&alice), LightningState::Refunded);
    let reopened = WalletService::open_with_prover(
        network,
        ReqwestTransport::shared(),
        Box::new(storage),
        PROVER,
    )
    .await
    .unwrap();
    assert_eq!(state(&reopened), LightningState::Refunded);
}

/// A Lightning payment whose answer was lost, its commit written, is
/// answered on a retry under its intent after the wallet is reopened: one
/// debit, one withdrawal. The intent given to other terms pays nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retry_under_its_intent_after_a_reopen_pays_once() {
    let mut s = setup("reopened-retry", Policy::default()).await;
    let url = served(&s.payouts).await;
    let network = Network {
        withdraw: Some(withdraw_at(&url).await),
        ..s.nodes.network.clone()
    };
    let storage = Committing {
        inner: Arc::new(MemoryStorage::new()),
        mode: Arc::default(),
        sending: Arc::default(),
    };
    let mut alice = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    alice.mint(Value(50_000)).await.unwrap();
    let pay = async |alice: &mut WalletService<NetworkProver>, amount, timeout| {
        alice
            .pay_lightning_with_cap(
                "bob@pay.test",
                Value(amount),
                3,
                Some(METADATA),
                Some("send-1"),
                timeout,
                |_| async {},
            )
            .await
    };
    // The save committing the payment is written; its answer never comes.
    storage.arm(1, 0);
    assert!(
        tokio::time::timeout(
            Duration::from_secs(2),
            pay(&mut alice, 1_000, Duration::ZERO)
        )
        .await
        .is_err()
    );
    drop(alice);
    s.nodes.flush_and_scan().await;

    let mut alice = WalletService::open_with_prover(
        network,
        ReqwestTransport::shared(),
        Box::new(storage),
        PROVER,
    )
    .await
    .unwrap();
    assert_eq!(alice.balance(), Value(48_997));
    let again = pay(&mut alice, 1_000, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(alice.balance(), Value(48_997));
    assert_eq!(alice.lightning_payments().len(), 1);
    assert_eq!(again.payout, alice.lightning_payments()[0].payout);
    // Another amount under the same intent is refused, not answered with
    // the payment of 1 000.
    let refused = pay(&mut alice, 2_000, Duration::ZERO).await.unwrap_err();
    assert!(
        matches!(refused, glass_wallet::service::Error::IntentConflict { .. }),
        "{refused}"
    );
    assert_eq!(alice.balance(), Value(48_997));
}

/// A Lightning payment cut short while its sigil was being published, its
/// withdrawal recorded but nothing signed, is unmade when the wallet is
/// opened again, and takes its note with it: the next plain payment, whose
/// coin can have the same identifier, carries none. A retry under its
/// intent pays under the withdrawal recorded for it, with the instructions,
/// salt included, recorded for it, so its coin pays the address they
/// derive. An invoice too long to
/// send in a note is refused before anything is recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lightning_payment_cut_short_leaves_no_note_and_keeps_its_withdrawal() {
    let mut s = setup("cut-short", Policy::default()).await;
    let url = served(&s.payouts).await;
    let network = Network {
        withdraw: Some(withdraw_at(&url).await),
        ..s.nodes.network.clone()
    };
    // A publisher that takes the connection and never answers.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let unpublished = Network {
        publisher: format!("http://{}", silent.local_addr().unwrap()),
        ..network.clone()
    };
    let storage = Arc::new(MemoryStorage::new());
    let mut alice = WalletService::create_with_prover(
        unpublished,
        ReqwestTransport::shared(),
        Box::new(Shared(storage.clone())),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    alice.mint(Value(50_000)).await.unwrap();
    let too_long = format!(
        "lntbs1{}",
        "q".repeat(glass_wallet::lightning::MAX_INVOICE_CHARS)
    );
    let refused = alice
        .pay_lightning(
            &too_long,
            Value(1_000),
            None,
            None,
            Duration::ZERO,
            |_| async {},
        )
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("at most"), "{refused}");
    assert!(alice.lightning_payments().is_empty());

    let pay = async |alice: &mut WalletService<NetworkProver>| {
        alice
            .pay_lightning(
                "bob@pay.test",
                Value(1_000),
                Some(METADATA),
                Some("send-1"),
                Duration::from_secs(5),
                |_| async {},
            )
            .await
    };
    assert!(
        tokio::time::timeout(Duration::from_secs(2), pay(&mut alice))
            .await
            .is_err()
    );
    drop(alice);

    let mut alice = WalletService::open_with_prover(
        network,
        ReqwestTransport::shared(),
        Box::new(Shared(storage)),
        PROVER,
    )
    .await
    .unwrap();
    assert_eq!(alice.balance(), Value(50_000));
    let original = alice.lightning_payments()[0].clone();
    let recorded = original.payout.clone();
    alice.refresh_lightning().await.unwrap();
    pay_with(&s.payouts, &mut alice, 1_000, None).await;
    let coin = alice.history().last().unwrap().coin;
    assert_eq!(
        alice.wallet().note(&coin),
        None,
        "a plain payment took the undone note"
    );
    s.nodes.flush_and_scan().await;
    let paid = pay(&mut alice).await.unwrap();
    assert_eq!(paid.payout, recorded);
    assert_eq!(paid.refund, original.refund);
    let sent = alice.history().last().unwrap().clone();
    let note = alice.wallet().note(&sent.coin).unwrap().to_vec();
    assert_eq!(Instructions::decode(&note).unwrap().withdrawal, recorded);
    // The retry sends the instructions recorded the first time, their salt
    // too, so its coin pays the address those derive.
    assert_eq!(Instructions::decode(&note).unwrap().salt, original.salt);
    assert_eq!(note, original.instructions().encode());
    let standing = alice.parse_request(&original.request).unwrap();
    assert_eq!(
        sent.counterparty,
        standing.address_for(Some(&original.instructions().encode()))
    );
    assert_ne!(sent.counterparty, standing.opening.address());
}

/// A retry under its intent of a Lightning payment recorded but never made
/// pays after the service restarted, which signs its standing request again
/// with a fresh nonce: the terms are the same, so it pays the same
/// withdrawal. A request whose identity changed is other terms: the
/// recorded note would derive another address, so that retry is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorded_retry_pays_after_the_service_restarts() {
    let s = setup("restarted-request", Policy::default()).await;
    drop(s.payouts);
    let storage = s.storage.clone();
    let receiving = own_wallet(&s.storage, s.nodes.network.clone()).await;
    let first = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        receiving,
    )
    .await;
    first.reconcile().await;
    let before_restart = first.status().request;
    let status = Arc::new(StdMutex::new(first.status()));
    let original_url = spawn_router(axum::Router::new().route(
        "/status",
        axum::routing::get({
            let status = status.clone();
            move || {
                let terms = status.lock().unwrap().clone();
                async move { axum::Json(terms) }
            }
        }),
    ))
    .await;
    // A publisher that takes the connection and never answers.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let paying = Network {
        withdraw: Some(withdraw_at(&original_url).await),
        publisher: format!("http://{}", silent.local_addr().unwrap()),
        ..s.nodes.network.clone()
    };
    let alice_storage = Arc::new(MemoryStorage::new());
    let mut alice = WalletService::create_with_prover(
        paying,
        ReqwestTransport::shared(),
        Box::new(Shared(alice_storage.clone())),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    alice.mint(Value(50_000)).await.unwrap();
    let pay = async |alice: &mut WalletService<NetworkProver>| {
        alice
            .pay_lightning(
                "bob@pay.test",
                Value(1_000),
                Some(METADATA),
                Some("send-1"),
                Duration::from_secs(5),
                |_| async {},
            )
            .await
    };
    assert!(
        tokio::time::timeout(Duration::from_secs(2), pay(&mut alice))
            .await
            .is_err()
    );
    drop(alice);

    // The service restarts over the same wallet: its request is signed anew.
    drop(first);
    let receiving = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap();
    let second = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        receiving,
    )
    .await;
    second.reconcile().await;
    assert_ne!(second.status().request, before_restart);

    // A standing request on the same mailbox, signed by its key, that
    // carries another identity would derive another address from the
    // recorded note: the retry is refused, and nothing is paid.
    let key = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
        PROVER,
    )
    .await
    .unwrap()
    .wallet()
    .mailbox_key(0);
    let standing = PaymentRequest::decode(&second.status().request).unwrap();
    let elsewhere = PaymentRequest {
        identity: Some([7; 32]),
        signature: None,
        ..standing
    }
    .signed(&key)
    .unwrap();
    *status.lock().unwrap() = second.status();
    status.lock().unwrap().request = elsewhere.encode().unwrap();
    let other_calls = Arc::new(AtomicU64::new(0));
    let other_url = spawn_router(axum::Router::new().fallback({
        let other_calls = other_calls.clone();
        let advertised = second.status();
        move || {
            other_calls.fetch_add(1, Ordering::SeqCst);
            let advertised = advertised.clone();
            async move { axum::Json(advertised) }
        }
    }))
    .await;
    let mut alice = WalletService::open_with_prover(
        Network {
            withdraw: Some(withdraw_at(&other_url).await),
            ..s.nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(Shared(alice_storage.clone())),
        PROVER,
    )
    .await
    .unwrap();
    let refused = tokio::time::timeout(Duration::from_secs(20), pay(&mut alice))
        .await
        .expect("the retry returned")
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("changed the network or receiving request"),
        "{refused}"
    );
    assert_eq!(alice.balance(), Value(50_000));
    assert_eq!(
        alice.lightning_payments()[0].state,
        LightningState::Recorded
    );
    drop(alice);

    *status.lock().unwrap() = second.status();
    let mut alice = WalletService::open_with_prover(
        Network {
            withdraw: Some(withdraw_at(&other_url).await),
            ..s.nodes.network.clone()
        },
        ReqwestTransport::shared(),
        Box::new(Shared(alice_storage)),
        PROVER,
    )
    .await
    .unwrap();
    let recorded = alice.lightning_payments()[0].payout.clone();
    let paid = tokio::time::timeout(Duration::from_secs(20), pay(&mut alice))
        .await
        .expect("the retry returned")
        .unwrap();
    assert_eq!(paid.payout, recorded);
    assert_eq!(paid.service, original_url);
    assert_eq!(alice.balance(), Value(49_000));
    assert_eq!(other_calls.load(Ordering::SeqCst), 0);
}

/// A coin the service's wallet no longer holds (its sigil can no longer
/// land, so the wallet dropped it) is lost: no new attempt is made, and a
/// later coin under the same withdrawal pays instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_coin_that_never_lands_is_lost_and_a_replacement_pays() {
    use glass_wallet::storage::Storage;
    let mut s = setup("replaced", Policy::default()).await;
    let before = s.storage.0.load().await.unwrap().unwrap();
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let refund = refund_request(&mut alice).await;
    let lost = instructions("bob@pay.test", 1_000, &refund);
    pay_with(&s.payouts, &mut alice, 1_000, Some(lost.encode())).await;
    s.payouts.receive().await;
    // Its attempt fails, so nothing is under way when it is dropped.
    *s.lnd.script.lock().unwrap() = vec![Payment::Failed("FAILURE_REASON_NO_ROUTE".into())];
    pay_out(&s.payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);

    // Over the wallet as it was before the coin, which does not hold it,
    // as after the wallet dropped it.
    drop(s.payouts);
    s.storage.0.save(&before).await.unwrap();
    let reopened = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        own_wallet(&s.storage, s.nodes.network.clone()).await,
    )
    .await;
    let status = reopened.payout(&lost.withdrawal).unwrap();
    assert_eq!(status.state, "lost");
    assert!(status.reason.unwrap().contains("did not land"));
    // Past its retry gap: still no new attempt.
    s.clock.fetch_add(6, Ordering::SeqCst);
    pay_out(&reopened).await;
    reopened.refund().await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1, "no new attempt");
    assert_eq!(reopened.payout(&lost.withdrawal).unwrap().state, "lost");

    // The payer pays again under the same withdrawal: that coin pays.
    land(&mut s.nodes, &mut alice).await;
    pay_with(&reopened, &mut alice, 1_000, Some(lost.encode())).await;
    reopened.receive().await;
    pay_out(&reopened).await;
    let status = reopened.payout(&lost.withdrawal).unwrap();
    assert_eq!(status.state, "paid", "{status:?}");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2);
}

/// Storage whose keyfile the test can set back, as a service restored from
/// an older copy of its wallet.
#[derive(Clone, Default)]
struct Shared(Arc<MemoryStorage>);

impl glass_wallet::storage::Storage for Shared {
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
        "shared memory storage".into()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reopened_payout_keeps_the_network_accepted_on_receipt() {
    let s = setup("restart-network", Policy::default()).await;
    drop(s.payouts);
    let storage = s.storage.clone();
    let receiving = own_wallet(&s.storage, s.nodes.network.clone()).await;
    let payouts = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        receiving,
    )
    .await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let withdrawal = withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    payouts.receive().await;
    drop(payouts);

    let receiving = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
        PROVER,
    )
    .await
    .unwrap();
    let other = Arc::new(Lnd {
        node: "node-a".into(),
        network: Some(L1Network::Regtest),
        ..Lnd::default()
    });
    let payouts = open(
        &s.dir,
        &other,
        &s.pay,
        &s.clock,
        Policy::default(),
        receiving,
    )
    .await;
    pay_out(&payouts).await;
    assert_eq!(s.pay.issued.load(Ordering::SeqCst), 0);
    assert_eq!(other.sends.load(Ordering::SeqCst), 0);
    assert!(
        payouts
            .payout(&withdrawal)
            .unwrap()
            .reason
            .unwrap()
            .contains("signet")
    );
}

/// A lost coin found again after its replacement paid is returned, not paid
/// as well; and while lost it took nothing of the day's cap, which the
/// replacement fits under.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_coin_found_after_its_replacement_paid_goes_back() {
    restored_coin(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_coin_respects_the_capacity_used_by_another_withdrawal() {
    restored_coin(false).await;
}

async fn restored_coin(same_withdrawal: bool) {
    use glass_wallet::storage::Storage;
    let policy = Policy {
        daily_sats: 1_500,
        ..Policy::default()
    };
    let mut s = setup(
        if same_withdrawal {
            "found-again"
        } else {
            "restored-cap"
        },
        policy.clone(),
    )
    .await;
    drop(s.payouts);
    let storage = s.storage.clone();
    let receiving = own_wallet(&s.storage, s.nodes.network.clone()).await;
    let checkpoint = receiving.wallet().to_keyfile();
    let payouts = open(&s.dir, &s.lnd, &s.pay, &s.clock, policy.clone(), receiving).await;

    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let refund = refund_request(&mut alice).await;
    let withdrawal = instructions("bob@pay.test", 1_000, &refund);
    pay_with(&payouts, &mut alice, 1_000, Some(withdrawal.encode())).await;
    payouts.receive().await;
    *s.lnd.script.lock().unwrap() = vec![Payment::Failed("FAILURE_REASON_NO_ROUTE".into())];
    pay_out(&payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);

    // The service's wallet is set back to before the coin: it is lost.
    drop(payouts);
    storage.0.save(&checkpoint).await.unwrap();
    let receiving = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage),
        PROVER,
    )
    .await
    .unwrap();
    let payouts = open(&s.dir, &s.lnd, &s.pay, &s.clock, policy, receiving).await;
    assert_eq!(
        payouts.payout(&withdrawal.withdrawal).unwrap().state,
        "lost"
    );

    // Its replacement pays, under a cap the lost coin no longer takes.
    land(&mut s.nodes, &mut alice).await;
    s.clock.fetch_add(6, Ordering::SeqCst);
    let mut replacement = withdrawal.clone();
    if !same_withdrawal {
        replacement.withdrawal = hex::encode([77; 16]);
    }
    pay_with(&payouts, &mut alice, 1_000, Some(replacement.encode())).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    let status = payouts.payout(&replacement.withdrawal).unwrap();
    assert_eq!(status.state, "paid", "{status:?}");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2);

    // The original coin's handoff arrives again: it is not paid as well.
    assert!(
        alice
            .deliver_completed()
            .await
            .iter()
            .any(|(_, result)| result.is_ok())
    );
    payouts.receive().await;
    pay_out(&payouts).await;
    assert_eq!(
        s.lnd.sends.load(Ordering::SeqCst),
        2,
        "the original coin was paid after its replacement"
    );
    assert_eq!(
        payouts.payout(&withdrawal.withdrawal).unwrap().state,
        if same_withdrawal { "paid" } else { "refunding" }
    );
}

/// The service over the wallet in `data_dir`, made there if need be (or set
/// aside and made afresh), its payout log beside it.
async fn open_in(s: &Setup, data_dir: &std::path::Path) -> Arc<Payouts> {
    let time = s.clock.clone();
    Arc::new(
        Payouts::open_in(
            s.nodes.network.clone(),
            PROVER,
            data_dir,
            s.lnd.clone(),
            s.pay.clone(),
            Policy::default(),
        )
        .await
        .unwrap()
        .with_clock(move || time.load(Ordering::SeqCst)),
    )
}

/// The lines of the payout log in `data_dir`.
fn log_lines(data_dir: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(data_dir.join("wallet").join(LOG_FILE))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// A service wallet saved by an older version is set aside with its payout
/// log, and LND still holds the payout of its coin. The wallet made in its
/// place starts its log at LND's latest payment, since those payouts are the
/// earlier wallet's: it is not paused, and pays a new coin. A service
/// started over a directory of its own with the same LND still looks
/// through LND's payments from the first, and pauses, until the operator's
/// word, though it has looked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_set_aside_leaves_lnds_earlier_payouts_to_it() {
    let mut s = setup("set-aside", Policy::default()).await;
    let data_dir = s.dir.join("service");
    let payouts = open_in(&s, &data_dir).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    drop(payouts);

    let keyfile = data_dir.join("wallet").join("wallet.bin");
    let mut older = std::fs::read(&keyfile).unwrap();
    older[0] = 0; // Simulate a format older than the first release.
    std::fs::write(&keyfile, &older).unwrap();
    let payouts = open_in(&s, &data_dir).await;
    let aside: Vec<_> = std::fs::read_dir(&data_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("wallet.bak-"))
        })
        .collect();
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert_eq!(std::fs::read(aside[0].join("wallet.bin")).unwrap(), older);
    assert!(aside[0].join(LOG_FILE).exists(), "the log goes with it");
    // Its log starts at LND's latest payment, before any look.
    let lines = log_lines(&data_dir);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[1], r#"{"event":"settled","to":1}"#);
    pay_out(&payouts).await;
    assert_eq!(payouts.hold(), None);
    land(&mut s.nodes, &mut alice).await;
    let withdrawal = withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    assert_eq!(payouts.payout(&withdrawal).unwrap().state, "paid");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2);
    drop(payouts);
    // Reopened over the same wallet and log: still at the cursor it kept.
    let payouts = open_in(&s, &data_dir).await;
    pay_out(&payouts).await;
    assert_eq!(payouts.hold(), None);
    assert_eq!(payouts.payout(&withdrawal).unwrap().state, "paid");
    drop(payouts);

    // A brand-new directory: no wallet set aside, so it looks from LND's
    // first payment, and pauses on the payouts of both wallets.
    let elsewhere = s.dir.join("elsewhere");
    let payouts = open_in(&s, &elsewhere).await;
    assert_eq!(log_lines(&elsewhere).len(), 1, "no cursor");
    pay_out(&payouts).await;
    assert!(payouts.paused().is_some());
    // The operator's word goes on from LND's latest: a log that has looked
    // and holds no coin takes it.
    payouts.skip_lnd_history().await.unwrap();
    pay_out(&payouts).await;
    assert_eq!(payouts.hold(), None);
}

/// A paying coin still pending when its retry window closes is not reported
/// `refunding`: it can go back only once it lands, and may never. Dropped
/// as never to land, it is `lost`, having never told its payer it was
/// coming back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_coin_past_its_window_is_lost_without_ever_refunding() {
    use glass_wallet::storage::Storage;
    let s = setup("pending-past-window", Policy::default()).await;
    let before = s.storage.0.load().await.unwrap().unwrap();
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let id = withdraw(&s.payouts, &mut alice, "bob@pay.test", 1_000).await;
    s.payouts.receive().await;
    *s.lnd.script.lock().unwrap() = vec![Payment::Failed("FAILURE_REASON_NO_ROUTE".into())];
    pay_out(&s.payouts).await;
    s.clock
        .fetch_add(Policy::default().retry_secs + 1, Ordering::SeqCst);
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    s.payouts.refund().await;
    let status = s.payouts.payout(&id).unwrap();
    assert_eq!(status.state, "sending", "{status:?}");
    assert!(
        status.reason.as_deref().is_some_and(
            |r| r.ends_with("the coin goes back once the payment to the service lands")
        ),
        "{status:?}"
    );
    assert_eq!(
        s.lnd.sends.load(Ordering::SeqCst),
        1,
        "no attempt past the window"
    );

    // The wallet drops it: lost.
    drop(s.payouts);
    s.storage.0.save(&before).await.unwrap();
    let reopened = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        Policy::default(),
        own_wallet(&s.storage, s.nodes.network.clone()).await,
    )
    .await;
    reopened.refund().await;
    assert_eq!(reopened.payout(&id).unwrap().state, "lost");
}

/// An address's invoice that runs out between its fetch and its send (the
/// attempt waited for the wallet to save the log's checkpoint) is not sent:
/// the attempt fails at once, saying so, and the next one fetches afresh.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invoice_that_runs_out_before_its_send_is_not_sent() {
    let policy = Policy {
        retry_secs: 3_600,
        ..Policy::default()
    };
    let s = setup("ran-out", policy).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let id = withdraw(&s.payouts, &mut alice, "bob@pay.test", 1_000).await;
    s.payouts.receive().await;
    // The mock's invoices run out 590 s after the start.
    s.pay.age.store(600, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    assert_eq!(s.pay.issued.load(Ordering::SeqCst), 1);
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 0, "sent expired");
    let status = s.payouts.payout(&id).unwrap();
    assert_eq!(status.state, "sending");
    assert_eq!(
        status.reason.as_deref(),
        Some("the Lightning invoice expired before the service could send it")
    );
}

/// Saving the log checkpoint can take the attempt past the retry deadline
/// even while the address's invoice is still usable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkpoint_finishing_after_the_retry_window_does_not_send() {
    use glass_wallet::storage::{Storage, StorageError};
    use glass_wallet::transport::BoxFuture;

    struct SlowSave {
        inner: Shared,
        clock: Arc<AtomicU64>,
        advance: Arc<AtomicU64>,
    }

    impl Storage for SlowSave {
        fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
            self.inner.load()
        }

        fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
            Box::pin(async move {
                self.clock
                    .fetch_add(self.advance.swap(0, Ordering::SeqCst), Ordering::SeqCst);
                self.inner.save(bytes).await
            })
        }

        fn describe(&self) -> String {
            self.inner.describe()
        }
    }

    let policy = Policy {
        retry_secs: 60,
        ..Policy::default()
    };
    let retry_secs = policy.retry_secs;
    let mut s = setup("slow-checkpoint", policy.clone()).await;
    drop(s.payouts);
    let advance = Arc::new(AtomicU64::new(0));
    let receiving = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(SlowSave {
            inner: s.storage,
            clock: s.clock.clone(),
            advance: advance.clone(),
        }),
        PROVER,
    )
    .await
    .unwrap();
    let payouts = open(&s.dir, &s.lnd, &s.pay, &s.clock, policy, receiving).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let id = withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    payouts.reconcile().await;

    advance.store(retry_secs + 1, Ordering::SeqCst);
    for task in payouts.pay_out() {
        task.await.unwrap();
    }
    assert_eq!(advance.load(Ordering::SeqCst), 0);
    assert_eq!(s.pay.issued.load(Ordering::SeqCst), 1);
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 0);
    assert_eq!(payouts.payout(&id).unwrap().state, "refunding");
}

/// [`Lnd`], with an index of its latest payment that can be out of reach,
/// and payout-record lookups that can be made to wait for a signal.
struct Gated {
    lnd: Arc<Lnd>,
    /// `last_payment_index` fails.
    no_index: std::sync::atomic::AtomicBool,
    /// While set, `record_of` waits for `open`.
    gated: std::sync::atomic::AtomicBool,
    open: Arc<std::sync::atomic::AtomicBool>,
}

impl Gated {
    fn new(lnd: Arc<Lnd>) -> Self {
        Self {
            lnd,
            no_index: Default::default(),
            gated: Default::default(),
            open: Default::default(),
        }
    }
}

#[async_trait]
impl Payments for Gated {
    fn network(&self) -> L1Network {
        self.lnd.network()
    }
    fn fee_limit_sats(&self) -> u64 {
        self.lnd.fee_limit_sats()
    }
    fn node_id(&self) -> &str {
        self.lnd.node_id()
    }
    async fn send(
        &self,
        invoice: &str,
        hash: &Digest,
        amount: u64,
        fee: u64,
        tag: &[u8],
    ) -> anyhow::Result<Payment> {
        self.lnd.send(invoice, hash, amount, fee, tag).await
    }
    async fn lookup(&self, hash: &Digest, amount: u64, fee: u64) -> anyhow::Result<Payment> {
        self.lnd.lookup(hash, amount, fee).await
    }
    async fn holds(&self, hash: &Digest) -> anyhow::Result<bool> {
        self.lnd.holds(hash).await
    }
    async fn last_payment_index(&self) -> anyhow::Result<u64> {
        anyhow::ensure!(
            !self.no_index.load(Ordering::SeqCst),
            "the connection was refused"
        );
        self.lnd.last_payment_index().await
    }
    async fn record_of(&self, hash: &Digest) -> anyhow::Result<Option<String>> {
        if self.gated.load(Ordering::SeqCst) {
            wait_for(&self.open).await;
        }
        self.lnd.record_of(hash).await
    }
    async fn payments_after(&self, index: u64, pages: usize) -> anyhow::Result<Listing> {
        self.lnd.payments_after(index, pages).await
    }
}

/// Wait, up to ten seconds, for `flag` to be set.
async fn wait_for(flag: &std::sync::atomic::AtomicBool) {
    for _ in 0..1_000 {
        if flag.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("waited ten seconds for a signal");
}

/// A pause that begins while an attempt, logged as sending, waits to save
/// the log's checkpoint in the wallet stops the send: the attempt is failed,
/// never sent, saying why, and the coin waits as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_while_the_checkpoint_is_saved_stops_the_send() {
    use glass_wallet::storage::{Storage, StorageError};
    use glass_wallet::transport::BoxFuture;

    /// Storage whose next save, once armed, says it began and then waits
    /// for `go`.
    struct HeldSave {
        inner: Shared,
        armed: Arc<std::sync::atomic::AtomicBool>,
        saving: Arc<std::sync::atomic::AtomicBool>,
        go: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Storage for HeldSave {
        fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
            self.inner.load()
        }

        fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
            Box::pin(async move {
                if self.armed.swap(false, Ordering::SeqCst) {
                    self.saving.store(true, Ordering::SeqCst);
                    wait_for(&self.go).await;
                }
                self.inner.save(bytes).await
            })
        }

        fn describe(&self) -> String {
            self.inner.describe()
        }
    }

    let mut s = setup("paused-checkpoint", Policy::default()).await;
    drop(s.payouts);
    let lnd = Arc::new(Gated::new(s.lnd.clone()));
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let go = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let receiving = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(HeldSave {
            inner: s.storage.clone(),
            armed: armed.clone(),
            saving: lnd.open.clone(),
            go: go.clone(),
        }),
        PROVER,
    )
    .await
    .unwrap();
    let time = s.clock.clone();
    let payouts = Arc::new(
        Payouts::new(
            receiving,
            Some(&s.dir.join(LOG_FILE)),
            lnd.clone(),
            s.pay.clone(),
            Policy::default(),
        )
        .await
        .unwrap()
        .with_clock(move || time.load(Ordering::SeqCst)),
    );
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();

    // A pasted invoice whose first attempt fails, and which LND then holds
    // paid under that coin's tag: the coin's next attempt pauses the
    // service.
    let preimage = [93; 32];
    s.lnd.knows(preimage);
    let pasted = invoice(preimage, None, 7_200);
    *s.lnd.script.lock().unwrap() = vec![Payment::Failed("FAILURE_REASON_NO_ROUTE".into())];
    withdraw(&payouts, &mut alice, &pasted, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    // A second coin, to an address, due now; the first is not, until its
    // retry gap has passed.
    let withdrawal = withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    payouts.reconcile().await;
    let hash = sha256::Hash::hash(&preimage).to_byte_array();
    s.lnd.outcomes.lock().unwrap().insert(
        hash,
        Payment::Succeeded {
            preimage: hex::encode(preimage),
            fee_msat: 1_000,
        },
    );

    // The second coin's attempt is logged and waits in its save; only then
    // does the first coin's attempt look its earlier hash up, and pause.
    armed.store(true, Ordering::SeqCst);
    lnd.gated.store(true, Ordering::SeqCst);
    let saving = payouts.pay_out();
    assert_eq!(saving.len(), 1);
    wait_for(&lnd.open).await;
    s.clock.fetch_add(6, Ordering::SeqCst);
    let pausing = payouts.pay_out();
    assert_eq!(pausing.len(), 1);
    for task in pausing {
        task.await.unwrap();
    }
    let paused = payouts.paused().expect("paused");
    assert!(paused.contains("records as failed"), "{paused}");
    go.store(true, Ordering::SeqCst);
    for task in saving {
        task.await.unwrap();
    }

    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1, "sent while paused");
    let status = payouts.payout(&withdrawal).unwrap();
    assert_eq!(status.state, "sending", "{status:?}");
    let reason = status.reason.unwrap();
    assert!(
        reason.starts_with("payouts were held before the service could send it")
            && reason.contains("records as failed"),
        "{reason}"
    );
}

/// The service over the wallet in `data_dir`, as [`open_in`], paying
/// through `payments`.
async fn open_in_over(
    s: &Setup,
    data_dir: &std::path::Path,
    payments: Arc<dyn Payments>,
) -> anyhow::Result<Arc<Payouts>> {
    let time = s.clock.clone();
    Ok(Arc::new(
        Payouts::open_in(
            s.nodes.network.clone(),
            PROVER,
            data_dir,
            payments,
            s.pay.clone(),
            Policy::default(),
        )
        .await?
        .with_clock(move || time.load(Ordering::SeqCst)),
    ))
}

/// A start that sets the wallet aside but cannot ask LND where its payments
/// end leaves a record of the setting aside in the data directory: the next
/// start writes the new log's cursor at LND's latest payment, as the first
/// would have, rather than look through the earlier wallet's payouts and
/// pause on them. The record goes once the cursor is in the log; one left
/// after it (a stop in between) is dropped, and one naming no directory is
/// no setting aside.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_stopped_after_setting_the_wallet_aside_still_leaves_lnds_payouts_to_it() {
    let s = setup("set-aside-stopped", Policy::default()).await;
    let lnd = Arc::new(Gated::new(s.lnd.clone()));
    let data_dir = s.dir.join("service");
    let record = data_dir.join("lightning.set-aside");
    let payouts = open_in_over(&s, &data_dir, lnd.clone()).await.unwrap();
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    drop(payouts);
    assert!(!record.exists());

    let keyfile = data_dir.join("wallet").join("wallet.bin");
    let mut older = std::fs::read(&keyfile).unwrap();
    older[0] = 0; // Simulate a format older than the first release.
    std::fs::write(&keyfile, &older).unwrap();
    lnd.no_index.store(true, Ordering::SeqCst);
    let refused = open_in_over(&s, &data_dir, lnd.clone())
        .await
        .err()
        .expect("LND out of reach");
    assert!(
        format!("{refused:#}").contains("asking LND's latest payment"),
        "{refused:#}"
    );
    let aside = data_dir.join(std::fs::read_to_string(&record).unwrap());
    assert_eq!(std::fs::read(aside.join("wallet.bin")).unwrap(), older);
    assert!(aside.join(LOG_FILE).exists());

    lnd.no_index.store(false, Ordering::SeqCst);
    let payouts = open_in_over(&s, &data_dir, lnd.clone()).await.unwrap();
    let lines = log_lines(&data_dir);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[1], r#"{"event":"settled","to":1}"#);
    assert!(!record.exists());
    pay_out(&payouts).await;
    assert_eq!(payouts.hold(), None);
    drop(payouts);

    // Left behind after the cursor was written: dropped, no second cursor.
    let lines = log_lines(&data_dir);
    std::fs::write(&record, aside.file_name().unwrap().as_encoded_bytes()).unwrap();
    let payouts = open_in_over(&s, &data_dir, lnd.clone()).await.unwrap();
    assert!(!record.exists());
    assert_eq!(log_lines(&data_dir), lines);
    drop(payouts);

    // Naming no directory (a stop before the rename): no setting aside, and
    // a fresh directory beside it still looks from LND's first payment.
    let elsewhere = s.dir.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let stale = elsewhere.join("lightning.set-aside");
    std::fs::write(&stale, "wallet.bak-1").unwrap();
    let payouts = open_in_over(&s, &elsewhere, lnd.clone()).await.unwrap();
    assert!(!stale.exists());
    assert_eq!(log_lines(&elsewhere).len(), 1, "no cursor");
    pay_out(&payouts).await;
    assert!(payouts.paused().is_some());
}

/// Storage whose next save, once `advance` is set, moves the clock on by
/// that many seconds: a save that waited that long for the wallet.
struct ClockedSave {
    inner: Shared,
    clock: Arc<AtomicU64>,
    advance: Arc<AtomicU64>,
}

impl glass_wallet::storage::Storage for ClockedSave {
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
            self.clock
                .fetch_add(self.advance.swap(0, Ordering::SeqCst), Ordering::SeqCst);
            self.inner.save(bytes).await
        })
    }
    fn describe(&self) -> String {
        self.inner.describe()
    }
}

/// An attempt whose checkpoint save takes longer than the submission grace,
/// and whose send then never answers, is waited on for the whole grace from
/// its send, not from when it was logged: LND may only just have been
/// handed it, so a first lookup that finds no payment does not fail it.
/// After the grace it is failed as never sent, and paid on the next try,
/// once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_grace_for_an_unanswered_send_runs_from_the_send() {
    let policy = Policy {
        retry_secs: 3_600,
        ..Policy::default()
    };
    let mut s = setup("grace-from-send", policy.clone()).await;
    drop(s.payouts);
    let advance = Arc::new(AtomicU64::new(0));
    let receiving = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(ClockedSave {
            inner: s.storage.clone(),
            clock: s.clock.clone(),
            advance: advance.clone(),
        }),
        PROVER,
    )
    .await
    .unwrap();
    let payouts = open(&s.dir, &s.lnd, &s.pay, &s.clock, policy, receiving).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let preimage = [61; 32];
    s.lnd.knows(preimage);
    let pasted = invoice(preimage, Some(1_000_000), 7_200);
    let id = withdraw(&payouts, &mut alice, &pasted, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    payouts.reconcile().await;

    // The save takes a minute and a half; the send then gets no answer,
    // and LND has no payment of it yet.
    advance.store(90, Ordering::SeqCst);
    s.lnd.unreachable.store(true, Ordering::SeqCst);
    for task in payouts.pay_out() {
        task.await.unwrap();
    }
    assert_eq!(
        advance.load(Ordering::SeqCst),
        0,
        "the save moved the clock"
    );
    assert_eq!(payouts.payout(&id).unwrap().state, "sending");
    s.lnd.unreachable.store(false, Ordering::SeqCst);

    // Looked up at once: within the grace from the send, waited on.
    pay_out(&payouts).await;
    let status = payouts.payout(&id).unwrap();
    assert_eq!(status.state, "sending");
    assert_eq!(status.reason, None, "failed within the grace from its send");
    // After it, failed as never sent, and paid on the next try.
    s.clock.fetch_add(61, Ordering::SeqCst);
    pay_out(&payouts).await;
    assert_eq!(
        payouts.payout(&id).unwrap().reason.as_deref(),
        Some("the payment never reached the Lightning node")
    );
    s.clock.fetch_add(5, Ordering::SeqCst);
    pay_out(&payouts).await;
    let status = payouts.payout(&id).unwrap();
    assert_eq!(status.state, "paid", "{status:?}");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
}

/// After a restart, an attempt logged as sending by the run before, whose
/// send that run may have made just before it stopped, is waited on for the
/// whole grace from the restart, however long ago it was logged: the log
/// does not say when it was handed to LND.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attempt_from_before_a_restart_gets_its_grace_from_the_restart() {
    let policy = Policy {
        retry_secs: 3_600,
        ..Policy::default()
    };
    let mut s = setup("grace-after-restart", policy.clone()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let preimage = [62; 32];
    s.lnd.knows(preimage);
    let pasted = invoice(preimage, Some(1_000_000), 7_200);
    let id = withdraw(&s.payouts, &mut alice, &pasted, 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    s.lnd.unreachable.store(true, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&id).unwrap().state, "sending");
    s.lnd.unreachable.store(false, Ordering::SeqCst);

    drop(s.payouts);
    s.clock.fetch_add(1_000, Ordering::SeqCst);
    let reopened = open(
        &s.dir,
        &s.lnd,
        &s.pay,
        &s.clock,
        policy,
        own_wallet(&s.storage, s.nodes.network.clone()).await,
    )
    .await;
    pay_out(&reopened).await;
    let status = reopened.payout(&id).unwrap();
    assert_eq!(status.state, "sending");
    assert_eq!(
        status.reason, None,
        "failed within the grace from the restart"
    );
    s.clock.fetch_add(61, Ordering::SeqCst);
    pay_out(&reopened).await;
    assert_eq!(
        reopened.payout(&id).unwrap().reason.as_deref(),
        Some("the payment never reached the Lightning node")
    );
    s.clock.fetch_add(5, Ordering::SeqCst);
    pay_out(&reopened).await;
    assert_eq!(reopened.payout(&id).unwrap().state, "paid");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
}

/// [`Lnd`], with a payment listing that can be made to say it began and
/// then wait for a signal.
struct GatedListing {
    lnd: Arc<Lnd>,
    /// While set, `payments_after` sets `listing` and waits for `open`.
    gated: std::sync::atomic::AtomicBool,
    listing: Arc<std::sync::atomic::AtomicBool>,
    open: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl Payments for GatedListing {
    fn network(&self) -> L1Network {
        self.lnd.network()
    }
    fn fee_limit_sats(&self) -> u64 {
        self.lnd.fee_limit_sats()
    }
    fn node_id(&self) -> &str {
        self.lnd.node_id()
    }
    async fn send(
        &self,
        invoice: &str,
        hash: &Digest,
        amount: u64,
        fee: u64,
        tag: &[u8],
    ) -> anyhow::Result<Payment> {
        self.lnd.send(invoice, hash, amount, fee, tag).await
    }
    async fn lookup(&self, hash: &Digest, amount: u64, fee: u64) -> anyhow::Result<Payment> {
        self.lnd.lookup(hash, amount, fee).await
    }
    async fn holds(&self, hash: &Digest) -> anyhow::Result<bool> {
        self.lnd.holds(hash).await
    }
    async fn last_payment_index(&self) -> anyhow::Result<u64> {
        self.lnd.last_payment_index().await
    }
    async fn record_of(&self, hash: &Digest) -> anyhow::Result<Option<String>> {
        self.lnd.record_of(hash).await
    }
    async fn payments_after(&self, index: u64, pages: usize) -> anyhow::Result<Listing> {
        if self.gated.load(Ordering::SeqCst) {
            self.listing.store(true, Ordering::SeqCst);
            wait_for(&self.open).await;
        }
        self.lnd.payments_after(index, pages).await
    }
}

/// A hold that begins while a refund, logged, waits to save the log's
/// checkpoint in the wallet stops the refund: none is made, the refund is
/// recorded as not made, so its coin is not left waiting on it, and once
/// the hold lifts the coin goes back, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_while_a_refunds_checkpoint_is_saved_stops_the_refund() {
    use glass_wallet::storage::{Storage, StorageError};
    use glass_wallet::transport::BoxFuture;

    /// Storage whose next save, once armed, says it began and then waits
    /// for `go`.
    struct HeldSave {
        inner: Shared,
        armed: Arc<std::sync::atomic::AtomicBool>,
        saving: Arc<std::sync::atomic::AtomicBool>,
        go: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Storage for HeldSave {
        fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
            self.inner.load()
        }

        fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
            Box::pin(async move {
                if self.armed.swap(false, Ordering::SeqCst) {
                    self.saving.store(true, Ordering::SeqCst);
                    wait_for(&self.go).await;
                }
                self.inner.save(bytes).await
            })
        }

        fn describe(&self) -> String {
            self.inner.describe()
        }
    }

    let policy = Policy::default();
    let mut s = setup("refund-held-in-save", policy.clone()).await;
    drop(s.payouts);
    let lnd = Arc::new(GatedListing {
        lnd: s.lnd.clone(),
        gated: Default::default(),
        listing: Default::default(),
        open: Default::default(),
    });
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saving = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let go = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let receiving = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(HeldSave {
            inner: s.storage.clone(),
            armed: armed.clone(),
            saving: saving.clone(),
            go: go.clone(),
        }),
        PROVER,
    )
    .await
    .unwrap();
    let time = s.clock.clone();
    let payouts = Arc::new(
        Payouts::new(
            receiving,
            Some(&s.dir.join(LOG_FILE)),
            lnd.clone(),
            s.pay.clone(),
            policy.clone(),
        )
        .await
        .unwrap()
        .with_clock(move || time.load(Ordering::SeqCst)),
    );
    let log = || -> Vec<String> {
        std::fs::read_to_string(s.dir.join(LOG_FILE))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    };
    let count = |lines: &[String], event: &str| {
        let event = format!("\"event\":\"{event}\"");
        lines.iter().filter(|line| line.contains(&event)).count()
    };

    // A coin whose address cannot be reached, due back once its window is
    // over.
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    s.pay.down.store(true, Ordering::SeqCst);
    let id = withdraw(&payouts, &mut alice, "bob@pay.test", 1_000).await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 0);
    s.clock.fetch_add(policy.retry_secs + 1, Ordering::SeqCst);

    // A pass through LND's payments begins, and waits in the listing.
    lnd.gated.store(true, Ordering::SeqCst);
    let pass = tokio::spawn({
        let payouts = payouts.clone();
        async move { payouts.reconcile().await }
    });
    wait_for(&lnd.listing).await;
    // The refund is logged, and waits in its save; meanwhile the pass
    // fails, so LND's payments are no longer known to be looked through.
    armed.store(true, Ordering::SeqCst);
    let refunding = tokio::spawn({
        let payouts = payouts.clone();
        async move { payouts.refund().await }
    });
    wait_for(&saving).await;
    s.lnd.unlisted.store(true, Ordering::SeqCst);
    lnd.open.store(true, Ordering::SeqCst);
    pass.await.unwrap();
    assert!(payouts.hold().is_some());
    go.store(true, Ordering::SeqCst);
    refunding.await.unwrap();

    let lines = log();
    assert_eq!(count(&lines, "refunding"), 1, "{lines:?}");
    assert_eq!(
        count(&lines, "unrefunded"),
        1,
        "refunded while held: {lines:?}"
    );
    assert_ne!(payouts.payout(&id).unwrap().state, "refunded");

    // The hold lifts with the next whole pass: the coin goes back, once.
    lnd.gated.store(false, Ordering::SeqCst);
    s.lnd.unlisted.store(false, Ordering::SeqCst);
    payouts.reconcile().await;
    assert_eq!(payouts.hold(), None);
    payouts.refund().await;
    assert_eq!(payouts.payout(&id).unwrap().state, "refunded");
    let lines = log();
    assert_eq!(count(&lines, "refunding"), 2, "{lines:?}");
    assert_eq!(count(&lines, "unrefunded"), 1, "{lines:?}");
}

/// A refund the wallet has made is published and handed over while LND
/// keeps the lookups before another coin's refund waiting: carrying
/// refunds on asks LND nothing, and runs apart from making them.
#[tokio::test]
async fn a_refund_already_made_is_carried_on_while_lnd_is_slow() {
    let mut s = setup("carry-refunds", Policy::default()).await;
    drop(s.payouts);
    let lnd = Arc::new(Gated::new(s.lnd.clone()));
    let receiving = WalletService::open_with_prover(
        s.nodes.network.clone(),
        ReqwestTransport::shared(),
        Box::new(s.storage.clone()),
        PROVER,
    )
    .await
    .unwrap();
    let time = s.clock.clone();
    let payouts = Arc::new(
        Payouts::new(
            receiving,
            Some(&s.dir.join(LOG_FILE)),
            lnd.clone(),
            s.pay.clone(),
            Policy::default(),
        )
        .await
        .unwrap()
        .with_clock(move || time.load(Ordering::SeqCst)),
    );
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();

    // A coin attempted once, at a hash LND is asked about before it goes
    // back, and credited.
    let second = withdraw(&payouts, &mut alice, "bob@pay.test", 3_000).await;
    payouts.receive().await;
    *s.lnd.script.lock().unwrap() = vec![Payment::Failed("FAILURE_REASON_NO_ROUTE".into())];
    pay_out(&payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;

    // Another, over what the service pays, is due back as soon as it is
    // credited: its refund is made, and not yet published.
    let first = withdraw(&payouts, &mut alice, "bob@pay.test", 25_000).await;
    payouts.receive().await;
    land(&mut s.nodes, &mut alice).await;
    payouts.receive().await;
    pay_out(&payouts).await;
    payouts.make_refunds().await;
    assert_eq!(payouts.payout(&first).unwrap().state, "refunding");
    assert_eq!(payouts.payout(&second).unwrap().state, "sending");

    // The attempted coin's window closes: it is due back too.
    s.clock.fetch_add(10_000, Ordering::SeqCst);

    // LND does not answer: that coin's refund waits on its lookup.
    lnd.gated.store(true, Ordering::SeqCst);
    let making = tokio::spawn({
        let payouts = payouts.clone();
        async move { payouts.make_refunds().await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!making.is_finished(), "the lookup is waiting on LND");
    // The refund already made goes on all the same.
    tokio::time::timeout(Duration::from_secs(10), payouts.carry_refunds())
        .await
        .expect("carrying refunds on waits for no LND lookup");
    assert_eq!(payouts.payout(&first).unwrap().state, "refunded");
    assert!(!making.is_finished());
    assert_ne!(payouts.payout(&second).unwrap().state, "refunded");

    // LND answers, and the pass goes on.
    lnd.open.store(true, Ordering::SeqCst);
    making.await.unwrap();
    payouts.refund().await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
}

/// A coin bound to instructions the service cannot read, which name no
/// refund request it can pay, is kept under the withdrawal its note names:
/// its payer is told it is kept, and why, not left with no payout known.
#[tokio::test]
async fn a_kept_coin_with_unreadable_instructions_is_found_by_its_withdrawal() {
    let mut s = setup("kept-unreadable", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    // No salt, so the instructions are not read, and no refund request.
    let withdrawal = hex::encode(rand::random::<[u8; 16]>());
    let note = serde_json::to_vec(&serde_json::json!({
        "withdrawal": withdrawal,
        "to": "bob@pay.test",
        "amount": 2_000,
        "network": "signet",
        "refund": "not a request",
    }))
    .unwrap();
    pay_with(&s.payouts, &mut alice, 2_000, Some(note)).await;
    s.payouts.receive().await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    s.payouts.refund().await;

    let status = s
        .payouts
        .payout(&withdrawal)
        .expect("the coin is known under its withdrawal");
    assert_eq!(status.state, "kept", "{status:?}");
    assert_eq!(
        status.reason.as_deref(),
        Some("the coin's payout instructions could not be read")
    );
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 0);
}

/// A backlog of coins due a payout is worked through a bounded number at a
/// time: a pass starts no more attempts than there is room for, and the
/// coins left over are started by later passes.
#[tokio::test]
async fn a_backlog_of_payouts_is_started_a_bounded_number_at_a_time() {
    use glass_cli::lightning::PAYOUTS_AT_ONCE;
    let mut s = setup("backlog", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let backlog = PAYOUTS_AT_ONCE + 2;
    let mut ids = Vec::new();
    for _ in 0..backlog {
        ids.push(withdraw(&s.payouts, &mut alice, "bob@pay.test", 100).await);
        s.payouts.receive().await;
        land(&mut s.nodes, &mut alice).await;
    }
    s.payouts.receive().await;
    s.payouts.reconcile().await;

    // One pass starts as many as may be under way at once, and a pass made
    // while they are starts none.
    let first = s.payouts.pay_out();
    assert_eq!(first.len(), PAYOUTS_AT_ONCE);
    assert!(s.payouts.pay_out().is_empty());
    for task in first {
        task.await.unwrap();
    }
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), PAYOUTS_AT_ONCE as u64);
    // The rest are started by the next.
    let rest = s.payouts.pay_out();
    assert_eq!(rest.len(), 2);
    for task in rest {
        task.await.unwrap();
    }
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), backlog as u64);
    for id in &ids {
        assert_eq!(s.payouts.payout(id).unwrap().state, "paid");
    }
}

/// A withdrawal is the bytes its id spells, in whatever letter case: a
/// second coin naming a paid withdrawal in another case is not paid again,
/// and the withdrawal is found by either spelling.
#[tokio::test]
async fn a_withdrawal_is_the_same_in_either_letter_case() {
    let mut s = setup("id-case", Policy::default()).await;
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    // An id with letters in it, so the two spellings differ.
    let lower = "0a1b2c3d4e5f60718293a4b5c6d7e8f9".to_owned();
    let upper = lower.to_ascii_uppercase();
    let refund = refund_request(&mut alice).await;
    let first = Instructions {
        fee_cap_sats: 0,
        withdrawal: lower.clone(),
        ..instructions("bob@pay.test", 2_000, &refund)
    };
    pay_with(&s.payouts, &mut alice, 2_000, Some(first.encode())).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    assert_eq!(s.payouts.payout(&lower).unwrap().state, "paid");
    // Found in the other case too, and named as the wallet names it.
    let status = s.payouts.payout(&upper).expect("found in either case");
    assert_eq!((status.state, status.id.as_str()), ("paid", lower.as_str()));

    // A second coin of the withdrawal, its id in the other case.
    land(&mut s.nodes, &mut alice).await;
    let refund = refund_request(&mut alice).await;
    let second = Instructions {
        fee_cap_sats: 0,
        withdrawal: upper.clone(),
        ..instructions("bob@pay.test", 2_000, &refund)
    };
    pay_with(&s.payouts, &mut alice, 2_000, Some(second.encode())).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    s.clock.fetch_add(5, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1, "paid once");
    assert_eq!(s.payouts.payout(&upper).unwrap().state, "paid");
}

/// A wallet with 50 000 sats on a network whose payout service is `s`'s.
async fn cli_payer(s: &Setup) -> WalletService<NetworkProver> {
    let network = Network {
        withdraw: Some(withdraw_at(&served(&s.payouts).await).await),
        ..s.nodes.network.clone()
    };
    let mut alice = wallet(&network).await;
    alice.mint(Value(50_000)).await.unwrap();
    alice
}

/// The CLI's Lightning payment to an address funds the service's quote out
/// of the amount entered, the whole budget: the payee receives the rest,
/// the payment is sent under the quoted cap, and the cap's unused sats come
/// back. A retry under its intent keeps the cap recorded, whatever the
/// service quotes now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_funds_an_addresss_quoted_fee_cap_out_of_its_budget() {
    let mut s = setup("cli-address-cap", Policy::default()).await;
    *s.lnd.estimate.lock().unwrap() = Some(3);
    let mut alice = cli_payer(&s).await;
    let paid = glass_cli::wallet::pay_lightning(&mut alice, "bob@pay.test", 1_000, 0, Some("tip"))
        .await
        .unwrap();
    assert_eq!((paid.amount, paid.fee_cap_sats), (Value(997), 3));
    assert_eq!(alice.balance(), Value(49_000));

    *s.lnd.estimate.lock().unwrap() = Some(5);
    let again = glass_cli::wallet::pay_lightning(&mut alice, "bob@pay.test", 1_000, 0, Some("tip"))
        .await
        .unwrap();
    assert_eq!(again.payout, paid.payout);
    assert_eq!(alice.balance(), Value(49_000), "paid once");

    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let status = s.payouts.payout(&paid.payout).unwrap();
    assert_eq!(status.state, "paid", "{status:?}");
    assert_eq!(*s.lnd.fee_limits.lock().unwrap(), [3]);
    let info = parse_lightning_invoice(status.invoice.as_deref().unwrap(), None, 0).unwrap();
    assert_eq!(info.amount_msat, Some(997_000));

    s.nodes.flush_and_scan().await;
    s.payouts.receive().await;
    s.payouts.refund().await;
    s.nodes.flush_and_scan().await;
    s.payouts.refund().await;
    alice.ratchet().await.unwrap();
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(
        alice.balance(),
        Value(49_002),
        "two of the three sats came back"
    );
}

/// The CLI's Lightning payment of an invoice naming an amount pays that
/// amount and funds the quoted cap on top of it, which the payment is sent
/// under; of an amountless invoice, the cap comes out of the amount entered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_adds_a_fixed_invoices_quoted_fee_cap_to_its_debit() {
    let mut s = setup("cli-invoice-cap", Policy::default()).await;
    *s.lnd.estimate.lock().unwrap() = Some(4);
    let mut alice = cli_payer(&s).await;
    let preimage = [41; 32];
    s.lnd.knows(preimage);
    let pasted = invoice(preimage, Some(1_000_000), 600);
    let paid = glass_cli::wallet::pay_lightning(&mut alice, &pasted, 1_000, 0, None)
        .await
        .unwrap();
    assert_eq!((paid.amount, paid.fee_cap_sats), (Value(1_000), 4));
    assert_eq!(alice.balance(), Value(48_996));

    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&paid.payout).unwrap().state, "paid");
    assert_eq!(*s.lnd.fee_limits.lock().unwrap(), [4]);

    // An amountless invoice takes the cap out of the amount entered.
    s.nodes.flush_and_scan().await;
    let preimage = [43; 32];
    s.lnd.knows(preimage);
    let open = invoice(preimage, None, 600);
    let paid = glass_cli::wallet::pay_lightning(&mut alice, &open, 1_000, 0, None)
        .await
        .unwrap();
    assert_eq!((paid.amount, paid.fee_cap_sats), (Value(996), 4));
    assert_eq!(alice.balance(), Value(47_996));
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&paid.payout).unwrap().state, "paid");
    assert_eq!(*s.lnd.fee_limits.lock().unwrap(), [4, 4]);

    // An amount other than the invoice's is refused before any quote.
    let refused = glass_cli::wallet::pay_lightning(&mut alice, &pasted, 1_004, 0, None)
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("different amount"),
        "{refused}"
    );
}

/// A payee the node's graph has no route to, reached by a private channel
/// its invoice hints at, is quoted the graph's fee to the hint's entry plus
/// the hint's own; without the hint it is not quoted at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_privately_connected_payee_is_quoted_through_its_route_hint() {
    let s = setup("hinted-quote", Policy::default()).await;
    let url = served(&s.payouts).await;
    let entry = secp256k1::PublicKey::from_secret_key(
        secp256k1::SECP256K1,
        &SecretKey::from_slice(&[5; 32]).unwrap(),
    )
    .serialize();
    let hint = glass_core::lightning::InvoiceRouteHint {
        hops: vec![glass_core::lightning::InvoiceRouteHop {
            source: entry,
            base_msat: 1_000,
            proportional_millionths: 1_000,
        }],
    };
    let hinted = glass_core::testing::lightning_invoice_routed(
        L1Network::Signet,
        [44; 32],
        START - 10,
        600,
        Some(1_000_000),
        &[hint],
    );
    let payee = parse_lightning_invoice(&hinted, None, 0).unwrap().payee;
    s.lnd
        .routes
        .lock()
        .unwrap()
        .extend([(payee, None), (entry, Some(2))]);
    let quote = |to: String| {
        let url = url.clone();
        async move {
            reqwest::Client::new()
                .post(format!("{url}/fee-quote"))
                .json(&serde_json::json!({"to": to, "sats": 1_000}))
                .send()
                .await
                .unwrap()
        }
    };
    // 2 000 msat to the entry, and 1 000 + 0.1% of 1 000 000 msat over the
    // private channel: 4 000 msat.
    let answer = quote(hinted).await;
    assert_eq!(answer.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = answer.json().await.unwrap();
    assert_eq!(body["fee_cap_sats"], 4);

    let unhinted = invoice([45; 32], Some(1_000_000), 600);
    let refused = quote(unhinted).await;
    assert_eq!(refused.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.text().await.unwrap().contains("no route"));
}

/// A quote the CLI cannot get spends nothing and records nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cli_pays_nothing_without_a_fee_quote() {
    let s = setup("cli-no-quote", Policy::default()).await;
    let mut alice = cli_payer(&s).await;
    let issued = alice.wallet().addresses_issued();
    let pasted = invoice([42; 32], Some(1_000_000), 600);
    for to in ["bob@pay.test", pasted.as_str()] {
        let refused = glass_cli::wallet::pay_lightning(&mut alice, to, 1_000, 0, Some("order"))
            .await
            .unwrap_err();
        assert!(
            format!("{refused:#}").contains("no routing fee quote"),
            "{refused:#}"
        );
    }
    assert_eq!(alice.balance(), Value(50_000));
    assert!(alice.lightning_payments().is_empty());
    assert_eq!(alice.wallet().addresses_issued(), issued);
    assert!(s.lnd.fee_limits.lock().unwrap().is_empty());
}

/// The bridge's token spends, standing in: each token is spent for the first
/// withdrawal it is asked for; or no answer comes; or a real bridge is asked.
#[derive(Default)]
struct Spends {
    spent: StdMutex<HashMap<Vec<u8>, String>>,
    asked: AtomicU64,
    down: std::sync::atomic::AtomicBool,
    bridge: std::sync::OnceLock<SpendClient>,
}

#[async_trait]
impl Tokens for Spends {
    async fn spend(&self, token: &[u8], withdrawal: &str) -> anyhow::Result<Spend> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        anyhow::ensure!(!self.down.load(Ordering::SeqCst), "no answer");
        if let Some(bridge) = self.bridge.get() {
            return bridge.spend(token, withdrawal).await;
        }
        if token[0] == 0 {
            return Ok(Spend::Invalid);
        }
        let mut spent = self.spent.lock().unwrap();
        let held = spent
            .entry(token.to_vec())
            .or_insert_with(|| withdrawal.to_owned());
        Ok(match held == withdrawal {
            true => Spend::Spent,
            false => Spend::AlreadySpent,
        })
    }
}

/// `payouts`, asking for tokens spent through `spends`.
fn gated(payouts: Arc<Payouts>, spends: &Arc<Spends>) -> Arc<Payouts> {
    let payouts = Arc::into_inner(payouts).expect("not served yet");
    Arc::new(payouts.with_tokens(spends.clone()))
}

/// Where tokens are required, a coin pays only once the bridge spent its
/// token for its withdrawal; one with no token, or one the bridge refuses,
/// goes back, and one that goes back anyway spends none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_coin_pays_only_with_a_withdrawal_token() {
    let mut s = setup("token", Policy::default()).await;
    let spends = Arc::new(Spends::default());
    assert!(!s.payouts.status().token_required);
    s.payouts = gated(s.payouts, &spends);
    assert!(s.payouts.status().token_required);
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(100_000)).await.unwrap();
    let refund = refund_request(&mut alice).await;
    let good = hex::encode([1; 146]);
    // The token, what the coin funds, the reason it goes back, if it does,
    // and how often the bridge is asked.
    for (token, coin, reason, asked) in [
        (None, 1_000, Some("no withdrawal token"), 0),
        (
            Some("zz".into()),
            1_000,
            Some("not one the bridge takes"),
            0,
        ),
        (
            Some(hex::encode([1; 145])),
            1_000,
            Some("not one the bridge takes"),
            0,
        ),
        (
            Some(hex::encode([0; 146])),
            1_000,
            Some("not one the bridge takes"),
            1,
        ),
        // Of another amount than its instructions name: not spent.
        (Some(good.clone()), 1_001, Some("not of the amount"), 0),
        (Some(good.clone()), 1_000, None, 1),
        (Some(good.clone()), 1_000, Some("already spent"), 1),
    ] {
        let instructions = Instructions {
            token: token.clone(),
            ..instructions("bob@pay.test", 1_000, &refund)
        };
        spends.asked.store(0, Ordering::SeqCst);
        pay_with(&s.payouts, &mut alice, coin, Some(instructions.encode())).await;
        land(&mut s.nodes, &mut alice).await;
        s.payouts.receive().await;
        // Decided once: a later pull asks nothing.
        s.payouts.receive().await;
        assert_eq!(spends.asked.load(Ordering::SeqCst), asked, "{token:?}");
        let status = s.payouts.payout(&instructions.withdrawal).unwrap();
        match reason {
            Some(reason) => {
                assert_eq!(status.state, "refunding", "{status:?}");
                assert!(
                    status.reason.as_deref().unwrap().contains(reason),
                    "{status:?}"
                );
            }
            None => assert_eq!(status.state, "sending", "{status:?}"),
        }
    }
    pay_out(&s.payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
}

/// While the bridge does not answer, a coin with a token waits undecided,
/// one without goes back, and the first pays once the bridge answers: after
/// a restart too, and with its token already spent for it, as after a stop
/// between the spend and the record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_coin_waits_for_the_bridge_that_spends_its_token() {
    let mut s = setup("token-wait", Policy::default()).await;
    let spends = Arc::new(Spends::default());
    s.payouts = gated(s.payouts, &spends);
    spends.down.store(true, Ordering::SeqCst);
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let refund = refund_request(&mut alice).await;
    let waits = Instructions {
        token: Some(hex::encode([1; 146])),
        ..instructions("bob@pay.test", 1_000, &refund)
    };
    pay_with(&s.payouts, &mut alice, 1_000, Some(waits.encode())).await;
    land(&mut s.nodes, &mut alice).await;
    let bare = instructions("bob@pay.test", 1_000, &refund);
    pay_with(&s.payouts, &mut alice, 1_000, Some(bare.encode())).await;
    land(&mut s.nodes, &mut alice).await;
    for asked in 1..=2 {
        s.payouts.receive().await;
        assert_eq!(spends.asked.load(Ordering::SeqCst), asked, "once a pull");
        assert!(s.payouts.payout(&waits.withdrawal).is_none());
        assert_eq!(
            s.payouts.payout(&bare.withdrawal).unwrap().state,
            "refunding"
        );
    }
    drop(s.payouts);
    let storage = s.storage.clone();
    s.payouts = Arc::new(
        Payouts::new(
            own_wallet(&storage, s.nodes.network.clone()).await,
            Some(&s.dir.join(LOG_FILE)),
            s.lnd.clone(),
            s.pay.clone(),
            Policy::default(),
        )
        .await
        .unwrap()
        .with_clock(|| START),
    );
    s.payouts = gated(s.payouts, &spends);
    spends
        .spent
        .lock()
        .unwrap()
        .insert(vec![1; 146], waits.withdrawal.clone());
    spends.down.store(false, Ordering::SeqCst);
    s.payouts.receive().await;
    assert_eq!(
        s.payouts.payout(&waits.withdrawal).unwrap().state,
        "sending"
    );
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&waits.withdrawal).unwrap().state, "paid");
}

/// A real bridge over HTTP whose gate gives each account `tokens` tokens and
/// which `s`'s service, gated from here on, spends them at: `s` with it, the
/// network naming it, and the text of every post on X, all Alice's.
async fn gated_bridge(
    mut s: Setup,
    tokens: usize,
) -> (
    Setup,
    Arc<glass_node::bridge::Bridge<glass_core::ledger::Archival>>,
    Network,
    Arc<StdMutex<String>>,
) {
    use glass_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy};
    use glass_node::bridge::{Bridge, BridgeConfig};
    use glass_node::gate::{Gate, GateConfig};

    let spends = Arc::new(Spends::default());
    s.payouts = gated(s.payouts, &spends);
    let lightning = served(&s.payouts).await;
    // X, standing in: every post is Alice's, with the text last set.
    let text = Arc::new(StdMutex::new(String::new()));
    let posted = text.clone();
    let x = spawn_router(axum::Router::new().route(
        "/oembed",
        axum::routing::get(move || {
            let text = posted.lock().unwrap().clone();
            async move {
                axum::Json(serde_json::json!({
                    "author_url": "https://x.com/alice",
                    "html": format!("<p>{text}</p>"),
                }))
            }
        }),
    ))
    .await;
    let dir = s.dir.join("bridge");
    let bridge = Arc::new(
        Bridge::open(
            BridgeConfig {
                lightning,
                key: BridgeKey::new(SecretKey::from_slice(&[3; 32]).unwrap()),
                receipt_key: glass_core::claim::sigil::ReceiptKey::L1(
                    PublisherKey::new(SecretKey::from_slice(&[9u8; 32]).unwrap()).public(),
                ),
                depth: 1,
                policy: WithdrawalPolicy::default(),
            },
            s.nodes.vrpc.clone(),
            Default::default(),
            Some(&dir),
        )
        .await
        .unwrap()
        .with_gate(
            Gate::open(
                GateConfig {
                    issuer: "https://bridge.example".into(),
                    epoch: "test".into(),
                    tokens,
                    require: Vec::new(),
                    oembed: format!("{x}/oembed"),
                },
                &dir,
            )
            .unwrap(),
        )
        .unwrap()
        .with_spend_key(SpendKey::new(&"k".repeat(32)).unwrap())
        .unwrap(),
    );
    let url = spawn_router(glass_node::bridge::router(bridge.clone())).await;
    let client = SpendClient::new(&url, SpendKey::new(&"k".repeat(32)).unwrap()).unwrap();
    assert!(spends.bridge.set(client).is_ok());
    let network = Network {
        withdraw: Some(url),
        ..s.nodes.network.clone()
    };
    (s, bridge, network, text)
}

/// A wallet withdraws over Lightning with a gated bridge's token: refused
/// before anything is made without one or with one the bridge will not take,
/// kept with the payment through a restart, sent once, spent at the bridge
/// for on-chain claims too, and never given to another withdrawal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_pays_lightning_with_a_token_of_the_bridge() {
    use glass_node::bridge::SubmitError;
    use glass_wallet::service::Error;

    let s = setup("token-wallet", Policy::default()).await;
    let (mut s, bridge, network, text) = gated_bridge(s, 4).await;
    let storage = Shared::default();
    let mut alice = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    alice.mint(Value(50_000)).await.unwrap();
    assert!(alice.lightning_terms().await.unwrap().token_required);
    let gate = alice.withdrawal_gate().await.unwrap().unwrap();
    *text.lock().unwrap() = alice.withdrawal_post_code(&gate);
    let tokens = alice
        .withdrawal_tokens(&gate, "https://x.com/alice/status/1")
        .await
        .unwrap();

    let pay = async |alice: &mut WalletService<NetworkProver>, token: Option<&Vec<u8>>, intent| {
        alice
            .pay_lightning_with_token(
                "bob@pay.test",
                Value(1_000),
                0,
                token.cloned(),
                Some(METADATA),
                Some(intent),
                Duration::ZERO,
                |_| async {},
            )
            .await
    };
    assert!(matches!(
        pay(&mut alice, None, "first").await,
        Err(Error::TokenRequired)
    ));
    assert!(matches!(
        pay(&mut alice, Some(&vec![0; 146]), "first").await,
        Err(Error::TokenRefused(_))
    ));
    assert!(alice.lightning_payments().is_empty() && alice.history().is_empty());

    let paid = pay(&mut alice, Some(&tokens[0]), "first").await.unwrap();
    let coin = alice.history().last().unwrap().coin;
    let sent = Instructions::decode(alice.wallet().note(&coin).unwrap()).unwrap();
    assert_eq!(sent.withdrawal, paid.payout);
    assert_eq!(sent.token, Some(hex::encode(&tokens[0])));
    // Used here from now on, before the service has taken the coin even.
    assert_eq!(bridge.check_token(&tokens[0]).await, Ok(()));
    drop(alice);
    let mut alice = own_wallet(&storage, network.clone()).await;
    assert!(alice.wallet().used_withdrawal_token(&tokens[0]));
    assert!(!alice.wallet().used_withdrawal_token(&tokens[1]));
    s.nodes.flush_and_scan().await;
    assert!(matches!(
        pay(&mut alice, Some(&tokens[0]), "second").await,
        Err(Error::TokenRefused(_))
    ));
    let onchain = [&[0u8, 20][..], &[1; 20]].concat();
    assert!(matches!(
        alice
            .withdraw_with(
                onchain.clone(),
                Value(5_000),
                Some(tokens[0].clone()),
                Duration::ZERO,
                |_| async {}
            )
            .await,
        Err(Error::TokenRefused(_))
    ));

    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&paid.payout).unwrap().state, "paid");
    assert_eq!(
        bridge.check_token(&tokens[0]).await,
        Err(SubmitError::TokenSpent)
    );

    // Recorded and cut short: the retry sends the same withdrawal and the
    // token it was recorded with, whatever token it is given.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let unpublished = Network {
        publisher: format!("http://{}", silent.local_addr().unwrap()),
        ..network.clone()
    };
    let mut cut = own_wallet(&storage, unpublished).await;
    assert!(
        tokio::time::timeout(
            Duration::from_secs(2),
            pay(&mut cut, Some(&tokens[1]), "second")
        )
        .await
        .is_err()
    );
    drop(cut);
    let mut alice = own_wallet(&storage, network).await;
    let recorded = alice.lightning_payments()[1].clone();
    assert_eq!(recorded.state, LightningState::Recorded);
    assert!(alice.wallet().used_withdrawal_token(&tokens[1]));
    let paid = pay(&mut alice, Some(&tokens[2]), "second").await.unwrap();
    assert_eq!(paid.payout, recorded.payout);
    let coin = alice.history().last().unwrap().coin;
    let sent = Instructions::decode(alice.wallet().note(&coin).unwrap()).unwrap();
    assert_eq!(sent.withdrawal, recorded.payout);
    assert_eq!(sent.token, Some(hex::encode(&tokens[1])));
    assert!(!alice.wallet().used_withdrawal_token(&tokens[2]));
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.payouts.payout(&paid.payout).unwrap().state, "paid");
}

/// A Lightning payout that fails and comes back is tried again with the same
/// token, the bridge's only one for the account: with a new invoice of
/// another amount, under the same withdrawal id, which is paid once. No other
/// use of the token gets through: not while the first is under way, not
/// on-chain, and not a third time, from this wallet or past it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_returned_lightning_payment_is_made_again_with_its_token_and_paid_once() {
    use glass_node::bridge::SubmitError;
    use glass_wallet::service::Error;

    let s = setup("token-again", Policy::default()).await;
    let (mut s, bridge, network, text) = gated_bridge(s, 1).await;
    let storage = Shared::default();
    let mut alice = WalletService::create_with_prover(
        network.clone(),
        ReqwestTransport::shared(),
        Box::new(storage.clone()),
        PROVER,
    )
    .await
    .unwrap()
    .0;
    alice.mint(Value(50_000)).await.unwrap();
    let gate = alice.withdrawal_gate().await.unwrap().unwrap();
    *text.lock().unwrap() = alice.withdrawal_post_code(&gate);
    let token = alice
        .withdrawal_tokens(&gate, "https://x.com/alice/status/1")
        .await
        .unwrap()
        .remove(0);
    let pay = async |alice: &mut WalletService<NetworkProver>, to: &str, amount, intent| {
        alice
            .pay_lightning_with_token(
                to,
                Value(amount),
                0,
                Some(token.clone()),
                None,
                Some(intent),
                Duration::ZERO,
                |_| async {},
            )
            .await
    };
    let refused = |paid: Result<glass_wallet::LightningPayment, Error>| {
        matches!(paid, Err(Error::TokenRefused(_)))
    };
    let (first_invoice, second_invoice) = (
        invoice([1; 32], Some(1_000_000), 86_400),
        invoice([2; 32], Some(2_000_000), 86_400),
    );
    s.lnd.knows([2; 32]);

    let first = pay(&mut alice, &first_invoice, 1_000, "first")
        .await
        .unwrap();
    s.nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    assert!(refused(
        pay(&mut alice, &second_invoice, 2_000, "second").await
    ));
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 1);
    assert_eq!(
        alice.refresh_lightning().await.unwrap()[0].state,
        LightningState::Sending
    );
    assert!(refused(
        pay(&mut alice, &second_invoice, 2_000, "second").await
    ));
    // Its retry window over, the coin goes back.
    s.clock
        .fetch_add(Policy::default().retry_secs, Ordering::SeqCst);
    assert_eq!(
        alice.refresh_lightning().await.unwrap()[0].state,
        LightningState::Refunding
    );
    assert!(refused(
        pay(&mut alice, &second_invoice, 2_000, "second").await
    ));
    s.payouts.reconcile().await;
    s.payouts.refund().await;
    s.nodes.flush_and_scan().await;
    s.payouts.refund().await;
    assert_eq!(
        alice.refresh_lightning().await.unwrap()[0].state,
        LightningState::Refunded
    );
    alice.receive(Origin::Courier).await.unwrap();
    assert_eq!(alice.balance(), Value(50_000));

    // Spent at the bridge, so of no use on-chain; and good here, after a
    // restart too, for Lightning alone.
    assert_eq!(
        bridge.check_token(&token).await,
        Err(SubmitError::TokenSpent)
    );
    drop(alice);
    let mut alice = own_wallet(&storage, network).await;
    assert!(alice.wallet().used_withdrawal_token(&token));
    assert!(alice.wallet().returned_lightning_token(&token));
    let onchain = [&[0u8, 20][..], &[1; 20]].concat();
    assert!(matches!(
        alice
            .withdraw_with(
                onchain,
                Value(5_000),
                Some(token.clone()),
                Duration::ZERO,
                |_| async {}
            )
            .await,
        Err(Error::TokenRefused(_))
    ));

    let second = pay(&mut alice, &second_invoice, 2_000, "second")
        .await
        .unwrap();
    assert_ne!(second.payout, first.payout);
    let coin = alice.history().last().unwrap().coin;
    let sent = Instructions::decode(alice.wallet().note(&coin).unwrap()).unwrap();
    assert_eq!(sent.withdrawal, first.payout);
    assert_eq!(
        (sent.to.as_str(), sent.amount),
        (second_invoice.as_str(), 2_000)
    );
    assert!(!alice.wallet().returned_lightning_token(&token));
    // The service knows only the first coin yet: that one's refund is not
    // taken for this one's.
    assert_eq!(s.payouts.payout(&first.payout).unwrap().state, "refunded");
    let states = |payments: Vec<glass_wallet::LightningPayment>| {
        payments.iter().map(|p| p.state.name()).collect::<Vec<_>>()
    };
    assert_eq!(
        states(alice.refresh_lightning().await.unwrap()),
        ["refunded", "sending"]
    );
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2);
    assert_eq!(
        states(alice.refresh_lightning().await.unwrap()),
        ["refunded", "paid"]
    );

    // A third time: refused here, and by the service of a coin sent anyway.
    s.nodes.flush_and_scan().await;
    alice.ratchet().await.unwrap();
    let third_invoice = invoice([3; 32], Some(1_000_000), 86_400);
    s.lnd.knows([3; 32]);
    assert!(refused(
        pay(&mut alice, &third_invoice, 1_000, "third").await
    ));
    let refund = refund_request(&mut alice).await;
    let address = alice.parse_request(&refund).unwrap().opening.address().0;
    let third = Instructions {
        withdrawal: first.payout.clone(),
        token: Some(hex::encode(&token)),
        ..instructions(&third_invoice, 1_000, &refund)
    };
    pay_with(&s.payouts, &mut alice, 1_000, Some(third.encode())).await;
    land(&mut s.nodes, &mut alice).await;
    s.payouts.receive().await;
    pay_out(&s.payouts).await;
    let status = s
        .payouts
        .payout_to(&first.payout, Some(&hex::encode(address)))
        .unwrap();
    assert_eq!(status.state, "refunding");
    assert_eq!(
        status.reason.as_deref(),
        Some("another coin was paid for this withdrawal")
    );
    assert_eq!(s.payouts.payout(&first.payout).unwrap().state, "paid");
    assert_eq!(s.lnd.sends.load(Ordering::SeqCst), 2);
}

/// A later coin pays a withdrawal only once every earlier one was returned
/// unpaid: not while an earlier payment's outcome is not known, whatever the
/// clock says, not while that coin is due back but not yet being returned,
/// and not once one is paid. After a restart too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawal_takes_another_coin_only_once_the_last_was_returned() {
    // Shorter than the stand-in's invoices last.
    let policy = Policy {
        retry_secs: 60,
        ..Policy::default()
    };
    let mut s = setup("token-one-paid", policy.clone()).await;
    let spends = Arc::new(Spends::default());
    s.payouts = gated(s.payouts, &spends);
    let mut alice = wallet(&s.nodes.network).await;
    alice.mint(Value(50_000)).await.unwrap();
    let id = hex::encode([9; 16]);
    // A coin under the id, landed and taken in: the refund address it is
    // asked about by.
    async fn coin(s: &mut Setup, alice: &mut WalletService<NetworkProver>, id: &str) -> String {
        let refund = refund_request(alice).await;
        let address = alice.parse_request(&refund).unwrap().opening.address().0;
        let note = Instructions {
            withdrawal: id.to_owned(),
            token: Some(hex::encode([1; 146])),
            ..instructions("bob@pay.test", 1_000, &refund)
        };
        pay_with(&s.payouts, alice, 1_000, Some(note.encode())).await;
        land(&mut s.nodes, alice).await;
        s.payouts.receive().await;
        hex::encode(address)
    }
    let state = |s: &Setup, refund: &str| s.payouts.payout_to(&id, Some(refund)).unwrap().state;
    let returned = |s: &Setup, refund: &str| {
        let status = s.payouts.payout_to(&id, Some(refund)).unwrap();
        assert_eq!(
            status.reason.as_deref(),
            Some("another coin was paid for this withdrawal")
        );
    };

    *s.lnd.script.lock().unwrap() = vec![Payment::InFlight];
    let first = coin(&mut s, &mut alice, &id).await;
    pay_out(&s.payouts).await;
    s.clock.fetch_add(policy.retry_secs, Ordering::SeqCst);
    let second = coin(&mut s, &mut alice, &id).await;
    returned(&s, &second);
    assert_eq!(state(&s, &first), "sending");

    // It failed after all, and is due back, but not returned yet.
    for outcome in s.lnd.outcomes.lock().unwrap().values_mut() {
        *outcome = Payment::Failed("FAILURE_REASON_NO_ROUTE".into());
    }
    pay_out(&s.payouts).await;
    assert_eq!(state(&s, &first), "refunding");
    let third = coin(&mut s, &mut alice, &id).await;
    returned(&s, &third);

    s.payouts.refund().await;
    s.nodes.flush_and_scan().await;
    s.payouts.refund().await;
    for refund in [&first, &second, &third] {
        assert_eq!(state(&s, refund), "refunded");
    }
    // The log says so after a restart.
    let clock = s.clock.clone();
    drop(s.payouts);
    let own = own_wallet(&s.storage, s.nodes.network.clone()).await;
    s.payouts = gated(
        open(&s.dir, &s.lnd, &s.pay, &clock, policy.clone(), own).await,
        &spends,
    );
    let fourth = coin(&mut s, &mut alice, &id).await;
    assert_eq!(state(&s, &fourth), "sending");
    pay_out(&s.payouts).await;
    assert_eq!(state(&s, &fourth), "paid");
    let fifth = coin(&mut s, &mut alice, &id).await;
    returned(&s, &fifth);
    s.clock.fetch_add(policy.retry_secs, Ordering::SeqCst);
    pay_out(&s.payouts).await;
    assert_eq!(
        s.lnd.sends.load(Ordering::SeqCst),
        2,
        "one failed, one paid"
    );
    assert_eq!(s.payouts.payout(&id).unwrap().state, "paid");
}
