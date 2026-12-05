//! The header in front of each preview JPEG published as a byte sample (the Orion output): what a
//! viewer shows beside the image. Fixed size, little-endian:
//!
//! | bytes | field |
//! |---|---|
//! | 0..4 | magic `SPV1` |
//! | 4..6 | version (2) |
//! | 6..8 | header length in bytes (64) |
//! | 8..12 | width of the JPEG |
//! | 12..16 | height of the JPEG |
//! | 16..24 | the source frame's capture time, `CLOCK_MONOTONIC` ns of the board |
//! | 24..32 | sequence: previews published before this one |
//! | 32..40 | dropped: frames offered and not published, before this one |
//! | 40..44 | the camera's delivered rate, milli-fps (0: not known) |
//! | 44..48 | exposure, µs (0: not known) |
//! | 48..52 | analogue gain, thousandths (0: not known) |
//! | 52..56 | JPEG length in bytes |
//! | 56..64 | the same capture time on the board's wall clock, `CLOCK_REALTIME` ns since 1970 (0: not known); version 2 |
//!
//! The JPEG follows at once. A reader takes a newer version's header by its length and the fields
//! it knows; a different magic is not a preview. Version 1's header is 56 bytes, without the wall
//! clock time.
//!
//! Latency from capture to display: on the board, `CLOCK_MONOTONIC` now minus bytes 16..24. Off the
//! board, a viewer moves its own wall clock onto the board's with Orion's clock comparison
//! (`Orion::clock`, whose `offset_ns` is the board's wall clock minus the viewer's): latency is
//! `wall_now + offset_ns - capture_wall_ns`.

/// The header's first bytes.
pub const MAGIC: [u8; 4] = *b"SPV1";
/// The layout this crate writes.
pub const VERSION: u16 = 2;
/// The header's length in bytes.
pub const HEADER_LEN: usize = 64;
/// Version 1's length: the shortest header a reader takes.
const V1_LEN: usize = 56;

/// What a camera says about a frame, for the preview's header. Zero where not known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameMeta {
    /// The camera's delivered rate, milli-fps.
    pub delivered_fps_milli: u32,
    /// Exposure, µs.
    pub exposure_us: u32,
    /// Analogue gain, thousandths.
    pub gain_milli: u32,
}

/// One preview's header.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreviewHeader {
    /// The JPEG's width.
    pub width: u32,
    /// The JPEG's height.
    pub height: u32,
    /// The source frame's capture time, `CLOCK_MONOTONIC` ns of the board.
    pub timestamp_ns: u64,
    /// Previews published before this one.
    pub sequence: u64,
    /// Frames offered and not published, before this one.
    pub dropped: u64,
    /// What the camera said about the frame.
    pub meta: FrameMeta,
    /// The JPEG's length in bytes.
    pub jpeg_len: u32,
    /// The capture time on the board's wall clock, `CLOCK_REALTIME` ns since 1970 (0: not known,
    /// or a version 1 header).
    pub capture_wall_ns: u64,
}

impl PreviewHeader {
    /// Writes the header into the first [`HEADER_LEN`] bytes of `out`.
    ///
    /// # Panics
    ///
    /// If `out` is shorter than [`HEADER_LEN`].
    pub fn write(&self, out: &mut [u8]) {
        let out = &mut out[..HEADER_LEN];
        out[0..4].copy_from_slice(&MAGIC);
        out[4..6].copy_from_slice(&VERSION.to_le_bytes());
        out[6..8].copy_from_slice(&(HEADER_LEN as u16).to_le_bytes());
        out[8..12].copy_from_slice(&self.width.to_le_bytes());
        out[12..16].copy_from_slice(&self.height.to_le_bytes());
        out[16..24].copy_from_slice(&self.timestamp_ns.to_le_bytes());
        out[24..32].copy_from_slice(&self.sequence.to_le_bytes());
        out[32..40].copy_from_slice(&self.dropped.to_le_bytes());
        out[40..44].copy_from_slice(&self.meta.delivered_fps_milli.to_le_bytes());
        out[44..48].copy_from_slice(&self.meta.exposure_us.to_le_bytes());
        out[48..52].copy_from_slice(&self.meta.gain_milli.to_le_bytes());
        out[52..56].copy_from_slice(&self.jpeg_len.to_le_bytes());
        out[56..64].copy_from_slice(&self.capture_wall_ns.to_le_bytes());
    }

