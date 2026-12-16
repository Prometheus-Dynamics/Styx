//! The `styx:frame` foreign interface, version 2: what a frame's handle answers in any build, a
//! plugin's included. The table and its records are `repr(C)` and name no Rust type of Styx's, so
//! a separately built library reads a frame through them, in place.
//!
//! A change to a record ([`FrameEntryC`], [`FrameBufferC`], [`FramePlaneC`]) or to [`MAX_PLANES`]
//! is not seen by the interface's layout hash, which covers the table's own field text only: it
//! must bump [`FRAME_VERSION`]. `tests/foreign.rs` pins each record's size, alignment and field
//! offsets, so such a change fails there first.

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use std::sync::{Mutex, PoisonError};

use daedalus_abi::{
    ForeignHandle, ForeignInterfaces, ForeignOwner, ProvideForeignSet, foreign_interface,
};
use daedalus_dmabuf::{BytesInterface, BytesTable, DmaBufInterface, DmaBufTable, NO_DMABUF};
use styx_controls::FrameMetadata;
use styx_frame::{CpuAccess, ErasedLease, MemoryKind};
#[cfg(feature = "ring")]
use styx_socket::Frame;

use crate::value::StyxFrame;

/// The interface's version. Bump it with any change to the records below or to [`MAX_PLANES`].
pub const FRAME_VERSION: u32 = 2;

/// The companion-frame interface's version (`styx:frame_second`).
pub const SECOND_FRAME_VERSION: u32 = 1;
/// The version of [`FrameToneInterface`].
pub const TONE_FRAME_VERSION: u32 = 1;

/// Planes a frame's entry carries at most (`styx_format::MAX_PLANES`).
pub const MAX_PLANES: usize = styx_format::MAX_PLANES;

/// [`FrameBufferC::kind`]: heap memory of the producer's process, not passed by descriptor.
pub const MEMORY_HOST: u32 = 0;
/// [`FrameBufferC::kind`]: a memfd.
pub const MEMORY_MEMFD: u32 = 1;
/// [`FrameBufferC::kind`]: a dma-buf.
pub const MEMORY_DMABUF: u32 = 2;
/// [`FrameBufferC::kind`]: GPU memory, not mapped for the CPU.
pub const MEMORY_GPU: u32 = 3;

/// One plane: where it starts in the buffer, bytes from row to row, and its bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FramePlaneC {
    pub offset: u64,
    pub stride: u64,
    pub len: u64,
}

/// A frame's entry: its id, capture time (`CLOCK_MONOTONIC` ns), generation, FourCC, size and
/// planes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameEntryC {
    pub id: u64,
    pub timestamp_ns: u64,
    /// Which frame of its buffer this is (`styx_frame::FrameLease::generation`): new on every
    /// acquire of the buffer and every renewal, the same for every holder of one frame. With the
    /// buffer ([`FrameBufferC`]'s descriptor and offset) it names one frame where the id, the
    /// timestamp and the buffer's address all repeat.
    pub generation: u64,
    /// The FourCC, little-endian as V4L2 and DRM write it.
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
    /// Planes used, at most [`MAX_PLANES`].
    pub planes: u32,
    pub plane: [FramePlaneC; MAX_PLANES],
}

/// Where a frame's bytes live. The descriptor is borrowed: valid while the handle is held.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameBufferC {
    /// The buffer's descriptor, -1 when it has none (host or GPU memory).
    pub fd: i32,
    /// [`MEMORY_HOST`], [`MEMORY_MEMFD`], [`MEMORY_DMABUF`] or [`MEMORY_GPU`].
    pub kind: u32,
    /// 1 when the descriptor only allows reading.
    pub read_only: u32,
    pub reserved: u32,
    /// Where the frame starts in the descriptor, in bytes.
    pub offset: u64,
    /// The buffer's mapped length, from `offset`.
    pub len: u64,
    /// The length a device imports the dma-buf with: the pool's allocation (payload and GPU
    /// slack), or the buffer's own length for a ring frame.
    pub import_len: u64,
}

