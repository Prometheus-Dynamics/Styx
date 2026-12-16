//! The pool: buffers given once, a slot per buffer.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::fmt;

use crate::entry::FrameEntry;
use crate::lease::FrameLease;
use crate::memory::{BufferMemory, CpuAccess, HostMemory};
use crate::sync::{Arc, AtomicBool, AtomicU32, AtomicUsize, Ordering, try_update};

/// Why [`FramePool::acquire`] gave no buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquireError {
    /// Every buffer is held. Nothing was allocated; drop the frame.
    Exhausted,
    /// A plane of the entry ends past the buffer's payload (or its end overflows).
    TooSmall { needed: usize, len: usize },
    /// [`FramePool::acquire_at`]: a lease on buffer `index` is still out.
    Held { index: usize },
    /// [`FramePool::acquire_at`]: the pool has no buffer `index`.
    NoSuchBuffer { index: usize },
}

impl fmt::Display for AcquireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exhausted => f.write_str("every buffer in the pool is held"),
            Self::TooSmall { needed, len } => {
                write!(f, "frame needs {needed} bytes, the buffer has {len}")
            }
            Self::Held { index } => write!(f, "buffer {index} is still held"),
            Self::NoSuchBuffer { index } => write!(f, "the pool has no buffer {index}"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for AcquireError {}

/// How big a pool's buffers are: the bytes frames may use, and the slack after them.
///
/// The slack is room past the payload that a GPU reads when it imports the buffer (some GPUs
/// fetch up to a few hundred bytes past the last row, and refuse a dma-buf without it). The pool
/// asks for `payload + gpu_slack` once, when its buffers are made, so a GPU import of any buffer
/// in it is never refused for length. Frames never use the slack.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct BufferSize {
    /// Bytes a frame may use, from offset 0.
    pub payload: usize,
    /// Bytes past the payload left for a GPU import.
    pub gpu_slack: usize,
}

impl BufferSize {
    pub const fn new(payload: usize, gpu_slack: usize) -> Self {
        Self { payload, gpu_slack }
    }

    /// The bytes each buffer has: payload and slack. `None` on overflow.
    pub const fn allocation(&self) -> Option<usize> {
        self.payload.checked_add(self.gpu_slack)
    }
}

/// Why [`FramePool::new`] refused its buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolError {
    /// Buffer `index` is shorter than [`BufferSize::allocation`].
    BufferTooShort {
        index: usize,
        len: usize,
        needed: usize,
    },
    /// Payload plus slack overflows.
    SizeOverflow,
    /// [`FramePool::register`]: every slot already has a buffer.
    Full { capacity: usize },
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BufferTooShort { index, len, needed } => write!(
                f,
                "buffer {index} has {len} bytes, the pool needs {needed} (payload and GPU slack)"
            ),
            Self::SizeOverflow => f.write_str("buffer payload plus GPU slack overflows"),
            Self::Full { capacity } => write!(f, "the pool already has its {capacity} buffers"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for PoolError {}

/// Counts for a pool.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolStats {
    pub buffers: usize,
    /// Buffers holding a frame now.
    pub in_use: usize,
    pub acquired: usize,
    /// Acquires that found every buffer held.
    pub misses: usize,
}

/// A fixed set of buffers, given once, that frames are written into and handed out from.
///
/// `M` is per-frame metadata kept beside each buffer's [`FrameEntry`], written while one lease
/// holds the frame and read in place by its shares. Cloning the pool clones a handle.
pub struct FramePool<M = ()> {
    pub(crate) shared: Arc<Shared<M>>,
}

pub(crate) struct Shared<M> {
    pub(crate) slots: Box<[Slot<M>]>,
    pub(crate) size: BufferSize,
    /// Slots claimed by `register`.
    registered: AtomicUsize,
    next: AtomicUsize,
    acquired: AtomicUsize,
    misses: AtomicUsize,
    /// What to call when a buffer comes free while armed ([`FramePool::with_free_hook`]).
    free: Option<FreeSignal>,
}

/// Called when a buffer of a pool comes free (the last lease on it is dropped) while the pool's
/// free hook is armed ([`FramePool::arm_free_hook`]). It runs on the thread that dropped the
/// lease, so it should only wake someone (an eventfd write).
pub type FreeHook = Box<dyn Fn() + Send + Sync>;

