use super::*;
use crate::da::memory::{MemoryBlock, MemoryHandle, MemoryScanner};
use glass_core::ledger::StateRoot;
use glass_core::testing::{bundle, sigil, sigil_anchored, test_publisher, validator_key};
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn settings(scan_start_height: u32, data_dir: Option<PathBuf>) -> Settings {
    Settings {
        da: "memory".into(),
        consensus: Consensus::new(8, 8),
        publisher_key: test_publisher().public(),
        validator_pubkey: None,
        secret: None,
        unbound_for_testing: true,
        marker: "",
        carrier: Carrier::Annex,
        scan_start_height: Some(scan_start_height),
        genesis_deposit: None,
        ledger_start_permit: None,
        publisher: None,
        vrpc: Some(VrpcSettings {
            addr: String::new(),
            retention: 16,
            data_dir,
        }),
        archive: None,
        courier: None,
        validator: Some(ValidatorSettings {
            addr: String::new(),
            key: validator_key(5),
        }),
        validator_relay: None,
        explorer: None,
        bridge: None,
        bitcoind: crate::da::network::RpcConfig::new("http://127.0.0.1:18443"),
    }
}

fn ledger<D: NullifierDa>(services: &Services<D>) -> SharedLedger<Pruned> {
    let Some(ValidatorLedger::Pruned(ledger)) = &services.validator else {
        panic!("bootstrap fixtures run a pruned validator ledger");
    };
    ledger.clone()
}

fn root<D: NullifierDa>(services: &Services<D>) -> StateRoot {
    ledger(services).lock().unwrap().root()
}

async fn caught_up<D: NullifierDa + Clone>(services: &Services<D>, da: &D) {
    tokio::time::timeout(Duration::from_secs(5), catch_up(services, da))
        .await
        .expect("historical catch-up should finish at the captured tip")
        .unwrap();
}

#[derive(Clone)]
struct HighTipDa {
    height: u32,
    hash_calls: Arc<AtomicUsize>,
}

struct NoHistoricalFetch;

impl NullifierScanner for NoHistoricalFetch {
    type Error = Infallible;
    type Block = MemoryBlock;

    async fn next_block(&mut self) -> Result<Self::Block, Self::Error> {
        panic!("an unconfigured fresh node must not fetch historical blocks");
    }

    async fn try_next_block(&mut self) -> Result<Option<Self::Block>, Self::Error> {
        panic!("an unconfigured fresh node must not fetch historical blocks");
    }
}

impl NullifierDa for HighTipDa {
    type Handle = MemoryHandle;
    type Error = Infallible;
    type Scanner = NoHistoricalFetch;
    const MAY_LAG: bool = false;

    async fn publish(&self, _: &[u8], _: u64) -> Result<Self::Handle, Self::Error> {
        panic!("startup must not publish");
    }

    async fn known(&self, _: &Self::Handle, _: &[u8]) -> Result<bool, Self::Error> {
        Ok(false)
    }

    async fn tip_height(&self) -> Result<Option<u32>, Self::Error> {
        Ok(Some(self.height))
    }

    async fn block_hash(&self, height: u32) -> Result<Option<[u8; 32]>, Self::Error> {
        self.hash_calls.fetch_add(1, Ordering::SeqCst);
        assert!(height > self.height - SCAN_TRAIL_LEN as u32);
        assert!(height <= self.height);
        let mut hash = [0; 32];
        hash[..4].copy_from_slice(&height.to_le_bytes());
        Ok(Some(hash))
    }

    fn scanner(&self, from_height: u32) -> Self::Scanner {
        assert_eq!(from_height, self.height + 1);
        NoHistoricalFetch
    }
}

#[tokio::test]
async fn shipped_unset_origin_seeds_a_high_tip_without_historical_requests() {
    let deployed: Config =
        toml::from_str(include_str!("../../../deploy/glass_coins.toml")).unwrap();
    let mut cfg = settings(0, None);
    cfg.scan_start_height = deployed.scan_start_height;
    assert_eq!(cfg.scan_start_height, None);
    let da = HighTipDa {
        height: 2_000_000,
        hash_calls: Arc::new(AtomicUsize::new(0)),
    };
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    assert_eq!(services.committer.cursor().await.unwrap().height, da.height);
    assert_eq!(root(&services), StateRoot::genesis());
    assert!(da.hash_calls.load(Ordering::SeqCst) <= SCAN_TRAIL_LEN + 3);
}

