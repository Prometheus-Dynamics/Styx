//! Reassembling wire receiver backed by a pre-allocated [`FramePool`].
//!
//! Each incoming opaque byte packet (e.g. from an Orion `Bytes` topic) is decoded and copied
//! directly into a pool buffer. Steady-state reception allocates nothing and counts every copied
//! byte in [`COPY_WIRE_IN`].

use core::fmt;

use styx_format::{ChromaSubsampling, LayoutError, Storage, plane_geometry};
use styx_frame::{
    AcquireError, CopyCounter, FrameEntry, FrameLease, FramePool, Layouts, PlaneLayout,
    packed_layouts,
};

use crate::codec::{ChunkHeader, FrameDescriptor, MAX_CHUNKS, WireError};

/// Every byte copied from incoming wire packets into a [`FramePool`] buffer.
pub static COPY_WIRE_IN: CopyCounter = CopyCounter::new("styx-wire: FrameReceiver::push");

/// Every copy site in this crate.
pub fn copy_counters() -> &'static [&'static CopyCounter] {
    static ALL: [&CopyCounter; 1] = [&COPY_WIRE_IN];
    &ALL
}

/// How far behind an in-flight sequence number a chunk must be to be treated as stale rather than
/// a sender reboot / sequence reset.
const STALE_WINDOW: u64 = 16;

/// Counters maintained by [`FrameReceiver`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReceiverStats {
    /// Complete frames emitted as [`FrameLease`]s.
    pub frames_completed: u64,
    /// Valid chunks accepted (single-chunk and multi-chunk).
    pub chunks_received: u64,
    /// Duplicate chunks ignored.
    pub duplicate_chunks: u64,
    /// Late chunks from an already-superseded frame ignored.
    pub stale_chunks: u64,
    /// Incomplete multi-chunk frames dropped when a newer frame arrived.
    pub incomplete_dropped: u64,
    /// Frames dropped because every buffer in the pool was held.
    pub pool_exhausted: u64,
}

/// Why [`FrameReceiver::push`] rejected a packet or could not produce a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveError {
    /// Packet failed wire decoding or validation.
    Wire(WireError),
    /// Format plane geometry could not be computed.
    Layout(LayoutError),
    /// Explicit row stride is smaller than the format's visible row bytes.
    InvalidStride { stride: usize, row_bytes: usize },
    /// Descriptor `total_len` does not match the format's plane layout span.
    FrameSizeMismatch {
        header_total: usize,
        layout_span: usize,
    },
    /// Two chunks with the same sequence number disagreed on frame descriptor or chunk count.
    HeaderMismatch,
    /// All `chunk_count` chunk indices arrived, but their summed byte lengths did not equal
    /// `total_len` (gapped or overlapping chunks).
    IncompletePayload { received: usize, expected: usize },
    /// The pool could not provide a buffer for the frame (exhausted or buffer too small).
    Acquire(AcquireError),
    /// The pool's memory is not mapped CPU-writable.
    NotWritable,
}

