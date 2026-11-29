//! The `styx:frame` value: a Styx frame's buffer, held, and its dma-buf.

use std::fmt;
use std::os::fd::BorrowedFd;
use std::sync::Arc;

use daedalus::layers::types::{TypeExpr, TypeKey, Typed};
use daedalus_abi::{ForeignHandle, ForeignInterfaceMismatch, ForeignRef, SharedForeign};
use daedalus_dmabuf::{DmaBufBacked, DmaBufMemory};
use styx_frame::{BufferSize, ErasedLease, FrameLease, MediaFormat, MemoryKind};
use styx_socket::Frame;

use crate::foreign::{
    FrameBufferC, FrameEntryC, FrameInterface, Held, MEMORY_DMABUF, MEMORY_GPU, MEMORY_MEMFD, TABLE,
};

/// The type key of a frame: the name of `styx:frame` across a graph.
pub const FRAME_KEY: &str = "styx:frame";

/// A Styx frame as a Daedalus value: a foreign handle to the frame (interface `styx:frame`, see
/// [`crate::FrameInterface`]), so the same value is read in place by a node linked into this
/// program and by a plugin built apart from it. Dropping the last holder gives the frame's buffer
/// back: to its pool, or to the ring it was read from.
///
/// Making one costs one allocation (the handle's owner, freed with the frame and reused by the
/// allocator, so a steady stream does not grow) and one atomic increment on the frame; nothing is
/// copied. A value of it holds one pooled record (`Value::foreign`).
#[derive(Clone)]
pub struct StyxFrame(SharedForeign);

impl StyxFrame {
    /// A frame from a pool lease. The import length is the pool's `size.allocation()`. `None` when
    /// that overflows.
    pub fn from_lease<M: Send + Sync + 'static>(
        lease: FrameLease<M>,
        size: BufferSize,
    ) -> Option<Self> {
        let import_len = u64::try_from(size.allocation()?).ok()?;
        Some(Self::made(Held::new(lease.erase(), None, import_len)))
    }

    /// A frame a ring reader holds. The import length is the buffer's own length. The value keeps
    /// the ring's hold, so the producer keeps the buffer while the graph has the value.
    pub fn from_ring(frame: Frame) -> Self {
        let import_len = frame.lease().memory().len() as u64;
        Self::made(Held::new(frame.lease().erase(), Some(frame), import_len))
    }

    fn made(held: Held) -> Self {
        let handle = ForeignHandle::from_arc::<Held, FrameInterface>(Arc::new(held));
        Self(SharedForeign::new(handle))
    }

    /// A frame from a foreign handle, any build's: it must implement `styx:frame` v1. Refused,
    /// naming both interfaces, when it does not.
    pub fn from_shared(shared: SharedForeign) -> Result<Self, ForeignInterfaceMismatch> {
        shared.view::<FrameInterface>()?;
        Ok(Self(shared))
    }

    /// The handle, to feed a graph with (`Host::feed_foreign`) or hand on.
    pub fn shared(&self) -> &SharedForeign {
        &self.0
    }

    /// The handle, giving this value's count up to it.
    pub fn into_shared(self) -> SharedForeign {
        self.0
    }

    fn view(&self) -> ForeignRef<'_, FrameInterface> {
        // Checked when the frame was made (`from_shared`, or this build's own table).
        match self.0.view::<FrameInterface>() {
            Ok(view) => view,
            Err(mismatch) => unreachable!("a StyxFrame's handle is `styx:frame`: {mismatch}"),
        }
    }

    /// The frame's own object, when this build made it: its table is this build's.
    fn held(&self) -> Option<&Held> {
        let view = self.view();
        if !core::ptr::eq(view.vtable(), &TABLE) {
            return None;
        }
        // SAFETY: a handle with this build's table was made from an `Arc<Held>` by `made`, and
        // its data is that `Held`, alive while this value holds the handle.
        Some(unsafe { &*view.data().cast::<Held>() })
    }

    /// The frame as a lease, read in place: its planes ([`ErasedLease::read`]), layouts, entry,
    /// progress and metadata. `Some` in the build that made the frame (a linked node); a plugin
    /// built apart gets `None` and reads the frame through [`StyxFrame::entry`],
    /// [`StyxFrame::buffer`] and [`StyxFrame::bytes`].
    pub fn lease(&self) -> Option<&ErasedLease> {
        self.held().map(|held| &held.lease)
    }

    /// The frame's entry, through the interface: id, time, FourCC, size and planes.
    pub fn entry(&self) -> FrameEntryC {
        let view = self.view();
        let mut out = FrameEntryC::default();
        // SAFETY: the table is the handle's own, called with its data while the handle is held.
        unsafe { (view.vtable().entry)(view.data(), &mut out) };
        out
    }

    /// Where the frame's bytes live, through the interface.
    pub fn buffer(&self) -> FrameBufferC {
        let view = self.view();
        let mut out = FrameBufferC::default();
        // SAFETY: as for `entry`.
        unsafe { (view.vtable().buffer)(view.data(), &mut out) };
        out
    }

    /// The frame's bytes in this process's mapping, through the interface, inside a CPU read
    /// bracket held until the frame's last holder lets it go. `None` when not mapped here.
    pub fn bytes(&self) -> Option<&[u8]> {
        let view = self.view();
        let mut len = 0_u64;
        // SAFETY: as for `entry`.
        let ptr = unsafe { (view.vtable().bytes)(view.data(), &mut len) };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: the table gives `len` bytes at `ptr` of the frame's mapping, alive while the
        // frame is held, which the borrow of `self` keeps.
        Some(unsafe { core::slice::from_raw_parts(ptr, usize::try_from(len).ok()?) })
    }

    /// The frame's metadata blob (`styx_controls::FrameMetadata` wire form) written into `out`,
    /// through the interface; 0 when it carries none.
    pub fn meta(&self, out: &mut [u8]) -> usize {
        let view = self.view();
        // SAFETY: as for `entry`; `out` is `out.len()` writable bytes.
        let n = unsafe { (view.vtable().meta)(view.data(), out.as_mut_ptr(), out.len() as u64) };
        usize::try_from(n).unwrap_or(0).min(out.len())
    }

    /// The frame's id, as its producer gave it.
    pub fn id(&self) -> u64 {
        self.entry().id
    }

    /// When the frame was captured, `CLOCK_MONOTONIC` nanoseconds.
    pub fn timestamp_ns(&self) -> u64 {
        self.entry().timestamp_ns
    }

    /// The frame's format: its FourCC, size and colour. `None` in a build that did not make the
    /// frame, where [`StyxFrame::entry`] gives the FourCC and size. Daedalus never reads it.
    pub fn format(&self) -> Option<&MediaFormat> {
        self.lease().map(ErasedLease::format)
    }

    /// Which buffer of its pool holds the frame; `None` in a build that did not make it.
    pub fn buffer_index(&self) -> Option<usize> {
        self.lease().map(ErasedLease::buffer_index)
    }

    /// How many leases hold the frame's buffer now: this value's, and any share of it. 0 in a
    /// build that did not make the frame.
    pub fn holders(&self) -> u32 {
        self.lease().map_or(0, ErasedLease::holders)
    }

    /// Where the frame's bytes live.
    pub fn memory_kind(&self) -> MemoryKind {
        match self.buffer().kind {
            MEMORY_MEMFD => MemoryKind::Memfd,
            MEMORY_DMABUF => MemoryKind::Dmabuf,
            MEMORY_GPU => MemoryKind::Gpu,
            _ => MemoryKind::Host,
        }
    }

    /// The length Daedalus imports the dma-buf with.
    pub fn import_len(&self) -> u64 {
        self.buffer().import_len
    }
}