foreign_interface! {
    /// A Styx frame, as any build reads it: key `styx:frame`, version [`FRAME_VERSION`].
    pub interface FrameInterface("styx:frame", version = 2);
    /// The functions of a frame's handle. Each takes the handle's data pointer.
    pub struct FrameTable {
        /// Writes the frame's entry.
        pub entry: unsafe extern "C" fn(*const c_void, *mut FrameEntryC),
        /// Writes where the frame's bytes live.
        pub buffer: unsafe extern "C" fn(*const c_void, *mut FrameBufferC),
        /// The frame's bytes in this process's mapping, and their length; null when the buffer
        /// is not mapped here. The first call opens a CPU read bracket, held until the frame's
        /// last holder lets it go.
        pub bytes: unsafe extern "C" fn(*const c_void, *mut u64) -> *const u8,
        /// Writes the frame's metadata blob (`styx_controls::FrameMetadata` wire form) into
        /// `cap` bytes at the pointer, and returns its length: 0 when the frame carries none or
        /// it does not fit.
        pub meta: unsafe extern "C" fn(*const c_void, *mut u8, u64) -> u64,
    }
}

const _: () = assert!(FRAME_VERSION == 2, "the interface above says version 2");

foreign_interface! {
    /// Optional companion frame (the paired `isp1` frame of an `isp0` frame), key
    /// `styx:frame_second`, version [`SECOND_FRAME_VERSION`].
    pub interface SecondFrameInterface("styx:frame_second", version = 1);
    /// The functions of a frame's companion interface. Each takes the handle's data pointer.
    pub struct SecondFrameTable {
        /// Writes a retained `ForeignHandle` to the companion frame into `out` and returns `true`;
        /// returns `false` (leaving `out` uninitialised) when the frame carries no companion.
        pub second: unsafe extern "C" fn(*const c_void, *mut MaybeUninit<ForeignHandle>) -> bool,
    }
}

const _: () = assert!(
    SECOND_FRAME_VERSION == 1,
    "the interface above says version 1"
);

foreign_interface! {
    /// A frame's transfer and tone curve, key `styx:frame_tone`, version [`TONE_FRAME_VERSION`]:
    /// apart from `styx:frame`, so a plugin built before it reads frames as it did.
    pub interface FrameToneInterface("styx:frame_tone", version = 1);
    /// The functions of a frame's tone interface. Each takes the handle's data pointer.
    pub struct FrameToneTable {
        /// The frame's transfer, as `styx_format::Transfer::code` (0 unknown, 1 linear, 2 sRGB,
        /// 3 BT.709, 4 curve).
        pub transfer: unsafe extern "C" fn(*const c_void) -> u32,
        /// Writes the frame's tone stamp at the `u8` pointer and, when the frame has its curve,
        /// its knots as `linear, code` pairs of `u16` into the `u16` pointer, which holds
        /// `2 * cap` of them. Returns the knots written: 0 when the frame has no curve, or a later
        /// one is sent, or it does not fit (`styx_format::MAX_TONE_KNOTS` always does).
        pub tone: unsafe extern "C" fn(*const c_void, *mut u16, u32, *mut u8) -> u32,
    }
}

const _: () = assert!(
    TONE_FRAME_VERSION == 1,
    "the interface above says version 1"
);

/// What a frame's handle owns: a share of the frame, the ring's hold for a frame read from a
/// ring, and an optional companion frame (`isp1` paired with `isp0`). Dropping the last holder drops
/// this, which lets every held buffer go.
pub(crate) struct Held {
    /// Declared first, so the share is let go before the ring's hold.
    pub(crate) lease: ErasedLease,
    /// The producer keeps the buffer while this lives; it also gives the frame's tone.
    #[cfg(feature = "ring")]
    ring: Option<Frame>,
    /// Optional companion frame (e.g. `isp1` paired with `isp0`), held for this frame's lifetime.
    pub(crate) second: Option<StyxFrame>,
    pub(crate) import_len: u64,
    /// Whether the CPU read bracket is open (opened by the first `bytes`).
    bracket: AtomicBool,
}

