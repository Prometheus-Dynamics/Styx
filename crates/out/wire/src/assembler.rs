//! Pure `no_std`, zero-allocation frame reassembler writing directly into a caller-supplied
//! `&mut [u8]` framebuffer slice.
//!
//! Designed for microcontrollers (ESP32-C3/C5/S3/P4) receiving live video frames over Orion
//! `Bytes` topics into static SRAM or PSRAM framebuffers without a heap allocator or `styx-frame`.
//! Because [`StaticFrameAssembler::push`] borrows `dst: &mut [u8]` per call, callers can ping-pong
//! between two static framebuffers cleanly on frame completion.

use core::fmt;

use crate::codec::{ChunkHeader, FrameDescriptor, MAX_CHUNKS, WireError};

/// How far behind an in-flight sequence number a chunk must be to be treated as stale rather than
/// a sender reboot / sequence reset.
pub(crate) const STALE_WINDOW: u64 = 16;

/// Returns `true` when `incoming` is slightly behind `current` (a late/reordered chunk rather than
/// a sender sequence reset).
pub(crate) const fn is_stale(incoming: u64, current: u64) -> bool {
    incoming < current && (current - incoming) <= STALE_WINDOW
}

/// Inline 1024-bit chunk mask (`MAX_CHUNKS == 1024`), zero heap allocation.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ChunkBitset {
    words: [u64; 16],
}

const _: () = assert!(16 * 64 == MAX_CHUNKS as usize);

impl ChunkBitset {
    /// Marks `index` as seen; returns `true` if it was not yet set.
    pub(crate) fn insert(&mut self, index: u16) -> bool {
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

/// Counters maintained by [`StaticFrameAssembler`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AssemblerStats {
    /// Complete frames assembled into the destination slice.
    pub frames_completed: u64,
    /// Valid chunks accepted (single-chunk and multi-chunk).
    pub chunks_received: u64,
    /// Duplicate chunks ignored.
    pub duplicate_chunks: u64,
    /// Late chunks from an already-superseded frame ignored.
    pub stale_chunks: u64,
    /// Incomplete multi-chunk frames abandoned when a newer frame arrived or [`StaticFrameAssembler::reset`] was called.
    pub incomplete_dropped: u64,
}

/// Metadata of a completed frame written into `dst[..completed.len()]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CompletedFrame {
    /// Producer sequence number (`ChunkHeader::seq`).
    pub seq: u64,
    /// Frame format, resolution, stride, and total payload length in bytes.
    pub frame: FrameDescriptor,
}

impl CompletedFrame {
    /// Number of valid frame bytes written into the start of the destination slice.
    pub const fn len(&self) -> usize {
        self.frame.total_len as usize
    }

    /// Always `false` for valid decoded frames (`total_len > 0`).
    pub const fn is_empty(&self) -> bool {
        self.frame.total_len == 0
    }
}

/// Why [`StaticFrameAssembler::push`] rejected a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssembleError {
    /// Packet failed wire decoding or validation.
    Wire(WireError),
    /// Frame `total_len` exceeds the caller-supplied destination slice.
    BufferTooSmall { needed: usize, available: usize },
    /// Two chunks with the same sequence number disagreed on frame descriptor or chunk count.
    HeaderMismatch,
    /// All `chunk_count` chunk indices arrived, but their summed byte lengths did not equal
    /// `total_len` (gapped or overlapping chunks).
    IncompletePayload { received: usize, expected: usize },
}

impl fmt::Display for AssembleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Wire(err) => write!(f, "{err}"),
            Self::BufferTooSmall { needed, available } => {
                write!(f, "destination slice has {available} bytes, needs {needed}")
            }
            Self::HeaderMismatch => {
                f.write_str("chunk header disagrees with in-flight frame of the same sequence")
            }
            Self::IncompletePayload { received, expected } => write!(
                f,
                "all chunks arrived but covered {received} bytes instead of {expected}"
            ),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for AssembleError {}

impl From<WireError> for AssembleError {
    fn from(err: WireError) -> Self {
        Self::Wire(err)
    }
}

#[derive(Debug, Clone, Copy)]
struct InFlightState {
    seq: u64,
    frame: FrameDescriptor,
    chunk_count: u16,
    received_chunks: u16,
    received_bytes: usize,
    seen: ChunkBitset,
}

/// Pure `no_std`, zero-allocation reassembler writing wire frame chunks directly into a
/// caller-supplied `&mut [u8]` framebuffer slice.
#[derive(Debug)]
pub struct StaticFrameAssembler {
    in_flight: Option<InFlightState>,
    last_completed_multi_seq: Option<u64>,
    stats: AssemblerStats,
}

impl Default for StaticFrameAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl StaticFrameAssembler {
    /// Creates an empty assembler. `const fn` so it can live in a `static` or on the stack.
    pub const fn new() -> Self {
        Self {
            in_flight: None,
            last_completed_multi_seq: None,
            stats: AssemblerStats {
                frames_completed: 0,
                chunks_received: 0,
                duplicate_chunks: 0,
                stale_chunks: 0,
                incomplete_dropped: 0,
            },
        }
    }

