//! Fixed-size frame chunk wire header and zero-allocation chunker.
//!
//! Every packet carries a fixed 40-byte little-endian header followed by non-empty chunk bytes:
//!
//! | Bytes | Field | Meaning |
//! | --- | --- | --- |
//! | 0 | `version` | Protocol version ([`VERSION`] = 1) |
//! | 1 | `flags` | Reserved (0 in v1) |
//! | 2 | `color_space` | [`ColorSpace::code`] |
//! | 3 | `color_range` | 0 = `Unknown`, 1 = `Full`, 2 = `Limited` |
//! | 4..6 | `chunk_index` | 0-based chunk index (`0..chunk_count`) |
//! | 6..8 | `chunk_count` | Total chunks in the frame (`1..=MAX_CHUNKS`) |
//! | 8..12 | `fourcc` | Four-byte [`FourCc`] code |
//! | 12..16 | `width` | Width in pixels (> 0) |
//! | 16..20 | `height` | Height in pixels (> 0) |
//! | 20..24 | `stride` | First-plane row stride in bytes (0 = tightly packed or compressed) |
//! | 24..28 | `total_len` | Total frame payload bytes across all chunks (> 0) |
//! | 28..32 | `chunk_offset` | Byte offset of this chunk within `[0..total_len]` |
//! | 32..40 | `seq` | Producer frame sequence / id (maps to `FrameEntry::id`) |

use core::fmt;

use styx_format::{
    ColorRange, ColorSpace, FourCc, LayoutError, MediaFormat, Resolution, plane_sizes,
};

/// Wire protocol version. Decoders refuse any other value.
pub const VERSION: u8 = 1;

/// Fixed size of [`ChunkHeader`] on the wire, in bytes.
pub const HEADER_LEN: usize = 40;

/// Maximum chunks supported per frame. Matches the receiver's fixed inline chunk bitset
/// (1024 chunks: e.g. up to 8 MiB at 8 KiB/chunk, with zero heap allocation).
pub const MAX_CHUNKS: u16 = 1024;

const fn range_to_code(range: ColorRange) -> u8 {
    match range {
        ColorRange::Unknown => 0,
        ColorRange::Full => 1,
        ColorRange::Limited => 2,
    }
}

const fn range_from_code(code: u8) -> ColorRange {
    match code {
        1 => ColorRange::Full,
        2 => ColorRange::Limited,
        _ => ColorRange::Unknown,
    }
}

/// Errors returned while constructing, encoding, or decoding wire packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    /// Input packet is shorter than [`HEADER_LEN`].
    Truncated,
    /// Packet header carries an unsupported protocol version.
    Version(u8),
    /// Packet header sets unknown flag bits.
    UnknownFlags(u8),
    /// A required non-zero field (`width`, `height`, or `total_len`) is zero.
    Zero,
    /// `chunk_count` is 0 or exceeds [`MAX_CHUNKS`], `chunk_index >= chunk_count`, or a
    /// single-chunk frame has a non-zero offset or mismatched length.
    InvalidChunk,
    /// Packet carries zero payload bytes after the header.
    EmptyPayload,
    /// `chunk_offset + payload.len()` exceeds `total_len`.
    OutOfBounds,
    /// Supplied frame byte slice length does not match `frame.total_len`.
    LengthMismatch { expected: usize, actual: usize },
    /// `max_packet_len` is not strictly larger than [`HEADER_LEN`].
    PacketTooSmall,
    /// Splitting the frame at `max_packet_len` requires more than [`MAX_CHUNKS`] chunks.
    TooManyChunks,
    /// Caller's output buffer is smaller than the encoded header or packet.
    BufferTooSmall { needed: usize, available: usize },
    /// [`FrameDescriptor::compressed`] was called with a non-compressed format code.
    NotCompressed(FourCc),
    /// Format plane layout failed while building a descriptor.
    Layout(LayoutError),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "wire packet shorter than {HEADER_LEN}-byte header"),
            Self::Version(v) => write!(f, "unsupported wire version {v} (expected {VERSION})"),
            Self::UnknownFlags(flags) => write!(f, "unsupported wire flags 0x{flags:02x}"),
            Self::Zero => f.write_str("wire header has a zero width, height, or total_len"),
            Self::InvalidChunk => {
                f.write_str("invalid wire chunk index, count, or single-chunk layout")
            }
            Self::EmptyPayload => f.write_str("wire packet has an empty payload"),
            Self::OutOfBounds => f.write_str("wire chunk offset + length exceeds total_len"),
            Self::LengthMismatch { expected, actual } => {
                write!(
                    f,
                    "frame bytes length {actual} does not match descriptor total_len {expected}"
                )
            }
            Self::PacketTooSmall => {
                write!(f, "max_packet_len must be greater than {HEADER_LEN}")
            }
            Self::TooManyChunks => write!(f, "frame requires more than {MAX_CHUNKS} chunks"),
            Self::BufferTooSmall { needed, available } => {
                write!(f, "output buffer has {available} bytes, needs {needed}")
            }
            Self::NotCompressed(code) => write!(f, "{code} is not a compressed format"),
            Self::Layout(err) => write!(f, "{err}"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for WireError {}

impl From<LayoutError> for WireError {
    fn from(err: LayoutError) -> Self {
        Self::Layout(err)
    }
}

/// Format, geometry, and payload size of a frame carried on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameDescriptor {
    /// Pixel/stream format, dimensions, colour space, and range.
    pub format: MediaFormat,
    /// First-plane row stride in bytes (`0` means tightly packed or compressed).
    pub stride: u32,
    /// Total frame payload length in bytes across all chunks (`> 0`).
    pub total_len: u32,
}

