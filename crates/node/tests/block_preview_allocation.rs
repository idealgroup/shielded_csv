//! Validating a carried block must allocate for its changes, not copy every
//! nullifier still in the uniqueness window. Exercise the production ledger
//! acceptance path for both a mismatching body and the valid signed block.
use glass_core::ledger::batch::CarriedBlock;
use glass_core::ledger::{BlockViolation, Ledger, LedgerConfig, Pruned};
use glass_core::parameters::{Consensus, Sequencing};
use glass_core::testing::{rebundled, sigil, sigil_anchored, test_publisher, test_validator};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCATED.fetch_add(size, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOC: Count = Count;

fn measured<T>(run: impl FnOnce() -> T) -> (T, usize) {
    ALLOCATED.store(0, Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    let result = run();
    COUNTING.store(false, Ordering::SeqCst);
    (result, ALLOCATED.load(Ordering::SeqCst))
}

fn validate_one_sigil(live: u128) -> (usize, usize) {
    let publisher = test_publisher();
    let validator = test_validator();
    let config = LedgerConfig {
        consensus: Consensus::new(8, 8).with_sequencing(Sequencing::Validator),
        publisher: Some(publisher.public()),
        validator: Some(validator.public()),
        ..LedgerConfig::new(16)
    };
    let mut source = Ledger::<Pruned>::new(config);
    let initial: Vec<_> = (1..=live).map(sigil).collect();
    let first = source
        .sequence_block(&publisher, &initial, &validator)
        .unwrap();
    assert_eq!(first.sigils.len(), live as usize);
    let mut follower = Ledger::<Pruned>::new(config);
    follower.apply_block(&CarriedBlock::from(&first)).unwrap();
    let before = follower.root();
    let next = source
        .sequence_block(&publisher, &[sigil_anchored(live + 1, before)], &validator)
        .unwrap();

    // Copy the authentic next-root signature onto another valid sigil. The
    // body must be refused without changing the live ledger or copying it.
    let wrong = CarriedBlock::from(&rebundled(&next, vec![sigil_anchored(live + 2, before)]));
    let (refused, rejected_bytes) = measured(|| follower.apply_block(&wrong));
    assert!(matches!(refused, Err(BlockViolation::WrongRoot(_))));
    assert_eq!(follower.root(), before);
    assert_eq!(follower.history_leaf_count(), 2);

    let next = CarriedBlock::from(&next);
    let (accepted, accepted_bytes) = measured(|| follower.apply_block(&next));
    accepted.unwrap();
    assert_eq!(follower.root(), source.root());
    assert_eq!(follower.history_leaf_count(), 3);
    (rejected_bytes, accepted_bytes)
}

#[test]
fn one_sigil_block_validation_does_not_copy_the_live_window() {
    // Bound changed-key proof construction and ordinary acceptance allocations
    // independently of the number of unchanged leaves in the live window.
    const MAX_ONE_SIGIL_ALLOCATION: usize = 512 * 1024;
    const MAX_WINDOW_GROWTH: usize = 64 * 1024;
    let small = validate_one_sigil(128);
    let large = validate_one_sigil(2_000);
    for (name, (small, large)) in [
        ("rejected", (small.0, large.0)),
        ("accepted", (small.1, large.1)),
    ] {
        assert!(
            large < MAX_ONE_SIGIL_ALLOCATION,
            "{name} one-sigil block allocated {large} bytes with 2,000 live nullifiers"
        );
        assert!(
            large <= small + MAX_WINDOW_GROWTH,
            "{name} one-sigil block allocation grew from {small} to {large} with its live window"
        );
    }
}
