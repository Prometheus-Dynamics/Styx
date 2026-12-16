//! The `styx:frame` value: a Styx frame's buffer, held, and its dma-buf.

use core::mem::MaybeUninit;
use std::fmt;

use daedalus::layers::types::{CopyRule, TypeExpr, TypeKey, Typed};
use daedalus_abi::ForeignTyped;
use daedalus_abi::{ForeignHandle, ForeignInterfaceMismatch, ForeignRef, SharedForeign};
use daedalus_dmabuf::{DmaBufMemory, LentDmaBuf, lent_dmabuf};
use std::sync::atomic::Ordering;
use styx_frame::{BufferSize, ErasedLease, FrameLease, MediaFormat, MemoryKind};
#[cfg(feature = "ring")]
use styx_socket::Frame;

use crate::foreign::{
    FRAME_TABLE, FrameBufferC, FrameEntryC, FrameInterface, FrameToneInterface, Held,
    MEMORY_DMABUF, MEMORY_GPU, MEMORY_MEMFD, SecondFrameInterface, handle, owner_refs,
};

/// The type key of a frame: the name of `styx:frame` across a graph.
pub const FRAME_KEY: &str = "styx:frame";

/// A Styx frame as a Daedalus value: a foreign handle to the frame (interface `styx:frame`, see
/// [`crate::FrameInterface`]), so the same value is read in place by a node linked into this
/// program and by a plugin built apart from it. Dropping the last holder gives the frame's buffer
/// back: to its pool, or to the ring it was read from.
///
/// Making one allocates nothing in steady state: the handle's owner is recycled (one is made only
/// when more frames are out at once than ever before, and kept), its record is Daedalus's pooled
/// one, and the frame costs one atomic increment; nothing is copied. A producer that refills one
/// output frame takes it back writable with [`StyxFrame::try_reclaim`] once the graph has let it
/// go. [`StyxFrame::generation`] tells frames of one buffer apart.
#[derive(Clone)]
pub struct StyxFrame(SharedForeign);

