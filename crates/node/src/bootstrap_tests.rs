use super::*;
use crate::da::memory::{MemoryBlock, MemoryHandle, MemoryScanner};
use shielded_csv_core::ledger::{LedgerRef, StateRoot};
use shielded_csv_core::testing::{
    bundle, genesis_roots, sigil, sigil_anchored, test_publisher, validator_key,
};
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn settings(scan_start_height: u32, data_dir: Option<PathBuf>) -> Settings {
    Settings {
        da: "memory".into(),
        consensus: Consensus::new(8, 8),
        publisher_key: Some(test_publisher().public()),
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
            key: std::sync::Arc::new(validator_key(5)),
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

fn tip<D: NullifierDa>(services: &Services<D>) -> LedgerRef {
    ledger(services).lock().unwrap().tip()
}

async fn caught_up<D: NullifierDa + Clone>(services: &Services<D>, da: &D) {
    tokio::time::timeout(Duration::from_secs(5), catch_up(services, da))
        .await
        .expect("historical catch-up should finish at the captured tip")
        .unwrap();
}

/// Wait up to five seconds for `done`, failing with `what`.
async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting: {what}");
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
        toml::from_str(include_str!("../../../deploy/shielded_csv.toml")).unwrap();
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
    let dir =
        std::env::temp_dir().join(format!("shielded-csv-unset-origin-{}", std::process::id()));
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
    let dir = std::env::temp_dir().join(format!(
        "shielded-csv-empty-unset-origin-{}",
        std::process::id()
    ));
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
    let second = sigil_anchored(2, tip(&running));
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
        signed.checked_root(&validator_key(5).service_key(), &state.network()),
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
        publisher: cfg.publisher_key,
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
    let dir = std::env::temp_dir().join(format!(
        "shielded-csv-bootstrap-restart-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let da = MemoryDa::default();
    let first = bundle(&[sigil(20)]);
    da.mine(vec![first.clone()]);
    let cfg = settings(0, Some(dir.clone()));
    let initial = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&initial, &da).await.unwrap();
    caught_up(&initial, &da).await;
    let before = root(&initial);
    let anchor = tip(&initial);
    ledger(&initial).lock().unwrap().checkpoint().unwrap();
    drop(initial);

    da.mine(vec![]);
    let during_downtime = sigil_anchored(21, anchor);
    let later = bundle(&[during_downtime]);
    da.mine(vec![later.clone()]);
    let resumed = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    assert_eq!(resumed.committer.cursor().await.unwrap().height, 0);
    start_scan(&resumed, &da).await.unwrap();
    assert_eq!(resumed.committer.cursor().await.unwrap().height, 0);
    caught_up(&resumed, &da).await;

    let mut expected = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        publisher: cfg.publisher_key,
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
    const CHILD: &str = "SHIELDED_CSV_TEST_STARTUP_STALE_SCAN";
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

/// A validator-sequenced node whose scan starts at the chain's beginning
/// (`scan_start_height = 0`) recovers every batch after its data directory
/// is replaced.
#[tokio::test]
async fn an_origin_at_genesis_rebuilds_batches_after_a_data_reset() {
    use shielded_csv_core::ledger::batch::Batch;
    let dir = std::env::temp_dir().join(format!("shielded-csv-l2-origin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let key = std::sync::Arc::new(validator_key(5));
    let mut cfg = settings(0, Some(dir.clone()));
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(key.service_key());
    cfg.publisher_key = None;
    cfg.scan_start_height = Some(0);
    let mut sequencer = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        publisher: Some(test_publisher().public()),
        validator: Some(key.service_key()),
        ..LedgerConfig::new(8)
    });
    let first = sequencer
        .sequence_block(&[sigil(600)], &key)
        .unwrap()
        .unwrap();
    let da = MemoryDa::default();
    da.mine(vec![Batch::encode_blocks(&[first], &genesis_roots)]);
    let initial = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&initial, &da).await.unwrap();
    caught_up(&initial, &da).await;
    assert_eq!(root(&initial), sequencer.root());
    drop(initial);
    // A reset moves incompatible ledger data aside. A replacement
    // directory must recover every predecessor, not seed at the live tip.
    std::fs::remove_dir_all(&dir).unwrap();
    let second = sequencer
        .sequence_block(&[sigil_anchored(601, sequencer.tip())], &key)
        .unwrap()
        .unwrap();
    da.mine(vec![Batch::encode_blocks(&[second], &genesis_roots)]);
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

/// A reset that keeps `queue.bin` and `bundles.jsonl` rebuilds the ledger
/// around them. The publisher replays its signed blocks into the
/// fresh ledger and checkpoints it before the scan starts, so the scan finds
/// a checkpoint without a cursor and resumes, not seeds. Without
/// `scan_start_height` that resume is from DA height 0: every earlier batch
/// is found again, at the cost of the whole chain. The node says so.
#[tokio::test]
async fn a_rebuilt_validator_publisher_without_an_origin_rescans_from_genesis() {
    let dir =
        std::env::temp_dir().join(format!("shielded-csv-l2-no-origin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let key = std::sync::Arc::new(validator_key(5));
    let mut cfg = settings(0, Some(dir.clone()));
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(key.service_key());
    cfg.publisher_key = None;
    cfg.scan_start_height = None;
    cfg.publisher = Some(PublisherSettings {
        addr: String::new(),
        bundle: 8,
        max_queue: 100,
        interval: 1,
        fees: crate::da::fees::FeePolicy::FIXED_MIN_RELAY,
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

    // The reset: everything but the queue and the log goes.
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
    cfg.validator_pubkey = Some(validator_key(5).service_key());
    cfg.publisher_key = None;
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
    use shielded_csv_core::ledger::batch::Batch;
    let da = MemoryDa::default();
    let dir =
        std::env::temp_dir().join(format!("shielded-csv-replay-reorg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cfg = settings(0, Some(dir.clone()));
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(validator_key(5).service_key());
    cfg.publisher_key = None;
    let mut source = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        validator: cfg.validator_pubkey,
        ..LedgerConfig::new(8)
    });
    let first = source
        .sequence_block(&[sigil(700)], &validator_key(5))
        .unwrap()
        .unwrap();
    let second = source
        .sequence_block(&[sigil(701)], &validator_key(5))
        .unwrap()
        .unwrap();
    for _ in 0..10 {
        da.mine(vec![]);
    }
    da.mine(vec![Batch::encode_blocks(&[second], &genesis_roots)]);
    for _ in 11..100 {
        da.mine(vec![]);
    }
    da.mine(vec![Batch::encode_blocks(&[first], &genesis_roots)]);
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
    const CHILD: &str = "SHIELDED_CSV_TEST_STARTUP_OTHER_VERSION_LOG";
    let line = b"{\"event\":\"reconciled\",\"through\":null}\n";
    if let Ok(dir) = std::env::var(CHILD) {
        let mut settings = settings(0, Some(PathBuf::from(dir)));
        settings.publisher = Some(PublisherSettings {
            addr: String::new(),
            bundle: 8,
            max_queue: 8,
            interval: 1,
            fees: crate::da::fees::FeePolicy::FIXED_MIN_RELAY,
            data_dir: None,
            key: Some(test_publisher()),
            sequencing: None,
        });
        let _ = build_services(&settings, MemoryDa::default(), &LedgerStart::Unguarded);
        panic!("a log of another version must exit");
    }
    let dir = std::env::temp_dir().join(format!("shielded-csv-exit-66-{}", std::process::id()));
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
    use shielded_csv_core::ledger::batch::Batch;
    let da = MemoryDa::default();
    let mut cfg = settings(1, None);
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(validator_key(5).service_key());
    cfg.publisher_key = None;
    let mut source = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        validator: cfg.validator_pubkey,
        ..LedgerConfig::new(8)
    });
    for i in 1..=2 {
        let block = source
            .sequence_block(&[sigil(i)], &validator_key(5))
            .unwrap()
            .unwrap();
        da.mine(vec![Batch::encode_blocks(&[block], &genesis_roots)]);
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
    use shielded_csv_core::ledger::batch::Batch;
    let da = MemoryDa::default();
    let mut cfg = settings(0, None);
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(validator_key(5).service_key());
    cfg.publisher_key = None;
    let mut source = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        validator: cfg.validator_pubkey,
        ..LedgerConfig::new(8)
    });
    let first = source
        .sequence_block(&[sigil(901)], &validator_key(5))
        .unwrap()
        .unwrap();
    let copied = shielded_csv_core::ledger::batch::L2Block {
        ordinal: 99,
        ..first.clone()
    };
    da.mine(vec![Batch::encode_blocks(&[copied], &genesis_roots)]);
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    assert_eq!(root(&services), StateRoot::genesis());
    da.mine(vec![Batch::encode_blocks(&[first], &genesis_roots)]);
    caught_up(&services, &da).await;
    assert_eq!(root(&services), source.root());
}

/// Replay preserves the *old live* chain identity independently of the older
/// replay cursor. Otherwise the replacement chain is parent-contiguous from
/// the rewind point and leaves orphaned locations looking confirmed forever.
#[tokio::test]
async fn deferred_replay_reconciles_a_reorg_above_its_rewound_cursor() {
    use shielded_csv_core::ledger::batch::Batch;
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
            "shielded-csv-replay-live-chain-{case}-{}",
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
        cfg.validator_pubkey = Some(validator_key(5).service_key());
        cfg.publisher_key = None;
        let mut source = Ledger::<Pruned>::new(LedgerConfig {
            consensus: cfg.consensus,
            validator: cfg.validator_pubkey,
            ..LedgerConfig::new(8)
        });
        let first = source
            .sequence_block(&[sigil(1901)], &validator_key(5))
            .unwrap()
            .unwrap();
        let second = source
            .sequence_block(&[sigil(1902)], &validator_key(5))
            .unwrap()
            .unwrap();
        for _ in 0..10 {
            memory.mine(vec![]);
        }
        memory.mine(vec![Batch::encode_blocks(
            std::slice::from_ref(&second),
            &genesis_roots,
        )]);
        for _ in 11..100 {
            memory.mine(vec![]);
        }
        memory.mine(vec![Batch::encode_blocks(
            std::slice::from_ref(&first),
            &genesis_roots,
        )]);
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
                    median_time: None,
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
                        median_time: None,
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
    use shielded_csv_core::ledger::batch::Batch;
    let da = MemoryDa::default();
    let mut cfg = settings(0, None);
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(validator_key(5).service_key());
    cfg.publisher_key = None;
    let mut source = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        validator: cfg.validator_pubkey,
        ..LedgerConfig::new(8)
    });
    source
        .sequence_block(&[sigil(1991)], &validator_key(5))
        .unwrap()
        .unwrap();
    let future = source
        .sequence_block(&[sigil(1992)], &validator_key(5))
        .unwrap()
        .unwrap();
    for _ in 0..10 {
        da.mine(vec![]);
    }
    da.mine(vec![Batch::encode_blocks(&[future], &genesis_roots)]);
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
    use shielded_csv_core::ledger::batch::Batch;
    let da = MemoryDa::default();
    let dir = restart.then(|| {
        std::env::temp_dir().join(format!("shielded-csv-replay-origin-{}", std::process::id()))
    });
    if let Some(dir) = &dir {
        let _ = std::fs::remove_dir_all(dir);
    }
    let mut cfg = settings(100, dir.clone());
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(validator_key(5).service_key());
    cfg.publisher_key = None;
    let mut source = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        validator: cfg.validator_pubkey,
        ..LedgerConfig::new(8)
    });
    let first = source
        .sequence_block(&[sigil(81001)], &validator_key(5))
        .unwrap()
        .unwrap();
    let second = source
        .sequence_block(&[sigil(81002)], &validator_key(5))
        .unwrap()
        .unwrap();
    for _ in 0..100 {
        da.mine(vec![]);
    }
    da.mine(vec![Batch::encode_blocks(
        std::slice::from_ref(&second),
        &genesis_roots,
    )]);
    da.mine(vec![Batch::encode_blocks(
        std::slice::from_ref(&first),
        &genesis_roots,
    )]);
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
                median_time: None,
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
            92 => vec![Batch::encode_blocks(
                std::slice::from_ref(&second),
                &genesis_roots,
            )],
            100 => vec![Batch::encode_blocks(
                std::slice::from_ref(&first),
                &genesis_roots,
            )],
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
    let dir = std::env::temp_dir().join(format!("shielded-csv-replay-v6-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = LedgerConfig {
        consensus: Consensus::new(8, 8).with_sequencing(Sequencing::Validator),
        scan_start_height: Some(100),
        validator: Some(validator_key(5).service_key()),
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

/// A validator block held back for a missing predecessor holds the bridge's
/// close unresolved, though the scan has reached the DA tip. Once the
/// predecessor arrives and the held block is replayed, it is resolved, on
/// this undated backend at a tip that includes it, and a completed proof of
/// the coin it published is admitted.
#[tokio::test]
async fn a_deferred_validator_block_holds_the_closing_point_back() {
    use crate::bridge::{Bridge, BridgeConfig};
    use shielded_csv_core::claim::coin::{Coin, CoinHandoff};
    use shielded_csv_core::claim::sigil::PublisherKey;
    use shielded_csv_core::claim::withdrawal::{
        BridgeKey, WithdrawalClaim, WithdrawalOpening, WithdrawalPolicy, WithdrawalWindow,
    };
    use shielded_csv_core::ledger::LedgerRef;
    use shielded_csv_core::ledger::batch::Batch;
    use shielded_csv_core::relations::Mock;
    use shielded_csv_core::resource::id::IDSeed;
    use shielded_csv_core::resource::value::Value;
    let da = MemoryDa::default();
    let mut cfg = settings(0, None);
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(validator_key(5).service_key());
    cfg.publisher_key = None;
    let window = cfg.consensus.uniqueness_window;
    let mut source = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        validator: cfg.validator_pubkey,
        ..LedgerConfig::new(8)
    });
    let receipts = PublisherKey::new(secp256k1::SecretKey::from_slice(&[9; 32]).unwrap());
    let mut script = vec![0x00, 0x14];
    script.extend_from_slice(&[1; 20]);
    let opening = WithdrawalOpening::Onchain {
        script,
        salt: [1; 32],
    };
    let coin = Coin {
        seed: [1; 32],
        recipient: opening.commitment(),
        amount: Value(5_000),
        anchor: StateRoot::empty(),
    };
    let pending = shielded_csv_core::testing::pending_coins(
        IDSeed([5; 32]),
        &[coin],
        window,
        LedgerRef::genesis(),
        &receipts,
    )
    .swap_remove(0);
    let first = source
        .sequence_block(&[sigil(2001)], &validator_key(5))
        .unwrap()
        .unwrap();
    let second = source
        .sequence_block(&[sigil(2002)], &validator_key(5))
        .unwrap()
        .unwrap();
    let third = source
        .sequence_block(&[pending.sigil], &validator_key(5))
        .unwrap()
        .unwrap();
    // The third block reaches DA before its predecessor.
    da.mine(vec![Batch::encode_blocks(&[first], &genesis_roots)]);
    da.mine(vec![Batch::encode_blocks(
        std::slice::from_ref(&third),
        &genesis_roots,
    )]);
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    {
        let ledger = ledger(&services);
        let ledger = ledger.lock().unwrap();
        assert!(!ledger.missing_bootstrap_block());
        assert!(ledger.holds_deferred_blocks(), "the third block waits");
    }
    let Some(WindowHandle::Pruned(vrpc)) = services.vrpc.clone() else {
        panic!("the fixture serves a pruned vRPC");
    };
    // Withdrawals closed at the start of 2026, long due by the clock.
    let bridge = Bridge::open(
        BridgeConfig {
            key: BridgeKey::new(secp256k1::SecretKey::from_slice(&[3; 32]).unwrap()),
            receipt_key: shielded_csv_core::claim::sigil::ReceiptKey::L1(receipts.public()),
            depth: 1,
            policy: WithdrawalPolicy::default(),
            lightning: "http://127.0.0.1:8160".into(),
        },
        vrpc.clone(),
        services.index.clone(),
        None,
    )
    .await
    .unwrap()
    .with_window(WithdrawalWindow::parse(None, Some("2025-12-31")).unwrap());
    assert_eq!(
        bridge.closing_point().await,
        Ok(None),
        "a block is held back"
    );

    da.mine(vec![Batch::encode_blocks(&[second], &genesis_roots)]);
    caught_up(&services, &da).await;
    assert_eq!(root(&services), source.root());
    assert!(!ledger(&services).lock().unwrap().holds_deferred_blocks());
    assert_eq!(
        bridge.closing_point().await,
        Ok(Some(crate::bridge::ClosingPoint::Ordinal(third.ordinal))),
        "the point includes the replayed block"
    );
    let proved = {
        let vrpc = vrpc.lock().await;
        pending
            .clone()
            .complete(
                crate::bridge::landing_on(&vrpc, &pending),
                &Mock {
                    uniqueness_window: window,
                },
            )
            .unwrap()
    };
    let claim = WithdrawalClaim {
        handoff: CoinHandoff::Coin(Box::new(proved)),
        opening,
    };
    assert!(bridge.submit(claim).await.unwrap().new, "admitted");
}

/// The withdrawals bridge the closing-point tests below run over
/// `services`' ledger and index, its window closed at the end of 2025 and
/// its clock the system's, so the point is long due. Its receipt key is
/// the one [`withdrawal_coin`] signs with.
async fn closing_bridge<D: NullifierDa>(services: &Services<D>) -> crate::bridge::Bridge<Pruned> {
    use crate::bridge::{Bridge, BridgeConfig};
    use shielded_csv_core::claim::sigil::PublisherKey;
    use shielded_csv_core::claim::withdrawal::{BridgeKey, WithdrawalPolicy, WithdrawalWindow};
    let Some(WindowHandle::Pruned(vrpc)) = services.vrpc.clone() else {
        panic!("the fixture serves a pruned vRPC");
    };
    let receipts = PublisherKey::new(secp256k1::SecretKey::from_slice(&[9; 32]).unwrap());
    Bridge::open(
        BridgeConfig {
            key: BridgeKey::new(secp256k1::SecretKey::from_slice(&[3; 32]).unwrap()),
            receipt_key: shielded_csv_core::claim::sigil::ReceiptKey::L1(receipts.public()),
            depth: 1,
            policy: WithdrawalPolicy::default(),
            lightning: "http://127.0.0.1:8160".into(),
        },
        vrpc,
        services.index.clone(),
        None,
    )
    .await
    .unwrap()
    .with_window(WithdrawalWindow::parse(None, Some("2025-12-31")).unwrap())
}

/// When [`closing_bridge`]'s point falls due: six hours into 2026 (UTC).
fn closing_due() -> u64 {
    u64::from(shielded_csv_core::date::parse_date("2026-01-01").unwrap()) * 86_400
        + crate::bridge::CLAIM_GRACE_SECS
}

/// A claim of a withdrawal of 5,000 sats to a script of its own (`tag`),
/// pending its sigil, anchored at genesis and receipted for
/// [`closing_bridge`], with that sigil.
fn withdrawal_coin(
    tag: u8,
) -> (
    shielded_csv_core::claim::withdrawal::WithdrawalClaim,
    shielded_csv_core::claim::sigil::Sigil,
) {
    use shielded_csv_core::claim::coin::{Coin, CoinHandoff};
    use shielded_csv_core::claim::sigil::PublisherKey;
    use shielded_csv_core::claim::withdrawal::{WithdrawalClaim, WithdrawalOpening};
    use shielded_csv_core::ledger::LedgerRef;
    use shielded_csv_core::resource::id::IDSeed;
    use shielded_csv_core::resource::value::Value;
    let receipts = PublisherKey::new(secp256k1::SecretKey::from_slice(&[9; 32]).unwrap());
    let mut script = vec![0x00, 0x14];
    script.extend_from_slice(&[tag; 20]);
    let opening = WithdrawalOpening::Onchain {
        script,
        salt: [tag; 32],
    };
    let coin = Coin {
        seed: [tag; 32],
        recipient: opening.commitment(),
        amount: Value(5_000),
        anchor: StateRoot::empty(),
    };
    let pending = shielded_csv_core::testing::pending_coins(
        IDSeed([tag; 32]),
        &[coin],
        Consensus::new(8, 8).uniqueness_window,
        LedgerRef::genesis(),
        &receipts,
    )
    .swap_remove(0);
    let sigil = pending.sigil;
    (
        WithdrawalClaim {
            handoff: CoinHandoff::Pending(Box::new(pending)),
            opening,
        },
        sigil,
    )
}

/// The ordinal of the ledger block that accepted `sigil`.
async fn accepted_at<D: NullifierDa>(
    services: &Services<D>,
    sigil: &shielded_csv_core::claim::sigil::Sigil,
) -> u64 {
    let Some(WindowHandle::Pruned(vrpc)) = services.vrpc.clone() else {
        panic!("the fixture serves a pruned vRPC");
    };
    let vrpc = vrpc.lock().await;
    let root = vrpc.inclusion(sigil.nullifier()).unwrap().root;
    let count = vrpc
        .ledger()
        .lock()
        .unwrap()
        .history_leaf_count_of(&root.digest());
    count.unwrap() - 1
}

/// A DA backend that dates its blocks and is stuck in the past (a lagging
/// replica) does not let the bridge resolve its close, though the scan has
/// reached the tip that backend reports and the clock is long past the
/// deadline: the tip's median time past is before it. Once a block dated
/// at the deadline or later is scanned, the close is resolved, by carrier.
#[tokio::test]
async fn a_backend_dated_before_the_close_holds_the_closing_point_back() {
    use crate::bridge::ClosingPoint;
    let due = closing_due();
    let da = MemoryDa::dated();
    assert!(da.dates_blocks());
    da.mine_at(vec![bundle(&[sigil(3001)])], due - 3_600);
    let cfg = settings(0, None);
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    let bridge = closing_bridge(&services).await;
    assert_eq!(
        bridge.closing_point().await,
        Ok(None),
        "the backend's tip is dated before the deadline"
    );

    // The backend catches up: a block dated at the deadline is scanned.
    da.mine_at(vec![bundle(&[sigil(3002)])], due - 1);
    da.mine_at(vec![bundle(&[sigil(3003)])], due);
    caught_up(&services, &da).await;
    assert_eq!(
        bridge.closing_point().await,
        Ok(Some(ClosingPoint::ByCarrier))
    );
}

/// The judgement does not move with when the bridge resolves the close: a
/// node down over the deadline scans, days later, a coin in a block dated
/// before the deadline and one in a block dated at it, and more after. The
/// first is admitted and the second refused, as if resolved on time.
#[tokio::test]
async fn a_late_pin_keeps_the_closing_point_at_the_deadline() {
    use crate::bridge::SubmitError;
    let due = closing_due();
    let (early, early_sigil) = withdrawal_coin(1);
    let (late, late_sigil) = withdrawal_coin(2);
    let da = MemoryDa::dated();
    da.mine_at(vec![bundle(&[early_sigil])], due - 600);
    da.mine_at(vec![bundle(&[late_sigil])], due);
    da.mine_at(vec![bundle(&[sigil(3101)])], due + 3 * 86_400);
    let cfg = settings(0, None);
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    let bridge = closing_bridge(&services).await;
    assert!(accepted_at(&services, &late_sigil).await > accepted_at(&services, &early_sigil).await);
    assert!(bridge.submit(early).await.unwrap().new, "admitted");
    assert_eq!(
        bridge.submit(late).await,
        Err(SubmitError::PublishedAfterClose {
            closes: "2025-12-31".into()
        })
    );
}

/// A DA reorganisation forgets what the scan learnt of the abandoned
/// blocks: the old branch reached a block dated after the deadline, the
/// new one, once rescanned, not yet, so the close is not resolved until it
/// does; then a coin the new branch carries before the deadline is
/// admitted, and one it carries after is refused.
#[tokio::test]
async fn a_reorganisation_around_the_deadline_puts_the_closing_point_off() {
    use crate::bridge::SubmitError;
    let due = closing_due();
    let (first, first_sigil) = withdrawal_coin(1);
    let (second, second_sigil) = withdrawal_coin(2);
    let (late, late_sigil) = withdrawal_coin(3);
    let da = MemoryDa::dated();
    da.mine_at(vec![bundle(&[sigil(3201)])], due - 3_600);
    da.mine_at(vec![], due + 60);
    let cfg = settings(0, None);
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    assert!(
        services.index.caught_up_by(due),
        "the old branch is late enough"
    );

    // The late block is replaced by one dated before the deadline.
    da.reorg(0);
    da.mine_at(vec![bundle(&[first_sigil])], due - 1_800);
    caught_up(&services, &da).await;
    let bridge = closing_bridge(&services).await;
    assert_eq!(
        bridge.closing_point().await,
        Ok(None),
        "the new branch is not yet dated late enough"
    );
    assert_eq!(
        bridge.submit(first.clone()).await,
        Err(SubmitError::ClosingPointPending {
            closes: "2025-12-31".into()
        })
    );

    // The new branch carries another coin before the deadline, then
    // reaches it.
    da.mine_at(vec![bundle(&[second_sigil])], due - 600);
    da.mine_at(vec![bundle(&[late_sigil])], due + 30);
    caught_up(&services, &da).await;
    assert!(bridge.closing_point().await.unwrap().is_some());
    assert!(bridge.submit(first).await.unwrap().new);
    assert!(bridge.submit(second).await.unwrap().new);
    assert_eq!(
        bridge.submit(late).await,
        Err(SubmitError::PublishedAfterClose {
            closes: "2025-12-31".into()
        })
    );
}

/// Resolved before a reorganisation, the close is no single ledger point:
/// a coin the replacement branch carries in a block dated before the
/// deadline is admitted, though the ledger gives it a later ordinal than
/// any block of the abandoned branch dated before it.
#[tokio::test]
async fn a_coin_moved_later_by_a_reorganisation_still_counts_by_its_carrier() {
    let due = closing_due();
    let (moved, moved_sigil) = withdrawal_coin(1);
    let da = MemoryDa::dated();
    da.mine_at(vec![bundle(&[sigil(3401)])], due - 3_600);
    da.mine_at(vec![], due + 60);
    let cfg = settings(0, None);
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    let bridge = closing_bridge(&services).await;
    assert!(
        bridge.closing_point().await.unwrap().is_some(),
        "resolved on the old branch"
    );
    let before = accepted_at(&services, &sigil(3401)).await;

    // The empty late block is replaced by a branch carrying another block
    // and then the coin before the deadline.
    da.reorg(0);
    da.mine_at(vec![bundle(&[sigil(3402)])], due - 1_800);
    da.mine_at(vec![bundle(&[moved_sigil])], due - 1_200);
    da.mine_at(vec![], due + 120);
    caught_up(&services, &da).await;
    assert!(accepted_at(&services, &moved_sigil).await > before + 1);
    assert!(bridge.submit(moved).await.unwrap().new, "admitted");
}

/// Validator blocks can reach the DA chain out of order: here the
/// validator's third block is carried before the deadline and its second,
/// which it waits for, after. Each is judged by its own carrier: a coin in
/// the third is admitted, one in the second refused, though its ordinal is
/// lower.
#[tokio::test]
async fn out_of_order_validator_blocks_are_judged_by_their_own_carriers() {
    use crate::bridge::SubmitError;
    use shielded_csv_core::ledger::batch::Batch;
    let due = closing_due();
    let (late, late_sigil) = withdrawal_coin(1);
    let (early, early_sigil) = withdrawal_coin(2);
    let da = MemoryDa::dated();
    let mut cfg = settings(0, None);
    cfg.consensus = cfg.consensus.with_sequencing(Sequencing::Validator);
    cfg.validator_pubkey = Some(validator_key(5).service_key());
    cfg.publisher_key = None;
    let mut source = Ledger::<Pruned>::new(LedgerConfig {
        consensus: cfg.consensus,
        validator: cfg.validator_pubkey,
        ..LedgerConfig::new(8)
    });
    let first = source
        .sequence_block(&[sigil(3501)], &validator_key(5))
        .unwrap()
        .unwrap();
    let second = source
        .sequence_block(&[late_sigil], &validator_key(5))
        .unwrap()
        .unwrap();
    let third = source
        .sequence_block(&[early_sigil], &validator_key(5))
        .unwrap()
        .unwrap();
    assert!(second.ordinal < third.ordinal);
    da.mine_at(
        vec![Batch::encode_blocks(&[first], &genesis_roots)],
        due - 3_600,
    );
    da.mine_at(
        vec![Batch::encode_blocks(&[third], &genesis_roots)],
        due - 600,
    );
    da.mine_at(
        vec![Batch::encode_blocks(&[second], &genesis_roots)],
        due + 60,
    );
    let services = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    caught_up(&services, &da).await;
    assert_eq!(root(&services), source.root());
    assert!(!ledger(&services).lock().unwrap().holds_deferred_blocks());
    let bridge = closing_bridge(&services).await;
    assert!(bridge.submit(early).await.unwrap().new, "carried in time");
    assert_eq!(
        bridge.submit(late).await,
        Err(SubmitError::PublishedAfterClose {
            closes: "2025-12-31".into()
        }),
        "carried after the deadline"
    );
}

/// A node restarted with its saved cursor already at the DA tip scans
/// nothing, but dates that block again: the bridge resolves its close at
/// once, and judges claims by the dates its index kept, rather than wait
/// for a block.
#[tokio::test]
async fn a_restart_at_the_tip_recovers_the_closing_point_evidence() {
    let dir = std::env::temp_dir().join(format!(
        "shielded-csv-closing-restart-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let due = closing_due();
    let (early, early_sigil) = withdrawal_coin(1);
    let da = MemoryDa::dated();
    da.mine_at(vec![bundle(&[early_sigil])], due - 600);
    da.mine_at(vec![bundle(&[sigil(3301)])], due + 600);
    let cfg = settings(0, Some(dir.clone()));
    let initial = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&initial, &da).await.unwrap();
    caught_up(&initial, &da).await;
    ledger(&initial).lock().unwrap().checkpoint().unwrap();
    drop(initial);

    let resumed = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&resumed, &da).await.unwrap();
    caught_up(&resumed, &da).await;
    assert_eq!(resumed.committer.cursor().await.unwrap().height, 1);
    let bridge = closing_bridge(&resumed).await;
    assert!(bridge.closing_point().await.unwrap().is_some());
    assert!(bridge.submit(early).await.unwrap().new);
    drop(bridge);
    drop(resumed);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A [`MemoryDa`] that dates its blocks, whose scanner cannot read the
/// blocks at the heights in `bodiless` though their headers are served, as
/// a backend that has a block's header but not yet its transactions.
#[derive(Clone)]
struct BodilessDa {
    inner: MemoryDa,
    bodiless: Arc<std::sync::Mutex<std::collections::HashSet<u32>>>,
}
struct BodilessScanner {
    inner: MemoryScanner,
    next: u32,
    bodiless: Arc<std::sync::Mutex<std::collections::HashSet<u32>>>,
}
impl NullifierScanner for BodilessScanner {
    type Error = &'static str;
    type Block = MemoryBlock;
    async fn next_block(&mut self) -> Result<MemoryBlock, Self::Error> {
        loop {
            if let Some(block) = self.try_next_block().await? {
                return Ok(block);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    async fn try_next_block(&mut self) -> Result<Option<MemoryBlock>, Self::Error> {
        if self.bodiless.lock().unwrap().contains(&self.next) {
            return Err("simulated missing block body");
        }
        let block = self.inner.try_next_block().await.unwrap();
        if block.is_some() {
            self.next += 1;
        }
        Ok(block)
    }
}
impl NullifierDa for BodilessDa {
    type Error = &'static str;
    type Handle = MemoryHandle;
    type Scanner = BodilessScanner;
    const MAY_LAG: bool = false;
    fn dates_blocks(&self) -> bool {
        self.inner.dates_blocks()
    }
    async fn median_time_of(&self, hash: [u8; 32]) -> Result<Option<u64>, Self::Error> {
        Ok(self.inner.median_time_of(hash).await.unwrap())
    }
    async fn publish(&self, bytes: &[u8], generation: u64) -> Result<MemoryHandle, Self::Error> {
        Ok(self.inner.publish(bytes, generation).await.unwrap())
    }
    async fn known(&self, handle: &MemoryHandle, data: &[u8]) -> Result<bool, Self::Error> {
        Ok(self.inner.known(handle, data).await.unwrap())
    }
    async fn tip_height(&self) -> Result<Option<u32>, Self::Error> {
        Ok(self.inner.tip_height().await.unwrap())
    }
    async fn block_hash(&self, height: u32) -> Result<Option<[u8; 32]>, Self::Error> {
        Ok(self.inner.block_hash(height).await.unwrap())
    }
    fn scanner(&self, from: u32) -> Self::Scanner {
        BodilessScanner {
            inner: self.inner.scanner(from),
            next: from,
            bodiless: self.bodiless.clone(),
        }
    }
}

/// The saved cursor's block is dated after a restart by its header alone:
/// a backend that serves that block's header but not its transactions
/// still lets the bridge resolve its close at once.
#[tokio::test]
async fn a_restart_at_the_tip_dates_the_cursor_by_its_header() {
    let dir = std::env::temp_dir().join(format!(
        "shielded-csv-closing-header-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let due = closing_due();
    let (early, early_sigil) = withdrawal_coin(1);
    let da = BodilessDa {
        inner: MemoryDa::dated(),
        bodiless: Default::default(),
    };
    da.inner.mine_at(vec![bundle(&[early_sigil])], due - 600);
    da.inner.mine_at(vec![bundle(&[sigil(3302)])], due + 600);
    let cfg = settings(0, Some(dir.clone()));
    let initial = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&initial, &da).await.unwrap();
    caught_up(&initial, &da).await;
    ledger(&initial).lock().unwrap().checkpoint().unwrap();
    drop(initial);

    // The cursor's block, dated after the deadline, has no body to read.
    da.bodiless.lock().unwrap().insert(1);
    let resumed = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&resumed, &da).await.unwrap();
    caught_up(&resumed, &da).await;
    assert_eq!(resumed.committer.cursor().await.unwrap().height, 1);
    let bridge = closing_bridge(&resumed).await;
    assert!(
        bridge.closing_point().await.unwrap().is_some(),
        "resolved by the cursor's header"
    );
    assert!(bridge.submit(early).await.unwrap().new);
    drop(bridge);
    drop(resumed);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An index an older node wrote holds no dates. A claim is never admitted
/// by an undated carrier: after a restart the scan reads those blocks
/// again and dates them, so a coin carried before the deadline is admitted
/// and one carried after it refused, though the scan knows no block dated
/// at the deadline below the late coin's.
#[tokio::test]
async fn an_undated_legacy_index_is_dated_before_claims_are_judged() {
    use crate::bridge::SubmitError;
    let dir = std::env::temp_dir().join(format!(
        "shielded-csv-closing-legacy-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let due = closing_due();
    let (early, early_sigil) = withdrawal_coin(1);
    let (late, late_sigil) = withdrawal_coin(2);
    let da = MemoryDa::dated();
    da.mine_at(vec![bundle(&[early_sigil])], due - 600);
    da.mine_at(vec![bundle(&[late_sigil])], due + 10);
    da.mine_at(vec![bundle(&[sigil(3601)])], due + 20);
    let cfg = settings(0, Some(dir.clone()));
    let initial = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&initial, &da).await.unwrap();
    caught_up(&initial, &da).await;
    ledger(&initial).lock().unwrap().checkpoint().unwrap();
    drop(initial);
    // As an older node wrote it: no dates.
    let path = dir.join(crate::publications::INDEX_FILE);
    let written = std::fs::read_to_string(&path).unwrap();
    let legacy: String = written
        .lines()
        .map(|line| {
            let mut entry: serde_json::Value = serde_json::from_str(line).unwrap();
            entry.as_object_mut().unwrap().remove("median_time");
            format!("{entry}\n")
        })
        .collect();
    assert_ne!(legacy, written);
    std::fs::write(&path, &legacy).unwrap();

    let resumed = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    // The bridge asks for dated carriers ([`PublicationIndex::want_dates`]).
    let bridge = closing_bridge(&resumed).await;
    assert!(resumed.index.wants_dates());
    start_scan(&resumed, &da).await.unwrap();
    caught_up(&resumed, &da).await;
    // Dated beside the scan ([`spawn_carrier_dating`]).
    let dating = spawn_carrier_dating(resumed.index.clone(), da.clone());
    eventually("the legacy carriers are dated", || {
        resumed.index.undated_carriers().is_empty()
    })
    .await;
    dating.await.unwrap();
    assert!(dir.join(crate::publications::DATES_FILE).exists());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        legacy,
        "the dates are kept beside the index, not in it"
    );
    assert!(bridge.submit(early).await.unwrap().new);
    assert_eq!(
        bridge.submit(late).await,
        Err(SubmitError::PublishedAfterClose {
            closes: "2025-12-31".into()
        })
    );
    drop(bridge);
    drop(resumed);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A [`MemoryDa`] that dates its blocks, whose header lookup fails for the
/// block hashes in `failing` ([`NullifierDa::median_time_of`]), as a
/// backend missing one historical block would.
#[derive(Clone)]
struct HeaderFailsDa {
    inner: MemoryDa,
    failing: Arc<std::sync::Mutex<std::collections::HashSet<[u8; 32]>>>,
    /// Header lookups that never answer, counted as they are asked.
    held: Arc<std::sync::Mutex<std::collections::HashSet<[u8; 32]>>>,
    held_asked: Arc<AtomicUsize>,
}
impl NullifierDa for HeaderFailsDa {
    type Error = &'static str;
    type Handle = MemoryHandle;
    type Scanner = FallibleScanner;
    const MAY_LAG: bool = false;
    fn dates_blocks(&self) -> bool {
        self.inner.dates_blocks()
    }
    async fn median_time_of(&self, hash: [u8; 32]) -> Result<Option<u64>, Self::Error> {
        if self.failing.lock().unwrap().contains(&hash) {
            return Err("simulated missing block");
        }
        if self.held.lock().unwrap().contains(&hash) {
            self.held_asked.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
        Ok(self.inner.median_time_of(hash).await.unwrap())
    }
    async fn publish(&self, bytes: &[u8], generation: u64) -> Result<MemoryHandle, Self::Error> {
        Ok(self.inner.publish(bytes, generation).await.unwrap())
    }
    async fn known(&self, handle: &MemoryHandle, data: &[u8]) -> Result<bool, Self::Error> {
        Ok(self.inner.known(handle, data).await.unwrap())
    }
    async fn tip_height(&self) -> Result<Option<u32>, Self::Error> {
        Ok(self.inner.tip_height().await.unwrap())
    }
    async fn block_hash(&self, height: u32) -> Result<Option<[u8; 32]>, Self::Error> {
        Ok(self.inner.block_hash(height).await.unwrap())
    }
    fn scanner(&self, from: u32) -> Self::Scanner {
        FallibleScanner(self.inner.scanner(from))
    }
}

/// One legacy carrier the backend cannot date now does not hold up the
/// others: they are dated by their headers and their coins admitted, while
/// that one's claim is put off; once the backend serves it again it is
/// dated too.
#[tokio::test]
async fn an_undatable_legacy_carrier_does_not_hold_up_the_others() {
    use crate::bridge::SubmitError;
    let dir = std::env::temp_dir().join(format!("shielded-csv-undatable-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let due = closing_due();
    let coins: Vec<_> = (1..=3).map(withdrawal_coin).collect();
    let da = HeaderFailsDa {
        inner: MemoryDa::dated(),
        failing: Default::default(),
        held: Default::default(),
        held_asked: Default::default(),
    };
    for (at, (_, sigil)) in coins.iter().enumerate() {
        da.inner
            .mine_at(vec![bundle(&[*sigil])], due - 600 + at as u64);
    }
    da.inner.mine_at(vec![], due + 20);
    let cfg = settings(0, Some(dir.clone()));
    let initial = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&initial, &da).await.unwrap();
    caught_up(&initial, &da).await;
    ledger(&initial).lock().unwrap().checkpoint().unwrap();
    drop(initial);
    let path = dir.join(crate::publications::INDEX_FILE);
    let legacy: String = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut entry: serde_json::Value = serde_json::from_str(line).unwrap();
            entry.as_object_mut().unwrap().remove("median_time");
            format!("{entry}\n")
        })
        .collect();
    std::fs::write(&path, legacy).unwrap();

    let resumed = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    let bridge = closing_bridge(&resumed).await;
    let undated = resumed.index.undated_carriers();
    assert_eq!(undated.len(), 3);
    // The block tried first, the newest coin's, cannot be read.
    let (stuck_height, stuck_hash) = undated[2].clone();
    da.failing
        .lock()
        .unwrap()
        .insert(<[u8; 32] as hex::FromHex>::from_hex(&stuck_hash).unwrap());
    start_scan(&resumed, &da).await.unwrap();
    caught_up(&resumed, &da).await;
    let dating = spawn_carrier_dating(resumed.index.clone(), da.clone());
    let stuck = vec![(stuck_height, stuck_hash)];
    eventually("the others are dated", || {
        resumed.index.undated_carriers() == stuck
    })
    .await;
    let [first, second, third] = <[_; 3]>::try_from(coins).ok().unwrap();
    assert!(bridge.submit(first.0).await.unwrap().new);
    assert!(bridge.submit(second.0).await.unwrap().new);
    assert_eq!(
        bridge.submit(third.0.clone()).await,
        Err(SubmitError::PublicationUndated {
            closes: "2025-12-31".into()
        })
    );

    // The backend serves it again: dated at a later look.
    da.failing.lock().unwrap().clear();
    eventually("the last is dated", || {
        resumed.index.undated_carriers().is_empty()
    })
    .await;
    dating.await.unwrap();
    assert!(bridge.submit(third.0).await.unwrap().new);
    drop(bridge);
    drop(resumed);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A historical header lookup the backend never answers holds up neither
/// catch-up nor the live scan: dating undated carriers runs in a task of its
/// own, so the scan still ingests new blocks and marks itself caught up,
/// and the other carriers are dated meanwhile.
#[tokio::test]
async fn a_held_header_lookup_does_not_hold_up_the_scan() {
    let dir = std::env::temp_dir().join(format!("shielded-csv-held-header-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let due = closing_due();
    let da = HeaderFailsDa {
        inner: MemoryDa::dated(),
        failing: Default::default(),
        held: Default::default(),
        held_asked: Default::default(),
    };
    for n in 0..3u128 {
        da.inner
            .mine_at(vec![bundle(&[sigil(3700 + n)])], due - 600 + n as u64);
    }
    let cfg = settings(0, Some(dir.clone()));
    let initial = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&initial, &da).await.unwrap();
    caught_up(&initial, &da).await;
    ledger(&initial).lock().unwrap().checkpoint().unwrap();
    drop(initial);
    let path = dir.join(crate::publications::INDEX_FILE);
    let legacy: String = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut entry: serde_json::Value = serde_json::from_str(line).unwrap();
            entry.as_object_mut().unwrap().remove("median_time");
            format!("{entry}\n")
        })
        .collect();
    std::fs::write(&path, legacy).unwrap();

    let resumed = build_services(&cfg, da.clone(), &LedgerStart::Unguarded).unwrap();
    let bridge = closing_bridge(&resumed).await;
    let undated = resumed.index.undated_carriers();
    assert_eq!(undated.len(), 3);
    // The block tried first never answers.
    let (held_height, held_hash) = undated[2].clone();
    da.held
        .lock()
        .unwrap()
        .insert(<[u8; 32] as hex::FromHex>::from_hex(&held_hash).unwrap());
    start_scan(&resumed, &da).await.unwrap();
    caught_up(&resumed, &da).await;
    // As the node runs them ([`spawn_scan`]): the live scan, with the
    // dating beside it.
    let dating = spawn_carrier_dating(resumed.index.clone(), da.clone());
    let scanning = tokio::spawn(scan(resumed.clone(), da.clone()));
    eventually("the held lookup is asked", || {
        da.held_asked.load(Ordering::SeqCst) > 0
    })
    .await;

    // New blocks are ingested and the scan marks itself caught up while
    // that lookup is still open.
    let tip = da.inner.mine_at(vec![bundle(&[sigil(3710)])], due + 60);
    let asked = due + 60;
    for _ in 0..200 {
        if resumed.committer.cursor().await.unwrap().height == tip {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(resumed.committer.cursor().await.unwrap().height, tip);
    eventually("the scan marks itself caught up", || {
        resumed.index.caught_up_by(asked)
    })
    .await;
    // The others are dated meanwhile; the held one waits its turn.
    eventually("the others are dated", || {
        resumed.index.undated_carriers() == vec![(held_height, held_hash.clone())]
    })
    .await;
    assert!(!dating.is_finished(), "still waiting on the held block");
    scanning.abort();
    dating.abort();
    let _ = (scanning.await, dating.await);
    drop(bridge);
    drop(resumed);
    std::fs::remove_dir_all(dir).unwrap();
}