    /// The header at the start of `sample` and the JPEG after it, or `None` when `sample` is not a
    /// preview (another magic, too short, or a JPEG length past its end).
    #[must_use]
    pub fn read(sample: &[u8]) -> Option<(Self, &[u8])> {
        let head: &[u8; V1_LEN] = sample.get(..V1_LEN)?.as_array()?;
        if head[0..4] != MAGIC {
            return None;
        }
        let u16_at = |at: usize| u16::from_le_bytes([head[at], head[at + 1]]);
        let u32_at =
            |at: usize| u32::from_le_bytes(*head[at..at + 4].as_array::<4>().unwrap_or(&[0; 4]));
        let u64_at =
            |at: usize| u64::from_le_bytes(*head[at..at + 8].as_array::<8>().unwrap_or(&[0; 8]));
        let len = usize::from(u16_at(6));
        if len < V1_LEN || sample.len() < len {
            return None;
        }
        let capture_wall_ns = if len >= HEADER_LEN {
            sample
                .get(56..64)
                .and_then(|b| b.as_array::<8>())
                .map_or(0, |b| u64::from_le_bytes(*b))
        } else {
            0
        };
        let header = Self {
            width: u32_at(8),
            height: u32_at(12),
            timestamp_ns: u64_at(16),
            sequence: u64_at(24),
            dropped: u64_at(32),
            meta: FrameMeta {
                delivered_fps_milli: u32_at(40),
                exposure_us: u32_at(44),
                gain_milli: u32_at(48),
            },
            jpeg_len: u32_at(52),
            capture_wall_ns,
        };
        let jpeg = sample.get(len..len + header.jpeg_len as usize)?;
        Some((header, jpeg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_reads_back_as_written_with_its_jpeg() {
        let header = PreviewHeader {
            width: 640,
            height: 400,
            timestamp_ns: 123_456_789,
            sequence: 7,
            dropped: 3,
            meta: FrameMeta {
                delivered_fps_milli: 60_000,
                exposure_us: 2_000,
                gain_milli: 1_500,
            },
            jpeg_len: 4,
            capture_wall_ns: 1_764_892_800_123_456_789,
        };
        let mut sample = [0_u8; HEADER_LEN + 4];
        header.write(&mut sample);
        sample[HEADER_LEN..].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xD9]);
        let (back, jpeg) = PreviewHeader::read(&sample).expect("a preview");
        assert_eq!(back, header);
        assert_eq!(jpeg, &[0xFF, 0xD8, 0xFF, 0xD9]);
    }

    #[test]
    fn a_version_1_header_still_reads_without_the_wall_clock_time() {
        let header = PreviewHeader {
            width: 16,
            height: 8,
            timestamp_ns: 99,
            jpeg_len: 2,
            capture_wall_ns: 5,
            ..PreviewHeader::default()
        };
        let mut long = [0_u8; HEADER_LEN];
        header.write(&mut long);
        // Version 1: 56 bytes, then the JPEG.
        let mut sample = [0_u8; V1_LEN + 2];
        sample[..V1_LEN].copy_from_slice(&long[..V1_LEN]);
        sample[4..6].copy_from_slice(&1_u16.to_le_bytes());
        sample[6..8].copy_from_slice(&(V1_LEN as u16).to_le_bytes());
        sample[V1_LEN..].copy_from_slice(&[0xAB, 0xCD]);
        let (back, jpeg) = PreviewHeader::read(&sample).expect("a version 1 preview");
        assert_eq!(back.timestamp_ns, 99);
        assert_eq!(back.capture_wall_ns, 0);
        assert_eq!(jpeg, &[0xAB, 0xCD]);
    }

    #[test]
    fn anything_else_is_not_a_preview() {
        assert!(PreviewHeader::read(b"short").is_none());
        let mut sample = [0_u8; HEADER_LEN];
        assert!(PreviewHeader::read(&sample).is_none(), "no magic");
        PreviewHeader {
            jpeg_len: 10,
            ..PreviewHeader::default()
        }
        .write(&mut sample);
        assert!(
            PreviewHeader::read(&sample).is_none(),
            "the JPEG runs past the end"
        );
    }
}