impl StyxFrame {
    /// A frame from a pool lease. The import length is the pool's `size.allocation()`. `None` when
    /// that overflows.
    pub fn from_lease<M: Send + Sync + 'static>(
        lease: FrameLease<M>,
        size: BufferSize,
    ) -> Option<Self> {
        Self::from_lease_with_second(lease, size, None)
    }

    /// Like [`StyxFrame::from_lease`], attaching an optional companion frame (for example `isp1`
    /// paired with `isp0`) held for this frame's lifetime and read with [`StyxFrame::second`].
    pub fn from_lease_with_second<M: Send + Sync + 'static>(
        lease: FrameLease<M>,
        size: BufferSize,
        second: Option<StyxFrame>,
    ) -> Option<Self> {
        let import_len = u64::try_from(size.allocation()?).ok()?;
        Some(Self::made(Held::from_lease_with_second(
            lease.erase(),
            import_len,
            second,
        )))
    }

    /// A frame a ring reader holds. The import length is the buffer's own length. The value keeps
    /// the ring's hold, so the producer keeps the buffer while the graph has the value.
    #[cfg(feature = "ring")]
    pub fn from_ring(frame: Frame) -> Self {
        Self::from_ring_with_second(frame, None)
    }

    /// Like [`StyxFrame::from_ring`], attaching an optional companion frame (for example the
    /// `isp1` frame with the same id) held for this frame's lifetime and read with
    /// [`StyxFrame::second`].
    #[cfg(feature = "ring")]
    pub fn from_ring_with_second(frame: Frame, second: Option<StyxFrame>) -> Self {
        let import_len = frame.lease().memory().len() as u64;
        Self::made(Held::from_ring_with_second(
            frame.lease().erase(),
            frame,
            import_len,
            second,
        ))
    }

    fn made(held: Held) -> Self {
        Self(SharedForeign::new(handle(held)))
    }

    /// The frame's lease back, writable, when this value is its only holder: no other value, cell
    /// or handle holds the frame and no other lease shares its buffer. Its generation is renewed
    /// ([`FrameLease::renew`]), so the frame refilled into it is another frame to every reader.
    /// Nothing is allocated; [`StyxFrame::from_lease`] makes it a value again.
    ///
    /// The value back when it is not the only holder, when it was made by another build, when it
    /// holds a ring's frame (the ring's producer owns that buffer), or when the frame's metadata
    /// is not an `M`.
    pub fn try_reclaim<M: Send + Sync + 'static>(self) -> Result<FrameLease<M>, Self> {
        let Some(held) = self.held() else {
            return Err(self);
        };
        if held.has_ring() || !held.lease.is::<M>() {
            return Err(self);
        }
        // Each count is read with acquire, so a holder's last use comes before the refill. While
        // every count is 1 and this value holds it, nothing can take another.
        let sole = self.record_refs() == 1 && owner_refs(held) == 1 && held.lease.holders() == 1;
        if !sole {
            return Err(self);
        }
        let lease = held.lease.share();
        // The value's count was the only one on the record, whose handle was the owner's only
        // count: this lets the `Held` go (its share and its read bracket), leaving `lease` alone.
        drop(self);
        let Ok(mut lease) = lease.downcast::<M>() else {
            unreachable!("the metadata type was checked above");
        };
        let renewed = lease.renew();
        debug_assert!(renewed, "the reclaimed lease is the frame's only one");
        Ok(lease)
    }

    /// Counts on this value's record: values and cells holding it.
    fn record_refs(&self) -> usize {
        // A bitwise copy of the value, turned into its record pointer at once: `into_record`
        // forgets the copy, so no count is taken or given back.
        // SAFETY: `self.0` stays owned by `self`; the copy is never dropped.
        let record = unsafe { core::ptr::read(&self.0) }.into_record();
        // SAFETY: this value's count keeps the record live while it is read.
        unsafe { record.as_ref() }.refs.load(Ordering::Acquire)
    }

    /// A frame from a foreign handle, any build's: it must implement `styx:frame` v2. Refused,
    /// naming both interfaces, when it does not.
    pub fn checked(shared: SharedForeign) -> Result<Self, ForeignInterfaceMismatch> {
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

    /// A handle of its own to the frame (one count), to feed a graph with
    /// (`HostGraph::feed_foreign`).
    pub fn handle(&self) -> ForeignHandle {
        self.0.handle().clone()
    }

    /// The handle, giving this value's count up to it: the frame is held by the handle alone.
    pub fn into_handle(self) -> ForeignHandle {
        self.handle()
    }

    /// The dma-buf the frame lends (`daedalus:dmabuf`): descriptor, offset, import length.
    /// `None` for a frame not in a dma-buf, which a device reads from its bytes
    /// (`daedalus:bytes`), and for a handle whose descriptor is broken.
    pub fn dmabuf(&self) -> Option<LentDmaBuf<'_>> {
        lent_dmabuf(self.0.handle()).ok().flatten()
    }

    fn view(&self) -> ForeignRef<'_, FrameInterface> {
        // Checked when the frame was made by `checked` or this build's table. A handle Daedalus
        // gives a node's frame port is unchecked (`ForeignTyped::from_shared`): another build's
        // `styx:frame` of another version, or another type fed to the port. Reading it panics,
        // which Daedalus catches at the node and reports as the node's fault with this text, so it
        // names both interfaces within a fault reason's 120 bytes.
        match self.0.view::<FrameInterface>() {
            Ok(view) => view,
            Err(mismatch) => panic!(
                "not a frame: `{}` v{} given for `{}` v{}",
                mismatch.found.key(),
                mismatch.found.version,
                mismatch.expected.key(),
                mismatch.expected.version
            ),
        }
    }

    /// The frame's own object, when this build made it: its table is this build's.
    fn held(&self) -> Option<&Held> {
        let view = self.view();
        if !core::ptr::eq(view.vtable(), &FRAME_TABLE) {
            return None;
        }
        // SAFETY: a handle with this build's table was made by `foreign::handle`, and its data is
        // the `Held` of a recycled owner, alive while this value holds the handle.
        Some(unsafe { &*view.data().cast::<Held>() })
    }

    /// The frame as a lease, read in place: its planes ([`ErasedLease::read`]), layouts, entry,
    /// progress and metadata. `Some` in the build that made the frame (a linked node); a plugin
    /// built apart gets `None` and reads the frame through [`StyxFrame::entry`],
    /// [`StyxFrame::buffer`] and [`StyxFrame::bytes`].
    pub fn lease(&self) -> Option<&ErasedLease> {
        self.held().map(|held| &held.lease)
    }

    /// The companion frame paired with this one (for example the `isp1` frame with the same id as
    /// an `isp0` frame), held by this frame for its lifetime. `None` when no companion was
    /// attached.
    ///
    /// A GPU node moves only the outer frame (`isp0`), not the companion. In the build that made
    /// the frame this clones the companion handle in place with one atomic increment and no
    /// allocation; across a plugin boundary it reads the companion through
    /// [`crate::SecondFrameInterface`].
    pub fn second(&self) -> Option<StyxFrame> {
        if let Some(held) = self.held() {
            return held.second.clone();
        }
        let view = self.0.view::<SecondFrameInterface>().ok()?;
        let mut slot = MaybeUninit::<ForeignHandle>::uninit();
        // SAFETY: `view` is this handle's `SecondFrameInterface`, called with its data and a
        // writable slot; the function initializes `slot` iff it returns `true`.
        let present = unsafe { (view.vtable().second)(view.data(), &mut slot) };
        if !present {
            return None;
        }
        // SAFETY: `second` returned `true`, so `slot` holds a valid retained `ForeignHandle`.
        let handle = unsafe { slot.assume_init() };
        Self::checked(SharedForeign::new(handle)).ok()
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

    /// The shared ring's monotonic entry sequence number (`styx_socket::Frame::seq`), when this
    /// frame was created from a ring reader in this build; `None` otherwise.
    #[cfg(feature = "ring")]
    pub fn ring_seq(&self) -> Option<u64> {
        self.held().and_then(Held::ring_seq)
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

    /// The frame's transfer, in any build (through `styx:frame_tone`); unknown for a frame of a
    /// build that gives no tone interface.
    pub fn transfer(&self) -> styx_format::Transfer {
        if let Some(lease) = self.lease() {
            return lease.format().transfer;
        }
        let Ok(view) = self.0.view::<FrameToneInterface>() else {
            return styx_format::Transfer::Unknown;
        };
        // SAFETY: the table is the handle's own, called with its data while the handle is held.
        let code = unsafe { (view.vtable().transfer)(view.data()) };
        u8::try_from(code).map_or(
            styx_format::Transfer::Unknown,
            styx_format::Transfer::from_code,
        )
    }

    /// The tone curve the frame was made with, for a frame labelled
    /// [`styx_format::Transfer::Curve`] read from a camera's socket: `None` for a frame with no
    /// curve, and when the camera has sent a later curve since this frame was made (take the
    /// frame as its transfer says, then). Reads the producer's state page: call it when
    /// [`StyxFrame::tone_seq`] moves, not on every frame.
    pub fn tone(&self) -> Option<styx_format::ToneCurve> {
        self.tone_parts().1
    }

    /// A stamp that moves each time the camera sends a curve: frames with the last frame's stamp
    /// have its curve. 0 for a frame with no curve to give.
    pub fn tone_seq(&self) -> u8 {
        self.tone_parts().0
    }

    fn tone_parts(&self) -> (u8, Option<styx_format::ToneCurve>) {
        if let Some(held) = self.held() {
            return held.tone();
        }
        let Ok(view) = self.0.view::<FrameToneInterface>() else {
            return (0, None);
        };
        let mut knots = [0_u16; 2 * styx_format::MAX_TONE_KNOTS];
        let mut stamp = 0_u8;
        // SAFETY: as for `transfer`, with room for every knot and a byte for the stamp.
        let n = unsafe {
            (view.vtable().tone)(
                view.data(),
                knots.as_mut_ptr(),
                styx_format::MAX_TONE_KNOTS as u32,
                &mut stamp,
            )
        } as usize;
        let mut pairs = [[0_u16; 2]; styx_format::MAX_TONE_KNOTS];
        for (pair, knot) in pairs.iter_mut().zip(knots.as_chunks::<2>().0) {
            *pair = *knot;
        }
        let curve = pairs
            .get(..n)
            .filter(|p| !p.is_empty())
            .and_then(styx_format::ToneCurve::new);
        (stamp, curve)
    }

    /// Which frame of its buffer this is: new on every acquire of the buffer and every
    /// [`StyxFrame::try_reclaim`], the same for every holder of one frame and in every build
    /// (through the interface, `FrameEntryC::generation`). With the buffer it names one frame where
    /// the id, the timestamp and the buffer's address all repeat.
    pub fn generation(&self) -> u64 {
        self.entry().generation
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

    /// Whether CPU reads of this frame's mapping are uncached or write-combined (hinting that a
    /// multi-pass CPU consumer should copy sequentially once into cached memory). Uses the
    /// underlying [`styx_frame::BufferMemory::cpu_uncached`] in the build that made the frame, and
    /// falls back to `self.memory_kind() == MemoryKind::Dmabuf` across a plugin boundary.
    pub fn is_cpu_uncached(&self) -> bool {
        self.lease().map_or_else(
            || self.memory_kind() == MemoryKind::Dmabuf,
            ErasedLease::is_cpu_uncached,
        )
    }

    /// The length Daedalus imports the dma-buf with.
    pub fn import_len(&self) -> u64 {
        self.buffer().import_len
    }

    /// The frame's row progress when handed out before completion
    /// ([`styx_frame::FrameLease::progress`]). `None` for a complete frame or a frame created in
    /// another build.
    pub fn progress(&self) -> Option<styx_frame::FrameProgressRef<'_>> {
        self.lease().and_then(ErasedLease::progress)
    }

    /// Rows ready to read from the top of the frame. Returns the full frame height for complete
    /// frames (and across plugin boundaries), or the rows final so far for a progressive/sliced
    /// frame.
    pub fn rows_ready(&self) -> u32 {
        self.lease()
            .map_or_else(|| self.entry().height, ErasedLease::rows_ready)
    }

    /// Waits up to `timeout` until at least `at_least` rows are ready, or the frame completes or
    /// fails. Returns [`styx_frame::ProgressWait::Complete`] immediately for complete frames (and
    /// across plugin boundaries).
    pub fn wait_rows(
        &self,
        at_least: u32,
        timeout: std::time::Duration,
    ) -> styx_frame::ProgressWait {
        self.lease()
            .map_or(styx_frame::ProgressWait::Complete, |lease| {
                lease.wait_rows(at_least, timeout)
            })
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
    // A frame is a lease on one ring buffer: a copy of it would be a second frame with the same id
    // and none of the ring's accounting. Every graph that would copy or convert one is refused
    // when it is planned (`CopyRefused`, naming the node and the port); a handoff, an import and
    // a read in place are not copies, so a frame still moves and is read as it is.
    const COPY: CopyRule = CopyRule::Refused;
}

impl ForeignTyped for StyxFrame {
    /// A handle of any build. A handle that is not a `styx:frame` v2 panics where a frame's table
    /// is first read, naming both interfaces; in a node, Daedalus reports that as the node's fault
    /// ([`StyxFrame::checked`] is the checked way in).
    fn from_shared(shared: SharedForeign) -> Self {
        Self(shared)
    }

    fn shared(&self) -> &SharedForeign {
        &self.0
    }

    fn into_shared(self) -> SharedForeign {
        self.0
    }
}

/// The dma-buf memory space, listing the moves of a `styx:frame` between it and the host. Add it
/// to a plan beside the other backends.
pub fn dmabuf_memory() -> DmaBufMemory {
    DmaBufMemory::new().with_foreign(StyxFrame::KEY)
}

/// `backend`, also importing `styx:frame` values' dma-bufs (`daedalus:dmabuf`, read-only).
#[cfg(feature = "wgpu")]
pub fn with_frames(backend: daedalus_wgpu::WgpuBackend) -> daedalus_wgpu::WgpuBackend {
    backend.with_dmabuf_foreign(StyxFrame::KEY, true)
}

/// `backend`, a loaded plugin's, listing `styx:frame` as a type held by foreign handles: a frame
/// reaches the plugin's nodes as it is, by reference, and one it gives back is the same frame. The
/// listing is what refuses, when the graph is planned, a plugin built before Daedalus had foreign
/// cells (it could not read a frame), naming the node, the port and the type.
#[cfg(feature = "plugin")]
pub fn with_plugin_frames(
    backend: daedalus_loader::PluginBackend,
) -> daedalus_loader::PluginBackend {
    backend.with_foreign(StyxFrame::KEY)
}