impl fmt::Debug for StyxFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let buffer = self.buffer();
        f.debug_struct("StyxFrame")
            .field("id", &self.id())
            .field("timestamp_ns", &self.timestamp_ns())
            .field("memory", &self.memory_kind())
            .field("import_len", &buffer.import_len)
            .finish()
    }
}

impl Typed for StyxFrame {
    const KEY: TypeKey = TypeKey::new(FRAME_KEY);
    // A frame holds a lease, which has no `Typed` impl of its own, so the derive can't describe
    // it. The core never looks inside an opaque value, so this is all Daedalus needs.
    const EXPR: TypeExpr = TypeExpr::Opaque(TypeKey::new(FRAME_KEY));
}

impl DmaBufBacked for StyxFrame {
    /// A Styx frame's fd is read-only where the producer hands it out so (Lemnos does), so the
    /// planner may import it on a device that takes a read-only fd.
    const READ_ONLY: bool = true;

    /// The dma-buf holding the frame, and the import length, through the interface. `None` for a
    /// frame that is not in a dma-buf (host, memfd, GPU), and for a length the dma-buf can't
    /// hold. A frame cut from a dma-buf at an offset is named here too: the descriptor is the
    /// whole dma-buf, and [`DmaBufBacked::offset`] says where the frame starts in it.
    fn dmabuf(&self) -> Option<(BorrowedFd<'_>, u64)> {
        let buffer = self.buffer();
        if buffer.kind != MEMORY_DMABUF || buffer.fd < 0 || buffer.import_len > buffer.len {
            return None;
        }
        // SAFETY: the table's descriptor is the frame's buffer's, open while the handle is held,
        // which the borrow of `self` keeps.
        Some((
            unsafe { BorrowedFd::borrow_raw(buffer.fd) },
            buffer.import_len,
        ))
    }

    /// Where the frame starts in its dma-buf: the memory's offset in the descriptor. A device that
    /// can bind there imports the frame in place; one that can't copies it from the dma-buf at
    /// this offset, so a misaligned frame still arrives with its own bytes. `u64::MAX` when the
    /// offset doesn't fit a `u64`, which no device can bind at, so the copy fails rather than
    /// reading the wrong bytes.
    fn offset(&self) -> u64 {
        self.buffer().offset
    }

    /// The frame's bytes, borrowed from the mapping with no copy ([`StyxFrame::bytes`]).
    /// Daedalus reads these only for a frame with no dma-buf (host and memfd frames, and a
    /// dma-buf too long for its descriptor).
    fn bytes(&self) -> Option<&[u8]> {
        StyxFrame::bytes(self)
    }
}

/// The dma-buf memory space, listing the moves of a `styx:frame` between it and the host. Add it
/// to a plan beside the other backends.
pub fn dmabuf_memory() -> DmaBufMemory {
    DmaBufMemory::new().with::<StyxFrame>()
}