#[tokio::test]
async fn unset_origin_resumes_the_saved_tip_instead_of_skipping_downtime() {
    let dir = std::env::temp_dir().join(format!("glass-unset-origin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cfg = settings(0, Some(dir.clone()));
    cfg.scan_start_height = None;
    let da = MemoryDa::default();
    da.mine(vec![bundle(&[sigil(70)])]);
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    assert_eq!(root(&services), StateRoot::genesis());
    assert_eq!(services.index.publication(&sigil(70).nullifier().0), None);
    drop(services);

    da.mine(vec![bundle(&[sigil(71)])]);
    let resumed = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&resumed, &da).await.unwrap();
    assert_eq!(resumed.committer.cursor().await.unwrap().height, 0);
    caught_up(&resumed, &da).await;
    assert_ne!(root(&resumed), StateRoot::genesis());
    assert_eq!(
        resumed
            .index
            .publication(&sigil(71).nullifier().0)
            .unwrap()
            .height,
        1
    );
    drop(resumed);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn unset_origin_on_an_empty_chain_scans_its_first_publication() {
    let mut cfg = settings(0, None);
    cfg.scan_start_height = None;
    let da = MemoryDa::default();
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    da.mine(vec![bundle(&[sigil(72)])]);
    caught_up(&services, &da).await;
    assert_ne!(root(&services), StateRoot::genesis());
    assert_eq!(services.committer.cursor().await.unwrap().height, 0);
}

#[tokio::test]
async fn unset_empty_origin_survives_restart_before_the_first_publication() {
    let dir = std::env::temp_dir().join(format!("glass-empty-unset-origin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cfg = settings(0, Some(dir.clone()));
    cfg.scan_start_height = None;
    let da = MemoryDa::default();
    let initial = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&initial, &da).await.unwrap();
    caught_up(&initial, &da).await;
    assert!(initial.committer.cursor().await.is_none());
    drop(initial);

    da.mine(vec![bundle(&[sigil(73)])]);
    let restarted = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&restarted, &da).await.unwrap();
    assert!(restarted.committer.cursor().await.is_none());
    caught_up(&restarted, &da).await;
    assert_ne!(root(&restarted), StateRoot::genesis());
    assert_eq!(
        restarted
            .index
            .publication(&sigil(73).nullifier().0)
            .unwrap()
            .height,
        0
    );
    drop(restarted);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_late_joiner_reconstructs_the_running_nodes_pinned_history() {
    let da = MemoryDa::default();
    let cfg = settings(0, None);
    let running = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&running, &da).await.unwrap();
    assert_eq!(running.committer.cursor().await, None);

    da.mine(vec![bundle(&[sigil(1)])]);
    caught_up(&running, &da).await;
    let first_root = root(&running);
    let second = sigil_anchored(2, first_root);
    da.mine(vec![bundle(&[second])]);
    caught_up(&running, &da).await;
    let expected = root(&running);

    let late = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&late, &da).await.unwrap();
    assert_eq!(root(&late), StateRoot::genesis());
    caught_up(&late, &da).await;
    assert_eq!(root(&late), expected);
    let cursor = late.committer.cursor().await.unwrap();
    assert_eq!(cursor.height, 1);
    assert_eq!(Some(cursor.block_hash), da.block_hash(1).await.unwrap());

    let state = ledger(&late);
    let state = state.lock().unwrap();
    let signed = validator_key(5).attest(&state, &expected).unwrap();
    assert_eq!(
        signed.checked_root(&validator_key(5).public(), &state.network()),
        Some(expected)
    );
    drop(state);
    assert_eq!(
        late.index
            .publication(&sigil(1).nullifier().0)
            .unwrap()
            .height,
        0
    );
    assert_eq!(
        late.index
            .publication(&second.nullifier().0)
            .unwrap()
            .height,
        1
    );
    assert_eq!(late.index.publications_at(&expected).unwrap().height, 1);
}

#[tokio::test]
async fn a_configured_network_height_skips_earlier_publications() {
    let da = MemoryDa::default();
    da.mine(vec![bundle(&[sigil(10)])]);
    da.mine(vec![]);
    let included = bundle(&[sigil(11)]);
    da.mine(vec![included.clone()]);
    let cfg = settings(2, None);
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    assert_eq!(root(&services), StateRoot::genesis());
    let start = services.committer.cursor().await.unwrap();
    assert_eq!(start.height, 1);
    assert_eq!(Some(start.block_hash), da.block_hash(1).await.unwrap());
    caught_up(&services, &da).await;

    let mut expected = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        publisher: Some(cfg.publisher_key),
        scan_start_height: Some(2),
        ..LedgerConfig::new(8)
    });
    assert_eq!(expected.ingest_block(2, [included]).accepted, 1);
    assert_eq!(root(&services), expected.root());
    assert_eq!(services.index.publication(&sigil(10).nullifier().0), None);
    assert_eq!(
        services
            .index
            .publication(&sigil(11).nullifier().0)
            .unwrap()
            .height,
        2
    );
    let Some(WindowHandle::Pruned(vrpc)) = &services.vrpc else {
        unreachable!("bootstrap fixture uses a pruned vRPC");
    };
    let url = crate::testing::spawn_router(vrpc_server::router(
        vrpc.clone(),
        services.index.clone(),
        Attestations::None,
    ))
    .await;
    let status: serde_json::Value = reqwest::get(format!("{url}/status"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["scan_start_height"].as_u64(), Some(2));
}

#[tokio::test]
async fn restart_replays_publications_mined_during_downtime() {
    let dir = std::env::temp_dir().join(format!("glass-bootstrap-restart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let da = MemoryDa::default();
    let first = bundle(&[sigil(20)]);
    da.mine(vec![first.clone()]);
    let cfg = settings(0, Some(dir.clone()));
    let initial = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&initial, &da).await.unwrap();
    caught_up(&initial, &da).await;
    let before = root(&initial);
    ledger(&initial).lock().unwrap().checkpoint().unwrap();
    drop(initial);

    da.mine(vec![]);
    let during_downtime = sigil_anchored(21, before);
    let later = bundle(&[during_downtime]);
    da.mine(vec![later.clone()]);
    let resumed = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    assert_eq!(resumed.committer.cursor().await.unwrap().height, 0);
    start_scan(&resumed, &da).await.unwrap();
    assert_eq!(resumed.committer.cursor().await.unwrap().height, 0);
    caught_up(&resumed, &da).await;

    let mut expected = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        publisher: Some(cfg.publisher_key),
        ..LedgerConfig::new(8)
    });
    expected.ingest_block(0, [first]);
    expected.ingest_block(2, [later]);
    assert_eq!(root(&resumed), expected.root());
    assert_ne!(root(&resumed), before);
    assert_eq!(resumed.committer.cursor().await.unwrap().height, 2);
    assert_eq!(
        resumed
            .index
            .publication(&during_downtime.nullifier().0)
            .unwrap()
            .height,
        2
    );
    drop(resumed);
    std::fs::remove_dir_all(dir).unwrap();
}

#[derive(Clone)]
struct PausedDa {
    inner: MemoryDa,
    paused: Arc<AtomicBool>,
    entered: Arc<tokio::sync::Notify>,
    max_scan_height: Option<u32>,
    empty_tip: Arc<AtomicBool>,
}

struct PausedScanner {
    inner: MemoryScanner,
    paused: Arc<AtomicBool>,
    entered: Arc<tokio::sync::Notify>,
    next_height: u32,
    max_scan_height: Option<u32>,
}

impl NullifierScanner for PausedScanner {
    type Error = Infallible;
    type Block = MemoryBlock;

