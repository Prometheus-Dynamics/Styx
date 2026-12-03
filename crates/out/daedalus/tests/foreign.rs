//! A Styx frame as a foreign value: interface `styx:frame` v2. Its records are pinned, a handle of
//! another interface is refused naming both, a frame read through the table is the lease's own
//! (descriptor, offset, planes, bytes; nothing copied), the buffer goes back on the last release
//! and only then, making frames allocates nothing in steady state (refilled through
//! `try_reclaim` or acquired anew), and each frame of a buffer has a generation of its own.
#![cfg(all(feature = "daedalus", target_os = "linux"))]

use crate::support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::ffi::c_void;
use std::mem::{align_of, offset_of, size_of};
use std::os::fd::AsRawFd;
use std::sync::Arc;

use daedalus_abi::{ForeignHandle, ProvideForeign, SharedForeign, foreign_interface};
use styx_controls::FrameMetadata;
use styx_daedalus::{
    FRAME_VERSION, FrameBufferC, FrameEntryC, FrameInterface, FramePlaneC, FrameTable, MAX_PLANES,
    MEMORY_DMABUF, MEMORY_HOST, SECOND_FRAME_VERSION, SecondFrameTable, StyxFrame,
};
use styx_frame::FramePool;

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
fn the_records_keep_their_layout() {
    // A change here is a change to the interface: bump FRAME_VERSION with it.
    assert_eq!(FRAME_VERSION, 2);
    assert_eq!(MAX_PLANES, 3);

    assert_eq!(size_of::<FramePlaneC>(), 24);
    assert_eq!(align_of::<FramePlaneC>(), 8);
    assert_eq!(offset_of!(FramePlaneC, offset), 0);
    assert_eq!(offset_of!(FramePlaneC, stride), 8);
    assert_eq!(offset_of!(FramePlaneC, len), 16);

    assert_eq!(size_of::<FrameEntryC>(), 40 + 3 * 24);
    assert_eq!(align_of::<FrameEntryC>(), 8);
    assert_eq!(offset_of!(FrameEntryC, id), 0);
    assert_eq!(offset_of!(FrameEntryC, timestamp_ns), 8);
    assert_eq!(offset_of!(FrameEntryC, generation), 16);
    assert_eq!(offset_of!(FrameEntryC, fourcc), 24);
    assert_eq!(offset_of!(FrameEntryC, width), 28);
    assert_eq!(offset_of!(FrameEntryC, height), 32);
    assert_eq!(offset_of!(FrameEntryC, planes), 36);
    assert_eq!(offset_of!(FrameEntryC, plane), 40);

    assert_eq!(size_of::<FrameBufferC>(), 40);
    assert_eq!(align_of::<FrameBufferC>(), 8);
    assert_eq!(offset_of!(FrameBufferC, fd), 0);
    assert_eq!(offset_of!(FrameBufferC, kind), 4);

    assert_eq!(SECOND_FRAME_VERSION, 1);
    assert_eq!(size_of::<SecondFrameTable>(), size_of::<usize>());
    assert_eq!(offset_of!(FrameBufferC, read_only), 8);
    assert_eq!(offset_of!(FrameBufferC, reserved), 12);
    assert_eq!(offset_of!(FrameBufferC, offset), 16);
    assert_eq!(offset_of!(FrameBufferC, len), 24);
    assert_eq!(offset_of!(FrameBufferC, import_len), 32);

    assert_eq!(size_of::<FrameTable>(), 4 * size_of::<usize>());
}

// The same key at another version, as a build with an older Styx would name it.
foreign_interface! {
    pub interface FrameV1("styx:frame", version = 1);
    pub struct FrameV1Table {
        pub entry: unsafe extern "C" fn(*const c_void, *mut FrameEntryC),
    }
}

// Another interface altogether.
foreign_interface! {
    pub interface Other("test:other", version = 1);
    pub struct OtherTable {
        pub nothing: unsafe extern "C" fn(*const c_void),
    }
}

struct Nothing;

unsafe extern "C" fn nothing(_: *const c_void) {}

static OTHER: OtherTable = OtherTable { nothing };

// SAFETY: `nothing` reads nothing.
unsafe impl ProvideForeign<Other> for Nothing {
    fn vtable() -> &'static OtherTable {
        &OTHER
    }
}

