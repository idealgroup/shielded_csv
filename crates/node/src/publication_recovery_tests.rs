use super::*;
use shielded_csv_core::testing::{bundle, sigil, test_publisher};

fn settings(dir: PathBuf) -> Settings {
    Settings {
        da: "memory".into(),
        consensus: Consensus::new(8, 8),
        publisher_key: Some(test_publisher().public()),
        validator_pubkey: None,
        secret: None,
        unbound_for_testing: true,
        marker: "",
        scan_start_height: Some(0),
        genesis_deposit: None,
        ledger_start_permit: None,
        carrier: Carrier::Annex,
        publisher: None,
        vrpc: Some(VrpcSettings {
            addr: String::new(),
            retention: 16,
            data_dir: Some(dir),
        }),
        archive: None,
        courier: None,
        validator: None,
        validator_relay: None,
        explorer: None,
        bridge: None,
        bitcoind: crate::da::network::RpcConfig::new("http://127.0.0.1:18443"),
    }
}

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "shielded-csv-index-recovery-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

async fn fixture(name: &str) -> (Settings, MemoryDa, Services<MemoryDa>, PendingScan) {
    let settings = settings(test_dir(name));
    let da = MemoryDa::default();
    da.mine(vec![]);
    let services = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    catch_up(&services, &da).await.unwrap();
    let payload = bundle(&[sigil(901)]);
    da.mine(vec![payload.clone()]);
    let pending = PendingScan {
        height: 1,
        block_hash: da.block_hash(1).await.unwrap().unwrap(),
        publications: vec![(format!("{:064x}", 901), payload)],
        median_time: None,
    };
    (settings, da, services, pending)
}

/// The old ordering checkpointed the ledger, then lost the index forever:
/// restart scanned from the following block and never saw its carrier again.
#[tokio::test]
async fn checkpoint_before_index_is_recovered_on_restart() {
    let (settings, da, services, pending) = fixture("after-checkpoint").await;
    services.journal.begin(&pending).unwrap();
    commit_all(
        &services,
        pending.height,
        pending.block_hash,
        &pending.publications[..1],
    )
    .await;
    assert_eq!(services.index.publication(&sigil(901).nullifier().0), None);
    drop(services);

    let resumed = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
    assert_eq!(resumed.committer.cursor().await.unwrap().height, 1);
    start_scan(&resumed, &da).await.unwrap();
    assert_eq!(
        resumed
            .index
            .publication(&sigil(901).nullifier().0)
            .unwrap()
            .height,
        1
    );
    let root = resumed
        .committer
        .with_trail(|ledger| {
            ledger
                .accepted_root(&shielded_csv_core::ledger::sigil_log::SigilRecord::of(
                    &sigil(901),
                    shielded_csv_core::ledger::LedgerRef::genesis(),
                    test_publisher().public(),
                ))
                .unwrap()
        })
        .await;
    assert_eq!(
        resumed.index.publications_at(&root).unwrap().txids,
        vec![format!("{:064x}", 901)]
    );
    assert!(resumed.journal.pending().unwrap().is_none());
    std::fs::remove_dir_all(settings.vrpc.unwrap().data_dir.unwrap()).unwrap();
}

#[tokio::test]
async fn crash_before_checkpoint_leaves_the_block_for_normal_replay() {
    let (settings, da, services, pending) = fixture("before-checkpoint").await;
    services.journal.begin(&pending).unwrap();
    drop(services);

    let resumed = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&resumed, &da).await.unwrap();
    assert_eq!(resumed.committer.cursor().await.unwrap().height, 0);
    assert_eq!(resumed.index.publication(&sigil(901).nullifier().0), None);
    assert!(resumed.journal.pending().unwrap().is_none());
    commit_scanned(&resumed, &pending).await.unwrap();
    assert!(
        resumed
            .index
            .publication(&sigil(901).nullifier().0)
            .is_some()
    );
    std::fs::remove_dir_all(settings.vrpc.unwrap().data_dir.unwrap()).unwrap();
}

