//! The preview's thread allocates nothing once warm: after a few previews are out (the encoder's
//! work areas grown), ten more published to a subscribed viewer allocate nothing on it.
//!
//! Its own binary with one test: allocations are counted on every thread named `styx-preview`,
//! and the other binary's tests run their own.

#![cfg(target_os = "linux")]

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use orion::{Address, Orion};

use common::orion::{comm_core, feed, setup, wait_until};

// Allocations are counted on the preview's thread (named `styx-preview`), so its steady state
// can be asserted.
thread_local! {
    static PREVIEW_THREAD: Cell<u8> = const { Cell::new(0) };
    static IN_ALLOC: Cell<bool> = const { Cell::new(false) };
}
static PREVIEW_ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

fn on_preview_thread() -> bool {
    PREVIEW_THREAD
        .try_with(|state| {
            if state.get() == 0 {
                // Looked up once per thread, with this counter off while it runs.
                let named = IN_ALLOC.try_with(|busy| {
                    busy.set(true);
                    let named = thread::current().name() == Some("styx-preview");
                    busy.set(false);
                    named
                });
                state.set(if named.unwrap_or(false) { 1 } else { 2 });
            }
            state.get() == 1
        })
        .unwrap_or(false)
}

fn count() {
    if IN_ALLOC.try_with(Cell::get).unwrap_or(true) {
        return;
    }
    if on_preview_thread() {
        PREVIEW_ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
    }
}

struct Counting;

// SAFETY: every call forwards to the system allocator with the same arguments; the only addition
// is a count kept in const-initialised thread-locals and an atomic, which do not allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the caller upholds GlobalAlloc's contract for `layout`; forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from this allocator with `layout`; forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count();
        // SAFETY: `ptr` and `layout` are the caller's, and `new_size` is the caller's; forwarded.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn publishing_to_a_viewer_allocates_nothing_once_warm() {
    let dir = tempfile::tempdir().expect("dir");
    let socket = dir.path().join("orion.sock");
    let (started, _stop) = comm_core(socket.clone());
    started.recv().expect("the comm core starts");
    let (mut producer, mut reader, preview) = setup(&socket, "camera0.preview", 64 * 1024);
    let viewer = Orion::connect(&Address::Local(socket.clone()), "viewer").expect("viewer");
    let mut subscriber = viewer.subscribe("camera0.preview").expect("subscribe");
    let mut id = 0;
    wait_until("warm", || {
        id += 1;
        feed(&mut producer, &mut reader, &preview, id);
        let _ = subscriber.wait(Duration::from_millis(5));
        preview.stats().published >= 5
    });
    let before = (
        PREVIEW_ALLOCATIONS.load(Ordering::Relaxed),
        preview.stats().published,
    );
    wait_until("ten more previews", || {
        id += 1;
        feed(&mut producer, &mut reader, &preview, id);
        let _ = subscriber.wait(Duration::from_millis(5));
        preview.stats().published >= before.1 + 10
    });
    assert!(
        before.0 > 0,
        "the count sees the preview's thread: its start makes the planes and the sample buffer"
    );
    let allocations = PREVIEW_ALLOCATIONS.load(Ordering::Relaxed) - before.0;
    assert_eq!(
        allocations, 0,
        "allocations on the preview's thread over ten previews"
    );
}