    async fn next_block(&mut self) -> Result<Self::Block, Self::Error> {
        loop {
            if let Some(block) = self.try_next_block().await? {
                return Ok(block);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn try_next_block(&mut self) -> Result<Option<Self::Block>, Self::Error> {
        assert!(
            self.max_scan_height
                .is_none_or(|max| self.next_height <= max),
            "startup requested a block beyond its captured tip"
        );
        self.entered.notify_one();
        if self.paused.load(Ordering::SeqCst) {
            Ok(None)
        } else {
            let block = self.inner.try_next_block().await?;
            if block.is_some() {
                self.next_height += 1;
            }
            Ok(block)
        }
    }
}

impl NullifierDa for PausedDa {
    type Handle = MemoryHandle;
    type Error = Infallible;
    type Scanner = PausedScanner;
    const MAY_LAG: bool = true;

    async fn publish(&self, data: &[u8], generation: u64) -> Result<Self::Handle, Self::Error> {
        self.inner.publish(data, generation).await
    }

    async fn known(&self, handle: &Self::Handle, data: &[u8]) -> Result<bool, Self::Error> {
        self.inner.known(handle, data).await
    }

    async fn tip_height(&self) -> Result<Option<u32>, Self::Error> {
        if self.empty_tip.load(Ordering::SeqCst) {
            self.entered.notify_one();
            Ok(None)
        } else {
            self.inner.tip_height().await
        }
    }

    async fn block_hash(&self, height: u32) -> Result<Option<[u8; 32]>, Self::Error> {
        self.inner.block_hash(height).await
    }

    fn scanner(&self, from_height: u32) -> Self::Scanner {
        PausedScanner {
            inner: self.inner.scanner(from_height),
            paused: self.paused.clone(),
            entered: self.entered.clone(),
            next_height: from_height,
            max_scan_height: self.max_scan_height,
        }
    }
}

#[tokio::test]
async fn foreground_catch_up_waits_until_historical_state_and_index_are_ready() {
    let inner = MemoryDa::default();
    inner.mine(vec![bundle(&[sigil(30)])]);
    let da = PausedDa {
        inner,
        paused: Arc::new(AtomicBool::new(true)),
        entered: Arc::new(tokio::sync::Notify::new()),
        empty_tip: Arc::new(AtomicBool::new(false)),
        max_scan_height: None,
    };
    let services = build_services(&settings(0, None), da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    let waiting = services.clone();
    let source = da.clone();
    let task = tokio::spawn(async move { catch_up(&waiting, &source).await });
    tokio::time::timeout(Duration::from_secs(5), da.entered.notified())
        .await
        .expect("catch-up should attempt the captured historical block");
    assert!(
        !task.is_finished(),
        "an unavailable historical block is not caught up"
    );
    assert_eq!(root(&services), StateRoot::genesis());
    assert_eq!(services.index.publication(&sigil(30).nullifier().0), None);
    // Extensions after the snapshot belong to the next pass. Catch-up has
    // a finite target rather than chasing a chain that keeps growing.
    da.inner.mine(vec![bundle(&[sigil(32)])]);
    da.paused.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("catch-up should finish after the block is available")
        .unwrap()
        .unwrap();
    let root = root(&services);
    assert_ne!(root, StateRoot::genesis());
    assert_eq!(services.committer.cursor().await.unwrap().height, 0);
    assert_eq!(
        services
            .index
            .publication(&sigil(30).nullifier().0)
            .unwrap()
            .height,
        0
    );
    assert_eq!(services.index.publications_at(&root).unwrap().height, 0);
    assert_eq!(services.index.publication(&sigil(32).nullifier().0), None);
    caught_up(&services, &da).await;
    assert_eq!(services.committer.cursor().await.unwrap().height, 1);
    assert!(
        services
            .index
            .publication(&sigil(32).nullifier().0)
            .is_some()
    );
}

#[tokio::test]
async fn foreground_catch_up_refuses_a_changed_tip_snapshot() {
    let inner = MemoryDa::default();
    inner.mine(vec![]);
    inner.mine(vec![bundle(&[sigil(40)])]);
    let da = PausedDa {
        inner,
        paused: Arc::new(AtomicBool::new(true)),
        entered: Arc::new(tokio::sync::Notify::new()),
        empty_tip: Arc::new(AtomicBool::new(false)),
        max_scan_height: None,
    };
    let services = build_services(&settings(0, None), da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    let waiting = services.clone();
    let source = da.clone();
    let task = tokio::spawn(async move { catch_up(&waiting, &source).await });
    tokio::time::timeout(Duration::from_secs(5), da.entered.notified())
        .await
        .expect("catch-up captured the historical tip before scanning");
    da.inner.reorg(0);
    da.inner.mine(vec![bundle(&[sigil(41)])]);
    da.paused.store(false, Ordering::SeqCst);
    let error = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("a replaced snapshot must stop startup")
        .unwrap()
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("changed during initial catch-up"),
        "{error}"
    );
    assert!(
        finish_startup::<()>(Err(error)).is_err(),
        "a replaced snapshot is restartable"
    );
    assert_eq!(services.index.publication(&sigil(40).nullifier().0), None);
}

#[tokio::test]
async fn foreground_catch_up_does_not_fetch_beyond_its_captured_tip() {
    let inner = MemoryDa::default();
    inner.mine(vec![bundle(&[sigil(50)])]);
    let da = PausedDa {
        inner,
        paused: Arc::new(AtomicBool::new(false)),
        entered: Arc::new(tokio::sync::Notify::new()),
        empty_tip: Arc::new(AtomicBool::new(false)),
        max_scan_height: Some(0),
    };
    let services = build_services(&settings(0, None), da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    let ready = root(&services);
    assert_ne!(ready, StateRoot::genesis());
    assert_eq!(services.committer.cursor().await.unwrap().height, 0);
    assert_eq!(
        services
            .index
            .publication(&sigil(50).nullifier().0)
            .unwrap()
            .height,
        0
    );
    assert_eq!(services.index.publications_at(&ready).unwrap().height, 0);
    // Resuming an already caught-up node must also finish without asking
    // the backend for the unavailable next block.
    caught_up(&services, &da).await;
    assert_eq!(root(&services), ready);
}

#[tokio::test]
async fn network_height_cannot_skip_past_the_next_da_block() {
    let empty = MemoryDa::default();
    let services =
        build_services(&settings(0, None), empty.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &empty).await.unwrap();
    caught_up(&services, &empty).await;
    assert_eq!(services.committer.cursor().await, None);
    let too_far =
        build_services(&settings(1, None), empty.clone(), &LedgerStart::Unguarded).unwrap();
    assert!(start_scan(&too_far, &empty).await.is_err());

    let da = MemoryDa::default();
    da.mine(vec![]);
    da.mine(vec![]);
    let too_far = build_services(&settings(3, None), da.clone(), &LedgerStart::Unguarded).unwrap();
    assert!(start_scan(&too_far, &da).await.is_err());
    let at_next = build_services(&settings(2, None), da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&at_next, &da).await.unwrap();
    caught_up(&at_next, &da).await;
    assert_eq!(at_next.committer.cursor().await.unwrap().height, 1);
    assert_eq!(root(&at_next), StateRoot::genesis());
    da.mine(vec![bundle(&[sigil(31)])]);
    caught_up(&at_next, &da).await;
    assert_ne!(root(&at_next), StateRoot::genesis());
}

#[test]
fn startup_stale_scan_exits_65() {
    const CHILD: &str = "GLASS_TEST_STARTUP_STALE_SCAN";
    if let Ok(case) = std::env::var(CHILD) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = runtime.block_on(async {
            let da = MemoryDa::default();
            for _ in 0..SCAN_TRAIL_LEN + 2 {
                da.mine(vec![]);
            }
            let services =
                build_services(&settings(0, None), da.clone(), &LedgerStart::Unguarded).unwrap();
            start_scan(&services, &da).await.unwrap();
            caught_up(&services, &da).await;
            // A fresh memory backend cannot recover the saved chain. Exercise
            // both an empty replacement and a replacement with no fork point.
            let replacement = MemoryDa::default();
            if case == "deep" {
                replacement.mine(vec![]);
            }
            catch_up(&services, &replacement).await
        });
        finish_startup(result.context("initial replay")).unwrap();
        panic!("stale startup must exit");
    }
    for case in ["empty", "deep"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::bootstrap_tests::startup_stale_scan_exits_65",
                "--nocapture",
            ])
            .env(CHILD, case)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(EXIT_STALE_DATA), "{output:?}");
    }
    // A changed snapshot or backend request failure must remain restartable.
    assert!(finish_startup::<()>(Err(anyhow::anyhow!("temporary backend failure"))).is_err());
}

#[tokio::test]
async fn startup_waits_for_an_empty_lagging_backend() {
    let inner = MemoryDa::default();
    inner.mine(vec![bundle(&[sigil(80)])]);
    let mut da = PausedDa {
        inner,
        paused: Arc::new(AtomicBool::new(false)),
        entered: Arc::new(tokio::sync::Notify::new()),
        max_scan_height: None,
        empty_tip: Arc::new(AtomicBool::new(false)),
    };
    let services = build_services(&settings(0, None), da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    da.entered = Arc::new(tokio::sync::Notify::new());
    da.empty_tip.store(true, Ordering::SeqCst);
    let source = da.clone();
    let resumed = services.clone();
    let task = tokio::spawn(async move { catch_up(&resumed, &source).await });
    tokio::time::timeout(Duration::from_secs(5), da.entered.notified())
        .await
        .unwrap();
    assert!(!task.is_finished());
    da.empty_tip.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(services.committer.cursor().await.unwrap().height, 0);
}

#[tokio::test]
async fn the_deployed_l2_origin_rebuilds_batches_after_a_data_reset() {
    use glass_core::ledger::batch::Batch;
    let deployed: Config =
        toml::from_str(include_str!("../../../deploy/glass_coins_l2.toml")).unwrap();
    let dir = std::env::temp_dir().join(format!("glass-l2-origin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let key = validator_key(5);
    let mut cfg = settings(0, Some(dir.clone()));
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(key.public());
    cfg.publisher_key = PublicKey(key.public());
    cfg.scan_start_height = deployed.scan_start_height;
    let mut sequencer = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        publisher: Some(test_publisher().public()),
        validator: Some(key.public()),
        ..LedgerConfig::new(8)
    });
    let first = sequencer.sequence_block(&[sigil(600)], &key).unwrap();
    let da = MemoryDa::default();
    da.mine(vec![Batch::encode_blocks(&[first])]);
    let initial = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&initial, &da).await.unwrap();
    caught_up(&initial, &da).await;
    assert_eq!(root(&initial), sequencer.root());
    drop(initial);
    // The deploy moves incompatible ledger data aside. A replacement
    // directory must recover every predecessor, not seed at the live tip.
    std::fs::remove_dir_all(&dir).unwrap();
    let second = sequencer
        .sequence_block(&[sigil_anchored(601, sequencer.root())], &key)
        .unwrap();
    da.mine(vec![Batch::encode_blocks(&[second])]);
    let rebuilt = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&rebuilt, &da).await.unwrap();
    caught_up(&rebuilt, &da).await;
    assert_eq!(root(&rebuilt), sequencer.root());
    drop(rebuilt);
    let reopened = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&reopened, &da).await.unwrap();
    caught_up(&reopened, &da).await;
    assert_eq!(root(&reopened), sequencer.root());
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The L2 deploy's reset keeps `queue.bin` and `bundles.jsonl` and rebuilds
/// the ledger around them. The publisher replays its signed blocks into the
/// fresh ledger and checkpoints it before the scan starts, so the scan finds
/// a checkpoint without a cursor and resumes, not seeds. Without
/// `scan_start_height` that resume is from DA height 0: every earlier batch
/// is found again, at the cost of the whole chain. The node says so.
#[tokio::test]
async fn a_rebuilt_validator_publisher_without_an_origin_rescans_from_genesis() {
    let dir = std::env::temp_dir().join(format!("glass-l2-no-origin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let key = validator_key(5);
    let mut cfg = settings(0, Some(dir.clone()));
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(key.public());
    cfg.publisher_key = PublicKey(key.public());
    cfg.scan_start_height = None;
    cfg.publisher = Some(PublisherSettings {
        addr: String::new(),
        bundle: 8,
        max_queue: 100,
        interval: 1,
        data_dir: None,
        key: None,
        sequencing: Some((key, Duration::from_millis(1))),
    });
    let publisher = |services: &Services<MemoryDa>| match services.publisher.clone() {
        Some(PubHandle::Pruned(publisher)) => publisher,
        _ => panic!("a pruned validator-publisher"),
    };
    let da = MemoryDa::default();
    for _ in 0..40 {
        da.mine(vec![]);
    }

    // A fresh node seeds its scan at the tip and warns of nothing.
    let node = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    assert_eq!(unrequested_genesis_scan(&node, &da).await.unwrap(), None);
    start_scan(&node, &da).await.unwrap();
    assert_eq!(node.committer.cursor().await.unwrap().height, 39);
    assert_eq!(unrequested_genesis_scan(&node, &da).await.unwrap(), None);
    let block = {
        let publisher = publisher(&node);
        publisher.lock().await.submit(sigil(650)).unwrap();
        let block = publisher.lock().await.sequence().unwrap();
        flush_round(&publisher, &da).await.unwrap();
        block
    };
    caught_up(&node, &da).await;
    assert_eq!(node.index.publications_at(&block.root).unwrap().height, 40);
    drop(node);

    // deploy/rebuild-l2-ledger.sh: everything but the queue and the log.
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("queue.bin" | "bundles.jsonl")
        ) {
            continue;
        }
        if path.is_dir() {
            std::fs::remove_dir_all(path).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
    }
    da.mine(vec![]);

    let rebuilt = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    assert_eq!(root(&rebuilt), block.root, "replayed from the log");
    assert_eq!(
        unrequested_genesis_scan(&rebuilt, &da).await.unwrap(),
        Some(41),
        "the scan is about to cover heights 0 through the tip"
    );
    start_scan(&rebuilt, &da).await.unwrap();
    assert_eq!(
        rebuilt.committer.cursor().await,
        None,
        "resumed, not seeded"
    );
    assert!(rebuilt.index.publications_at(&block.root).is_none());
    caught_up(&rebuilt, &da).await;
    assert_eq!(
        rebuilt.index.publications_at(&block.root).unwrap().height,
        40,
        "found again below the tip: the scan began at genesis"
    );
    assert_eq!(unrequested_genesis_scan(&rebuilt, &da).await.unwrap(), None);
    drop(rebuilt);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_fresh_validator_follower_requires_a_replay_origin() {
    let da = MemoryDa::default();
    let mut cfg = settings(0, None);
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(validator_key(5).public());
    cfg.publisher_key = PublicKey(validator_key(5).public());
    cfg.scan_start_height = None;
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    let error = start_scan(&services, &da).await.unwrap_err();
    assert!(error.to_string().contains("scan_start_height"));
    assert!(services.committer.cursor().await.is_none());
    cfg.scan_start_height = Some(0);
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
}

#[tokio::test]
async fn a_replay_keeps_shallow_reorg_recovery_after_the_source_ages_out() {
    use glass_core::ledger::batch::Batch;
    let da = MemoryDa::default();
    let dir = std::env::temp_dir().join(format!("glass-replay-reorg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cfg = settings(0, Some(dir.clone()));
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(validator_key(5).public());
    cfg.publisher_key = PublicKey(validator_key(5).public());
    let mut source = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        validator: cfg.validator_pubkey,
        ..LedgerConfig::new(8)
    });
    let first = source
        .sequence_block(&[sigil(700)], &validator_key(5))
        .unwrap();
    let second = source
        .sequence_block(&[sigil(701)], &validator_key(5))
        .unwrap();
    for _ in 0..10 {
        da.mine(vec![]);
    }
    da.mine(vec![Batch::encode_blocks(&[second])]);
    for _ in 11..100 {
        da.mine(vec![]);
    }
    da.mine(vec![Batch::encode_blocks(&[first])]);
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    // Drive commits directly so the test can interrupt precisely when
    // replay rewinds to the old, long-expired DA source.
    let mut scanner = da.scanner(0);
    for _ in 0..=100 {
        let block = scanner.next_block().await.unwrap();
        services
            .committer
            .commit(block.height, block.hash(), &block.publications())
            .await
            .unwrap();
    }
    assert_eq!(
        services
            .committer
            .with_trail(|ledger| ledger.replay_from())
            .await
            .unwrap(),
        Some(10)
    );
    restore_replay_trail(&services, &da).await.unwrap();
    da.reorg(8);
    da.mine(vec![]);
    da.mine(vec![]);
    assert_eq!(fork_point(&services, &da).await.unwrap(), Some(8));
    drop(services);
    let reopened = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    assert_eq!(fork_point(&reopened, &da).await.unwrap(), Some(8));
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}

#[derive(Clone)]
struct FailOnceDa {
    inner: MemoryDa,
    fail: Arc<AtomicBool>,
    failures: Arc<AtomicUsize>,
    // Cap the backend's visible chain without changing its eventual contents:
    // None is an empty replica, Some(u32::MAX) exposes the complete chain.
    visible_tip: Arc<std::sync::Mutex<Option<u32>>>,
}
struct FallibleScanner(MemoryScanner);
impl NullifierScanner for FallibleScanner {
    type Error = &'static str;
    type Block = MemoryBlock;
    async fn next_block(&mut self) -> Result<MemoryBlock, Self::Error> {
        Ok(self.0.next_block().await.unwrap())
    }
    async fn try_next_block(&mut self) -> Result<Option<MemoryBlock>, Self::Error> {
        Ok(self.0.try_next_block().await.unwrap())
    }
}
impl NullifierDa for FailOnceDa {
    type Error = &'static str;
    type Handle = MemoryHandle;
    type Scanner = FallibleScanner;
    // Pin this fixture to the production network backend's shorter-tip policy.
    const MAY_LAG: bool = <crate::da::annex::AnnexDa as NullifierDa>::MAY_LAG;
    async fn publish(&self, bytes: &[u8], generation: u64) -> Result<MemoryHandle, Self::Error> {
        Ok(self.inner.publish(bytes, generation).await.unwrap())
    }
    async fn known(&self, handle: &MemoryHandle, data: &[u8]) -> Result<bool, Self::Error> {
        Ok(self.inner.known(handle, data).await.unwrap())
    }
    async fn tip_height(&self) -> Result<Option<u32>, Self::Error> {
        let visible = *self.visible_tip.lock().unwrap();
        Ok(self
            .inner
            .tip_height()
            .await
            .unwrap()
            .zip(visible)
            .map(|(tip, limit)| tip.min(limit)))
    }
    async fn block_hash(&self, height: u32) -> Result<Option<[u8; 32]>, Self::Error> {
        if self.fail.swap(false, Ordering::SeqCst) {
            self.failures.fetch_add(1, Ordering::SeqCst);
            return Err("simulated Esplora timeout");
        }
        if self
            .visible_tip
            .lock()
            .unwrap()
            .is_none_or(|limit| height > limit)
        {
            return Ok(None);
        }
        Ok(self.inner.block_hash(height).await.unwrap())
    }
    fn scanner(&self, from: u32) -> Self::Scanner {
        FallibleScanner(self.inner.scanner(from))
    }
}

#[tokio::test]
async fn replay_predecessor_timeout_retries_without_invalidating_saved_state() {
    let da = FailOnceDa {
        inner: MemoryDa::default(),
        fail: Arc::new(AtomicBool::new(false)),
        failures: Arc::new(AtomicUsize::new(0)),
        visible_tip: Arc::new(std::sync::Mutex::new(Some(u32::MAX))),
    };
    for _ in 0..30 {
        da.inner.mine(vec![]);
    }
    let mut cfg = settings(0, None);
    cfg.scan_start_height = None;
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    let cursor = services.committer.cursor().await;
    da.fail.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(2), restore_replay_trail(&services, &da))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(da.failures.load(Ordering::SeqCst), 1);
    assert_eq!(services.committer.cursor().await, cursor);
    assert_eq!(fork_point(&services, &da).await.unwrap(), Some(29));
    assert_eq!(
        scan_exit_status(&anyhow::anyhow!("transport or I/O failure")),
        1
    );
    assert_eq!(
        scan_exit_status(&anyhow::Error::new(StaleScan("deep reorg".into()))),
        65
    );
}

/// A node started over a publisher log of another consensus version, here
/// one from before logs named a version, exits with status 66 and leaves
/// the log as found.
#[test]
fn startup_over_a_publisher_log_of_another_version_exits_66() {
    const CHILD: &str = "GLASS_TEST_STARTUP_OTHER_VERSION_LOG";
    let line = b"{\"event\":\"reconciled\",\"through\":null}\n";
    if let Ok(dir) = std::env::var(CHILD) {
        let mut settings = settings(0, Some(PathBuf::from(dir)));
        settings.publisher = Some(PublisherSettings {
            addr: String::new(),
            bundle: 8,
            max_queue: 8,
            interval: 1,
            data_dir: None,
            key: Some(test_publisher()),
            sequencing: None,
        });
        let _ = build_services(&settings, MemoryDa::default(), &LedgerStart::Unguarded);
        panic!("a log of another version must exit");
    }
    let dir = std::env::temp_dir().join(format!("glass-exit-66-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("bundles.jsonl"), line).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cli::bootstrap_tests::startup_over_a_publisher_log_of_another_version_exits_66",
            "--nocapture",
        ])
        .env(CHILD, &dir)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(EXIT_LOG_OF_ANOTHER_VERSION),
        "{output:?}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("names no consensus version"),
        "{output:?}"
    );
    assert_eq!(std::fs::read(dir.join("bundles.jsonl")).unwrap(), line);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Only a publisher log of another consensus version exits with status 66;
/// a damaged one is an ordinary failure.
#[test]
fn a_publisher_log_of_another_version_has_its_own_exit_status() {
    use crate::publisher::LogOfAnotherVersion;
    let invalid = |inner: Box<dyn std::error::Error + Send + Sync>| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, inner)
    };
    for logged in [Some(11), None] {
        let refusal = LogOfAnotherVersion {
            logged,
            running: 12,
        };
        assert_eq!(
            publisher_open_exit_status(&invalid(Box::new(refusal))),
            Some(66)
        );
    }
    assert_eq!(
        publisher_open_exit_status(&invalid("undecodable publisher queue".into())),
        None
    );
}

