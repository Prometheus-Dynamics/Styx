//! A share of a frame whose metadata type is erased: [`ErasedLease`].
//!
//! **One build only.** An `ErasedLease` holds the pool behind a Rust trait object, so the code
//! that made it and the code that reads it must be the same build: a linked host, and in-binary
//! ports of a fixed type (a graph node linked into the program). A plugin loaded at run time is
//! another build and must not be handed one; it takes the frame as a foreign-value handle or
//! through the C API (`styx-capi`).
//!
//! Only on targets with compare-and-swap: the erased pool is an `alloc` `Arc` coerced to a trait
//! object, which the portable-atomic `Arc` of a no-CAS build cannot do on stable Rust.

use core::any::{Any, TypeId};
use core::fmt;
use core::mem::ManuallyDrop;

use styx_format::MediaFormat;

use crate::crop::{CropError, CropRect};
use crate::entry::FrameEntry;
use crate::layout::Layouts;
use crate::lease::{CpuRead, FrameLease};
use crate::memory::{BufferMemory, MemoryKind};
use crate::pool::{Shared, SlotCore};
use crate::sync::{Arc, Ordering};

/// A pool with its metadata type erased: the slots' cores, and their metadata as `Any`.
pub(crate) trait SlotSource: Send + Sync {
    fn core(&self, index: usize) -> &SlotCore;
    fn meta_any(&self, index: usize) -> &dyn Any;
    /// `TypeId::of::<M>()` of the pool's `Shared<M>`: implemented for `Shared<M>` alone.
    fn meta_type(&self) -> TypeId;
    /// A buffer's last share was just dropped ([`Shared::came_free`]).
    fn came_free(&self);
}

impl<M: Send + Sync + 'static> SlotSource for Shared<M> {
    fn core(&self, index: usize) -> &SlotCore {
        &self.slots[index].core
    }

    fn came_free(&self) {
        Shared::came_free(self);
    }

    fn meta_any(&self, index: usize) -> &dyn Any {
        // SAFETY: as for `FrameLease::meta`: the metadata is written only through `&mut` on the
        // slot's only lease, and the caller holds a share, so there is no such lease now.
        unsafe { &*self.slots[index].meta.get() }
    }

    fn meta_type(&self) -> TypeId {
        TypeId::of::<M>()
    }
}

/// A read-only share of one frame, of any metadata type: [`FrameLease::erase`]. It counts as a
/// holder like any share (the buffer comes back only when the last share, typed or erased,
/// drops, and no lease may write while it lives), costs one atomic increment, and copies
/// nothing. [`ErasedLease::downcast`] turns it back into a [`FrameLease`] of its type. One build
/// only: see the module docs.
pub struct ErasedLease {
    shared: Arc<dyn SlotSource>,
    index: usize,
}

impl<M: Send + Sync + 'static> FrameLease<M> {
    /// Another share of this frame, its metadata type erased. Ends an open write window first,
    /// as [`FrameLease::share`] does.
    pub fn erase(&self) -> ErasedLease {
        self.finish_write_for_share();
        self.shared().slots[self.buffer_index()]
            .refs
            .fetch_add(1, Ordering::Relaxed);
        let shared: Arc<dyn SlotSource> = self.shared().clone();
        ErasedLease {
            shared,
            index: self.buffer_index(),
        }
    }
}

impl ErasedLease {
    fn core(&self) -> &SlotCore {
        self.shared.core(self.index)
    }

    /// The frame's entry: identity, timestamp, format and plane layout.
    pub fn entry(&self) -> &FrameEntry {
        // SAFETY: as for `FrameLease::entry`: written only before a lease existed or through
        // `&mut` on the only lease, and this share means there is none.
        unsafe { &*self.core().entry.get() }
    }

    pub fn id(&self) -> u64 {
        self.entry().id
    }

    pub fn timestamp_ns(&self) -> u64 {
        self.entry().timestamp_ns
    }

    pub fn format(&self) -> &MediaFormat {
        &self.entry().format
    }

    pub fn layouts(&self) -> &Layouts {
        &self.entry().layouts
    }

    pub fn buffer_index(&self) -> usize {
        self.index
    }

    /// Which frame of its buffer this is, as [`FrameLease::generation`].
    pub fn generation(&self) -> u64 {
        // SAFETY: as for `entry`.
        unsafe { *self.core().generation.get() }
    }

    pub fn memory(&self) -> &dyn BufferMemory {
        self.core().memory()
    }

    pub fn memory_kind(&self) -> MemoryKind {
        self.core().memory().kind()
    }