/// A pool's free hook and whether it is armed.
pub(crate) struct FreeSignal {
    armed: AtomicBool,
    hook: FreeHook,
}

impl<M> Shared<M> {
    /// A buffer's last lease was just dropped: calls the free hook if it is armed, once.
    #[inline]
    pub(crate) fn came_free(&self) {
        if let Some(free) = &self.free {
            // Pairs with the fence in `arm_free_hook`: either the arming thread sees the buffer
            // free when it looks after arming, or this sees the hook armed.
            core::sync::atomic::fence(Ordering::SeqCst);
            if free.armed.load(Ordering::Relaxed) && free.armed.swap(false, Ordering::Relaxed) {
                (free.hook)();
            }
        }
    }
}

/// One buffer's slot: everything about it that does not depend on the metadata type ([`SlotCore`]),
/// and the metadata.
pub(crate) struct Slot<M> {
    pub(crate) core: SlotCore,
    pub(crate) meta: UnsafeCell<M>,
}

impl<M> core::ops::Deref for Slot<M> {
    type Target = SlotCore;

    fn deref(&self) -> &SlotCore {
        &self.core
    }
}

/// A slot's buffer, count, windows, entry and progress: the part of a [`Slot`] that is the same for
/// every metadata type.
pub(crate) struct SlotCore {
    /// The buffer's memory: `None` until it is registered, then never changed.
    memory: UnsafeCell<Option<Box<dyn BufferMemory>>>,
    /// `memory` is written and may be read.
    ready: AtomicBool,
    /// Leases holding the buffer: 0 free, 1 one owner who may write, more: shared, read-only;
    /// [`UNREGISTERED`] before the buffer is given.
    pub(crate) refs: AtomicU32,
    /// A CPU write window is open (begun, not yet ended).
    pub(crate) writing: AtomicBool,
    pub(crate) readers: ReadWindow,
    pub(crate) entry: UnsafeCell<FrameEntry>,
    /// Which frame of this buffer the entry is: 1 for its first, one more on every acquire and
    /// every [`FrameLease::renew`]. Written, like `entry`, only while one lease or none holds it.
    pub(crate) generation: UnsafeCell<u64>,
    /// The frame's progress when the lease was made at its start ([`FramePool::acquire_started`]).
    pub(crate) progress: crate::progress::SlotProgress,
}

/// `refs` of a slot with no buffer yet: never free, so never acquired.
const UNREGISTERED: u32 = u32::MAX;

impl SlotCore {
    /// The slot's memory, once registered.
    pub(crate) fn registered(&self) -> Option<&dyn BufferMemory> {
        if !self.ready.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: `ready` is set (with release ordering) only after `memory` was written by the
        // one `register` call that claimed this slot, and `memory` is never written again.
        unsafe { (*self.memory.get()).as_deref() }
    }

    /// The memory of a slot a lease holds.
    pub(crate) fn memory(&self) -> &dyn BufferMemory {
        self.registered()
            .unwrap_or_else(|| unreachable!("a lease exists only on a registered buffer"))
    }
}

// SAFETY: `memory` is written once, by the `register` call that claimed the slot, before `ready`
// is set, and only read after. `entry` and `meta` are written only by the one lease holding the slot (refs == 1, through
// `&mut FrameLease`) or by `acquire` after winning the slot from refs == 0; every other access is
// a read while the slot is held, ordered by the acquire/release operations on `refs`. `M` crosses
// threads with the leases, so it must be `Send + Sync`.
unsafe impl<M: Send + Sync> Sync for Slot<M> {}
// SAFETY: as for `Slot`: the core's cells are written once (`memory`) or only by the slot's one
// lease or its acquire (`entry`, the progress timing), every other access a read ordered by
// `refs`.
unsafe impl Sync for SlotCore {}

impl<M: Default> FramePool<M> {
    /// A pool over `memories`, one buffer each, every one at least [`BufferSize::allocation`]
    /// bytes (made by the caller from that size, once). The only allocation the pool makes.
    pub fn new(
        size: BufferSize,
        memories: impl IntoIterator<Item = Box<dyn BufferMemory>>,
    ) -> Result<Self, PoolError> {
        let memories: Vec<Box<dyn BufferMemory>> = memories.into_iter().collect();
        let pool = Self::with_capacity(size, memories.len())?;
        for memory in memories {
            pool.register(memory)?;
        }
        Ok(pool)
    }