impl Held {
    pub(crate) fn from_lease_with_second(
        lease: ErasedLease,
        import_len: u64,
        second: Option<StyxFrame>,
    ) -> Self {
        Self {
            lease,
            #[cfg(feature = "ring")]
            ring: None,
            second,
            import_len,
            bracket: AtomicBool::new(false),
        }
    }

    #[cfg(feature = "ring")]
    pub(crate) fn from_ring_with_second(
        lease: ErasedLease,
        ring: Frame,
        import_len: u64,
        second: Option<StyxFrame>,
    ) -> Self {
        Self {
            lease,
            ring: Some(ring),
            second,
            import_len,
            bracket: AtomicBool::new(false),
        }
    }

    /// Whether this holds a ring's frame.
    pub(crate) fn has_ring(&self) -> bool {
        #[cfg(feature = "ring")]
        {
            self.ring.is_some()
        }
        #[cfg(not(feature = "ring"))]
        {
            false
        }
    }

    /// The shared ring's entry sequence number, when this frame came from a ring reader.
    #[cfg(feature = "ring")]
    pub(crate) fn ring_seq(&self) -> Option<u64> {
        self.ring.as_ref().map(Frame::seq)
    }

    pub(crate) fn entry(&self) -> FrameEntryC {
        let entry = self.lease.entry();
        let mut out = FrameEntryC {
            id: entry.id,
            timestamp_ns: entry.timestamp_ns,
            generation: self.lease.generation(),
            fourcc: entry.format.code.to_u32(),
            width: entry.format.resolution.width.get(),
            height: entry.format.resolution.height.get(),
            planes: 0,
            plane: [FramePlaneC::default(); MAX_PLANES],
        };
        for (slot, layout) in out.plane.iter_mut().zip(entry.layouts.iter()) {
            *slot = FramePlaneC {
                offset: layout.offset as u64,
                stride: layout.stride as u64,
                len: layout.len as u64,
            };
            out.planes += 1;
        }
        out
    }

    pub(crate) fn buffer(&self) -> FrameBufferC {
        let memory = self.lease.memory();
        let kind = match memory.kind() {
            MemoryKind::Host => MEMORY_HOST,
            MemoryKind::Memfd => MEMORY_MEMFD,
            MemoryKind::Dmabuf => MEMORY_DMABUF,
            MemoryKind::Gpu => MEMORY_GPU,
        };
        FrameBufferC {
            fd: memory.fd().map_or(-1, |fd| fd.as_raw_fd()),
            kind,
            read_only: u32::from(!memory.cpu_writable()),
            reserved: 0,
            offset: u64::try_from(memory.fd_offset()).unwrap_or(u64::MAX),
            len: memory.len() as u64,
            import_len: self.import_len,
        }
    }

    /// The buffer's bytes in this process's mapping, inside the read bracket.
    pub(crate) fn bytes(&self) -> Option<&[u8]> {
        let memory = self.lease.memory();
        let ptr = memory.cpu_ptr()?;
        if !self.bracket.swap(true, Ordering::AcqRel) {
            memory.begin_cpu(CpuAccess::Read);
        }
        // SAFETY: `cpu_ptr` is the start of `memory.len()` bytes of this buffer's mapping (Styx's
        // `BufferMemory` contract). The share owns the buffer and lives as long as `self`, and
        // the borrow is of `self`, so the mapping cannot be unmapped under the slice. While a
        // share lives no lease may write the frame, and the read bracket opened above covers a
        // dma-buf until `Drop` ends it.
        Some(unsafe { core::slice::from_raw_parts(ptr.as_ptr(), memory.len()) })
    }

    /// The frame's tone stamp and the curve it was made with (`styx_socket::Frame::tone`): a
    /// ring's frame only.
    pub(crate) fn tone(&self) -> (u8, Option<styx_format::ToneCurve>) {
        #[cfg(feature = "ring")]
        if let Some(ring) = self.ring.as_ref() {
            return (ring.tone_seq(), ring.tone());
        }
        (0, None)
    }