#[tokio::test]
async fn too_late_follower_origin_reports_the_missing_first_block() {
    use glass_core::ledger::batch::Batch;
    let da = MemoryDa::default();
    let mut cfg = settings(1, None);
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(validator_key(5).public());
    cfg.publisher_key = PublicKey(validator_key(5).public());
    let mut source = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        validator: cfg.validator_pubkey,
        ..LedgerConfig::new(8)
    });
    for i in 1..=2 {
        let block = source
            .sequence_block(&[sigil(i)], &validator_key(5))
            .unwrap();
        da.mine(vec![Batch::encode_blocks(&[block])]);
    }
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    assert!(ledger(&services).lock().unwrap().missing_bootstrap_block());
    assert_eq!(root(&services), StateRoot::genesis());
    cfg.scan_start_height = Some(0);
    let complete = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&complete, &da).await.unwrap();
    caught_up(&complete, &da).await;
    assert_eq!(root(&complete), source.root());
}

#[tokio::test]
async fn copied_future_block_before_genesis_does_not_stop_a_follower() {
    use glass_core::ledger::batch::Batch;
    let da = MemoryDa::default();
    let mut cfg = settings(0, None);
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(validator_key(5).public());
    cfg.publisher_key = PublicKey(validator_key(5).public());
    let mut source = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        validator: cfg.validator_pubkey,
        ..LedgerConfig::new(8)
    });
    let first = source
        .sequence_block(&[sigil(901)], &validator_key(5))
        .unwrap();
    let copied = glass_core::ledger::batch::L2Block {
        ordinal: 99,
        ..first.clone()
    };
    da.mine(vec![Batch::encode_blocks(&[copied])]);
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    assert_eq!(root(&services), StateRoot::genesis());
    da.mine(vec![Batch::encode_blocks(&[first])]);
    caught_up(&services, &da).await;
    assert_eq!(root(&services), source.root());
}