impl FrameDescriptor {
    /// Creates a descriptor from an explicit [`MediaFormat`], stride, and total payload length.
    pub const fn new(format: MediaFormat, stride: u32, total_len: u32) -> Result<Self, WireError> {
        if total_len == 0 {
            return Err(WireError::Zero);
        }
        Ok(Self {
            format,
            stride,
            total_len,
        })
    }

    /// Descriptor for a tightly packed uncompressed frame (`stride` and `total_len` derived from
    /// [`styx_format::plane_sizes`]).
    pub fn packed(code: FourCc, width: u32, height: u32) -> Result<Self, WireError> {
        Self::with_stride_alignment(code, width, height, None)
    }

    /// Descriptor for an uncompressed frame whose row stride is padded to `stride_alignment`.
    pub fn with_stride_alignment(
        code: FourCc,
        width: u32,
        height: u32,
        stride_alignment: Option<usize>,
    ) -> Result<Self, WireError> {
        let resolution = Resolution::new(width, height).ok_or(WireError::Zero)?;
        let planes = plane_sizes(code, width, height, stride_alignment, None)?;
        let stride = u32::try_from(planes[0].stride)
            .map_err(|_| WireError::Layout(LayoutError::Overflow))?;
        let mut total = 0usize;
        for plane in planes.iter() {
            total = total
                .checked_add(plane.len)
                .ok_or(WireError::Layout(LayoutError::Overflow))?;
        }
        let total_len =
            u32::try_from(total).map_err(|_| WireError::Layout(LayoutError::Overflow))?;
        Self::new(
            MediaFormat::with_defaults(code, resolution),
            stride,
            total_len,
        )
    }

    /// Descriptor for a compressed frame (`MJPG`, `JPEG`, `H264`, `H265`, `HEVC`), with `stride = 0`.
    pub fn compressed(
        code: FourCc,
        width: u32,
        height: u32,
        total_len: u32,
    ) -> Result<Self, WireError> {
        if !code.is_compressed() {
            return Err(WireError::NotCompressed(code));
        }
        let resolution = Resolution::new(width, height).ok_or(WireError::Zero)?;
        Self::new(MediaFormat::with_defaults(code, resolution), 0, total_len)
    }
}

/// Header carried at the start of every wire packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChunkHeader {
    /// Producer sequence number (becomes `FrameEntry::id` on the receiver).
    pub seq: u64,
    /// 0-based index of this chunk (`0..chunk_count`).
    pub chunk_index: u16,
    /// Number of chunks making up this frame (`1..=MAX_CHUNKS`).
    pub chunk_count: u16,
    /// Byte offset of this chunk's payload within `[0..frame.total_len]`.
    pub chunk_offset: u32,
    /// Descriptor of the whole frame.
    pub frame: FrameDescriptor,
}

impl ChunkHeader {
    /// Header for an unchunked frame (`chunk_index = 0, chunk_count = 1, chunk_offset = 0`).
    pub const fn single(seq: u64, frame: FrameDescriptor) -> Self {
        Self {
            seq,
            chunk_index: 0,
            chunk_count: 1,
            chunk_offset: 0,
            frame,
        }
    }

