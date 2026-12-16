//! The memory a buffer lives in.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::ptr::NonNull;

/// Where a buffer's bytes live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryKind {
    /// Heap memory owned by the pool.
    Host,
    /// A memfd: plain shared memory, passed between processes by descriptor.
    Memfd,
    /// A dma-buf: memory a device reads or writes. CPU access is bracketed with sync calls.
    Dmabuf,
    /// GPU memory, not mapped for the CPU.
    Gpu,
}

/// What a CPU access does, for the sync brackets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CpuAccess {
    Read,
    Write,
}

/// One buffer's memory, given to a [`crate::FramePool`] once.
///
/// # Safety
///
/// [`BufferMemory::cpu_ptr`], when `Some`, is the start of [`BufferMemory::len`] bytes that stay
/// valid and at that address until the value is dropped, and that nothing else writes while the
/// pool holds the value, except a device between sync brackets. When [`BufferMemory::cpu_writable`]
/// is `true` those bytes may be written through the pointer and nothing else reads or writes them
/// while the pool holds the value (except a device between sync brackets).
pub unsafe trait BufferMemory: Send + Sync {
    fn kind(&self) -> MemoryKind;

    /// Bytes in the buffer.
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The bytes as the CPU sees them. `None` when they are not mapped (GPU memory, a dma-buf not
    /// mapped here): such a frame's planes can be handed on but not read.
    fn cpu_ptr(&self) -> Option<NonNull<u8>>;

    /// Whether the CPU may write the bytes. Default `false`.
    fn cpu_writable(&self) -> bool {
        false
    }

    /// Whether CPU reads of this mapping are uncached or write-combined (so repeated or
    /// random-access CPU reads are slow and a consumer should copy once sequentially into cached
    /// memory). Defaults to `true` for [`MemoryKind::Dmabuf`] and `false` otherwise.
    fn cpu_uncached(&self) -> bool {
        self.kind() == MemoryKind::Dmabuf
    }

    /// The start of a CPU access (dma-buf: `DMA_BUF_IOCTL_SYNC` START). Default nothing.
    fn begin_cpu(&self, _access: CpuAccess) {}

    /// The end of a CPU access (dma-buf: `DMA_BUF_IOCTL_SYNC` END). Default nothing.
    fn end_cpu(&self, _access: CpuAccess) {}

    /// The descriptor holding the bytes, for handing the buffer to another process or device.
    /// Default `None`.
    #[cfg(all(feature = "std", unix))]
    fn fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        None
    }

    /// Where the buffer starts in [`BufferMemory::fd`]: several buffers may share one descriptor.
    /// Default 0.
    #[cfg(all(feature = "std", unix))]
    fn fd_offset(&self) -> usize {
        0
    }
}

impl fmt::Debug for dyn BufferMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufferMemory")
            .field("kind", &self.kind())
            .field("len", &self.len())
            .field("mapped", &self.cpu_ptr().is_some())
            .field("writable", &self.cpu_writable())
            .field("uncached", &self.cpu_uncached())
            .finish()
    }
}

/// Heap memory, either allocated once when the buffer is made or adopted from a caller-owned
/// allocation ([`HostMemory::from_boxed`], [`HostMemory::from_vec`]).
///
/// [`HostMemory::new`] allocates zeroed (the allocator hands out fresh pages for large buffers, so
/// this costs no writes), once, at registration. Frames written into it later reuse its bytes as
/// they are. Use [`HostMemory::read_only`] when a caller-owned buffer must not be written through
/// leases.
pub struct HostMemory {
    ptr: NonNull<u8>,
    len: usize,
    writable: bool,
}

impl HostMemory {
    pub fn new(len: usize) -> Self {
        Self::from_boxed(vec![0u8; len].into_boxed_slice())
    }

    /// Adopt a caller-owned boxed slice without copying. Writable by default; chain
    /// [`HostMemory::read_only`] to make leases read-only.
    pub fn from_boxed(bytes: Box<[u8]>) -> Self {
        let len = bytes.len();
        let ptr = NonNull::from(Box::leak(bytes)).cast::<u8>();
        Self {
            ptr,
            len,
            writable: true,
        }
    }

    /// Adopt a caller-owned `Vec<u8>`. Converts to a boxed slice (zero-copy when `len == capacity`)
    /// and stays writable by default; chain [`HostMemory::read_only`] to make leases read-only.
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        Self::from_boxed(bytes.into_boxed_slice())
    }

    /// Mark this buffer read-only so [`BufferMemory::cpu_writable`] returns `false`.
    pub fn read_only(mut self) -> Self {
        self.writable = false;
        self
    }
}

