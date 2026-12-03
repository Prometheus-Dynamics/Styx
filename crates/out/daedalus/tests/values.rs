//! A Styx frame as a Daedalus value: its key, its dma-buf, and when its buffer goes back.
#![cfg(all(feature = "daedalus", target_os = "linux"))]

use crate::support;

use std::sync::Arc;

use daedalus::layers::types::{TypeExpr, TypeKey, Typed};
use std::os::fd::AsRawFd;
use styx_daedalus::{FRAME_KEY, StyxFrame};
use styx_frame::{FramePool, MemoryKind};

#[test]
fn a_frame_is_the_styx_frame_value_and_opaque() {
    assert_eq!(StyxFrame::KEY, TypeKey::new("styx:frame"));
    assert_eq!(FRAME_KEY, "styx:frame");
    assert_eq!(
        StyxFrame::EXPR,
        TypeExpr::Opaque(TypeKey::new("styx:frame"))
    );
}

#[test]
fn a_dma_heap_frame_is_a_dmabuf_of_the_pools_allocation() {
    let Some(pool) = support::dma_pool(2) else {
        return;
    };
    let lease = pool.acquire(support::entry(7)).unwrap();
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
    assert_eq!(frame.id(), 7);
    assert_eq!(frame.timestamp_ns(), 1_007);
    assert_eq!(frame.memory_kind(), MemoryKind::Dmabuf);
    assert_eq!(frame.import_len(), 4096 + 256, "payload plus GPU slack");
    let lent = frame.dmabuf().expect("a dma-buf");
    let (fd, len) = (lent.fd, lent.len);
    assert_eq!(len, 4096 + 256);
    assert!(fd.as_raw_fd() >= 0);
}

#[test]
fn a_host_frame_is_not_a_dmabuf() {
    let pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let lease = pool.acquire(support::entry(1)).unwrap();
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
    assert_eq!(frame.memory_kind(), MemoryKind::Host);
    assert!(frame.dmabuf().is_none());
}

#[test]
fn a_host_frame_and_a_mapped_dma_buf_frame_have_their_bytes() {
    let pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let mut lease = pool.acquire(support::entry(2)).unwrap();
    lease.write().unwrap().bytes().fill(0x5a);
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
    let bytes = frame.bytes().expect("a host frame's bytes");
    assert_eq!(bytes.len(), support::SIZE.allocation().unwrap());
    assert!(bytes.iter().all(|&byte| byte == 0x5a));
    assert!(frame.dmabuf().is_none());

    let Some(pool) = support::dma_pool(1) else {
        return;
    };
    let mut lease = pool.acquire(support::entry(3)).unwrap();
    lease.write().unwrap().bytes().fill(0x3c);
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
    let bytes = frame
        .bytes()
        .expect("a mapped dma-buf's bytes, under its read bracket");
    assert!(bytes.iter().all(|&byte| byte == 0x3c));
    assert!(
        frame.dmabuf().is_some(),
        "the import still names the dma-buf"
    );
}

#[test]
fn a_frame_at_an_offset_in_its_dmabuf_names_the_dmabuf_and_the_offset() {
    // Several buffers in one dma-buf: the value names the whole dma-buf and says where it starts
    // in it, so Daedalus imports it there rather than from the dma-buf's start.
    let Some(heap) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/dma_heap/system")
        .ok()
    else {
        return;
    };
    use std::os::fd::AsFd;
    let len = support::SIZE.allocation().unwrap();
    let fd = lemnos_linux_sys::dma_heap::allocate(heap.as_fd(), (2 * len) as u64).unwrap();
    let memory = styx_frame::FdMemory::dmabuf_at(fd, len, len, true).unwrap();
    let pool: FramePool<()> = FramePool::new(
        support::SIZE,
        [Box::new(memory) as Box<dyn styx_frame::BufferMemory>],
    )
    .unwrap();
    let lease = pool.acquire(support::entry(1)).unwrap();
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
    assert_eq!(frame.memory_kind(), MemoryKind::Dmabuf);
    assert_eq!(
        frame.dmabuf().expect("a dma-buf").offset,
        len as u64,
        "the frame starts one buffer in"
    );
    let import = frame.dmabuf().expect("the whole dma-buf").len;
    assert_eq!(import, len as u64, "the import is the pool's allocation");
}