    /// Cumulative assembler counters.
    pub const fn stats(&self) -> AssemblerStats {
        self.stats
    }

    /// Sequence number of the incomplete multi-chunk frame currently being assembled, if any.
    pub const fn in_flight_seq(&self) -> Option<u64> {
        match self.in_flight {
            Some(ref state) => Some(state.seq),
            None => None,
        }
    }

    /// Descriptor of the incomplete multi-chunk frame currently being assembled, if any.
    pub const fn in_flight_frame(&self) -> Option<FrameDescriptor> {
        match self.in_flight {
            Some(ref state) => Some(state.frame),
            None => None,
        }
    }

    /// Abandons any incomplete in-flight multi-chunk frame.
    pub fn reset(&mut self) {
        if self.in_flight.take().is_some() {
            self.stats.incomplete_dropped += 1;
        }
    }

    /// Decodes one wire packet and copies its chunk payload directly into `dst`.
    ///
    /// - For a multi-chunk frame, callers should pass the same backing slice `dst` across all
    ///   chunks until `Ok(Some(completed))` is returned (then swap to another buffer if
    ///   double-buffering).
    /// - Returns `Ok(Some(completed))` when `dst[..completed.len()]` holds a complete frame.
    /// - Returns `Ok(None)` when waiting for remaining chunks, or when ignoring a duplicate or
    ///   stale chunk.
    /// - Returns `Err(_)` on malformed packets, oversized frames (`BufferTooSmall`), conflicting
    ///   headers, or gapped/overlapping chunk payloads.
    pub fn push(
        &mut self,
        packet: &[u8],
        dst: &mut [u8],
    ) -> Result<Option<CompletedFrame>, AssembleError> {
        let (header, payload) = ChunkHeader::decode(packet)?;
        let total_len = header.frame.total_len as usize;

        if header.chunk_count == 1 {
            return self.push_single(header, payload, dst);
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
            // Validate capacity before abandoning the current in-flight frame.
            if total_len > dst.len() {
                return Err(AssembleError::BufferTooSmall {
                    needed: total_len,
                    available: dst.len(),
                });
            }
            self.in_flight = None;
            self.stats.incomplete_dropped += 1;
        }

        if self.in_flight.is_none() {
            if total_len > dst.len() {
                return Err(AssembleError::BufferTooSmall {
                    needed: total_len,
                    available: dst.len(),
                });
            }
            self.in_flight = Some(InFlightState {
                seq: header.seq,
                frame: header.frame,
                chunk_count: header.chunk_count,
                received_chunks: 0,
                received_bytes: 0,
                seen: ChunkBitset::default(),
            });
        }

        let inflight = self
            .in_flight
            .as_mut()
            .expect("in_flight initialized above");
        if inflight.frame != header.frame || inflight.chunk_count != header.chunk_count {
            return Err(AssembleError::HeaderMismatch);
        }
        if total_len > dst.len() {
            return Err(AssembleError::BufferTooSmall {
                needed: total_len,
                available: dst.len(),
            });
        }
        if !inflight.seen.insert(header.chunk_index) {
            self.stats.duplicate_chunks += 1;
            return Ok(None);
        }

        let start = header.chunk_offset as usize;
        let end = start
            .checked_add(payload.len())
            .ok_or(AssembleError::Wire(WireError::OutOfBounds))?;
        let available = dst.len();
        let target = dst
            .get_mut(start..end)
            .ok_or(AssembleError::BufferTooSmall {
                needed: end,
                available,
            })?;
        target.copy_from_slice(payload);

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
            return Err(AssembleError::IncompletePayload {
                received: finished.received_bytes,
                expected,
            });
        }

        self.last_completed_multi_seq = Some(finished.seq);
        self.stats.frames_completed += 1;
        Ok(Some(CompletedFrame {
            seq: finished.seq,
            frame: finished.frame,
        }))
    }

    fn push_single(
        &mut self,
        header: ChunkHeader,
        payload: &[u8],
        dst: &mut [u8],
    ) -> Result<Option<CompletedFrame>, AssembleError> {
        if let Some(current) = self.in_flight.as_ref()
            && is_stale(header.seq, current.seq)
        {
            self.stats.stale_chunks += 1;
            return Ok(None);
        }

        let needed = header.frame.total_len as usize;
        if needed > dst.len() {
            return Err(AssembleError::BufferTooSmall {
                needed,
                available: dst.len(),
            });
        }

        if self.in_flight.take().is_some() {
            self.stats.incomplete_dropped += 1;
        }

        dst[..payload.len()].copy_from_slice(payload);
        self.last_completed_multi_seq = None;
        self.stats.chunks_received += 1;
        self.stats.frames_completed += 1;
        Ok(Some(CompletedFrame {
            seq: header.seq,
            frame: header.frame,
        }))
    }
}