impl From<Box<[u8]>> for HostMemory {
    fn from(bytes: Box<[u8]>) -> Self {
        Self::from_boxed(bytes)
    }
}

impl From<Vec<u8>> for HostMemory {
    fn from(bytes: Vec<u8>) -> Self {
        Self::from_vec(bytes)
    }
}

impl fmt::Debug for HostMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostMemory")
            .field("len", &self.len)
            .field("writable", &self.writable)
            .finish()
    }
}

impl Drop for HostMemory {
    fn drop(&mut self) {
        let slice = core::ptr::slice_from_raw_parts_mut(self.ptr.as_ptr(), self.len);
        // SAFETY: `ptr` and `len` came from `Box::leak` of a `Box<[u8]>` of `len` bytes in
        // `from_boxed`, and this is the only place it is given back.
        drop(unsafe { Box::from_raw(slice) });
    }
}

// SAFETY: the memory is a heap allocation owned by this value and not tied to a thread.
unsafe impl Send for HostMemory {}
// SAFETY: `&HostMemory` gives only the pointer; reads and writes through it are ordered by the
// pool's ownership rules (one writer, while it is the sole owner).
unsafe impl Sync for HostMemory {}

// SAFETY: `ptr` is the start of `len` bytes owned by this value until it drops, written only
// through the pool when `writable` is true.
unsafe impl BufferMemory for HostMemory {
    fn kind(&self) -> MemoryKind {
        MemoryKind::Host
    }

    fn len(&self) -> usize {
        self.len
    }

    fn cpu_ptr(&self) -> Option<NonNull<u8>> {
        Some(self.ptr)
    }

    fn cpu_writable(&self) -> bool {
        self.writable
    }
}

/// Static, read-only memory (`&'static [u8]`: embedded fixtures, ROM, or caller-leaked buffers).
///
/// Allocates nothing and copies nothing. [`BufferMemory::cpu_writable`] is always `false`, so
/// leases over it can only be read.
#[derive(Clone, Copy)]
pub struct StaticMemory {
    bytes: &'static [u8],
}

impl StaticMemory {
    pub const fn new(bytes: &'static [u8]) -> Self {
        Self { bytes }
    }

    pub const fn as_slice(&self) -> &'static [u8] {
        self.bytes
    }
}

impl From<&'static [u8]> for StaticMemory {
    fn from(bytes: &'static [u8]) -> Self {
        Self::new(bytes)
    }
}

impl fmt::Debug for StaticMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticMemory")
            .field("len", &self.bytes.len())
            .finish()
    }
}

// SAFETY: `bytes` is a `'static` immutable slice; its address and contents are valid forever, and
// `cpu_writable` is `false` so the pool only ever reads through the pointer.
unsafe impl BufferMemory for StaticMemory {
    fn kind(&self) -> MemoryKind {
        MemoryKind::Host
    }

    fn len(&self) -> usize {
        self.bytes.len()
    }

    fn cpu_ptr(&self) -> Option<NonNull<u8>> {
        Some(NonNull::from(self.bytes).cast::<u8>())
    }
}

/// Caller-shared, read-only memory backed by an [`alloc::sync::Arc`].
///
/// Copies nothing: the pool keeps a strong reference to the slice until it drops.
/// [`BufferMemory::cpu_writable`] is always `false`, so leases over it can only be read.
#[cfg(target_has_atomic = "ptr")]
#[derive(Clone)]
pub struct SharedMemory {
    bytes: alloc::sync::Arc<[u8]>,
}

#[cfg(target_has_atomic = "ptr")]
impl SharedMemory {
    pub fn new(bytes: alloc::sync::Arc<[u8]>) -> Self {
        Self { bytes }
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }
}

#[cfg(target_has_atomic = "ptr")]
impl From<alloc::sync::Arc<[u8]>> for SharedMemory {
    fn from(bytes: alloc::sync::Arc<[u8]>) -> Self {
        Self::new(bytes)
    }
}

#[cfg(target_has_atomic = "ptr")]
impl fmt::Debug for SharedMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedMemory")
            .field("len", &self.bytes.len())
            .finish()
    }
}

// SAFETY: `Arc<[u8]>` keeps its heap-allocated slice at a stable address and immutable while this
// strong reference is live, and `cpu_writable` is `false` so the pool only ever reads through the
// pointer.
#[cfg(target_has_atomic = "ptr")]
unsafe impl BufferMemory for SharedMemory {
    fn kind(&self) -> MemoryKind {
        MemoryKind::Host
    }

    fn len(&self) -> usize {
        self.bytes.len()
    }

    fn cpu_ptr(&self) -> Option<NonNull<u8>> {
        Some(NonNull::from(self.bytes.as_ref()).cast::<u8>())
    }
}