    /// A pool with room for `capacity` buffers and none yet: for a producer whose buffers first
    /// appear while it runs (a decoder's output dma-bufs). Each is given once with
    /// [`FramePool::register`]. Every slot is allocated here; registering allocates nothing.
    pub fn with_capacity(size: BufferSize, capacity: usize) -> Result<Self, PoolError> {
        Self::build(size, capacity, None)
    }

    /// As [`FramePool::with_capacity`], with a hook called when a buffer comes free while armed
    /// ([`FramePool::arm_free_hook`]): for a producer that sleeps until it can give a buffer back
    /// to whoever fills it, woken by the consumer that let it go instead of a timer.
    pub fn with_free_hook(
        size: BufferSize,
        capacity: usize,
        hook: FreeHook,
    ) -> Result<Self, PoolError> {
        Self::build(
            size,
            capacity,
            Some(FreeSignal {
                armed: AtomicBool::new(false),
                hook,
            }),
        )
    }

    fn build(
        size: BufferSize,
        capacity: usize,
        free: Option<FreeSignal>,
    ) -> Result<Self, PoolError> {
        size.allocation().ok_or(PoolError::SizeOverflow)?;
        let slots: Vec<Slot<M>> = (0..capacity)
            .map(|_| Slot {
                core: SlotCore {
                    memory: UnsafeCell::new(None),
                    ready: AtomicBool::new(false),
                    refs: AtomicU32::new(UNREGISTERED),
                    writing: AtomicBool::new(false),
                    readers: ReadWindow::new(),
                    entry: UnsafeCell::new(FrameEntry::EMPTY),
                    generation: UnsafeCell::new(0),
                    progress: crate::progress::SlotProgress::new(),
                },
                meta: UnsafeCell::new(M::default()),
            })
            .collect();
        Ok(Self {
            shared: Arc::new(Shared {
                slots: slots.into_boxed_slice(),
                size,
                registered: AtomicUsize::new(0),
                next: AtomicUsize::new(0),
                acquired: AtomicUsize::new(0),
                misses: AtomicUsize::new(0),
                free,
            }),
        })
    }

    /// `count` heap buffers of `size`, payload and slack.
    pub fn host(count: usize, size: BufferSize) -> Result<Self, PoolError> {
        let len = size.allocation().ok_or(PoolError::SizeOverflow)?;
        Self::new(
            size,
            (0..count).map(|_| Box::new(HostMemory::new(len)) as Box<dyn BufferMemory>),
        )
    }

    /// A one-buffer pool wrapping a single caller-supplied [`BufferMemory`] with no extra slack.
    pub fn from_memory(memory: impl BufferMemory + 'static) -> Result<Self, PoolError> {
        let size = BufferSize::new(memory.len(), 0);
        Self::new(size, [Box::new(memory) as Box<dyn BufferMemory>])
    }
}

impl<M> FramePool<M> {
    /// A free buffer for a new frame, holding `entry`, as the frame's one lease. Its metadata is
    /// what the buffer's last frame left; set it with [`FrameLease::meta_mut`]. The buffer's bytes
    /// are what its last frame left too: nothing is cleared.
    pub fn acquire(&self, entry: FrameEntry) -> Result<FrameLease<M>, AcquireError> {
        self.acquire_with(entry, None)
    }

    /// [`FramePool::acquire`] for a frame whose rows are delivered progressively via
    /// [`FrameLease::advance_progress`] and [`FrameLease::complete_progress`] /
    /// [`FrameLease::fail_progress`]. Allocates nothing.
    pub fn acquire_progressive(&self, entry: FrameEntry) -> Result<FrameLease<M>, AcquireError> {
        let rows = entry.format.resolution.height.get();
        self.acquire_with(entry, Some(crate::SliceTiming::explicit(rows)))
    }