    /// Validates header invariants (independent of a payload slice).
    pub const fn validate(&self) -> Result<(), WireError> {
        if self.frame.total_len == 0 {
            return Err(WireError::Zero);
        }
        if self.chunk_count == 0
            || self.chunk_count > MAX_CHUNKS
            || self.chunk_index >= self.chunk_count
        {
            return Err(WireError::InvalidChunk);
        }
        if self.chunk_count == 1 && self.chunk_offset != 0 {
            return Err(WireError::InvalidChunk);
        }
        if self.chunk_offset >= self.frame.total_len {
            return Err(WireError::OutOfBounds);
        }
        Ok(())
    }

    /// Encodes the 40-byte header into `out[..HEADER_LEN]`.
    pub fn encode(&self, out: &mut [u8]) -> Result<usize, WireError> {
        self.validate()?;
        let available = out.len();
        let dst: &mut [u8; HEADER_LEN] = out
            .get_mut(..HEADER_LEN)
            .and_then(|s| s.try_into().ok())
            .ok_or(WireError::BufferTooSmall {
                needed: HEADER_LEN,
                available,
            })?;
        self.write_bytes(dst);
        Ok(HEADER_LEN)
    }

    /// Encodes the 40-byte header into a fixed array on the stack.
    pub fn to_bytes(&self) -> Result<[u8; HEADER_LEN], WireError> {
        self.validate()?;
        let mut out = [0_u8; HEADER_LEN];
        self.write_bytes(&mut out);
        Ok(out)
    }

    pub(crate) fn write_bytes(&self, out: &mut [u8; HEADER_LEN]) {
        out[0] = VERSION;
        out[1] = 0;
        out[2] = self.frame.format.color.code();
        out[3] = range_to_code(self.frame.format.range);
        out[4..6].copy_from_slice(&self.chunk_index.to_le_bytes());
        out[6..8].copy_from_slice(&self.chunk_count.to_le_bytes());
        out[8..12].copy_from_slice(&self.frame.format.code.bytes());
        out[12..16].copy_from_slice(&self.frame.format.resolution.width.get().to_le_bytes());
        out[16..20].copy_from_slice(&self.frame.format.resolution.height.get().to_le_bytes());
        out[20..24].copy_from_slice(&self.frame.stride.to_le_bytes());
        out[24..28].copy_from_slice(&self.frame.total_len.to_le_bytes());
        out[28..32].copy_from_slice(&self.chunk_offset.to_le_bytes());
        out[32..40].copy_from_slice(&self.seq.to_le_bytes());
    }

    /// Encodes the header followed by `payload` into `out`, returning the total packet length.
    pub fn encode_packet(&self, payload: &[u8], out: &mut [u8]) -> Result<usize, WireError> {
        self.validate_payload(payload)?;
        let needed = HEADER_LEN
            .checked_add(payload.len())
            .ok_or(WireError::OutOfBounds)?;
        if out.len() < needed {
            return Err(WireError::BufferTooSmall {
                needed,
                available: out.len(),
            });
        }
        self.encode(out)?;
        out[HEADER_LEN..needed].copy_from_slice(payload);
        Ok(needed)
    }

    /// Decodes a packet into `(header, payload)` with zero copies.
    pub fn decode(packet: &[u8]) -> Result<(Self, &[u8]), WireError> {
        if packet.len() < HEADER_LEN {
            return Err(WireError::Truncated);
        }
        let version = packet[0];
        if version != VERSION {
            return Err(WireError::Version(version));
        }
        let flags = packet[1];
        if flags != 0 {
            return Err(WireError::UnknownFlags(flags));
        }
        let color = ColorSpace::from_code(packet[2]);
        let range = range_from_code(packet[3]);
        let chunk_index = u16::from_le_bytes([packet[4], packet[5]]);
        let chunk_count = u16::from_le_bytes([packet[6], packet[7]]);
        let code = FourCc::new([packet[8], packet[9], packet[10], packet[11]]);
        let width = u32::from_le_bytes([packet[12], packet[13], packet[14], packet[15]]);
        let height = u32::from_le_bytes([packet[16], packet[17], packet[18], packet[19]]);
        let stride = u32::from_le_bytes([packet[20], packet[21], packet[22], packet[23]]);
        let total_len = u32::from_le_bytes([packet[24], packet[25], packet[26], packet[27]]);
        let chunk_offset = u32::from_le_bytes([packet[28], packet[29], packet[30], packet[31]]);
        let seq = u64::from_le_bytes([
            packet[32], packet[33], packet[34], packet[35], packet[36], packet[37], packet[38],
            packet[39],
        ]);

        let resolution = Resolution::new(width, height).ok_or(WireError::Zero)?;
        let frame = FrameDescriptor::new(
            MediaFormat::new(code, resolution, color, range),
            stride,
            total_len,
        )?;
        let header = Self {
            seq,
            chunk_index,
            chunk_count,
            chunk_offset,
            frame,
        };
        let payload = &packet[HEADER_LEN..];
        header.validate_payload(payload)?;
        Ok((header, payload))
    }

