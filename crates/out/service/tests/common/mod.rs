//! Shared counting global allocator and process-state helpers for the consolidated `styx-service`
//! integration test binary (`tests/all.rs`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::backtrace::Backtrace;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
    static ISP_THREAD: Cell<u8> = const { Cell::new(0) };
    static IN_ALLOC: Cell<bool> = const { Cell::new(false) };
}

static ISP_TRACKING: AtomicBool = AtomicBool::new(false);
static ISP_ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static RECORD: AtomicBool = AtomicBool::new(false);
static FRAME_INDEX: AtomicU64 = AtomicU64::new(0);
static RECORDED: Mutex<Vec<Recorded>> = Mutex::new(Vec::new());
static ISP_TEST_LOCK: Mutex<()> = Mutex::new(());

pub struct Recorded {
    pub what: &'static str,
    pub size: usize,
    pub frame: u64,
    pub backtrace: Backtrace,
}

fn on_isp_thread() -> bool {
    ISP_THREAD
        .try_with(|state| {
            if state.get() == 0 {
                let named = IN_ALLOC
                    .try_with(|busy| {
                        busy.set(true);
                        let is_isp = std::thread::current()
                            .name()
                            .is_some_and(|n| n.starts_with("styx-isp:"));
                        busy.set(false);
                        is_isp
                    })
                    .unwrap_or(false);
                state.set(if named { 1 } else { 2 });
            }
            state.get() == 1
        })
        .unwrap_or(false)
}

fn record(what: &'static str, size: usize) {
    let _ = IN_ALLOC.try_with(|busy| {
        busy.set(true);
        let entry = Recorded {
            what,
            size,
            frame: FRAME_INDEX.load(Ordering::Relaxed),
            backtrace: Backtrace::force_capture(),
        };
        RECORDED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
        busy.set(false);
    });
}

fn count(what: &'static str, size: usize) {
    let _ = ALLOCATIONS.try_with(|c| c.set(c.get() + 1));
    if !ISP_TRACKING.load(Ordering::Relaxed) {
        return;
    }
    if IN_ALLOC.try_with(Cell::get).unwrap_or(true) {
        return;
    }
    if on_isp_thread() {
        ISP_ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        if RECORD.load(Ordering::Relaxed) {
            record(what, size);
        }
    }
}

struct Counting;

// SAFETY: every call forwards to the system allocator with the same arguments; additions only
// touch const-initialised thread-locals and atomics, or record under `IN_ALLOC` so internal
// allocations bypass `count` and go directly to `System`.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count("alloc", layout.size());
        // SAFETY: the caller upholds GlobalAlloc's contract for `layout`; forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from this allocator with `layout`; forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count("realloc", new_size);
        // SAFETY: `ptr` and `layout` are the caller's, and `new_size` is the caller's; forwarded.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count("alloc_zeroed", layout.size());
        // SAFETY: as for `alloc`.
        unsafe { System.alloc_zeroed(layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Allocations made on the calling thread since thread start.
pub fn allocations() -> u64 {
    ALLOCATIONS.try_with(Cell::get).unwrap_or(0)
}

/// Serializes tests that observe process-wide `styx-isp:*` allocations or `PISP_BE_INPUT`
/// counters under multi-threaded `cargo test` (no-op contention under `nextest`).
pub struct IspTestGuard {
    track: bool,
    _lock: MutexGuard<'static, ()>,
}

impl Drop for IspTestGuard {
    fn drop(&mut self) {
        if self.track {
            RECORD.store(false, Ordering::Relaxed);
            ISP_TRACKING.store(false, Ordering::Relaxed);
        }
    }
}

pub fn track_isp_allocations() -> IspTestGuard {
    let lock = ISP_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    RECORD.store(false, Ordering::Relaxed);
    ISP_TRACKING.store(true, Ordering::Relaxed);
    IspTestGuard {
        track: true,
        _lock: lock,
    }
}

pub fn isp_exclusive() -> IspTestGuard {
    let lock = ISP_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    IspTestGuard {
        track: false,
        _lock: lock,
    }
}

pub fn isp_allocations() -> u64 {
    ISP_ALLOCATIONS.load(Ordering::Relaxed)
}

pub fn clear_recorded() {
    RECORDED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

pub fn set_frame_index(frame: u64) {
    FRAME_INDEX.store(frame, Ordering::Relaxed);
}

pub fn set_record(on: bool) {
    RECORD.store(on, Ordering::Relaxed);
}

pub fn recorded_allocations() -> MutexGuard<'static, Vec<Recorded>> {
    RECORDED.lock().unwrap_or_else(PoisonError::into_inner)
}
