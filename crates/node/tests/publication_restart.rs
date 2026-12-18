use shielded_csv_core::ledger::{Ledger, LedgerConfig, Pruned, share};
use shielded_csv_core::parameters::{Consensus, Sequencing};
use shielded_csv_core::testing::{sigil, test_validator};
use shielded_csv_node::da::{NullifierDa, memory::MemoryDa};
use shielded_csv_node::publisher::{Posting, Publisher, PublisherConfig};
use std::path::Path;

fn open(da: &MemoryDa, dir: &Path) -> Publisher<MemoryDa> {
    let ledger = share(
        Ledger::<Pruned>::open(
            LedgerConfig {
                consensus: Consensus::new(8, 8).with_sequencing(Sequencing::Validator),
                validator: Some(test_validator().service_key()),
                scan_start_height: Some(0),
                ..LedgerConfig::new(8)
            },
            dir.into(),
        )
        .unwrap(),
    );
    let mut p = Publisher::with_ledger(
        da.clone(),
        PublisherConfig {
            max_bundle_size: 8,
            max_queue: 100,
            uniqueness_window: 8,
            max_anchor_age: 8,
        },
        None,
        ledger,
    )
    .sequencing_with(test_validator());
    p.persist(dir).unwrap();
    p
}
#[tokio::test]
async fn reset_after_deep_reorg_republishes_orphaned_signed_batch() {
    let base =
        std::env::temp_dir().join(format!("shielded-csv-restart-reset-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("archive");
    let da = MemoryDa::default();
    da.mine(vec![]);
    let mut p = open(&da, &dir);
    p.submit(sigil(1)).unwrap();
    p.sequence().unwrap();
    assert_eq!(p.flush().await.unwrap().len(), 1);
    let payloads = da.payloads(1).unwrap();
    p.commit_block(1, da.block_hash(1).await.unwrap().unwrap(), &payloads)
        .unwrap();
    assert!(matches!(
        p.sequenced_blocks(None, 1)[0].posting,
        Posting::Landed { height: 1, .. }
    ));
    drop(p);
    da.reorg(0);
    for _ in 0..30 {
        da.mine(vec![]);
    }
    // Reset the ledger while the node is stopped: every file but the
    // queue, the signed-block log and the DA publication records moves
    // aside, and those three stay in place.
    let backup = base.join("backup");
    std::fs::create_dir_all(&backup).unwrap();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_owned();
        if !matches!(
            name.to_str(),
            Some("queue.bin" | "bundles.jsonl" | "da-publications.json")
        ) {
            std::fs::rename(&path, backup.join(name)).unwrap();
        }
    }
    let mut p = open(&da, &dir);
    for height in 0..=30 {
        p.commit_block(
            height,
            da.block_hash(height).await.unwrap().unwrap(),
            da.payloads(height).unwrap(),
        )
        .unwrap();
    }
    assert_eq!(
        p.flush().await.unwrap().len(),
        1,
        "orphaned signed batch must be reposted after full rebuild"
    );
    std::fs::remove_dir_all(base).unwrap();
}
#[tokio::test]
async fn landing_logged_before_checkpoint_is_revalidated_on_restart() {
    use std::io::Write;
    let base =
        std::env::temp_dir().join(format!("shielded-csv-restart-crash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("archive");
    let da = MemoryDa::default();
    da.mine(vec![]);
    let mut p = open(&da, &dir);
    p.commit_block(
        0,
        da.block_hash(0).await.unwrap().unwrap(),
        da.payloads(0).unwrap(),
    )
    .unwrap();
    p.submit(sigil(1)).unwrap();
    p.sequence().unwrap();
    assert_eq!(p.flush().await.unwrap().len(), 1);
    let bid = hex::encode(shielded_csv_core::hash::hash(
        shielded_csv_core::hash::Untagged,
        &[&da.payloads(1).unwrap()[0]],
    ));
    drop(p);
    // A crash after note_landings syncs its events, before ledger commit.
    let mut log = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("bundles.jsonl"))
        .unwrap();
    for event in [
        serde_json::json!({"event":"landed","bid":bid,"height":1}),
        serde_json::json!({"event":"ingested","bid":bid}),
    ] {
        writeln!(&mut log, "{event}").unwrap();
    }
    log.sync_all().unwrap();
    drop(log);
    da.reorg(0);
    da.mine(vec![]);
    let mut p = open(&da, &dir);
    assert_eq!(p.cursor().unwrap().height, 0);
    p.commit_block(
        1,
        da.block_hash(1).await.unwrap().unwrap(),
        da.payloads(1).unwrap(),
    )
    .unwrap();
    assert_eq!(
        p.flush().await.unwrap().len(),
        1,
        "uncheckpointed orphan landing must not suppress repost"
    );
    std::fs::remove_dir_all(base).unwrap();
}