#[test]
fn a_frame_is_viewed_by_its_key_and_version_and_another_is_refused_naming_both() {
    let pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let lease = pool.acquire(support::entry(4)).unwrap();
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();

    let handle = frame.shared().handle();
    assert_eq!(
        handle.interface().key(),
        "daedalus:interfaces",
        "a set: styx:frame, daedalus:dmabuf and daedalus:bytes"
    );
    assert!(handle.view::<FrameInterface>().is_ok());

    let Err(refused) = handle.view::<FrameV1>() else {
        panic!("version 1 is not version 2");
    };
    let text = refused.to_string();
    assert!(
        text.contains("`styx:frame` v1") && text.contains("`daedalus:interfaces` v1"),
        "the wanted interface and the handle's named: {text}"
    );

    let other = SharedForeign::new(ForeignHandle::from_arc::<Nothing, Other>(Arc::new(Nothing)));
    let Err(refused) = StyxFrame::checked(other) else {
        panic!("not a frame");
    };
    let text = refused.to_string();
    assert!(
        text.contains("styx:frame") && text.contains("test:other"),
        "{text}"
    );
}

#[test]
fn a_frame_read_through_the_table_is_the_leases_own() {
    let Some(pool) = support::dma_pool(1) else {
        return;
    };
    let mut lease = pool.acquire(support::entry(9)).unwrap();
    lease.write().unwrap().bytes().fill(0x6b);
    let entry = *lease.entry();
    let fd = lease.memory().fd().unwrap().as_raw_fd();
    let mapped = lease.memory().cpu_ptr().unwrap().as_ptr().cast_const();
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();

    let got = frame.entry();
    assert_eq!(got.id, 9);
    assert_eq!(got.timestamp_ns, 1_009);
    assert_eq!(got.fourcc, entry.format.code.to_u32());
    assert_eq!((got.width, got.height), (64, 64));
    assert_eq!(got.planes as usize, entry.layouts.iter().count());
    for (plane, layout) in got.plane.iter().zip(entry.layouts.iter()) {
        assert_eq!(plane.offset, layout.offset as u64);
        assert_eq!(plane.stride, layout.stride as u64);
        assert_eq!(plane.len, layout.len as u64);
    }

    let buffer = frame.buffer();
    assert_eq!(buffer.kind, MEMORY_DMABUF);
    assert_eq!(buffer.fd, fd, "the lease's own descriptor, not a dup");
    assert_eq!(buffer.offset, 0);
    assert_eq!(buffer.import_len, 4096 + 256);

    let bytes = frame.bytes().expect("mapped here");
    assert_eq!(bytes.as_ptr(), mapped, "the lease's mapping, not a copy");
    assert!(bytes.iter().all(|&b| b == 0x6b));

    let lease = frame.lease().expect("this build made it");
    let read = lease.read().expect("a CPU read");
    assert_eq!(
        read.bytes().as_ptr(),
        mapped,
        "the lease reads the same bytes"
    );
}

#[test]
fn the_buffer_goes_back_on_the_last_release_and_only_then() {
    let pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let lease = pool.acquire(support::entry(1)).unwrap();
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
    assert_eq!(
        frame.holders(),
        1,
        "the typed lease gave its count to the frame"
    );

    let handles: Vec<SharedForeign> = (0..4).map(|_| frame.shared().clone()).collect();
    assert_eq!(
        frame.holders(),
        1,
        "a handle's count is the handle's, not the buffer's"
    );
    drop(frame);
    for handle in handles {
        assert!(!pool.is_free(0), "a handle still holds the frame");
        drop(handle);
    }
    assert!(pool.is_free(0), "the last release gave the buffer back");

    let again = pool
        .acquire(support::entry(2))
        .expect("the buffer is free once");
    assert!(pool.acquire(support::entry(3)).is_err(), "and only once");
    drop(again);
}