    pub(crate) fn meta(&self, out: &mut [u8]) -> usize {
        if let Some(meta) = self.lease.meta_any().downcast_ref::<FrameMetadata>() {
            return meta.to_bytes(out);
        }
        #[cfg(feature = "ring")]
        if let Some(ring) = self.ring.as_ref() {
            let user = ring.user();
            if !user.is_empty() && out.len() >= user.len() {
                out[..user.len()].copy_from_slice(user);
                return user.len();
            }
        }
        0
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if self.bracket.load(Ordering::Acquire) {
            self.lease.memory().end_cpu(CpuAccess::Read);
        }
    }
}

/// # Safety
///
/// `data` is a live `Held` (the handle's data pointer, while the handle is held).
unsafe fn held<'a>(data: *const c_void) -> &'a Held {
    // SAFETY: the caller's contract.
    unsafe { &*data.cast::<Held>() }
}

unsafe extern "C" fn entry(data: *const c_void, out: *mut FrameEntryC) {
    // SAFETY: the table is called with its handle's data, a live `Held`, and a record to write.
    unsafe { out.write(held(data).entry()) }
}

unsafe extern "C" fn buffer(data: *const c_void, out: *mut FrameBufferC) {
    // SAFETY: as for `entry`.
    unsafe { out.write(held(data).buffer()) }
}

unsafe extern "C" fn bytes(data: *const c_void, len: *mut u64) -> *const u8 {
    // SAFETY: as for `entry`; the slice lives as long as the handle that holds the frame.
    let found = unsafe { held(data) }.bytes();
    let (ptr, n) = found.map_or((core::ptr::null(), 0), |b| (b.as_ptr(), b.len() as u64));
    // SAFETY: `len` is the caller's record to write.
    unsafe { len.write(n) };
    ptr
}

unsafe extern "C" fn meta(data: *const c_void, out: *mut u8, cap: u64) -> u64 {
    let Ok(cap) = usize::try_from(cap) else {
        return 0;
    };
    if out.is_null() || cap == 0 {
        return 0;
    }
    // SAFETY: the caller lends `cap` writable bytes at `out`.
    let out = unsafe { core::slice::from_raw_parts_mut(out, cap) };
    // SAFETY: as for `entry`.
    unsafe { held(data) }.meta(out) as u64
}

/// This build's table: a handle whose table is this one holds a `Held` of this build.
pub(crate) static FRAME_TABLE: FrameTable = FrameTable {
    entry,
    buffer,
    bytes,
    meta,
};

// `daedalus:dmabuf` v1: the frame's dma-buf, lent. Its contract is Daedalus's: the same fd for
// the value's life, never given. A frame not in a dma-buf (host, memfd, GPU memory), or one whose
// import length its dma-buf can't hold, lends none: `NO_DMABUF`, so `lent_dmabuf` is `Ok(None)`
// and a reader takes the frame's bytes (`daedalus:bytes`) instead.

extern "C" fn dmabuf_fd(data: *const c_void) -> i32 {
    // SAFETY: the set's tables are called with its handle's data, a live `Held`.
    let buffer = unsafe { held(data) }.buffer();
    if buffer.kind != MEMORY_DMABUF || buffer.fd < 0 || buffer.import_len > buffer.len {
        return NO_DMABUF;
    }
    buffer.fd
}

extern "C" fn dmabuf_offset(data: *const c_void) -> u64 {
    // SAFETY: as for `dmabuf_fd`.
    unsafe { held(data) }.buffer().offset
}

extern "C" fn dmabuf_len(data: *const c_void) -> u64 {
    // SAFETY: as for `dmabuf_fd`.
    unsafe { held(data) }.import_len
}

/// A frame is read-only to the graph, whatever its descriptor allows: nothing writes through it.
extern "C" fn dmabuf_read_only(_: *const c_void) -> bool {
    true
}