    fn validate_payload(&self, payload: &[u8]) -> Result<(), WireError> {
        self.validate()?;
        if payload.is_empty() {
            return Err(WireError::EmptyPayload);
        }
        let end = u64::from(self.chunk_offset)
            .checked_add(payload.len() as u64)
            .ok_or(WireError::OutOfBounds)?;
        if end > u64::from(self.frame.total_len) {
            return Err(WireError::OutOfBounds);
        }
        if self.chunk_count == 1 && payload.len() as u64 != u64::from(self.frame.total_len) {
            return Err(WireError::InvalidChunk);
        }
        Ok(())
    }
}

/// Zero-allocation chunker splitting one frame's bytes into wire packets bounded by `max_packet_len`.
///
/// Use [`FrameChunks::next_into`] on an MCU to write each packet directly into a fixed TX buffer
/// (for example `[u8; 8192]` for `orion-link-serial` or `[u8; 1400]` for a socket link), or
/// iterate `(ChunkHeader, &[u8])` to scatter-write header and payload without an extra copy.
#[derive(Debug, Clone)]
pub struct FrameChunks<'a> {
    seq: u64,
    frame: FrameDescriptor,
    data: &'a [u8],
    max_payload: usize,
    chunk_count: u16,
    next_index: u16,
}

impl<'a> FrameChunks<'a> {
    /// Prepares a chunk iterator for `data` under `max_packet_len` (header + payload).
    pub fn new(
        seq: u64,
        frame: FrameDescriptor,
        data: &'a [u8],
        max_packet_len: usize,
    ) -> Result<Self, WireError> {
        if frame.total_len == 0 {
            return Err(WireError::Zero);
        }
        let expected = frame.total_len as usize;
        if data.len() != expected {
            return Err(WireError::LengthMismatch {
                expected,
                actual: data.len(),
            });
        }
        if max_packet_len <= HEADER_LEN {
            return Err(WireError::PacketTooSmall);
        }
        let max_payload = max_packet_len - HEADER_LEN;
        let count = data.len().div_ceil(max_payload);
        if count == 0 || count > usize::from(MAX_CHUNKS) {
            return Err(WireError::TooManyChunks);
        }
        Ok(Self {
            seq,
            frame,
            data,
            max_payload,
            chunk_count: count as u16,
            next_index: 0,
        })
    }

    /// Total number of packets this frame splits into.
    pub const fn chunk_count(&self) -> u16 {
        self.chunk_count
    }

    /// Maximum payload bytes carried in one packet (`max_packet_len - HEADER_LEN`).
    pub const fn max_payload_len(&self) -> usize {
        self.max_payload
    }

    /// Encodes the next chunk packet into `out`, returning its length, or `None` when done.
    pub fn next_into(&mut self, out: &mut [u8]) -> Option<Result<usize, WireError>> {
        let (header, payload) = self.next()?;
        Some(header.encode_packet(payload, out))
    }

    /// Returns the encoded 40-byte header and a zero-copy slice of the next chunk payload, or
    /// `None` when done.
    ///
    /// Use this to scatter-write `[header][payload]` directly into a transport TX buffer (such as
    /// Orion's framing buffer) without copying the payload through an intermediate bounce buffer.
    pub fn next_parts(&mut self) -> Option<([u8; HEADER_LEN], &'a [u8])> {
        let (header, payload) = self.next()?;
        let mut bytes = [0_u8; HEADER_LEN];
        header.write_bytes(&mut bytes);
        Some((bytes, payload))
    }
}

impl<'a> Iterator for FrameChunks<'a> {
    type Item = (ChunkHeader, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        if self.next_index >= self.chunk_count {
            return None;
        }
        let index = self.next_index;
        self.next_index += 1;
        let offset = usize::from(index) * self.max_payload;
        let end = (offset + self.max_payload).min(self.data.len());
        let header = ChunkHeader {
            seq: self.seq,
            chunk_index: index,
            chunk_count: self.chunk_count,
            chunk_offset: offset as u32,
            frame: self.frame,
        };
        Some((header, &self.data[offset..end]))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = usize::from(self.chunk_count - self.next_index);
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for FrameChunks<'_> {}