    fn acquire_with(
        &self,
        entry: FrameEntry,
        timing: Option<crate::SliceTiming>,
    ) -> Result<FrameLease<M>, AcquireError> {
        let count = self.shared.slots.len();
        let start = self.shared.next.load(Ordering::Relaxed);
        for step in 0..count {
            let index = (start + step) % count;
            match self.take(index, entry, timing) {
                Err(AcquireError::Held { .. }) => continue,
                Ok(lease) => {
                    self.shared
                        .next
                        .store((index + 1) % count, Ordering::Relaxed);
                    return Ok(lease);
                }
                Err(error) => return Err(error),
            }
        }
        self.shared.misses.fetch_add(1, Ordering::Relaxed);
        Err(AcquireError::Exhausted)
    }

    /// Buffer `index` for a new frame, holding `entry`: for a producer that is told which buffer
    /// a frame landed in (a driver's dequeued buffer, a stream's ring entry). [`AcquireError::Held`]
    /// when a lease on the buffer's last frame is still out: the producer wrote over a frame a
    /// consumer holds, or must drop this one. Counted as a miss.
    pub fn acquire_at(
        &self,
        index: usize,
        entry: FrameEntry,
    ) -> Result<FrameLease<M>, AcquireError> {
        if self.memory(index).is_none() {
            return Err(AcquireError::NoSuchBuffer { index });
        }
        let taken = self.take(index, entry, None);
        if matches!(taken, Err(AcquireError::Held { .. })) {
            self.shared.misses.fetch_add(1, Ordering::Relaxed);
        }
        taken
    }

    /// [`FramePool::acquire_at`] for a frame that is still being written: the lease carries
    /// `timing`'s progress ([`FrameLease::progress`]) until the producer ends it with
    /// [`FrameLease::complete_progress`] or [`FrameLease::fail_progress`]. Every share sees the
    /// same progress. Allocates nothing.
    ///
    /// # Errors
    ///
    /// As [`FramePool::acquire_at`].
    pub fn acquire_started(
        &self,
        index: usize,
        entry: FrameEntry,
        timing: crate::SliceTiming,
    ) -> Result<FrameLease<M>, AcquireError> {
        if self.memory(index).is_none() {
            return Err(AcquireError::NoSuchBuffer { index });
        }
        let taken = self.take(index, entry, Some(timing));
        if matches!(taken, Err(AcquireError::Held { .. })) {
            self.shared.misses.fetch_add(1, Ordering::Relaxed);
        }
        taken
    }

    /// [`FramePool::acquire_at`] for a frame whose rows are driven explicitly via
    /// [`FrameLease::advance_progress`] and [`FrameLease::complete_progress`] /
    /// [`FrameLease::fail_progress`]. Allocates nothing.
    pub fn acquire_progressive_at(
        &self,
        index: usize,
        entry: FrameEntry,
    ) -> Result<FrameLease<M>, AcquireError> {
        let rows = entry.format.resolution.height.get();
        self.acquire_started(index, entry, crate::SliceTiming::explicit(rows))
    }