impl fmt::Display for ReceiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Wire(err) => write!(f, "{err}"),
            Self::Layout(err) => write!(f, "{err}"),
            Self::InvalidStride { stride, row_bytes } => {
                write!(
                    f,
                    "stride {stride} is smaller than visible row bytes {row_bytes}"
                )
            }
            Self::FrameSizeMismatch {
                header_total,
                layout_span,
            } => write!(
                f,
                "wire total_len {header_total} does not match plane layout span {layout_span}"
            ),
            Self::HeaderMismatch => {
                f.write_str("chunk header disagrees with in-flight frame of the same sequence")
            }
            Self::IncompletePayload { received, expected } => write!(
                f,
                "all chunks arrived but covered {received} bytes instead of {expected}"
            ),
            Self::Acquire(err) => write!(f, "{err}"),
            Self::NotWritable => f.write_str("frame pool buffer is not CPU-writable"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ReceiveError {}

impl From<WireError> for ReceiveError {
    fn from(err: WireError) -> Self {
        Self::Wire(err)
    }
}

impl From<LayoutError> for ReceiveError {
    fn from(err: LayoutError) -> Self {
        Self::Layout(err)
    }
}

/// Inline 1024-bit chunk mask (`MAX_CHUNKS == 1024`), zero heap allocation.
#[derive(Debug, Clone, Copy, Default)]
struct ChunkBitset {
    words: [u64; 16],
}

const _: () = assert!(16 * 64 == MAX_CHUNKS as usize);

impl ChunkBitset {
    /// Marks `index` as seen; returns `true` if it was not yet set.
    fn insert(&mut self, index: u16) -> bool {
        let bit = usize::from(index);
        let word = bit / 64;
        let mask = 1u64 << (bit % 64);
        let entry = &mut self.words[word];
        if (*entry & mask) != 0 {
            return false;
        }
        *entry |= mask;
        true
    }
}

struct InFlight<M> {
    seq: u64,
    frame: FrameDescriptor,
    chunk_count: u16,
    received_chunks: u16,
    received_bytes: usize,
    seen: ChunkBitset,
    lease: FrameLease<M>,
}

/// Reassembly state machine independent of where [`FrameLease`] buffers come from.
///
/// Use [`FrameReceiver`] when acquiring from a standalone [`FramePool`], or drive
/// [`WireAssembler::push_with`] directly when acquiring from a [`styx_socket::Producer`] ring so
/// incoming wire bytes land in the shared-memory buffer in one counted copy.
pub struct WireAssembler<M = ()> {
    in_flight: Option<InFlight<M>>,
    last_completed_multi_seq: Option<u64>,
    stats: ReceiverStats,
}

impl<M> Default for WireAssembler<M> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M> fmt::Debug for WireAssembler<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireAssembler")
            .field("has_in_flight", &self.in_flight.is_some())
            .field("stats", &self.stats)
            .finish()
    }
}

impl<M> WireAssembler<M> {
    /// Creates an empty assembler with zero heap allocations.
    pub const fn new() -> Self {
        Self {
            in_flight: None,
            last_completed_multi_seq: None,
            stats: ReceiverStats {
                frames_completed: 0,
                chunks_received: 0,
                duplicate_chunks: 0,
                stale_chunks: 0,
                incomplete_dropped: 0,
                pool_exhausted: 0,
            },
        }
    }

    /// Cumulative receiver counters.
    pub const fn stats(&self) -> ReceiverStats {
        self.stats
    }

    /// Drops any incomplete in-flight frame, immediately returning its buffer to its pool.
    pub fn reset(&mut self) {
        if self.in_flight.take().is_some() {
            self.stats.incomplete_dropped += 1;
        }
    }

    /// Feeds one opaque wire packet stamped with `timestamp_ns` (`CLOCK_MONOTONIC` nanoseconds),
    /// calling `acquire` only when starting a new frame.
    pub fn push_with<F>(
        &mut self,
        packet: &[u8],
        timestamp_ns: u64,
        acquire: F,
    ) -> Result<Option<FrameLease<M>>, ReceiveError>
    where
        F: FnOnce(FrameEntry) -> Result<FrameLease<M>, AcquireError>,
    {
        let (header, payload) = ChunkHeader::decode(packet)?;

        if header.chunk_count == 1 {
            return self.push_single(header, payload, timestamp_ns, acquire);
        }

        // Ignore duplicate trailing chunks of the frame we just completed.
        if self.in_flight.is_none() && self.last_completed_multi_seq == Some(header.seq) {
            self.stats.duplicate_chunks += 1;
            return Ok(None);
        }

        if let Some(current) = self.in_flight.as_ref()
            && header.seq != current.seq
        {
            if is_stale(header.seq, current.seq) {
                self.stats.stale_chunks += 1;
                return Ok(None);
            }
            // Newer frame (or sender reboot back to a low seq): drop incomplete work first so
            // its buffer is immediately available for the new frame.
            self.in_flight = None;
            self.stats.incomplete_dropped += 1;
        }

        if self.in_flight.is_none() {
            let entry = entry_for(header.seq, timestamp_ns, header.frame)?;
            let lease = self.acquire_with(entry, acquire)?;
            self.in_flight = Some(InFlight {
                seq: header.seq,
                frame: header.frame,
                chunk_count: header.chunk_count,
                received_chunks: 0,
                received_bytes: 0,
                seen: ChunkBitset::default(),
                lease,
            });
        }

        let inflight = self
            .in_flight
            .as_mut()
            .expect("in_flight initialized above");
        if inflight.frame != header.frame || inflight.chunk_count != header.chunk_count {
            return Err(ReceiveError::HeaderMismatch);
        }
        if !inflight.seen.insert(header.chunk_index) {
            self.stats.duplicate_chunks += 1;
            return Ok(None);
        }

        write_chunk(&mut inflight.lease, header.chunk_offset as usize, payload)?;
        inflight.received_chunks += 1;
        inflight.received_bytes += payload.len();
        self.stats.chunks_received += 1;

        if inflight.received_chunks < inflight.chunk_count {
            return Ok(None);
        }

        let finished = self.in_flight.take().expect("in_flight present");
        let expected = finished.frame.total_len as usize;
        if finished.received_bytes != expected {
            self.stats.incomplete_dropped += 1;
            return Err(ReceiveError::IncompletePayload {
                received: finished.received_bytes,
                expected,
            });
        }

        self.last_completed_multi_seq = Some(finished.seq);
        self.stats.frames_completed += 1;
        Ok(Some(finished.lease))
    }