#[test]
fn a_frame_carries_its_metadata_through_the_table() {
    let pool: FramePool<FrameMetadata> = FramePool::host(1, support::SIZE).unwrap();
    let mut lease = pool.acquire(support::entry(5)).unwrap();
    let meta = lease.meta_mut().unwrap();
    meta.exposure_us = 8_000;
    meta.achieved_fps_milli = 60_000;
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();

    let mut blob = [0_u8; styx_controls::WIRE_BYTES];
    assert_eq!(frame.meta(&mut blob), styx_controls::WIRE_BYTES);
    let back = FrameMetadata::from_bytes(&blob).expect("the wire form");
    assert_eq!(back.exposure_us, 8_000);
    assert_eq!(back.achieved_fps_milli, 60_000);
    assert_eq!(frame.meta(&mut [0_u8; 8]), 0, "too short: nothing written");

    let plain: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let frame =
        StyxFrame::from_lease(plain.acquire(support::entry(6)).unwrap(), support::SIZE).unwrap();
    assert_eq!(
        frame.meta(&mut blob),
        0,
        "a frame with no metadata has none"
    );
}

/// A handle of another build: its own table, which reads the frame it wraps only through
/// `styx:frame`, as a plugin's would.
struct Relay(StyxFrame);

unsafe extern "C" fn relay_entry(data: *const c_void, out: *mut FrameEntryC) {
    // SAFETY: `data` is the handle's `Relay`, alive while the handle is held.
    let relay = unsafe { &*data.cast::<Relay>() };
    // SAFETY: the caller's record to write.
    unsafe { out.write(relay.0.entry()) }
}

unsafe extern "C" fn relay_buffer(data: *const c_void, out: *mut FrameBufferC) {
    // SAFETY: as for `relay_entry`.
    let relay = unsafe { &*data.cast::<Relay>() };
    // SAFETY: as for `relay_entry`.
    unsafe { out.write(relay.0.buffer()) }
}

unsafe extern "C" fn relay_bytes(data: *const c_void, len: *mut u64) -> *const u8 {
    // SAFETY: as for `relay_entry`.
    let relay = unsafe { &*data.cast::<Relay>() };
    let (ptr, n) = relay
        .0
        .bytes()
        .map_or((std::ptr::null(), 0), |b| (b.as_ptr(), b.len() as u64));
    // SAFETY: the caller's length to write.
    unsafe { len.write(n) };
    ptr
}

unsafe extern "C" fn relay_meta(data: *const c_void, out: *mut u8, cap: u64) -> u64 {
    // SAFETY: as for `relay_entry`.
    let relay = unsafe { &*data.cast::<Relay>() };
    // SAFETY: the caller lends `cap` writable bytes at `out`.
    let out = unsafe { std::slice::from_raw_parts_mut(out, cap as usize) };
    relay.0.meta(out) as u64
}

static RELAY: FrameTable = FrameTable {
    entry: relay_entry,
    buffer: relay_buffer,
    bytes: relay_bytes,
    meta: relay_meta,
};

// SAFETY: each function reads the handle's `Relay`, made from an `Arc<Relay>`.
unsafe impl ProvideForeign<FrameInterface> for Relay {
    fn vtable() -> &'static FrameTable {
        &RELAY
    }
}

#[test]
fn a_frame_of_another_build_is_read_through_its_table_with_no_lease() {
    let pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let mut lease = pool.acquire(support::entry(8)).unwrap();
    lease.write().unwrap().bytes().fill(0x21);
    let ours = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
    let handle = ForeignHandle::from_arc::<Relay, FrameInterface>(Arc::new(Relay(ours)));
    let theirs = StyxFrame::checked(SharedForeign::new(handle)).expect("a styx:frame");

    assert!(
        theirs.lease().is_none(),
        "another build's frame is not this build's lease"
    );
    assert_eq!(theirs.id(), 8);
    assert_eq!(theirs.buffer().kind, MEMORY_HOST);
    assert!(theirs.bytes().unwrap().iter().all(|&b| b == 0x21));
    assert_eq!(
        theirs.holders(),
        0,
        "the count is the other build's to know"
    );

    drop(theirs);
    assert!(
        pool.is_free(0),
        "the relay let the frame go with its handle"
    );
}