    fn take(
        &self,
        index: usize,
        entry: FrameEntry,
        timing: Option<crate::SliceTiming>,
    ) -> Result<FrameLease<M>, AcquireError> {
        let slot = &self.shared.slots[index];
        if slot
            .refs
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(AcquireError::Held { index });
        }
        let len = self.shared.size.payload;
        let fits = entry.layouts.span().filter(|&needed| needed <= len);
        if fits.is_none() {
            slot.refs.store(0, Ordering::Release);
            return Err(AcquireError::TooSmall {
                needed: entry.layouts.span().unwrap_or(usize::MAX),
                len,
            });
        }
        // SAFETY: this call moved `refs` from 0 to 1, so no lease holds the slot and nothing
        // else reads or writes its entry until a lease for it exists.
        unsafe { *slot.entry.get() = entry };
        // SAFETY: as above.
        unsafe { *slot.generation.get() += 1 };
        // SAFETY: as above: the slot is this call's alone and no lease on it exists yet.
        unsafe { slot.progress.reset(timing) };
        self.shared.acquired.fetch_add(1, Ordering::Relaxed);
        Ok(FrameLease::new(self.shared.clone(), index))
    }

    /// Payload and slack of every buffer: what a GPU import is told the buffer's length is
    /// ([`BufferSize::allocation`]).
    pub fn buffer_size(&self) -> BufferSize {
        self.shared.size
    }

    /// Gives the pool one more buffer, once, and returns its index. The buffer must be at least
    /// [`BufferSize::allocation`] bytes. Nothing is allocated: the slot was made with the pool.
    pub fn register(&self, memory: Box<dyn BufferMemory>) -> Result<usize, PoolError> {
        let needed = self
            .shared
            .size
            .allocation()
            .ok_or(PoolError::SizeOverflow)?;
        let capacity = self.shared.slots.len();
        if memory.len() < needed {
            return Err(PoolError::BufferTooShort {
                index: self.shared.registered.load(Ordering::Relaxed).min(capacity),
                len: memory.len(),
                needed,
            });
        }
        let claimed = try_update(&self.shared.registered, |n| (n < capacity).then_some(n + 1));
        let Ok(index) = claimed else {
            return Err(PoolError::Full { capacity });
        };
        let slot = &self.shared.slots[index];
        // SAFETY: `try_update` gave `index` to this call alone, `ready` is still false, so no
        // one reads `memory`, and no other call writes it.
        unsafe { *slot.memory.get() = Some(memory) };
        slot.ready.store(true, Ordering::Release);
        slot.refs.store(0, Ordering::Release);
        Ok(index)
    }

    /// Arms the free hook ([`FramePool::with_free_hook`]): the next buffer whose last lease is
    /// dropped calls it, once. A buffer that came free before this call does not, so look again
    /// ([`FramePool::is_free`]) after arming and before sleeping. `false` when the pool has no
    /// hook.
    pub fn arm_free_hook(&self) -> bool {
        let Some(free) = &self.shared.free else {
            return false;
        };
        free.armed.store(true, Ordering::Relaxed);
        // Pairs with the fence in `Shared::came_free`.
        core::sync::atomic::fence(Ordering::SeqCst);
        true
    }

    /// Whether buffer `index` is registered and no lease holds it: a producer checks this before
    /// giving the buffer back to whoever fills it.
    pub fn is_free(&self, index: usize) -> bool {
        self.shared
            .slots
            .get(index)
            .is_some_and(|slot| slot.refs.load(Ordering::Acquire) == 0)
    }

    /// Buffers registered.
    pub fn buffers(&self) -> usize {
        self.shared.registered.load(Ordering::Relaxed)
    }

    /// Buffers the pool has room for.
    pub fn capacity(&self) -> usize {
        self.shared.slots.len()
    }

    /// Buffer `index`'s memory, for handing the set to a reader once (descriptors, sizes).
    /// `None` when no buffer is registered there.
    pub fn memory(&self, index: usize) -> Option<&dyn BufferMemory> {
        self.shared.slots.get(index)?.registered()
    }

    pub fn stats(&self) -> PoolStats {
        PoolStats {
            buffers: self.buffers(),
            in_use: self
                .shared
                .slots
                .iter()
                .filter(|slot| !matches!(slot.refs.load(Ordering::Relaxed), 0 | UNREGISTERED))
                .count(),
            acquired: self.shared.acquired.load(Ordering::Relaxed),
            misses: self.shared.misses.load(Ordering::Relaxed),
        }
    }
}

impl<M> Clone for FramePool<M> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<M> fmt::Debug for FramePool<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FramePool")
            .field("stats", &self.stats())
            .finish()
    }
}

/// Open CPU reads of one buffer: the sync START when the first opens, END when the last closes.
/// A small spin lock orders the brackets; it is held only around them.
pub(crate) struct ReadWindow {
    lock: AtomicBool,
    open: AtomicU32,
}

impl ReadWindow {
    const fn new() -> Self {
        Self {
            lock: AtomicBool::new(false),
            open: AtomicU32::new(0),
        }
    }

    fn locked<R>(&self, f: impl FnOnce() -> R) -> R {
        while self
            .lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        let out = f();
        self.lock.store(false, Ordering::Release);
        out
    }

    pub(crate) fn begin(&self, memory: &dyn BufferMemory) {
        self.locked(|| {
            if self.open.load(Ordering::Relaxed) == 0 {
                memory.begin_cpu(CpuAccess::Read);
            }
            self.open.fetch_add(1, Ordering::Relaxed);
        });
    }

    pub(crate) fn end(&self, memory: &dyn BufferMemory) {
        self.locked(|| {
            if self.open.fetch_sub(1, Ordering::Relaxed) == 1 {
                memory.end_cpu(CpuAccess::Read);
            }
        });
    }
}