    fn push_single<F>(
        &mut self,
        header: ChunkHeader,
        payload: &[u8],
        timestamp_ns: u64,
        acquire: F,
    ) -> Result<Option<FrameLease<M>>, ReceiveError>
    where
        F: FnOnce(FrameEntry) -> Result<FrameLease<M>, AcquireError>,
    {
        if let Some(current) = self.in_flight.as_ref() {
            if is_stale(header.seq, current.seq) {
                self.stats.stale_chunks += 1;
                return Ok(None);
            }
            self.in_flight = None;
            self.stats.incomplete_dropped += 1;
        }

        let entry = entry_for(header.seq, timestamp_ns, header.frame)?;
        let mut lease = self.acquire_with(entry, acquire)?;
        write_chunk(&mut lease, 0, payload)?;
        self.last_completed_multi_seq = None;
        self.stats.chunks_received += 1;
        self.stats.frames_completed += 1;
        Ok(Some(lease))
    }

    fn acquire_with<F>(
        &mut self,
        entry: FrameEntry,
        acquire: F,
    ) -> Result<FrameLease<M>, ReceiveError>
    where
        F: FnOnce(FrameEntry) -> Result<FrameLease<M>, AcquireError>,
    {
        match acquire(entry) {
            Ok(lease) => Ok(lease),
            Err(AcquireError::Exhausted) => {
                self.stats.pool_exhausted += 1;
                Err(ReceiveError::Acquire(AcquireError::Exhausted))
            }
            Err(err) => Err(ReceiveError::Acquire(err)),
        }
    }
}

/// Receives wire-encoded frame packets (single-chunk or multi-chunk) into a pre-allocated
/// [`FramePool`] and emits ordinary [`FrameLease`]s with zero steady-state allocations.
pub struct FrameReceiver<M = ()> {
    pool: FramePool<M>,
    assembler: WireAssembler<M>,
}

impl<M> fmt::Debug for FrameReceiver<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameReceiver")
            .field("has_in_flight", &self.assembler.in_flight.is_some())
            .field("stats", &self.assembler.stats)
            .finish()
    }
}

impl<M> FrameReceiver<M> {
    /// Creates a receiver backed by `pool`. No buffers are allocated beyond those already in `pool`.
    pub fn new(pool: FramePool<M>) -> Self {
        Self {
            pool,
            assembler: WireAssembler::new(),
        }
    }

    /// The pool backing emitted [`FrameLease`]s.
    pub fn pool(&self) -> &FramePool<M> {
        &self.pool
    }

    /// Cumulative receiver counters.
    pub const fn stats(&self) -> ReceiverStats {
        self.assembler.stats()
    }

    /// Drops any incomplete in-flight frame, immediately returning its buffer to the pool.
    pub fn reset(&mut self) {
        self.assembler.reset();
    }

    /// Feeds one opaque wire packet (such as an Orion `Bytes` topic payload) stamped with arrival
    /// time `timestamp_ns` (`CLOCK_MONOTONIC` nanoseconds).
    ///
    /// Returns:
    /// - `Ok(Some(lease))` when the packet completes a frame (always on `chunk_count == 1`, or on
    ///   the final chunk of a multi-chunk frame).
    /// - `Ok(None)` when the packet was accepted into an in-flight multi-chunk frame, or ignored as
    ///   a duplicate/stale chunk.
    /// - `Err(_)` when the packet is malformed, incompatible with the pool's buffer size, or the
    ///   pool has no free buffers.
    pub fn push(
        &mut self,
        packet: &[u8],
        timestamp_ns: u64,
    ) -> Result<Option<FrameLease<M>>, ReceiveError> {
        let pool = &self.pool;
        self.assembler
            .push_with(packet, timestamp_ns, |entry| pool.acquire(entry))
    }
}

