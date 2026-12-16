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
//! | 24..32 | sequence: the source frame's id (`FrameLease::id`) |
//! | 32..40 | dropped: frames offered and not published, before this one |
//! | 40..44 | the camera's delivered rate, milli-fps (0: not known) |
//! | 44..48 | exposure, µs (0: not known) |
//! | 48..52 | analogue gain, thousandths (0: not known) |
//! | 52..56 | JPEG length in bytes |
//! | 56..64 | the same capture time on the board's wall clock, `CLOCK_REALTIME` ns since 1970 (0: not known) |
//!
//! The JPEG follows at once. A reader takes this layout only: another magic, version or length is
//! not a preview. Nothing is released, so the layout changes in place at its version until the
//! first release.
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
    /// The source frame's sequence number (`FrameLease::id`), matching the frame published to
    /// `styx.source` on `/run/styx/*.sock`.
    pub sequence: u64,
    /// Frames offered and not published, before this one.
    pub dropped: u64,
    /// What the camera said about the frame.
    pub meta: FrameMeta,
    /// The JPEG's length in bytes.
    pub jpeg_len: u32,
    /// The capture time on the board's wall clock, `CLOCK_REALTIME` ns since 1970 (0: not known).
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
    /// preview (another magic, version or header length, too short, or a JPEG length past its
    /// end).
    #[must_use]
    pub fn read(sample: &[u8]) -> Option<(Self, &[u8])> {
        let head: &[u8; HEADER_LEN] = sample.get(..HEADER_LEN)?.as_array()?;
        if head[0..4] != MAGIC {
            return None;
        }
        let u16_at = |at: usize| u16::from_le_bytes([head[at], head[at + 1]]);
        let u32_at =
            |at: usize| u32::from_le_bytes(*head[at..at + 4].as_array::<4>().unwrap_or(&[0; 4]));
        let u64_at =
            |at: usize| u64::from_le_bytes(*head[at..at + 8].as_array::<8>().unwrap_or(&[0; 8]));
        if u16_at(4) != VERSION || usize::from(u16_at(6)) != HEADER_LEN {
            return None;
        }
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
            capture_wall_ns: u64_at(56),
        };
        let jpeg = sample.get(HEADER_LEN..HEADER_LEN + header.jpeg_len as usize)?;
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
        let mut good = [0_u8; HEADER_LEN];
        PreviewHeader::default().write(&mut good);
        assert!(PreviewHeader::read(&good).is_some());
        let mut other_version = good;
        other_version[4..6].copy_from_slice(&(VERSION - 1).to_le_bytes());
        assert!(
            PreviewHeader::read(&other_version).is_none(),
            "another version"
        );
        let mut other_length = good;
        other_length[6..8].copy_from_slice(&56_u16.to_le_bytes());
        assert!(
            PreviewHeader::read(&other_length).is_none(),
            "another length"
        );
    }
}
