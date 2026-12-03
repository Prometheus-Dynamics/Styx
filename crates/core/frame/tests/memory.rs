//! Safe memory wrappers for caller-owned (`HostMemory`), static (`StaticMemory`), and shared
//! (`SharedMemory`) buffers: zero-copy adoption, read-only enforcement, and drop lifetimes.

use std::sync::Arc;

use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{
    BufferMemory, FrameEntry, FramePool, HostMemory, MemoryKind, SharedMemory, StaticMemory,
    packed_layouts,
};

fn grey_entry(id: u64, width: u32, height: u32) -> FrameEntry {
    let layouts = packed_layouts(FourCc::GREY, width, height, None, None).unwrap();
    let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(width, height).unwrap());
    FrameEntry::new(id, id * 1000, format, layouts)
}

#[test]
fn host_memory_adopts_vec_without_copying_and_allows_writes() {
    let mut data: Vec<u8> = (0u8..64).collect();
    data.shrink_to_fit();
    let original_ptr = data.as_ptr();

    let memory = HostMemory::from_vec(data);
    assert_eq!(memory.kind(), MemoryKind::Host);
    assert_eq!(memory.len(), 64);
    assert!(memory.cpu_writable());
    assert_eq!(memory.cpu_ptr().unwrap().as_ptr(), original_ptr.cast_mut());

    let pool: FramePool<()> = FramePool::from_memory(memory).unwrap();
    let mut lease = pool.acquire(grey_entry(1, 8, 8)).unwrap();
    {
        let read = lease.read().unwrap();
        assert_eq!(read.plane(0).unwrap().data.as_ptr(), original_ptr);
        assert_eq!(read.plane(0).unwrap().data[7], 7);
    }
    {
        let mut write = lease.write().unwrap();
        write.bytes()[7] = 0xAB;
    }
    let read = lease.read().unwrap();
    assert_eq!(read.plane(0).unwrap().data[7], 0xAB);
}

#[test]
fn host_memory_from_boxed_read_only_refuses_writes() {
    let boxed: Box<[u8]> = vec![0x5A; 64].into_boxed_slice();
    let original_ptr = boxed.as_ptr();

    let memory = HostMemory::from_boxed(boxed).read_only();
    assert!(!memory.cpu_writable());
    assert_eq!(memory.cpu_ptr().unwrap().as_ptr(), original_ptr.cast_mut());

    let pool: FramePool<()> = FramePool::from_memory(memory).unwrap();
    let mut lease = pool.acquire(grey_entry(2, 8, 8)).unwrap();
    assert!(
        lease.write().is_none(),
        "read-only host memory refuses writes"
    );
    let read = lease.read().unwrap();
    assert_eq!(read.plane(0).unwrap().data.as_ptr(), original_ptr);
    assert!(read.plane(0).unwrap().data.iter().all(|&b| b == 0x5A));
}

#[test]
fn static_memory_is_zero_copy_and_read_only() {
    static FRAME_BYTES: [u8; 64] = [0x3C; 64];

    let memory = StaticMemory::new(&FRAME_BYTES);
    assert_eq!(memory.kind(), MemoryKind::Host);
    assert_eq!(memory.len(), 64);
    assert!(!memory.cpu_writable());
    assert_eq!(memory.as_slice().as_ptr(), FRAME_BYTES.as_ptr());
    assert_eq!(
        memory.cpu_ptr().unwrap().as_ptr(),
        FRAME_BYTES.as_ptr().cast_mut()
    );

    let pool: FramePool<()> = FramePool::from_memory(memory).unwrap();
    let mut lease = pool.acquire(grey_entry(3, 8, 8)).unwrap();
    assert!(lease.write().is_none(), "static memory refuses writes");
    let read = lease.read().unwrap();
    assert_eq!(read.plane(0).unwrap().data.as_ptr(), FRAME_BYTES.as_ptr());
    assert!(read.plane(0).unwrap().data.iter().all(|&b| b == 0x3C));
}

