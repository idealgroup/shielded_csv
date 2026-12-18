use shielded_csv_core::ledger::batch::Batch;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
struct Count;
static ACTIVE: AtomicBool = AtomicBool::new(false);
static LARGEST: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ACTIVE.load(Ordering::Relaxed) {
            LARGEST.fetch_max(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) }
    }
}
#[global_allocator]
static ALLOC: Count = Count;
#[test]
fn malformed_batch_does_not_reserve_from_an_untrusted_length() {
    // First ordinal, aggregate response, then the first block's length.
    let mut bytes = 1u64.to_le_bytes().to_vec();
    bytes.extend_from_slice(&[0; 32]);
    bytes.extend_from_slice(&u32::MAX.to_le_bytes());
    ACTIVE.store(true, Ordering::SeqCst);
    let result = Batch::decode(&bytes);
    ACTIVE.store(false, Ordering::SeqCst);
    assert!(result.is_none());
    assert!(
        LARGEST.load(Ordering::SeqCst) < 4096,
        "forty-four input bytes must not cause a multi-gigabyte allocation"
    );
}