    /// Whether CPU reads of this frame's mapping are uncached or write-combined
    /// ([`BufferMemory::cpu_uncached`]).
    pub fn is_cpu_uncached(&self) -> bool {
        self.core().memory().cpu_uncached()
    }

    /// Leases on this frame now, typed and erased, this one included.
    pub fn holders(&self) -> u32 {
        self.core().refs.load(Ordering::Acquire)
    }

    /// The per-frame metadata, as `Any` (`downcast_ref::<M>()`).
    pub fn meta_any(&self) -> &dyn Any {
        self.shared.meta_any(self.index)
    }

    /// Whether the frame's metadata is an `M`.
    pub fn is<M: 'static>(&self) -> bool {
        self.shared.meta_type() == TypeId::of::<M>()
    }

    /// The planes for reading, inside a CPU read window, as [`FrameLease::read`].
    pub fn read(&self) -> Option<CpuRead<'_>> {
        // SAFETY: this share holds the slot, and while it lives no lease is the only one, so
        // nothing writes the buffer.
        unsafe { CpuRead::open(self.core(), self.entry().layouts) }
    }

    /// The [`FrameEntry`] for the sub-rectangle `rect` inside this frame's buffer (zero copy, zero
    /// allocation).
    pub fn cropped_entry(&self, rect: CropRect) -> Result<FrameEntry, CropError> {
        self.entry().cropped(rect)
    }

    /// Opens a zero-copy CPU read window over the sub-rectangle `rect` of this frame. Returns
    /// `Ok(None)` when the buffer is not CPU-mapped.
    pub fn read_cropped(&self, rect: CropRect) -> Result<Option<CpuRead<'_>>, CropError> {
        let cropped = self.entry().cropped(rect)?;
        // SAFETY: this share holds the slot, and while it lives no lease is the only one, so
        // nothing writes the buffer.
        Ok(unsafe { CpuRead::open(self.core(), cropped.layouts) })
    }

    /// The frame's progress, as [`FrameLease::progress`].
    pub fn progress(&self) -> Option<crate::FrameProgressRef<'_>> {
        let progress = &self.core().progress;
        progress
            .has_progress()
            .then_some(crate::FrameProgressRef { progress })
    }

    /// Rows ready to read from the top of the frame, as [`FrameLease::rows_ready`].
    pub fn rows_ready(&self) -> u32 {
        self.progress().map_or_else(
            || self.entry().format.resolution.height.get(),
            |progress| progress.rows(),
        )
    }

    /// Waits up to `timeout` until at least `at_least` rows are ready, as
    /// [`FrameLease::wait_rows`].
    #[cfg(feature = "std")]
    pub fn wait_rows(&self, at_least: u32, timeout: std::time::Duration) -> crate::ProgressWait {
        self.progress()
            .map_or(crate::ProgressWait::Complete, |progress| {
                progress.wait(at_least, timeout)
            })
    }

    /// Another erased share: one atomic increment.
    pub fn share(&self) -> Self {
        self.core().refs.fetch_add(1, Ordering::Relaxed);
        Self {
            shared: self.shared.clone(),
            index: self.index,
        }
    }

    /// This share as a [`FrameLease`] of its metadata type, keeping its count (nothing is
    /// incremented or copied); itself back when the type is another.
    pub fn downcast<M: Send + Sync + 'static>(self) -> Result<FrameLease<M>, Self> {
        if !self.is::<M>() {
            return Err(self);
        }
        let this = ManuallyDrop::new(self);
        // SAFETY: `this` is never dropped, so its `Arc` and its count move into the lease.
        let shared = unsafe { core::ptr::read(&this.shared) };
        let raw = Arc::into_raw(shared).cast::<Shared<M>>();
        // SAFETY: `SlotSource` is crate-private and implemented for `Shared<M>` alone, whose
        // `meta_type` is `TypeId::of::<M>()`, checked above: the erased value is a `Shared<M>`,
        // and `raw` is the pointer `Arc::into_raw` gave for it.
        let shared = unsafe { Arc::from_raw(raw) };
        Ok(FrameLease::new(shared, this.index))
    }
}

impl Clone for ErasedLease {
    fn clone(&self) -> Self {
        self.share()
    }
}

impl Drop for ErasedLease {
    fn drop(&mut self) {
        // Release: whoever takes the buffer next sees every access made through this share.
        if self.core().refs.fetch_sub(1, Ordering::Release) == 1 {
            self.shared.came_free();
        }
    }
}

impl fmt::Debug for ErasedLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ErasedLease")
            .field("buffer", &self.index)
            .field("holders", &self.holders())
            .field("entry", self.entry())
            .finish()
    }
}