#[test]
fn shared_memory_keeps_arc_alive_and_is_zero_copy_read_only() {
    let arc: Arc<[u8]> = Arc::from(vec![0x7E; 64].into_boxed_slice());
    let original_ptr = arc.as_ptr();
    assert_eq!(Arc::strong_count(&arc), 1);

    let memory = SharedMemory::from(Arc::clone(&arc));
    assert_eq!(Arc::strong_count(&arc), 2);
    assert_eq!(memory.kind(), MemoryKind::Host);
    assert_eq!(memory.len(), 64);
    assert!(!memory.cpu_writable());
    assert_eq!(memory.as_slice().as_ptr(), original_ptr);

    let pool: FramePool<()> = FramePool::from_memory(memory).unwrap();
    let mut lease = pool.acquire(grey_entry(4, 8, 8)).unwrap();
    assert!(lease.write().is_none(), "shared memory refuses writes");
    {
        let read = lease.read().unwrap();
        assert_eq!(read.plane(0).unwrap().data.as_ptr(), original_ptr);
        assert!(read.plane(0).unwrap().data.iter().all(|&b| b == 0x7E));
    }
    drop(lease);
    drop(pool);
    assert_eq!(
        Arc::strong_count(&arc),
        1,
        "pool drops its Arc reference when released"
    );
}

#[test]
fn empty_caller_memory_wrappers_are_safe() {
    let host = HostMemory::from(Vec::new());
    assert!(host.is_empty());
    assert!(host.cpu_ptr().is_some());

    let stat = StaticMemory::from(&[][..]);
    assert!(stat.is_empty());
    assert!(stat.cpu_ptr().is_some());

    let shared = SharedMemory::new(Arc::from([]));
    assert!(shared.is_empty());
    assert!(shared.cpu_ptr().is_some());
}

#[test]
fn uncached_hint_defaults_by_memory_kind_and_can_be_overridden() {
    let host_pool: FramePool<()> = FramePool::from_memory(HostMemory::new(64)).unwrap();
    let host_lease = host_pool.acquire(grey_entry(10, 8, 8)).unwrap();
    assert!(!host_lease.is_cpu_uncached());
    #[cfg(not(styx_portable_atomic))]
    assert!(!host_lease.erase().is_cpu_uncached());

    struct UncachedHost(HostMemory);
    // SAFETY: delegates directly to `HostMemory`.
    unsafe impl BufferMemory for UncachedHost {
        fn kind(&self) -> MemoryKind {
            self.0.kind()
        }
        fn len(&self) -> usize {
            self.0.len()
        }
        fn cpu_ptr(&self) -> Option<core::ptr::NonNull<u8>> {
            self.0.cpu_ptr()
        }
        fn cpu_writable(&self) -> bool {
            self.0.cpu_writable()
        }
        fn cpu_uncached(&self) -> bool {
            true
        }
    }

    let custom_pool: FramePool<()> =
        FramePool::from_memory(UncachedHost(HostMemory::new(64))).unwrap();
    let custom_lease = custom_pool.acquire(grey_entry(11, 8, 8)).unwrap();
    assert!(custom_lease.is_cpu_uncached());
    #[cfg(not(styx_portable_atomic))]
    assert!(custom_lease.erase().is_cpu_uncached());

    #[cfg(all(feature = "linux", target_os = "linux"))]
    {
        let fd = lemnos_linux_sys::dma_buf::sealed_memfd(c"styx-uncached-hint", 64).unwrap();
        let memfd = styx_frame::FdMemory::memfd(fd, 64, true).unwrap();
        assert!(!memfd.cpu_uncached(), "memfd defaults to cached");
        let memfd_uncached = memfd.with_uncached(true);
        assert!(memfd_uncached.cpu_uncached(), "with_uncached overrides");

        let fd2 = lemnos_linux_sys::dma_buf::sealed_memfd(c"styx-dmabuf-unmapped", 64).unwrap();
        let dmabuf = styx_frame::FdMemory::dmabuf_unmapped(fd2, 64);
        assert!(dmabuf.cpu_uncached(), "dma-buf defaults to uncached");
        let dmabuf_cached = dmabuf.with_uncached(false);
        assert!(!dmabuf_cached.cpu_uncached(), "with_uncached overrides");
    }
}
