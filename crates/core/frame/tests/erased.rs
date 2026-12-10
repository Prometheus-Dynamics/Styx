//! The erased share (`FrameLease::erase`): no copy, a holder like any share, write and entry
//! changes refused while it lives, read windows paired with typed reads, a downcast back, and the
//! buffer back only on the last share.

use std::ptr::NonNull;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{
    BufferMemory, BufferSize, CpuAccess, ErasedLease, FrameEntry, FramePool, HostMemory,
    MemoryKind, packed_layouts,
};

fn grey(id: u64) -> FrameEntry {
    let layouts = packed_layouts(FourCc::GREY, 8, 8, None, None).unwrap();
    let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(8, 8).unwrap());
    FrameEntry::new(id, id * 10, format, layouts)
}

#[test]
fn an_erased_share_holds_the_frame_and_copies_nothing() {
    let pool: FramePool<u32> = FramePool::host(1, BufferSize::new(64, 0)).unwrap();
    let mut lease = pool.acquire(grey(4)).unwrap();
    *lease.meta_mut().unwrap() = 77;
    lease.write().unwrap().bytes()[0] = 9;
    let erased = lease.erase();
    assert_eq!((erased.id(), erased.timestamp_ns()), (4, 40));
    assert_eq!(erased.holders(), 2);
    assert_eq!(erased.meta_any().downcast_ref::<u32>(), Some(&77));
    assert!(erased.is::<u32>() && !erased.is::<u64>());
    // The same bytes, not a copy of them (the copy counter is process-wide, and other tests
    // in this binary copy).
    let typed = lease.read().unwrap().bytes().as_ptr();
    let seen = erased.read().unwrap();
    assert_eq!(seen.bytes().as_ptr(), typed);
    assert_eq!(seen.bytes()[0], 9, "erase ended the write window");
    drop(seen);

    // While it lives the frame is read-only.
    assert!(lease.write().is_none());
    assert!(lease.meta_mut().is_none());
    assert!(lease.set_entry(grey(5)).is_err());
    drop(erased);
    assert!(lease.write().is_some(), "the only lease again");
    assert!(lease.meta_mut().is_some());
}

#[test]
fn the_buffer_comes_back_only_when_the_last_share_drops() {
    let pool: FramePool = FramePool::host(1, BufferSize::new(64, 0)).unwrap();
    let lease = pool.acquire(grey(1)).unwrap();
    let erased = lease.erase();
    let again: ErasedLease = erased.clone();
    assert_eq!(lease.holders(), 3);
    drop(lease);
    assert!(!pool.is_free(0), "erased shares hold it");
    drop(erased);
    assert!(!pool.is_free(0));
    let moved = std::thread::spawn(move || again.id()).join().unwrap();
    assert_eq!(moved, 1);
    assert!(pool.is_free(0), "back with the last share");
}

#[test]
fn a_downcast_keeps_the_count_and_refuses_another_type() {
    let pool: FramePool<u64> = FramePool::host(1, BufferSize::new(64, 0)).unwrap();
    let lease = pool.acquire(grey(2)).unwrap();
    let erased = lease.erase();
    let erased = erased.downcast::<u32>().expect_err("another type");
    let back = erased.downcast::<u64>().expect("its own type");
    assert_eq!(back.holders(), 2, "the count moved, not added");
    assert!(back.is_of(&pool));
    assert_eq!(back.id(), 2);
    drop(lease);
    assert!(back.is_sole_owner());
    drop(back);
    assert!(pool.is_free(0));
}

/// Memory that counts its open CPU windows.
#[derive(Default)]
struct Counting {
    inner: Option<HostMemory>,
    log: Mutex<Vec<(CpuAccess, bool)>>,
    open: AtomicUsize,
}

// SAFETY: forwards the pointer and length of the `HostMemory` it holds.
unsafe impl BufferMemory for Counting {
    fn kind(&self) -> MemoryKind {
        MemoryKind::Dmabuf
    }
    fn len(&self) -> usize {
        self.inner.as_ref().map_or(0, BufferMemory::len)
    }
    fn cpu_ptr(&self) -> Option<NonNull<u8>> {
        self.inner.as_ref()?.cpu_ptr()
    }
    fn begin_cpu(&self, access: CpuAccess) {
        self.open.fetch_add(1, Ordering::Relaxed);
        self.log.lock().unwrap().push((access, true));
    }
    fn end_cpu(&self, access: CpuAccess) {
        self.open.fetch_sub(1, Ordering::Relaxed);
        self.log.lock().unwrap().push((access, false));
    }
}

#[test]
fn erased_and_typed_reads_share_one_window_that_closes() {
    let memory = Box::new(Counting {
        inner: Some(HostMemory::new(64)),
        ..Default::default()
    });
    let counting: *const Counting = &*memory;
    let pool: FramePool =
        FramePool::new(BufferSize::new(64, 0), [memory as Box<dyn BufferMemory>]).unwrap();
    // SAFETY: the pool owns the box and outlives every use below.
    let counting = unsafe { &*counting };
    let lease = pool.acquire(grey(3)).unwrap();
    let erased = lease.erase();
    {
        let typed = lease.read().unwrap();
        let other = erased.read().unwrap();
        assert_eq!(typed.bytes().len(), other.bytes().len());
        assert_eq!(
            counting.open.load(Ordering::Relaxed),
            1,
            "one window for both"
        );
        drop(typed);
        assert_eq!(
            counting.open.load(Ordering::Relaxed),
            1,
            "the erased read keeps it"
        );
    }
    assert_eq!(
        counting.open.load(Ordering::Relaxed),
        0,
        "closed with the last read"
    );
    {
        let _alone = erased.read().unwrap();
        assert_eq!(counting.open.load(Ordering::Relaxed), 1);
    }
    assert_eq!(counting.open.load(Ordering::Relaxed), 0);
    use CpuAccess::Read;
    assert_eq!(
        *counting.log.lock().unwrap(),
        vec![(Read, true), (Read, false), (Read, true), (Read, false)]
    );
}

#[test]
fn an_erased_share_has_its_frames_generation() {
    let pool: FramePool = FramePool::host(1, BufferSize::new(64, 0)).unwrap();
    for _ in 0..2 {
        let lease = pool.acquire(grey(3)).unwrap();
        let erased = lease.erase();
        assert_eq!(erased.generation(), lease.generation());
        assert_eq!(erased.share().generation(), lease.generation());
    }
}

/// An erased share that is a buffer's last holder calls the pool's armed free hook when dropped,
/// as a typed lease does.
#[test]
fn the_last_erased_share_dropped_calls_the_armed_free_hook() {
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let counted = std::sync::Arc::clone(&calls);
    let pool: FramePool<u32> = FramePool::with_free_hook(
        BufferSize::new(64, 0),
        1,
        Box::new(move || {
            counted.fetch_add(1, Ordering::Relaxed);
        }),
    )
    .unwrap();
    pool.register(Box::new(HostMemory::new(64))).unwrap();
    let lease = pool.acquire(grey(1)).unwrap();
    let erased: ErasedLease = lease.erase();
    assert!(pool.arm_free_hook());
    drop(lease);
    assert_eq!(calls.load(Ordering::Relaxed), 0, "a share is left");
    drop(erased);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(pool.is_free(0));
}