fn is_stale(incoming: u64, current: u64) -> bool {
    incoming < current && (current - incoming) <= STALE_WINDOW
}

fn write_chunk<M>(
    lease: &mut FrameLease<M>,
    offset: usize,
    payload: &[u8],
) -> Result<(), ReceiveError> {
    let mut planes = lease.write().ok_or(ReceiveError::NotWritable)?;
    let end = offset
        .checked_add(payload.len())
        .ok_or(ReceiveError::Wire(WireError::OutOfBounds))?;
    let dst = planes
        .bytes()
        .get_mut(offset..end)
        .ok_or(ReceiveError::Wire(WireError::OutOfBounds))?;
    dst.copy_from_slice(payload);
    COPY_WIRE_IN.record(payload.len());
    Ok(())
}

fn entry_for(
    seq: u64,
    timestamp_ns: u64,
    frame: FrameDescriptor,
) -> Result<FrameEntry, ReceiveError> {
    let layouts = layouts_for_descriptor(frame)?;
    Ok(FrameEntry::new(seq, timestamp_ns, frame.format, layouts))
}

fn layouts_for_descriptor(frame: FrameDescriptor) -> Result<Layouts, ReceiveError> {
    let code = frame.format.code;
    let total_len = frame.total_len as usize;

    if code.is_compressed() {
        let layouts =
            Layouts::new(&[PlaneLayout::new(0, 0, total_len)]).ok_or(LayoutError::Overflow)?;
        return Ok(layouts);
    }

    let w = frame.format.resolution.width.get();
    let h = frame.format.resolution.height.get();
    let geometry = plane_geometry(code, w, h)?;

    if frame.stride == 0 {
        let layouts = packed_layouts(code, w, h, None, None)?;
        let span = layouts.span().ok_or(LayoutError::Overflow)?;
        if span != total_len {
            return Err(ReceiveError::FrameSizeMismatch {
                header_total: total_len,
                layout_span: span,
            });
        }
        return Ok(layouts);
    }

    let stride0 = frame.stride as usize;
    if stride0 < geometry[0].row_bytes {
        return Err(ReceiveError::InvalidStride {
            stride: stride0,
            row_bytes: geometry[0].row_bytes,
        });
    }

    let info = code.info().ok_or(LayoutError::UnknownFormat(code))?;
    let mut items = [PlaneLayout::default(); styx_format::MAX_PLANES];
    let mut offset = 0usize;

    for (index, plane) in geometry.iter().enumerate() {
        let stride = if index == 0 {
            stride0
        } else {
            chroma_stride(stride0, info.storage, info.subsampling)?
        };
        if stride < plane.row_bytes {
            return Err(ReceiveError::InvalidStride {
                stride,
                row_bytes: plane.row_bytes,
            });
        }
        let len = stride
            .checked_mul(plane.rows)
            .ok_or(LayoutError::Overflow)?;
        items[index] = PlaneLayout::new(offset, stride, len);
        offset = offset.checked_add(len).ok_or(LayoutError::Overflow)?;
    }

    if offset != total_len {
        return Err(ReceiveError::FrameSizeMismatch {
            header_total: total_len,
            layout_span: offset,
        });
    }

    let layouts = Layouts::new(&items[..geometry.len()]).ok_or(LayoutError::Overflow)?;
    Ok(layouts)
}

fn chroma_stride(
    luma_stride: usize,
    storage: Storage,
    subsampling: Option<ChromaSubsampling>,
) -> Result<usize, LayoutError> {
    match (storage, subsampling) {
        (Storage::SemiPlanar, Some(ChromaSubsampling::Cs420 | ChromaSubsampling::Cs422)) => {
            Ok(luma_stride)
        }
        (Storage::SemiPlanar, Some(ChromaSubsampling::Cs444)) => {
            luma_stride.checked_mul(2).ok_or(LayoutError::Overflow)
        }
        (Storage::Planar, Some(ChromaSubsampling::Cs420 | ChromaSubsampling::Cs422)) => {
            Ok(luma_stride.div_ceil(2))
        }
        (Storage::Planar, Some(ChromaSubsampling::Cs444)) => Ok(luma_stride),
        _ => Ok(luma_stride),
    }
}