pub(crate) static DMABUF_TABLE: DmaBufTable = DmaBufTable {
    fd: dmabuf_fd,
    offset: dmabuf_offset,
    len: dmabuf_len,
    read_only: dmabuf_read_only,
};

// `daedalus:bytes` v1: the frame's bytes in this process's mapping, lent to read, unchanged for the
// value's life (no lease may write while a share lives, and the read bracket opens on the first
// call and ends with the frame). Null for a frame not mapped here (GPU memory).
extern "C" fn bytes_lent(data: *const c_void, len: *mut usize) -> *const u8 {
    // SAFETY: as for `dmabuf_fd`.
    let found = unsafe { held(data) }.bytes();
    let (ptr, n) = found.map_or((core::ptr::null(), 0), |b| (b.as_ptr(), b.len()));
    if !len.is_null() {
        // SAFETY: the caller's length to write.
        unsafe { len.write(n) };
    }
    ptr
}

pub(crate) static BYTES_TABLE: BytesTable = BytesTable { ptr: bytes_lent };

unsafe extern "C" fn second_frame(
    data: *const c_void,
    out: *mut MaybeUninit<ForeignHandle>,
) -> bool {
    if out.is_null() {
        return false;
    }
    // SAFETY: the set's tables are called with its handle's data, a live `Held`.
    let Some(second) = unsafe { held(data) }.second.as_ref() else {
        return false;
    };
    // SAFETY: `out` is a valid non-null slot for a `ForeignHandle`, written once before returning `true`.
    unsafe { (*out).write(second.handle()) };
    true
}

pub(crate) static SECOND_TABLE: SecondFrameTable = SecondFrameTable {
    second: second_frame,
};

unsafe extern "C" fn tone_transfer(data: *const c_void) -> u32 {
    // SAFETY: as for `entry`.
    u32::from(unsafe { held(data) }.lease.format().transfer.code())
}

unsafe extern "C" fn tone_knots(
    data: *const c_void,
    out: *mut u16,
    cap: u32,
    stamp: *mut u8,
) -> u32 {
    // SAFETY: as for `entry`.
    let (seq, curve) = unsafe { held(data) }.tone();
    if !stamp.is_null() {
        // SAFETY: the caller's byte to write.
        unsafe { stamp.write(seq) };
    }
    let Some(curve) = curve else {
        return 0;
    };
    let knots = curve.knots();
    if out.is_null() || (cap as usize) < knots.len() {
        return 0;
    }
    // SAFETY: the caller lends `2 * cap` writable `u16`s at `out`, and `knots.len() <= cap`.
    let out = unsafe { core::slice::from_raw_parts_mut(out, 2 * knots.len()) };
    for (pair, knot) in out.as_chunks_mut::<2>().0.iter_mut().zip(knots) {
        *pair = *knot;
    }
    knots.len() as u32
}

pub(crate) static TONE_TABLE: FrameToneTable = FrameToneTable {
    transfer: tone_transfer,
    tone: tone_knots,
};

// Every function of `FRAME_TABLE`, `DMABUF_TABLE`, `BYTES_TABLE`, `SECOND_TABLE` and `TONE_TABLE` takes the data
// of a handle made by `handle` below (the only handles made with these tables), which is a live
// `Held` while the handle is held. The handle is a set (`daedalus:interfaces` v1).
daedalus_abi::provide_foreign_set!(Held: [
    FrameInterface = &FRAME_TABLE,
    DmaBufInterface = &DMABUF_TABLE,
    BytesInterface = &BYTES_TABLE,
    SecondFrameInterface = &SECOND_TABLE,
    FrameToneInterface = &TONE_TABLE,
]);