#[tokio::test]
async fn crash_after_index_append_retries_without_duplicate_listing() {
    let (settings, da, services, pending) = fixture("after-index").await;
    services.journal.begin(&pending).unwrap();
    commit_all(
        &services,
        pending.height,
        pending.block_hash,
        &pending.publications[..1],
    )
    .await;
    index_scanned(&services, &pending).await.unwrap();
    drop(services);

    let resumed = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&resumed, &da).await.unwrap();
    assert_eq!(resumed.index.landed_blocks(), 1);
    assert_eq!(resumed.index.recent(None, 10).len(), 1);
    assert!(resumed.journal.pending().unwrap().is_none());
    // An abandoned temporary write never replaces the durable pending scan.
    let dir = settings.vrpc.unwrap().data_dir.unwrap();
    std::fs::write(dir.join("publication-scan.json.tmp"), b"{").unwrap();
    assert!(resumed.journal.pending().unwrap().is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A crash after the ledger checkpointed a DA block whose batch carries
/// more blocks than the pruned node retains, before the index recorded it:
/// recovery re-indexes every block from the journal.
#[tokio::test]
async fn recovery_reindexes_a_batch_larger_than_retention() {
    use shielded_csv_core::ledger::batch::Batch;
    use shielded_csv_core::testing::{sigil_anchored, test_validator};
    let mut settings = settings(test_dir("pruned-batch"));
    settings.consensus = Consensus::new(2, 2).with_sequencing(Sequencing::Validator);
    settings.publisher_key = None;
    settings.validator_pubkey = Some(test_validator().service_key());
    settings.vrpc.as_mut().unwrap().retention = 2;
    let mut source = Ledger::<Pruned>::new(LedgerConfig {
        consensus: settings.consensus,
        validator: settings.validator_pubkey,
        ..LedgerConfig::new(2)
    });
    let blocks: Vec<_> = (1..=5)
        .map(|i| {
            let sigil = sigil_anchored(i, source.tip());
            (source.sequence_block(&[sigil], &test_validator()))
                .unwrap()
                .unwrap()
        })
        .collect();
    let da = MemoryDa::default();
    da.mine(vec![]);
    let services = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    catch_up(&services, &da).await.unwrap();
    let payload = Batch::encode_blocks(&blocks, &source);
    da.mine(vec![payload.clone()]);
    let pending = PendingScan {
        height: 1,
        block_hash: da.block_hash(1).await.unwrap().unwrap(),
        publications: vec![("batch".into(), payload)],
        median_time: None,
    };
    services.journal.begin(&pending).unwrap();
    commit_all(
        &services,
        pending.height,
        pending.block_hash,
        &pending.publications,
    )
    .await;
    assert!(services.index.publications_at(&blocks[0].root).is_none());
    drop(services);

    let resumed = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&resumed, &da).await.unwrap();
    for block in &blocks {
        assert_eq!(
            resumed.index.publications_at(&block.root).unwrap().height,
            1
        );
    }
    assert!(resumed.journal.pending().unwrap().is_none());
    std::fs::remove_dir_all(settings.vrpc.unwrap().data_dir.unwrap()).unwrap();
}

/// A replay changes the index without adding a ledger leaf. Its trail may
/// therefore lag on disk; keeping that index tail would miss a fork beyond
/// the saved cursor and retain an orphaned location indefinitely.
#[tokio::test]
async fn index_ahead_of_checkpoint_is_rewound_before_replaying() {
    let (settings, da, services, first) = fixture("index-ahead").await;
    commit_scanned(&services, &first).await.unwrap();
    da.mine(vec![first.publications[0].1.clone()]);
    let replay = PendingScan {
        height: 2,
        block_hash: da.block_hash(2).await.unwrap().unwrap(),
        publications: vec![(format!("{:064x}", 902), first.publications[0].1.clone())],
        median_time: None,
    };
    commit_scanned(&services, &replay).await.unwrap();
    assert_eq!(
        services
            .index
            .publication(&sigil(901).nullifier().0)
            .unwrap()
            .height,
        2
    );
    drop(services);
    da.reorg(1);
    da.mine(vec![]);

    let resumed = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
    assert_eq!(resumed.committer.cursor().await.unwrap().height, 1);
    start_scan(&resumed, &da).await.unwrap();
    assert_eq!(
        resumed
            .index
            .publication(&sigil(901).nullifier().0)
            .unwrap()
            .height,
        1
    );
    std::fs::remove_dir_all(settings.vrpc.unwrap().data_dir.unwrap()).unwrap();
}

