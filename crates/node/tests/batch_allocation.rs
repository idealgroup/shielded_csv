use glass_core::ledger::batch::Batch;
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
fn malformed_batch_header_does_not_reserve_from_untrusted_count() {
    ACTIVE.store(true, Ordering::SeqCst);
    let result = Batch::decode(&[0xc2, 0xff, 0xff]);
    ACTIVE.store(false, Ordering::SeqCst);
    assert!(result.is_none());
    assert!(
        LARGEST.load(Ordering::SeqCst) < 4096,
        "three input bytes must not cause a multi-megabyte allocation"
    );
}