#[test]
fn making_frames_allocates_nothing_in_steady_state() {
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
fn a_frame_is_reclaimed_only_from_its_only_holder() {
    let pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let lease = pool.acquire(support::entry(1)).unwrap();
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();

    // Another value on the record.
    let other = frame.clone();
    let frame = frame
        .try_reclaim::<()>()
        .expect_err("another value holds it");
    drop(other);
    // Another count on the handle, outside a record.
    let handle = frame.handle();
    let frame = frame
        .try_reclaim::<()>()
        .expect_err("another handle holds it");
    drop(handle);
    // Another lease on the buffer.
    let lease = frame.lease().unwrap().share();
    let frame = frame
        .try_reclaim::<()>()
        .expect_err("another lease shares the buffer");
    drop(lease);
    // Another metadata type.
    let frame = frame.try_reclaim::<u32>().expect_err("its metadata is ()");

    let generation = frame.generation();
    let mut lease = frame.try_reclaim::<()>().expect("the only holder");
    assert!(lease.is_sole_owner() && lease.write().is_some(), "writable");
    assert!(
        lease.generation() > generation,
        "a reclaimed frame is a new frame"
    );
    assert!(
        pool.acquire(support::entry(2)).is_err(),
        "the buffer stayed out"
    );
    drop(lease);
    assert!(pool.is_free(0));
}

#[test]
fn each_acquire_of_a_buffer_is_a_frame_of_its_own_generation() {
    let pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let first =
        StyxFrame::from_lease(pool.acquire(support::entry(5)).unwrap(), support::SIZE).unwrap();
    let generation = first.generation();
    assert_ne!(generation, 0);
    // One frame, the same generation everywhere: its lease, a clone, a plugin's read of the
    // table (`FrameEntryC`).
    assert_eq!(first.lease().unwrap().generation(), generation);
    assert_eq!(first.clone().generation(), generation);
    assert_eq!(
        StyxFrame::checked(first.shared().clone())
            .unwrap()
            .entry()
            .generation,
        generation
    );
    drop(first);

    // The same buffer, entry and owner again: the id, the timestamp and the buffer's address
    // repeat, the generation does not.
    let second =
        StyxFrame::from_lease(pool.acquire(support::entry(5)).unwrap(), support::SIZE).unwrap();
    assert_eq!(second.buffer_index(), Some(0));
    assert_eq!(second.id(), 5);
    assert!(
        second.generation() > generation,
        "{} after {generation}",
        second.generation()
    );
}

#[test]
fn a_frames_handle_lends_its_dma_buf_or_its_bytes_through_daedalus_interfaces() {
    use daedalus_dmabuf::{LentMemory, lent_bytes, lent_dmabuf, lent_memory};

    // A host frame lends no dma-buf (`NO_DMABUF`), and its bytes in place.
    let pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let mut lease = pool.acquire(support::entry(3)).unwrap();
    lease.write().unwrap().bytes().fill(0x44);
    let mapped = lease.memory().cpu_ptr().unwrap().as_ptr().cast_const();
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
    let handle = frame.shared().handle();
    assert!(
        matches!(lent_dmabuf(handle), Ok(None)),
        "no dma-buf, and no bad descriptor"
    );
    let bytes = lent_bytes(handle).expect("a host frame's bytes");
    assert_eq!(bytes.as_ptr(), mapped, "lent in place, not copied");
    assert!(bytes.iter().all(|&b| b == 0x44));
    assert!(matches!(lent_memory(handle), Ok(LentMemory::Bytes(_))));

    // A dma-heap frame lends its own descriptor, where it starts, its import length, read-only.
    let Some(pool) = support::dma_pool(1) else {
        return;
    };
    let lease = pool.acquire(support::entry(4)).unwrap();
    let fd = lease.memory().fd().unwrap().as_raw_fd();
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
    let lent = lent_dmabuf(frame.shared().handle())
        .expect("a good descriptor")
        .expect("a dma-buf");
    assert_eq!(
        lent.fd.as_raw_fd(),
        fd,
        "the lease's own descriptor, not a dup"
    );
    assert_eq!(lent.offset, 0);
    assert_eq!(lent.len, 4096 + 256, "the pool's allocation");
    assert!(lent.read_only, "a frame is read-only to the graph");
    assert!(matches!(
        lent_memory(frame.shared().handle()),
        Ok(LentMemory::DmaBuf(_))
    ));
}

#[test]
fn pairing_and_reading_second_allocates_nothing_in_steady_state() {
    let pool0: FramePool<()> = FramePool::host(4, support::SIZE).unwrap();
    let pool1: FramePool<()> = FramePool::host(4, support::SIZE).unwrap();

    // Warm the recycled owner pool and Daedalus's pooled records with headroom for concurrent
    // tests in the same binary under `cargo test`.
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