#[tokio::test]
async fn an_initialized_empty_scan_keeps_its_boundary_across_repeated_restarts() {
    let mut settings = settings(test_dir("first-scan"));
    settings.scan_start_height = None;
    let da = MemoryDa::default();
    let services = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&services, &da).await.unwrap();
    assert!(
        services
            .committer
            .with_trail(|ledger| ledger.has_checkpoint())
            .await
    );
    da.mine(vec![bundle(&[sigil(903)])]);
    let pending = PendingScan {
        height: 0,
        block_hash: da.block_hash(0).await.unwrap().unwrap(),
        publications: vec![("0".into(), bundle(&[sigil(903)]))],
        median_time: None,
    };
    services.journal.begin(&pending).unwrap();
    drop(services);

    for _ in 0..2 {
        let restarted = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
        start_scan(&restarted, &da).await.unwrap();
        assert!(restarted.committer.cursor().await.is_none());
        assert!(
            restarted
                .committer
                .with_trail(|ledger| ledger.has_checkpoint())
                .await
        );
        assert!(restarted.journal.pending().unwrap().is_none());
    }
    let restarted = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
    start_scan(&restarted, &da).await.unwrap();
    catch_up(&restarted, &da).await.unwrap();
    assert_eq!(restarted.committer.cursor().await.unwrap().height, 0);
    assert!(
        restarted
            .index
            .publication(&sigil(903).nullifier().0)
            .is_some()
    );
    assert!(restarted.journal.pending().unwrap().is_none());
    std::fs::remove_dir_all(settings.vrpc.unwrap().data_dir.unwrap()).unwrap();
}

#[tokio::test]
async fn a_leftover_journal_does_not_override_fresh_unset_tip_seeding() {
    let mut settings = settings(test_dir("fresh-unset"));
    settings.scan_start_height = None;
    let da = MemoryDa::default();
    let payload = bundle(&[sigil(904)]);
    da.mine(vec![payload.clone()]);
    da.mine(vec![]);
    da.mine(vec![]);
    let services = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
    assert!(
        !services
            .committer
            .with_trail(|ledger| ledger.has_checkpoint())
            .await
    );
    services
        .journal
        .begin(&PendingScan {
            height: 0,
            block_hash: da.block_hash(0).await.unwrap().unwrap(),
            publications: vec![("0".into(), payload)],
            median_time: None,
        })
        .unwrap();
    drop(services);

    for _ in 0..2 {
        let restarted = build_services(&settings, da.clone(), &LedgerStart::Unguarded).unwrap();
        start_scan(&restarted, &da).await.unwrap();
        catch_up(&restarted, &da).await.unwrap();
        let cursor = restarted.committer.cursor().await.unwrap();
        assert_eq!(cursor.height, 2);
        assert_eq!(cursor.block_hash, da.block_hash(2).await.unwrap().unwrap());
        assert!(restarted.journal.pending().unwrap().is_none());
        assert!(
            restarted
                .index
                .publication(&sigil(904).nullifier().0)
                .is_none()
        );
        assert!(
            restarted
                .committer
                .with_trail(|ledger| ledger.accepted_root(
                    &shielded_csv_core::ledger::sigil_log::SigilRecord::of(
                        &sigil(904),
                        shielded_csv_core::ledger::LedgerRef::genesis(),
                        test_publisher().public(),
                    )
                ))
                .await
                .is_none()
        );
    }
    std::fs::remove_dir_all(settings.vrpc.unwrap().data_dir.unwrap()).unwrap();
}