/// Replay preserves the *old live* chain identity independently of the older
/// replay cursor. Otherwise the replacement chain is parent-contiguous from
/// the rewind point and leaves orphaned locations looking confirmed forever.
#[tokio::test]
async fn deferred_replay_reconciles_a_reorg_above_its_rewound_cursor() {
    use glass_core::ledger::batch::Batch;
    for (case, restart, advance_replay, replacement_tip) in [
        (0, false, false, 101),
        (1, true, false, 101),
        (2, false, true, 95),
        (3, true, true, 101),
        (4, false, true, 90),
        (5, true, false, 95),
        (6, true, true, 90),
    ] {
        let dir = std::env::temp_dir().join(format!(
            "glass-replay-live-chain-{case}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let memory = MemoryDa::default();
        let da = FailOnceDa {
            inner: memory.clone(),
            fail: Arc::new(AtomicBool::new(false)),
            failures: Arc::new(AtomicUsize::new(0)),
            visible_tip: Arc::new(std::sync::Mutex::new(Some(u32::MAX))),
        };
        let mut cfg = settings(0, Some(dir.clone()));
        cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
        cfg.validator_pubkey = Some(validator_key(5).public());
        cfg.publisher_key = PublicKey(validator_key(5).public());
        let mut source = Ledger::<Pruned>::new(LedgerConfig {
            consensus: cfg.consensus,
            validator: cfg.validator_pubkey,
            ..LedgerConfig::new(8)
        });
        let first = source
            .sequence_block(&[sigil(1901)], &validator_key(5))
            .unwrap();
        let second = source
            .sequence_block(&[sigil(1902)], &validator_key(5))
            .unwrap();
        for _ in 0..10 {
            memory.mine(vec![]);
        }
        memory.mine(vec![Batch::encode_blocks(std::slice::from_ref(&second))]);
        for _ in 11..100 {
            memory.mine(vec![]);
        }
        memory.mine(vec![Batch::encode_blocks(std::slice::from_ref(&first))]);
        let old_hash = memory.block_hash(100).await.unwrap().unwrap();
        let mut services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
        start_scan(&services, &da).await.unwrap();
        let mut scanner = da.scanner(0);
        for _ in 0..=100 {
            let block = scanner.next_block().await.unwrap();
            commit_scanned(
                &services,
                &PendingScan {
                    height: block.height,
                    block_hash: block.hash,
                    publications: block.publications(),
                },
            )
            .await
            .unwrap();
        }
        assert_eq!(
            services
                .index
                .publications_at(&first.root)
                .unwrap()
                .block_hash,
            hex::encode(old_hash)
        );
        assert_eq!(
            services
                .committer
                .with_trail(|ledger| ledger.replay_from())
                .await
                .unwrap(),
            Some(10)
        );
        if advance_replay {
            restore_replay_trail(&services, &da).await.unwrap();
            let mut scanner = da.scanner(10);
            for _ in 10..=95 {
                let block = scanner.next_block().await.unwrap();
                commit_scanned(
                    &services,
                    &PendingScan {
                        height: block.height,
                        block_hash: block.hash,
                        publications: block.publications(),
                    },
                )
                .await
                .unwrap();
                assert_eq!(
                    services
                        .committer
                        .with_trail(|ledger| ledger.replay_from())
                        .await
                        .unwrap(),
                    None
                );
            }
            services
                .committer
                .with_trail(|ledger| ledger.checkpoint())
                .await
                .unwrap();
        }
        if restart {
            drop(services);
            services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
            start_scan(&services, &da).await.unwrap();
        }
        assert_eq!(
            services
                .committer
                .with_trail(|ledger| ledger.replay_chain_trail().last().copied())
                .await,
            Some(Cursor {
                height: 100,
                block_hash: old_hash
            })
        );
        if case == 5 {
            // A genuinely lagging network replica has no overlap with any
            // saved replay-chain anchor. Neither an empty replica nor a tip
            // below the oldest anchor authorizes discarding indexed landings.
            let cursor = services.committer.cursor().await;
            let trail = services
                .committer
                .with_trail(|ledger| ledger.replay_chain_trail())
                .await;
            let old_location = services.index.publications_at(&first.root);
            for visible in [None, Some(5)] {
                *da.visible_tip.lock().unwrap() = visible;
                assert!(
                    tokio::time::timeout(
                        Duration::from_millis(150),
                        reconcile_replay_chain(&services, &da),
                    )
                    .await
                    .is_err(),
                    "a backend behind every saved anchor must wait, not infer a reorg"
                );
                assert_eq!(services.committer.cursor().await, cursor);
                assert_eq!(
                    services
                        .committer
                        .with_trail(|ledger| ledger.replay_chain_trail())
                        .await,
                    trail
                );
                assert_eq!(services.index.publications_at(&first.root), old_location);
            }
            *da.visible_tip.lock().unwrap() = Some(u32::MAX);
            assert_eq!(reconcile_replay_chain(&services, &da).await.unwrap(), None);
            assert_eq!(services.index.publications_at(&first.root), old_location);
        }
        memory.reorg(90);
        for _ in 91..=replacement_tip {
            memory.mine(vec![]);
        }
        if case == 1 {
            // A transport error checking the old live tip retries before any
            // new candidate or scan boundary can be considered.
            da.fail.store(true, Ordering::SeqCst);
            assert_eq!(
                reconcile_replay_chain(&services, &da).await.unwrap(),
                Some(10)
            );
            assert_eq!(da.failures.load(Ordering::SeqCst), 1);
        }
        caught_up(&services, &da).await;
        assert_eq!(root(&services), source.root());
        assert_eq!(
            services.committer.cursor().await.unwrap().height,
            replacement_tip
        );
        assert!(
            services.index.publications_at(&first.root).is_none(),
            "orphaned complete location survived case {case}"
        );
        assert!(
            services
                .index
                .publication(&first.sigils[0].nullifier().0)
                .is_none(),
            "orphaned individual location survived case {case}"
        );
        assert_eq!(
            services.index.publications_at(&second.root).unwrap().height,
            10
        );
        assert!(
            services
                .committer
                .with_trail(|ledger| ledger.replay_chain_trail())
                .await
                .is_empty()
        );
        drop(services);
        let reopened = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
        start_scan(&reopened, &da).await.unwrap();
        assert!(reopened.index.publications_at(&first.root).is_none());
        assert!(
            reopened
                .index
                .publication(&first.sigils[0].nullifier().0)
                .is_none()
        );
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn a_reorg_ending_at_the_fork_services_ready_replay_without_a_new_da_block() {
    use glass_core::ledger::batch::Batch;
    let da = MemoryDa::default();
    let mut cfg = settings(0, None);
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(validator_key(5).public());
    cfg.publisher_key = PublicKey(validator_key(5).public());
    let mut source = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        validator: cfg.validator_pubkey,
        ..LedgerConfig::new(8)
    });
    source
        .sequence_block(&[sigil(1991)], &validator_key(5))
        .unwrap();
    let future = source
        .sequence_block(&[sigil(1992)], &validator_key(5))
        .unwrap();
    for _ in 0..10 {
        da.mine(vec![]);
    }
    da.mine(vec![Batch::encode_blocks(&[future])]);
    for _ in 11..=100 {
        da.mine(vec![]);
    }
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    assert!(
        !services
            .committer
            .with_trail(|ledger| ledger.has_replay())
            .await
    );
    da.reorg(90);
    caught_up(&services, &da).await;
    assert_eq!(services.committer.cursor().await.unwrap().height, 90);
    assert!(
        !services
            .committer
            .with_trail(|ledger| ledger.has_replay())
            .await,
        "finish the ready replay pass before waiting for a nonexistent block 91"
    );
    assert_eq!(root(&services), StateRoot::genesis());
}

/// Forward and replay callers use the same classification for their supplied
/// anchors; only their subsequent cursor transitions differ.
#[tokio::test]
async fn chain_classification_preserves_fork_lag_stale_and_retry_boundaries() {
    let da = FailOnceDa {
        inner: MemoryDa::default(),
        fail: Arc::new(AtomicBool::new(false)),
        failures: Arc::new(AtomicUsize::new(0)),
        visible_tip: Arc::new(std::sync::Mutex::new(Some(u32::MAX))),
    };
    for _ in 0..=8 {
        da.inner.mine(vec![]);
    }
    let mut anchors = Vec::new();
    for height in [2, 5, 8] {
        anchors.push(Cursor {
            height,
            block_hash: da.block_hash(height).await.unwrap().unwrap(),
        });
    }
    assert_eq!(
        classify_chain(&da, &[]).await.unwrap(),
        ChainView::SameChain
    );
    assert_eq!(
        classify_chain(&da, &anchors).await.unwrap(),
        ChainView::SameChain
    );
    da.inner.reorg(5);
    da.inner.mine(vec![]);
    let fork = ChainView::Fork {
        point: anchors[1],
        tip: Some(6),
    };
    assert_eq!(classify_chain(&da, &anchors).await.unwrap(), fork);
    da.fail.store(true, Ordering::SeqCst);
    assert_eq!(
        classify_chain(&da, &anchors).await.unwrap_err(),
        "simulated Esplora timeout"
    );
    assert_eq!(classify_chain(&da, &anchors).await.unwrap(), fork);
    for tip in [None, Some(1)] {
        *da.visible_tip.lock().unwrap() = tip;
        assert_eq!(
            classify_chain(&da, &anchors).await.unwrap(),
            ChainView::Behind
        );
    }
    // The same empty source is stale for an in-process backend that cannot
    // lag; treating it as a replica would wait forever for another publisher.
    assert_eq!(
        classify_chain(&MemoryDa::default(), &anchors)
            .await
            .unwrap(),
        ChainView::Stale
    );
    *da.visible_tip.lock().unwrap() = Some(u32::MAX);
    da.inner.reorg(0);
    for _ in 1..=8 {
        da.inner.mine(vec![]);
    }
    assert_eq!(
        classify_chain(&da, &anchors).await.unwrap(),
        ChainView::Stale
    );
}

async fn replay_reorg_before_explicit_origin(restart: bool) {
    use glass_core::ledger::batch::Batch;
    let da = MemoryDa::default();
    let dir = restart
        .then(|| std::env::temp_dir().join(format!("glass-replay-origin-{}", std::process::id())));
    if let Some(dir) = &dir {
        let _ = std::fs::remove_dir_all(dir);
    }
    let mut cfg = settings(100, dir.clone());
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(validator_key(5).public());
    cfg.publisher_key = PublicKey(validator_key(5).public());
    let mut source = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        validator: cfg.validator_pubkey,
        ..LedgerConfig::new(8)
    });
    let first = source
        .sequence_block(&[sigil(81001)], &validator_key(5))
        .unwrap();
    let second = source
        .sequence_block(&[sigil(81002)], &validator_key(5))
        .unwrap();
    for _ in 0..100 {
        da.mine(vec![]);
    }
    da.mine(vec![Batch::encode_blocks(std::slice::from_ref(&second))]);
    da.mine(vec![Batch::encode_blocks(std::slice::from_ref(&first))]);
    let mut follower = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&follower, &da).await.unwrap();
    let mut scanner = da.scanner(100);
    for _ in 100..=101 {
        let block = scanner.next_block().await.unwrap();
        commit_scanned(
            &follower,
            &PendingScan {
                height: block.height,
                block_hash: block.hash,
                publications: block.publications(),
            },
        )
        .await
        .unwrap();
    }
    assert_eq!(root(&follower), first.root);
    assert_eq!(
        follower
            .committer
            .with_trail(|l| l.replay_from())
            .await
            .unwrap(),
        Some(100)
    );
    restore_replay_trail(&follower, &da).await.unwrap();
    if restart {
        drop(follower);
        follower = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
        start_scan(&follower, &da).await.unwrap();
    }
    // Both exact signed blocks remain on the replacement chain. Block 2 was
    // only deferred before the fork; accepting it now at 92 would widen the
    // configured origin and disagree with a fresh scan starting at 100.
    da.reorg(90);
    for height in 91..=101 {
        let payloads = match height {
            92 => vec![Batch::encode_blocks(std::slice::from_ref(&second))],
            100 => vec![Batch::encode_blocks(std::slice::from_ref(&first))],
            _ => vec![],
        };
        da.mine(payloads);
    }
    let error = reconcile_replay_chain(&follower, &da).await.unwrap_err();
    assert!(error.is::<StaleScan>(), "{error:#}");
    assert_eq!(scan_exit_status(&error), EXIT_STALE_DATA);
    assert_eq!(follower.committer.cursor().await.unwrap().height, 99);
    assert!(
        follower
            .committer
            .with_trail(|l| l.replay_chain_trail())
            .await
            .iter()
            .all(|point| point.height >= 99)
    );
    let mut fresh_cfg = settings(100, None);
    fresh_cfg.consensus = cfg.consensus;
    fresh_cfg.validator_pubkey = cfg.validator_pubkey;
    fresh_cfg.publisher_key = cfg.publisher_key;
    let fresh = build_services(&fresh_cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&fresh, &da).await.unwrap();
    caught_up(&fresh, &da).await;
    assert_eq!(root(&follower), root(&fresh));
    assert_eq!(root(&fresh), first.root);
    assert!(fresh.index.publications_at(&second.root).is_none());
    drop(follower);
    if let Some(dir) = dir {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn replay_does_not_cross_explicit_origin() {
    replay_reorg_before_explicit_origin(false).await;
}

#[tokio::test]
async fn reopened_replay_does_not_cross_explicit_origin() {
    replay_reorg_before_explicit_origin(true).await;
}

#[test]
fn version_six_replay_state_is_refused_without_changing_files() {
    fn files(dir: &std::path::Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        let mut result = std::collections::BTreeMap::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                result.extend(files(&path));
            } else {
                result.insert(path.clone(), std::fs::read(path).unwrap());
            }
        }
        result
    }
    let dir = std::env::temp_dir().join(format!("glass-replay-v6-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = LedgerConfig {
        consensus: Consensus::new(8, 8).with_sequencing(Sequencing::Validator),
        scan_start_height: Some(100),
        validator: Some(validator_key(5).public()),
        ..LedgerConfig::new(8)
    };
    let mut old_config = config;
    old_config.consensus.version = 6;
    let mut old = Ledger::<Pruned>::open(old_config, dir.clone()).unwrap();
    old.start_trail(&[Cursor {
        height: 99,
        block_hash: [99; 32],
    }])
    .unwrap();
    drop(old);
    // The ledger refusal must also leave its publisher source records alone.
    std::fs::write(dir.join("bundles.jsonl"), b"audit-log-sentinel\n").unwrap();
    std::fs::write(dir.join("queue.bin"), b"pending-queue-sentinel").unwrap();
    let before = files(&dir);
    let error = Ledger::<Pruned>::open(config, dir.clone())
        .err()
        .expect("version 6 history requires a fresh ledger");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("consensus"), "{error}");
    assert_eq!(files(&dir), before);
    std::fs::remove_dir_all(dir).unwrap();
}