/// The owner of one frame's `Held`, recycled: a handle's count on it, the `Held` while a handle
/// holds it, and the link of the free list while none does. Owners are made when no free one is
/// left and never freed, so a steady stream of frames reuses as many as it has frames out at once
/// and allocates nothing: the handle's record is Daedalus's own pooled one.
#[repr(C)]
pub(crate) struct Owner {
    /// First, so a handle's data (the `Held`) is the owner's own address.
    held: UnsafeCell<MaybeUninit<Held>>,
    /// Handles holding the owner; 0 while it is on the free list.
    refs: AtomicUsize,
    /// The next free owner, while this one is free. Read and written under `FREE` only.
    next: UnsafeCell<*mut Owner>,
}

/// The free owners: a list through `Owner::next`.
struct Free(*mut Owner);

// SAFETY: the list's owners are `'static` and touched through it only under the mutex.
unsafe impl Send for Free {}

static FREE: Mutex<Free> = Mutex::new(Free(core::ptr::null_mut()));

/// A free owner, or a new one when none is left (the only allocation, once per frame out at a
/// time).
fn free_owner() -> &'static Owner {
    let mut free = FREE.lock().unwrap_or_else(PoisonError::into_inner);
    let head = free.0;
    if !head.is_null() {
        // SAFETY: owners on the list are `'static` and free: no handle reads them, and the lock
        // is held, so `next` is this call's to read.
        let owner = unsafe { &*head };
        // SAFETY: as above: the lock is held, and `next` is read under it only.
        free.0 = unsafe { *owner.next.get() };
        return owner;
    }
    drop(free);
    Box::leak(Box::new(Owner {
        held: UnsafeCell::new(MaybeUninit::uninit()),
        refs: AtomicUsize::new(0),
        next: UnsafeCell::new(core::ptr::null_mut()),
    }))
}

/// The handle of a frame, offering every interface of the set, with one count on a recycled
/// owner of `held`.
pub(crate) fn handle(held: Held) -> ForeignHandle {
    let owner = free_owner();
    // SAFETY: a free owner is this call's alone (taken off the list, or new), and holds no `Held`.
    unsafe { (*owner.held.get()).write(held) };
    owner.refs.store(1, Ordering::Release);
    let data: *const c_void = owner.held.get().cast_const().cast();
    let keep = ForeignOwner {
        ptr: core::ptr::from_ref(owner).cast(),
        retain: owner_retain,
        release: owner_release,
    };
    // SAFETY: the owner keeps the `Held` at `data` alive while a count on it is held, and the set's
    // tables (`provide_foreign_set!` above) take a live `Held`. The handle takes the one count.
    unsafe { ForeignHandle::from_raw_parts::<ForeignInterfaces>(data, Held::interfaces(), keep) }
}

/// Handles holding `held`'s owner now. `held` is a handle's data, made by [`handle`].
pub(crate) fn owner_refs(held: &Held) -> usize {
    // SAFETY: `Owner` is `repr(C)` with the `Held` first, so the `Held`'s address is the owner's.
    let owner = unsafe { &*core::ptr::from_ref(held).cast::<Owner>() };
    owner.refs.load(Ordering::Acquire)
}

unsafe extern "C" fn owner_retain(ptr: *const c_void) {
    // SAFETY: `ptr` is an owner (`handle`) a handle still counts on.
    let owner = unsafe { &*ptr.cast::<Owner>() };
    owner.refs.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "C" fn owner_release(ptr: *const c_void) {
    // SAFETY: as for `owner_retain`; this gives up that count.
    let owner = unsafe { &*ptr.cast::<Owner>() };
    // Release, then acquire on the last: the `Held` is dropped after every holder's last use.
    if owner.refs.fetch_sub(1, Ordering::Release) != 1 {
        return;
    }
    fence(Ordering::Acquire);
    // SAFETY: that was the last count, so no handle reads the `Held` now: it is dropped once.
    unsafe { (*owner.held.get()).assume_init_drop() };
    let mut free = FREE.lock().unwrap_or_else(PoisonError::into_inner);
    // SAFETY: the owner is free and this call's alone until it is on the list.
    unsafe { *owner.next.get() = free.0 };
    free.0 = core::ptr::from_ref(owner).cast_mut();
}
