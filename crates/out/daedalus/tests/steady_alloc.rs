//! Making frames allocates nothing in steady state: a frame made anew or refilled through
//! `try_reclaim`, and a paired frame read through `second()`.
//!
//! A process of its own (its own `[[test]]`): the counting allocator is the process's, and a
//! frame's handle takes its owner from a process-wide free list. Beside other tests that list is
//! shared: one of them takes the owner this test just gave back, and this test's next frame
//! allocates a new one (DEV-ROUND-1 follow-up: 7 of 10 runs of the shared binary counted 1 or 2).
//! The tests here run one at a time ([`alone`]), so each finds the list as it left it.
#![cfg(all(feature = "daedalus", target_os = "linux"))]

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::{Mutex, MutexGuard, PoisonError};

use styx_daedalus::StyxFrame;
use styx_frame::FramePool;

/// Held for a whole test: the tests of this process run one at a time.
fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Counting;

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

// SAFETY: forwards every call to `System` unchanged; it only counts this thread's allocations.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        // SAFETY: the caller's contract for `alloc` is passed on as it is.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        // SAFETY: as for `alloc`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        // SAFETY: as for `alloc`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: as for `alloc`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

fn allocations() -> u64 {
    ALLOCATIONS.with(Cell::get)
}

#[test]
fn making_frames_allocates_nothing_in_steady_state() {
    let _alone = alone();
    const FRAMES: u64 = 64;
    let pool: FramePool<()> = FramePool::host(2, support::SIZE).unwrap();
    let entry = support::entry(0);
    let make = |id: u64| {
        let mut entry = entry;
        entry.id = id;
        let lease = pool.acquire(entry).unwrap();
        let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
        let share = frame.shared().clone();
        std::hint::black_box((frame.entry(), frame.buffer(), frame.bytes().is_some()));
        drop(frame);
        drop(share);
    };
    for id in 0..8 {
        make(id);
    }
    let before = allocations();
    for id in 0..FRAMES {
        make(id);
    }
    let made = allocations() - before;
    // The handle's owner is recycled and its record is Daedalus's pooled one.
    assert_eq!(made, 0, "{made} allocations for {FRAMES} frames");
}

#[test]
fn a_refilled_output_frame_allocates_nothing_in_steady_state() {
    let _alone = alone();
    const FRAMES: u64 = 64;
    let pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let lease = pool.acquire(support::entry(0)).unwrap();
    let mut out = Some(StyxFrame::from_lease(lease, pool.buffer_size()).unwrap());
    // One tick of a producer that keeps one output frame: takes it back once the graph let it go,
    // refills it, and hands it on again; the graph's holder reads it and lets go.
    let mut tick = |id: u64| {
        let frame = out.take().unwrap();
        let mut lease = frame
            .try_reclaim::<()>()
            .expect("the producer's frame alone");
        let mut entry = *lease.entry();
        entry.id = id;
        lease.set_entry(entry).unwrap();
        lease.write().unwrap().bytes()[0] = id as u8;
        let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
        let reader = frame.shared().clone();
        std::hint::black_box((frame.entry(), frame.bytes().map(|b| b[0])));
        drop(reader);
        out = Some(frame);
    };
    for id in 0..8 {
        tick(id);
    }
    let before = allocations();
    for id in 8..8 + FRAMES {
        tick(id);
    }
    let made = allocations() - before;
    assert_eq!(made, 0, "{made} allocations for {FRAMES} refills");
}

#[test]
fn pairing_and_reading_second_allocates_nothing_in_steady_state() {
    let _alone = alone();
    let pool0: FramePool<()> = FramePool::host(4, support::SIZE).unwrap();
    let pool1: FramePool<()> = FramePool::host(4, support::SIZE).unwrap();

    // Warm the recycled owner pool and Daedalus's pooled records.
    let warmed: Vec<StyxFrame> = (0..4u64)
        .map(|id| {
            let s =
                StyxFrame::from_lease(pool1.acquire(support::entry(id)).unwrap(), support::SIZE)
                    .unwrap();
            StyxFrame::from_lease_with_second(
                pool0.acquire(support::entry(id)).unwrap(),
                support::SIZE,
                Some(s),
            )
            .unwrap()
        })
        .collect();
    for f in &warmed {
        let got = f.second().expect("companion");
        assert_eq!(got.id(), f.id());
    }
    drop(warmed);

    let before = allocations();
    for id in 10..60u64 {
        let s = StyxFrame::from_lease(pool1.acquire(support::entry(id)).unwrap(), support::SIZE)
            .unwrap();
        let f = StyxFrame::from_lease_with_second(
            pool0.acquire(support::entry(id)).unwrap(),
            support::SIZE,
            Some(s),
        )
        .unwrap();
        let got = f.second().expect("companion");
        assert_eq!(got.id(), id);
        drop(got);
        drop(f);
    }
    assert_eq!(
        allocations() - before,
        0,
        "pairing and reading second() allocates nothing in steady state"
    );
}
