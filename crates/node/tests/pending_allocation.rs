//! The public pending reader must not load signed batch history. Measure the
//! actual production source after a real sequencer log survives a ledger reset.
use shielded_csv_core::ledger::{Ledger, LedgerConfig, Pruned, share};
use shielded_csv_core::parameters::{Consensus, Sequencing};
use shielded_csv_core::testing::{sigil, sigil_anchored, test_validator};
use shielded_csv_node::da::memory::MemoryDa;
use shielded_csv_node::explorer::pending_from;
use shielded_csv_node::publisher::{Publisher, PublisherConfig};
use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::Mutex;

struct Count;
static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}
#[global_allocator]
static ALLOC: Count = Count;

// Compact bodies must still exceed the allocation budget in total, and
// every sigil takes one of the test validator's receipt leaves.
const HISTORY_BATCHES: u128 = 16;
const SIGILS_PER_BATCH: u128 = 3;
const QUEUED: u128 = 150;
const MAX_PENDING_ALLOCATION: usize = 32 * 1024;

fn config(max_bundle_size: usize) -> PublisherConfig {
    PublisherConfig {
        max_bundle_size,
        max_queue: 10_000,
        uniqueness_window: 8,
        max_anchor_age: 8,
    }
}

fn sequencer(da: &MemoryDa, dir: &Path) -> Publisher<MemoryDa> {
    let ledger = share(Ledger::<Pruned>::new(LedgerConfig {
        consensus: Consensus::new(8, 8).with_sequencing(Sequencing::Validator),
        validator: Some(test_validator().service_key()),
        ..LedgerConfig::new(8)
    }));
    let mut publisher =
        // Blocks are as large as the queue's admission window needs; each
        // history block holds the `SIGILS_PER_BATCH` queued before it.
        Publisher::with_ledger(da.clone(), config(32), None, ledger)
            .sequencing_with(test_validator());
    publisher.persist(dir).unwrap();
    publisher
}