/// Daedalus hands a value on by sharing it: each reference is another hold of the same frame, and
/// the buffer goes back to its pool only when the last one drops.
#[test]
fn the_buffer_goes_back_only_when_the_last_reference_drops() {
    let Some(pool) = support::dma_pool(1) else {
        return;
    };
    let lease = pool.acquire(support::entry(3)).unwrap();
    // A lease share of the same frame, as a second producer of the value would take.
    let share = lease.share();
    let frame = StyxFrame::from_lease(share, pool.buffer_size()).unwrap();
    assert_eq!(frame.holders(), 2, "the caller's lease and the value's");
    // Daedalus's own reference: an Arc clone of the value (no new lease).
    let value = Arc::new(frame);
    let other_reference = Arc::clone(&value);

    drop(lease);
    drop(value);
    assert!(!pool.is_free(0), "a reference is still out");
    assert_eq!(
        pool.acquire(support::entry(4)).err(),
        Some(styx_frame::AcquireError::Exhausted)
    );

    drop(other_reference);
    assert!(pool.is_free(0), "the last reference returned the buffer");
    assert!(pool.acquire(support::entry(5)).is_ok());
}

#[test]
fn uncached_hint_flows_through_styx_frame() {
    let host_pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let host_frame =
        StyxFrame::from_lease(host_pool.acquire(support::entry(1)).unwrap(), support::SIZE)
            .unwrap();
    assert!(!host_frame.is_cpu_uncached(), "host frames are cached");

    let len = support::SIZE.allocation().unwrap();
    let fd =
        lemnos_linux_sys::dma_buf::sealed_memfd(c"styx-daedalus-uncached", len as u64).unwrap();
    let mem = styx_frame::FdMemory::memfd(fd, len, true)
        .unwrap()
        .with_uncached(true);
    let pool: FramePool<()> = FramePool::new(
        support::SIZE,
        [Box::new(mem) as Box<dyn styx_frame::BufferMemory>],
    )
    .unwrap();
    let frame =
        StyxFrame::from_lease(pool.acquire(support::entry(2)).unwrap(), support::SIZE).unwrap();
    assert!(
        frame.is_cpu_uncached(),
        "custom uncached hint reaches StyxFrame"
    );
}

#[test]
fn row_progress_flows_through_styx_frame() {
    use std::time::Duration;
    use styx_daedalus::ProgressWait;

    let pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let complete =
        StyxFrame::from_lease(pool.acquire(support::entry(1)).unwrap(), support::SIZE).unwrap();
    assert!(complete.progress().is_none());
    assert_eq!(complete.rows_ready(), 64);
    assert_eq!(
        complete.wait_rows(64, Duration::ZERO),
        ProgressWait::Complete
    );
    drop(complete);

    let producer = pool.acquire_progressive(support::entry(2)).unwrap();
    let frame = StyxFrame::from_lease(producer.share(), support::SIZE).unwrap();
    assert!(frame.progress().is_some());
    assert_eq!(frame.rows_ready(), 0);

    let handle = std::thread::spawn(move || {
        let mid = frame.wait_rows(32, Duration::from_secs(10));
        let end = frame.wait_rows(64, Duration::from_secs(10));
        (mid, end, frame.rows_ready())
    });

    std::thread::sleep(Duration::from_millis(20));
    assert!(producer.advance_progress(32));
    std::thread::sleep(Duration::from_millis(20));
    assert!(producer.complete_progress());

    let (mid, end, rows) = handle.join().unwrap();
    assert!(matches!(mid, ProgressWait::Rows(r) if r >= 32), "{mid:?}");
    assert_eq!(end, ProgressWait::Complete);
    assert_eq!(rows, 64);
}