#[tokio::test]
async fn pending_is_queue_only_after_a_real_signed_history_is_orphaned_and_reopened() {
    let base = std::env::temp_dir().join(format!(
        "shielded-csv-pending-allocation-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("validator");
    let da = MemoryDa::default();
    da.mine(vec![]);
    let mut publisher = sequencer(&da, &dir);
    for batch in 0..HISTORY_BATCHES {
        let anchor = publisher.validator().lock().unwrap().tip();
        for offset in 0..SIGILS_PER_BATCH {
            publisher
                .submit(sigil_anchored(batch * SIGILS_PER_BATCH + offset, anchor))
                .unwrap();
        }
        publisher.sequence().unwrap();
        let handles = publisher.flush().await.unwrap();
        assert_eq!(handles.len(), 1);
        let handle = &handles[0];
        publisher
            .commit_block(
                handle.height,
                handle.hash,
                da.payloads(handle.height).unwrap(),
            )
            .unwrap();
    }
    let anchor = publisher.validator().lock().unwrap().tip();
    let expected: Vec<_> = (0..QUEUED)
        .map(|offset| sigil_anchored(HISTORY_BATCHES * SIGILS_PER_BATCH + offset, anchor))
        .collect();
    for queued in &expected {
        publisher.submit(*queued).unwrap();
    }
    drop(publisher);
    da.reorg(0);
    // A fresh ledger reconstructs its exact signed blocks and queue from the
    // retained publisher log. With no saved DA cursor, old landings are cleared.
    let publisher = sequencer(&da, &dir);
    assert_eq!(publisher.sequenced_count(), HISTORY_BATCHES as u64);
    let db = rusqlite::Connection::open(dir.join("publisher-index.sqlite")).unwrap();
    let (orphaned, body_bytes): (u64, usize) = db
        .query_row(
            "SELECT COUNT(*),SUM(length(body)) FROM batches WHERE ingested=1 AND on_chain=0",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(orphaned, HISTORY_BATCHES as u64);
    assert!(body_bytes > MAX_PENDING_ALLOCATION);
    drop(db);
    let shared = Arc::new(Mutex::new(publisher));
    let source = pending_from(shared.clone());
    ALLOCATED.store(0, Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    let pending = source().await;
    COUNTING.store(false, Ordering::SeqCst);
    let allocated = ALLOCATED.load(Ordering::SeqCst);
    assert!(
        allocated < MAX_PENDING_ALLOCATION,
        "a bounded pending response allocated {allocated} bytes from {body_bytes} bytes of orphaned history"
    );
    let pending = serde_json::to_value(pending).unwrap();
    assert_eq!(pending["queued_count"], QUEUED as u64);
    assert_eq!(
        pending["queued"],
        serde_json::json!(
            expected
                .iter()
                .take(100)
                .map(|s| s.nullifier().to_string())
                .collect::<Vec<_>>()
        )
    );
    assert!(pending["in_flight"].is_null());
    let publisher = shared.lock().await;
    ALLOCATED.store(0, Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    let unconfirmed = publisher.unconfirmed();
    COUNTING.store(false, Ordering::SeqCst);
    assert!(ALLOCATED.load(Ordering::SeqCst) < MAX_PENDING_ALLOCATION);
    assert_eq!(unconfirmed.queued.len(), QUEUED as usize);
    assert!(unconfirmed.in_flight.is_none());
    drop(publisher);
    drop(source);
    drop(shared);

    // Persisted L1 publishers still expose the exact in-flight bundle and its
    // handles, separately from queued sigils, and remove it after ingestion.
    let l1_da = MemoryDa::default();
    let mut l1 = Publisher::with_ledger(
        l1_da.clone(),
        config(2),
        shielded_csv_core::testing::test_publisher(),
        share(Ledger::<Pruned>::new(LedgerConfig {
            consensus: Consensus::new(8, 8),
            ..LedgerConfig::new(8)
        })),
    );
    l1.persist(&base.join("l1")).unwrap();
    for i in 1..=3 {
        l1.submit(sigil(i)).unwrap();
    }
    let handles = l1.flush().await.unwrap();
    let bundles = l1.in_flight_bundles();
    let l1 = Arc::new(Mutex::new(l1));
    let source = pending_from(l1.clone());
    let pending = serde_json::to_value(source().await).unwrap();
    assert_eq!(pending["queued_count"], 0);
    assert_eq!(pending["queued"], serde_json::json!([]));
    assert_eq!(
        pending["additional_in_flight"],
        serde_json::json!([{
            "id": hex::encode(bundles[1].id()),
            "txids": [handles[1]],
            "nullifiers": [sigil(3).nullifier().to_string()],
            "expired": [],
        }])
    );
    assert_eq!(pending["in_flight"]["id"], hex::encode(bundles[0].id()));
    assert_ne!(bundles[0].id(), bundles[1].id());
    assert_eq!(
        pending["in_flight"]["txids"],
        serde_json::json!([handles[0]])
    );
    // A bundle lists its nullifiers in its own order, not submission order.
    let mut nullifiers: Vec<String> =
        serde_json::from_value(pending["in_flight"]["nullifiers"].clone()).unwrap();
    nullifiers.sort();
    let mut expected = [1, 2].map(|i| sigil(i).nullifier().to_string());
    expected.sort();
    assert_eq!(nullifiers, expected);
    let handle = &handles[0];
    l1.lock()
        .await
        .commit_block(
            handle.height,
            handle.hash,
            l1_da.payloads(handle.height).unwrap(),
        )
        .unwrap();
    let pending = serde_json::to_value(source().await).unwrap();
    assert_eq!(
        pending["in_flight"]["txids"],
        serde_json::json!([handles[1]])
    );
    assert_eq!(pending["additional_in_flight"], serde_json::json!([]));
    drop(source);
    drop(l1);
    std::fs::remove_dir_all(base).unwrap();
}
