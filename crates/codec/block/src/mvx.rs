//! Stateful V4L2 M2M encoder runner and `codec.block/1` work framing for the Kendryte K230
//! Linlon VPU (`k230-vpu`, block name `mvx`).
//!
//! Wire tags, byte layouts, plane limits, buffer limits, and refused controls are cross-checked
//! verbatim against Lemnos `drivers/k230-vpu/src/{codec,setup,uapi}.rs`.
//!
//! Supports H.264, HEVC, and JPEG stateful encoding sessions over `codec.block/1`.
//! No `unsafe` code.

use lemnos_contract_codec_block::BufferRef;
use lemnos_contract_codec_block::work::Builder;
use styx_codec_api::CodecError;

use crate::decoder::Session;
use crate::link::Link;

/// Block name advertised by Lemnos `k230-vpu` under `codec.block/1`.
pub const BLOCK: &str = "mvx";

/// `codec.block/1` work item tags (verbatim from `Lemnos/drivers/k230-vpu/src/codec.rs`).
pub const TAG_SETUP: u32 = 1;
pub const TAG_SOURCE: u32 = 2;
pub const TAG_DESTINATION: u32 = 3;
pub const TAG_DRAIN: u32 = 4;
pub const TAG_CONTROL: u32 = 5;
pub const TAG_PRIVATE: u32 = 6;
pub const TAG_EVENTS: u32 = 7;
pub const TAG_ADOPT: u32 = 8;
pub const TAG_STOP: u32 = 9;

/// Work item and read-back sizes (verbatim from `Lemnos/drivers/k230-vpu/src/codec.rs`).
pub const MAX_PLANES: usize = 3;
pub const SETUP_BYTES: usize = 17 * 4;
pub const CONTROL_BYTES: usize = 8;
pub const MAX_CONTROLS: usize = 16;
pub const FORMAT_BYTES: usize = (4 + 2 * MAX_PLANES) * 4;
pub const SETUP_READ_BACK_BYTES: usize = 2 * FORMAT_BYTES + 8;
pub const SOURCE_READ_BACK_BYTES: usize = 16;
pub const DESTINATION_READ_BACK_BYTES: usize = (5 + MAX_PLANES) * 4;
pub const EVENTS_READ_BACK_BYTES: usize = 4 + FORMAT_BYTES + 4;
pub const MAX_BUFFERS: u32 = 64;
pub const MAX_WORK_BYTES: usize = 2048;

/// `TAG_SETUP` direction words.
pub const DIRECTION_DECODE: u32 = 0;
pub const DIRECTION_ENCODE: u32 = 1;

/// `V4L2_BUF_FLAG_LAST` and `V4L2_BUF_FLAG_ERROR`.
pub const BUF_FLAG_LAST: u32 = 0x0010_0000;
pub const BUF_FLAG_ERROR: u32 = 0x0000_0040;

/// FourCC pixel-format constants for K230 `mvx`.
pub const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*code)
}

pub const FMT_H264: u32 = fourcc(b"H264");
pub const FMT_HEVC: u32 = fourcc(b"HEVC");
pub const FMT_JPEG: u32 = fourcc(b"JPEG");
pub const FMT_NV12: u32 = fourcc(b"NV12");
pub const FMT_YU12: u32 = fourcc(b"YU12");
pub const FMT_NV16: u32 = fourcc(b"NV16");

/// Controls refused by Lemnos `k230-vpu` (`drivers/k230-vpu/src/setup.rs` `REFUSED_CONTROLS`).
pub mod control {
    pub const CLASS_CODEC: u32 = 0x0099_0000;
    pub const FRAME_RATE: u32 = CLASS_CODEC + 0x2000;
    pub const SECURE_VIDEO: u32 = FRAME_RATE + 26;
    pub const FW_PROFILING: u32 = FRAME_RATE + 44;

    /// Standard V4L2 codec controls used for H.264/HEVC/JPEG configuration.
    pub const BITRATE: u32 = 0x0099_09cf;
    pub const GOP_SIZE: u32 = 0x0099_09cb;
    pub const H264_I_FRAME_QP: u32 = 0x0099_0a5f;
    pub const H264_P_FRAME_QP: u32 = 0x0099_0a60;
    pub const HEVC_I_FRAME_QP: u32 = 0x0099_0b7a;
    pub const HEVC_P_FRAME_QP: u32 = 0x0099_0b7b;
    pub const JPEG_QUALITY: u32 = 0x009d_0903;
}

/// Controls forbidden by Lemnos `k230-vpu` security/confinement checks.
pub const REFUSED_CONTROLS: [u32; 2] = [control::SECURE_VIDEO, control::FW_PROFILING];

/// Coded output format supported by the K230 `mvx` encoder runner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MvxCodec {
    H264,
    Hevc,
    Jpeg,
}

impl MvxCodec {
    #[must_use]
    pub const fn pixelformat(self) -> u32 {
        match self {
            Self::H264 => FMT_H264,
            Self::Hevc => FMT_HEVC,
            Self::Jpeg => FMT_JPEG,
        }
    }
}

/// Raw input format accepted by the K230 `mvx` encoder runner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MvxInputFormat {
    Nv12,
    Yu12,
    Nv16,
}

impl MvxInputFormat {
    #[must_use]
    pub const fn pixelformat(self) -> u32 {
        match self {
            Self::Nv12 => FMT_NV12,
            Self::Yu12 => FMT_YU12,
            Self::Nv16 => FMT_NV16,
        }
    }

    #[must_use]
    pub const fn num_planes(self) -> u32 {
        match self {
            Self::Nv12 | Self::Nv16 => 2,
            Self::Yu12 => 3,
        }
    }
}

/// One plane description in a `mvx` multi-planar format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MvxPlaneFormat {
    pub size_image: u32,
    pub bytes_per_line: u32,
}

/// Multi-planar format matching `mvx` `TAG_SETUP` / read-back layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MvxPixFormat {
    pub pixelformat: u32,
    pub width: u32,
    pub height: u32,
    pub num_planes: u32,
    pub planes: [MvxPlaneFormat; MAX_PLANES],
}

/// One `(id, value)` V4L2 control sent via [`TAG_CONTROL`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MvxControl {
    pub id: u32,
    pub value: i32,
}

/// High-level encoder session configuration for K230 `mvx`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MvxEncoderConfig {
    pub codec: MvxCodec,
    pub input_format: MvxInputFormat,
    pub width: u32,
    pub height: u32,
    pub source_buffers: u32,
    pub destination_buffers: u32,
    pub bitrate_bps: Option<u32>,
    pub fps: Option<u32>,
    pub gop_size: Option<u32>,
    pub qp: Option<u8>,
    pub jpeg_quality: Option<u8>,
    /// Extra controls appended after the synthesized codec controls.
    pub controls: Vec<MvxControl>,
}

impl MvxEncoderConfig {
    /// Default configuration for an `input_format` -> `codec` session at `width x height`.
    #[must_use]
    pub fn new(codec: MvxCodec, input_format: MvxInputFormat, width: u32, height: u32) -> Self {
        Self {
            codec,
            input_format,
            width,
            height,
            source_buffers: 4,
            destination_buffers: 4,
            bitrate_bps: None,
            fps: None,
            gop_size: None,
            qp: None,
            jpeg_quality: None,
            controls: Vec::new(),
        }
    }

    /// Collects validated controls for `TAG_SETUP` (at most [`MAX_CONTROLS`]).
    pub fn collect_controls(&self) -> Result<Vec<MvxControl>, CodecError> {
        let mut out = Vec::new();
        if let Some(br) = self.bitrate_bps {
            out.push(MvxControl {
                id: control::BITRATE,
                value: i32::try_from(br).map_err(|_| rejected("bitrate exceeds i32::MAX"))?,
            });
        }
        if let Some(fps) = self.fps {
            if fps == 0 {
                return Err(rejected("fps must be > 0"));
            }
            out.push(MvxControl {
                id: control::FRAME_RATE,
                value: i32::try_from(fps).map_err(|_| rejected("fps exceeds i32::MAX"))?,
            });
        }
        if let Some(gop) = self.gop_size {
            out.push(MvxControl {
                id: control::GOP_SIZE,
                value: i32::try_from(gop).map_err(|_| rejected("gop_size exceeds i32::MAX"))?,
            });
        }
        if let Some(qp) = self.qp {
            if qp > 51 {
                return Err(rejected(format!("QP {qp} exceeds 51")));
            }
            match self.codec {
                MvxCodec::H264 => {
                    out.push(MvxControl {
                        id: control::H264_I_FRAME_QP,
                        value: i32::from(qp),
                    });
                    out.push(MvxControl {
                        id: control::H264_P_FRAME_QP,
                        value: i32::from(qp),
                    });
                }
                MvxCodec::Hevc => {
                    out.push(MvxControl {
                        id: control::HEVC_I_FRAME_QP,
                        value: i32::from(qp),
                    });
                    out.push(MvxControl {
                        id: control::HEVC_P_FRAME_QP,
                        value: i32::from(qp),
                    });
                }
                MvxCodec::Jpeg => {}
            }
        }
        if let Some(q) = self.jpeg_quality {
            if !(1..=100).contains(&q) {
                return Err(rejected(format!("JPEG quality {q} out of range 1..=100")));
            }
            if self.codec == MvxCodec::Jpeg {
                out.push(MvxControl {
                    id: control::JPEG_QUALITY,
                    value: i32::from(q),
                });
            }
        }
        out.extend_from_slice(&self.controls);
        if out.len() > MAX_CONTROLS {
            return Err(rejected(format!(
                "control count {} exceeds MAX_CONTROLS ({MAX_CONTROLS})",
                out.len()
            )));
        }
        for c in &out {
            if REFUSED_CONTROLS.contains(&c.id) {
                return Err(rejected(format!(
                    "control 0x{:08x} is refused by k230-vpu",
                    c.id
                )));
            }
        }
        Ok(out)
    }

    /// Validates geometry, buffer counts, plane counts, and controls before building `TAG_SETUP`.
    pub fn validate(&self) -> Result<Vec<MvxControl>, CodecError> {
        if self.width == 0 || self.height == 0 {
            return Err(rejected("zero picture dimensions"));
        }
        if self.source_buffers == 0 || self.source_buffers > MAX_BUFFERS {
            return Err(rejected(format!(
                "source_buffers {} out of range 1..={MAX_BUFFERS}",
                self.source_buffers
            )));
        }
        if self.destination_buffers == 0 || self.destination_buffers > MAX_BUFFERS {
            return Err(rejected(format!(
                "destination_buffers {} out of range 1..={MAX_BUFFERS}",
                self.destination_buffers
            )));
        }
        self.collect_controls()
    }
}

/// Parsed read-back of a [`TAG_SETUP`] job (`88` bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MvxSetupResult {
    pub source: MvxPixFormat,
    pub destination: MvxPixFormat,
    pub source_slots: u32,
    pub destination_slots: u32,
}

/// Parsed read-back of a [`TAG_SOURCE`] completion (`16` bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MvxSourceCompletion {
    pub flags: u32,
    pub sequence: u32,
    pub timestamp_ns: u64,
}

/// Parsed read-back of a [`TAG_DESTINATION`] completion (`32` bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MvxDestinationCompletion {
    pub flags: u32,
    pub sequence: u32,
    pub timestamp_ns: u64,
    pub planes: u32,
    pub bytes_used: [u32; MAX_PLANES],
}

impl MvxDestinationCompletion {
    #[must_use]
    pub const fn is_last(&self) -> bool {
        (self.flags & BUF_FLAG_LAST) != 0
    }

    #[must_use]
    pub const fn is_error(&self) -> bool {
        (self.flags & BUF_FLAG_ERROR) != 0
    }
}

/// Parsed read-back of a [`TAG_EVENTS`] or [`TAG_ADOPT`] job (`48` bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MvxEventsResult {
    pub changes: u32,
    pub destination: MvxPixFormat,
    pub destination_slots: u32,
}

fn rejected(msg: impl std::fmt::Display) -> CodecError {
    CodecError::Rejected(format!("{BLOCK}: {msg}"))
}

fn read_u32(bytes: &[u8], word_idx: usize) -> Result<u32, CodecError> {
    let off = word_idx * 4;
    let four = bytes.get(off..off + 4).ok_or_else(|| {
        CodecError::Failed(format!(
            "{BLOCK}: read-back truncated ({} bytes, need word {word_idx})",
            bytes.len()
        ))
    })?;
    Ok(u32::from_le_bytes(four.try_into().expect("four bytes")))
}

fn parse_pix_format(bytes: &[u8], start_word: usize) -> Result<MvxPixFormat, CodecError> {
    let pixelformat = read_u32(bytes, start_word)?;
    let width = read_u32(bytes, start_word + 1)?;
    let height = read_u32(bytes, start_word + 2)?;
    let num_planes = read_u32(bytes, start_word + 3)?;
    let mut planes = [MvxPlaneFormat::default(); MAX_PLANES];
    for (i, plane) in planes.iter_mut().enumerate() {
        plane.size_image = read_u32(bytes, start_word + 4 + 2 * i)?;
        plane.bytes_per_line = read_u32(bytes, start_word + 5 + 2 * i)?;
    }
    Ok(MvxPixFormat {
        pixelformat,
        width,
        height,
        num_planes,
        planes,
    })
}

fn write_format_words(dst: &mut [u8], word_off: usize, fmt: &MvxPixFormat) {
    let words = [
        fmt.pixelformat,
        fmt.width,
        fmt.height,
        fmt.num_planes,
        fmt.planes[0].size_image,
        fmt.planes[1].size_image,
        fmt.planes[2].size_image,
    ];
    for (i, w) in words.iter().enumerate() {
        let off = (word_off + i) * 4;
        dst[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }
}

/// Builds a [`TAG_SETUP`] work payload (plus optional [`TAG_CONTROL`] items) for an encoder session.
pub fn build_setup_work(cfg: &MvxEncoderConfig, out: &mut [u8]) -> Result<usize, CodecError> {
    let controls = cfg.validate()?;
    let source = MvxPixFormat {
        pixelformat: cfg.input_format.pixelformat(),
        width: cfg.width,
        height: cfg.height,
        num_planes: cfg.input_format.num_planes(),
        planes: [MvxPlaneFormat::default(); MAX_PLANES],
    };
    let destination = MvxPixFormat {
        pixelformat: cfg.codec.pixelformat(),
        width: cfg.width,
        height: cfg.height,
        num_planes: 1,
        planes: [MvxPlaneFormat::default(); MAX_PLANES],
    };
    let mut payload = [0u8; SETUP_BYTES];
    payload[0..4].copy_from_slice(&DIRECTION_ENCODE.to_le_bytes());
    write_format_words(&mut payload, 1, &source);
    write_format_words(&mut payload, 8, &destination);
    payload[15 * 4..16 * 4].copy_from_slice(&cfg.source_buffers.to_le_bytes());
    payload[16 * 4..17 * 4].copy_from_slice(&cfg.destination_buffers.to_le_bytes());

    let full = || rejected("work buffer too small");
    let mut builder = Builder::new(out).ok_or_else(full)?;
    builder.item(TAG_SETUP, &payload).ok_or_else(full)?;
    for c in controls {
        let mut item = [0u8; CONTROL_BYTES];
        item[0..4].copy_from_slice(&c.id.to_le_bytes());
        item[4..8].copy_from_slice(&c.value.to_le_bytes());
        builder.item(TAG_CONTROL, &item).ok_or_else(full)?;
    }
    Ok(builder.finish())
}

/// Builds a [`TAG_SOURCE`] work payload carrying `(buffer_index, payload_length)` per plane.
pub fn build_source_work(
    timestamp_ns: u64,
    planes: &[(u32, u32)],
    out: &mut [u8],
) -> Result<usize, CodecError> {
    if planes.is_empty() || planes.len() > MAX_PLANES {
        return Err(rejected(format!(
            "source plane count {} out of range 1..={MAX_PLANES}",
            planes.len()
        )));
    }
    let full = || rejected("work buffer too small");
    let mut builder = Builder::new(out).ok_or_else(full)?;
    for (slot, &(buffer, length)) in planes.iter().enumerate() {
        if length == 0 {
            return Err(rejected(format!("source plane {slot} has length 0")));
        }
        builder
            .reference(BufferRef {
                slot: slot as u32,
                buffer,
                offset: 0,
                length,
            })
            .ok_or_else(full)?;
    }
    builder
        .item(TAG_SOURCE, &timestamp_ns.to_le_bytes())
        .ok_or_else(full)?;
    Ok(builder.finish())
}

/// Builds a [`TAG_DESTINATION`] work payload carrying output buffer indices per plane.
pub fn build_destination_work(planes: &[u32], out: &mut [u8]) -> Result<usize, CodecError> {
    if planes.is_empty() || planes.len() > MAX_PLANES {
        return Err(rejected(format!(
            "destination plane count {} out of range 1..={MAX_PLANES}",
            planes.len()
        )));
    }
    let full = || rejected("work buffer too small");
    let mut builder = Builder::new(out).ok_or_else(full)?;
    for (slot, &buffer) in planes.iter().enumerate() {
        builder
            .reference(BufferRef {
                slot: slot as u32,
                buffer,
                offset: 0,
                length: 0,
            })
            .ok_or_else(full)?;
    }
    builder.item(TAG_DESTINATION, &[]).ok_or_else(full)?;
    Ok(builder.finish())
}

/// Builds a [`TAG_DRAIN`] work payload.
pub fn build_drain_work(out: &mut [u8]) -> Result<usize, CodecError> {
    let full = || rejected("work buffer too small");
    let mut builder = Builder::new(out).ok_or_else(full)?;
    builder.item(TAG_DRAIN, &[]).ok_or_else(full)?;
    Ok(builder.finish())
}

/// Builds a [`TAG_EVENTS`] work payload.
pub fn build_events_work(out: &mut [u8]) -> Result<usize, CodecError> {
    let full = || rejected("work buffer too small");
    let mut builder = Builder::new(out).ok_or_else(full)?;
    builder.item(TAG_EVENTS, &[]).ok_or_else(full)?;
    Ok(builder.finish())
}

/// Builds a [`TAG_ADOPT`] work payload.
pub fn build_adopt_work(destination_count: u32, out: &mut [u8]) -> Result<usize, CodecError> {
    if !(1..=MAX_BUFFERS).contains(&destination_count) {
        return Err(rejected(format!(
            "adopt count {destination_count} out of range 1..={MAX_BUFFERS}"
        )));
    }
    let full = || rejected("work buffer too small");
    let mut builder = Builder::new(out).ok_or_else(full)?;
    builder
        .item(TAG_ADOPT, &destination_count.to_le_bytes())
        .ok_or_else(full)?;
    Ok(builder.finish())
}

/// Builds a [`TAG_STOP`] work payload.
pub fn build_stop_work(out: &mut [u8]) -> Result<usize, CodecError> {
    let full = || rejected("work buffer too small");
    let mut builder = Builder::new(out).ok_or_else(full)?;
    builder.item(TAG_STOP, &[]).ok_or_else(full)?;
    Ok(builder.finish())
}

/// Builds a [`TAG_CONTROL`]-only work payload to update controls on an open session.
pub fn build_controls_work(controls: &[MvxControl], out: &mut [u8]) -> Result<usize, CodecError> {
    if controls.is_empty() || controls.len() > MAX_CONTROLS {
        return Err(rejected(format!(
            "control count {} out of range 1..={MAX_CONTROLS}",
            controls.len()
        )));
    }
    for c in controls {
        if REFUSED_CONTROLS.contains(&c.id) {
            return Err(rejected(format!(
                "control 0x{:08x} is refused by k230-vpu",
                c.id
            )));
        }
    }
    let full = || rejected("work buffer too small");
    let mut builder = Builder::new(out).ok_or_else(full)?;
    for c in controls {
        let mut item = [0u8; CONTROL_BYTES];
        item[0..4].copy_from_slice(&c.id.to_le_bytes());
        item[4..8].copy_from_slice(&c.value.to_le_bytes());
        builder.item(TAG_CONTROL, &item).ok_or_else(full)?;
    }
    Ok(builder.finish())
}

/// Parses the 88-byte read-back of [`TAG_SETUP`].
pub fn parse_setup_read_back(read_back: &[u8]) -> Result<MvxSetupResult, CodecError> {
    if read_back.len() < SETUP_READ_BACK_BYTES {
        return Err(CodecError::Failed(format!(
            "{BLOCK}: setup read-back too short ({} < {SETUP_READ_BACK_BYTES})",
            read_back.len()
        )));
    }
    let source = parse_pix_format(read_back, 0)?;
    let destination = parse_pix_format(read_back, 10)?;
    let source_slots = read_u32(read_back, 20)?;
    let destination_slots = read_u32(read_back, 21)?;
    Ok(MvxSetupResult {
        source,
        destination,
        source_slots,
        destination_slots,
    })
}

/// Parses the 16-byte read-back of [`TAG_SOURCE`].
pub fn parse_source_read_back(read_back: &[u8]) -> Result<MvxSourceCompletion, CodecError> {
    if read_back.len() < SOURCE_READ_BACK_BYTES {
        return Err(CodecError::Failed(format!(
            "{BLOCK}: source read-back too short ({} < {SOURCE_READ_BACK_BYTES})",
            read_back.len()
        )));
    }
    let flags = read_u32(read_back, 0)?;
    let sequence = read_u32(read_back, 1)?;
    let lo = read_u32(read_back, 2)?;
    let hi = read_u32(read_back, 3)?;
    Ok(MvxSourceCompletion {
        flags,
        sequence,
        timestamp_ns: u64::from(lo) | (u64::from(hi) << 32),
    })
}

/// Parses the 32-byte read-back of [`TAG_DESTINATION`].
pub fn parse_destination_read_back(
    read_back: &[u8],
) -> Result<MvxDestinationCompletion, CodecError> {
    if read_back.len() < DESTINATION_READ_BACK_BYTES {
        return Err(CodecError::Failed(format!(
            "{BLOCK}: destination read-back too short ({} < {DESTINATION_READ_BACK_BYTES})",
            read_back.len()
        )));
    }
    let flags = read_u32(read_back, 0)?;
    let sequence = read_u32(read_back, 1)?;
    let lo = read_u32(read_back, 2)?;
    let hi = read_u32(read_back, 3)?;
    let planes = read_u32(read_back, 4)?;
    let bytes_used = [
        read_u32(read_back, 5)?,
        read_u32(read_back, 6)?,
        read_u32(read_back, 7)?,
    ];
    Ok(MvxDestinationCompletion {
        flags,
        sequence,
        timestamp_ns: u64::from(lo) | (u64::from(hi) << 32),
        planes,
        bytes_used,
    })
}

/// Parses the 48-byte read-back of [`TAG_EVENTS`] or [`TAG_ADOPT`].
pub fn parse_events_read_back(read_back: &[u8]) -> Result<MvxEventsResult, CodecError> {
    if read_back.len() < EVENTS_READ_BACK_BYTES {
        return Err(CodecError::Failed(format!(
            "{BLOCK}: events read-back too short ({} < {EVENTS_READ_BACK_BYTES})",
            read_back.len()
        )));
    }
    let changes = read_u32(read_back, 0)?;
    let destination = parse_pix_format(read_back, 1)?;
    let destination_slots = read_u32(read_back, 11)?;
    Ok(MvxEventsResult {
        changes,
        destination,
        destination_slots,
    })
}

/// Lifecycle state of an [`MvxEncoderRunner`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MvxState {
    Idle,
    Open,
    Streaming,
    Draining,
}

/// Stateful M2M encoder session runner for K230 `k230-vpu` (`mvx`).
pub struct MvxEncoderRunner {
    link: Link,
    state: MvxState,
    setup: Option<MvxSetupResult>,
    work: Vec<u8>,
    read_back: [u8; 128],
}

impl std::fmt::Debug for MvxEncoderRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MvxEncoderRunner")
            .field("state", &self.state)
            .field("setup", &self.setup)
            .finish_non_exhaustive()
    }
}

impl MvxEncoderRunner {
    /// Creates a new idle runner using `open` to connect to the `mvx` `codec.block/1` session.
    #[must_use]
    pub fn new(open: impl FnMut() -> Result<Box<dyn Session>, CodecError> + Send + 'static) -> Self {
        Self {
            link: Link::new(Box::new(open)),
            state: MvxState::Idle,
            setup: None,
            work: vec![0u8; MAX_WORK_BYTES],
            read_back: [0u8; 128],
        }
    }

    #[must_use]
    pub fn state(&self) -> MvxState {
        self.state
    }

    #[must_use]
    pub fn setup_result(&self) -> Option<&MvxSetupResult> {
        self.setup.as_ref()
    }

    fn run(&mut self, len: usize) -> Result<u32, CodecError> {
        let work = std::mem::take(&mut self.work);
        let mut rb = self.read_back;
        let out = self.link.run_reading(&work[..len], &mut rb);
        self.work = work;
        self.read_back = rb;
        out
    }

    /// Opens and configures an encode session via [`TAG_SETUP`].
    pub fn open_session(&mut self, cfg: &MvxEncoderConfig) -> Result<MvxSetupResult, CodecError> {
        let len = build_setup_work(cfg, &mut self.work)?;
        let count = self.run(len)?;
        let res = parse_setup_read_back(&self.read_back[..count as usize])?;
        self.setup = Some(res);
        self.state = MvxState::Open;
        Ok(res)
    }

    /// Submits one raw source frame via [`TAG_SOURCE`].
    pub fn queue_source(
        &mut self,
        timestamp_ns: u64,
        planes: &[(u32, u32)],
    ) -> Result<MvxSourceCompletion, CodecError> {
        if self.state == MvxState::Idle {
            return Err(rejected("session is not open"));
        }
        let len = build_source_work(timestamp_ns, planes, &mut self.work)?;
        let count = self.run(len)?;
        let res = parse_source_read_back(&self.read_back[..count as usize])?;
        self.state = MvxState::Streaming;
        Ok(res)
    }

    /// Submits one destination bitstream buffer via [`TAG_DESTINATION`].
    pub fn queue_destination(
        &mut self,
        planes: &[u32],
    ) -> Result<MvxDestinationCompletion, CodecError> {
        if self.state == MvxState::Idle {
            return Err(rejected("session is not open"));
        }
        let len = build_destination_work(planes, &mut self.work)?;
        let count = self.run(len)?;
        let res = parse_destination_read_back(&self.read_back[..count as usize])?;
        if res.is_last() {
            self.state = MvxState::Open;
        }
        Ok(res)
    }

    /// Issues [`TAG_DRAIN`] to flush pending frames.
    pub fn drain(&mut self) -> Result<(), CodecError> {
        if self.state == MvxState::Idle {
            return Err(rejected("session is not open"));
        }
        let len = build_drain_work(&mut self.work)?;
        let _ = self.run(len)?;
        self.state = MvxState::Draining;
        Ok(())
    }

    /// Issues [`TAG_STOP`] to abort queued buffers and return to `Open`.
    pub fn stop(&mut self) -> Result<(), CodecError> {
        if self.state == MvxState::Idle {
            return Err(rejected("session is not open"));
        }
        let len = build_stop_work(&mut self.work)?;
        let _ = self.run(len)?;
        self.state = MvxState::Open;
        Ok(())
    }

    /// Polls session events via [`TAG_EVENTS`].
    pub fn poll_events(&mut self) -> Result<MvxEventsResult, CodecError> {
        if self.state == MvxState::Idle {
            return Err(rejected("session is not open"));
        }
        let len = build_events_work(&mut self.work)?;
        let count = self.run(len)?;
        parse_events_read_back(&self.read_back[..count as usize])
    }

    /// Updates controls on an open session via [`TAG_CONTROL`].
    pub fn set_controls(&mut self, controls: &[MvxControl]) -> Result<Vec<i32>, CodecError> {
        if self.state == MvxState::Idle {
            return Err(rejected("session is not open"));
        }
        let len = build_controls_work(controls, &mut self.work)?;
        let count = self.run(len)? as usize;
        let mut kept = Vec::with_capacity(controls.len());
        for i in 0..controls.len() {
            let off = i * 4;
            if off + 4 > count {
                return Err(CodecError::Failed(format!(
                    "{BLOCK}: controls read-back truncated ({count} < {})",
                    controls.len() * 4
                )));
            }
            kept.push(i32::from_le_bytes(
                self.read_back[off..off + 4].try_into().expect("four bytes"),
            ));
        }
        Ok(kept)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_contract_codec_block::work::Work;

    #[test]
    fn setup_source_dest_drain_framing_and_refused_controls() {
        let mut cfg = MvxEncoderConfig::new(MvxCodec::H264, MvxInputFormat::Nv12, 1280, 720);
        cfg.bitrate_bps = Some(4_000_000);
        cfg.fps = Some(30);
        cfg.gop_size = Some(30);
        cfg.qp = Some(28);

        let mut buf = [0u8; MAX_WORK_BYTES];
        let used = build_setup_work(&cfg, &mut buf).expect("build setup");
        let work = Work::parse(&buf[..used]).expect("parse setup");
        assert_eq!(work.ref_count(), 0);
        let items: Vec<_> = work.items().collect();
        assert_eq!(items[0].0, TAG_SETUP);
        assert_eq!(items[0].1.len(), SETUP_BYTES);
        assert_eq!(u32::from_le_bytes(items[0].1[0..4].try_into().unwrap()), DIRECTION_ENCODE);
        assert_eq!(u32::from_le_bytes(items[0].1[4..8].try_into().unwrap()), FMT_NV12);
        assert_eq!(u32::from_le_bytes(items[0].1[32..36].try_into().unwrap()), FMT_H264);
        // 5 controls: bitrate, fps, gop, i_qp, p_qp.
        assert_eq!(items.len(), 6);
        assert!(items[1..].iter().all(|(tag, b)| *tag == TAG_CONTROL && b.len() == CONTROL_BYTES));

        // HEVC & JPEG codecs accepted.
        let hevc = MvxEncoderConfig::new(MvxCodec::Hevc, MvxInputFormat::Yu12, 640, 480);
        assert!(build_setup_work(&hevc, &mut buf).is_ok());
        let mut jpeg = MvxEncoderConfig::new(MvxCodec::Jpeg, MvxInputFormat::Nv16, 640, 480);
        jpeg.jpeg_quality = Some(85);
        assert!(build_setup_work(&jpeg, &mut buf).is_ok());

        // Refused controls rejected before any job reaches the block.
        let mut bad = cfg.clone();
        bad.controls.push(MvxControl {
            id: control::SECURE_VIDEO,
            value: 1,
        });
        assert!(matches!(build_setup_work(&bad, &mut buf), Err(CodecError::Rejected(_))));
        let mut bad2 = cfg.clone();
        bad2.controls.push(MvxControl {
            id: control::FW_PROFILING,
            value: 1,
        });
        assert!(matches!(build_setup_work(&bad2, &mut buf), Err(CodecError::Rejected(_))));

        // Invalid counts & dimensions rejected.
        let mut zero_dim = cfg.clone();
        zero_dim.width = 0;
        assert!(build_setup_work(&zero_dim, &mut buf).is_err());
        let mut too_many_bufs = cfg;
        too_many_bufs.source_buffers = MAX_BUFFERS + 1;
        assert!(build_setup_work(&too_many_bufs, &mut buf).is_err());

        // Source & destination work payloads.
        let used = build_source_work(123_000, &[(0, 1280 * 720), (1, 1280 * 360)], &mut buf)
            .expect("source");
        let w = Work::parse(&buf[..used]).expect("parse source");
        assert_eq!(w.ref_count(), 2);
        assert!(build_source_work(123_000, &[(0, 0)], &mut buf).is_err());

        let used = build_destination_work(&[2], &mut buf).expect("dest");
        let w = Work::parse(&buf[..used]).expect("parse dest");
        assert_eq!(w.ref_count(), 1);
        assert_eq!(w.refs().next().unwrap().length, 0);

        let used = build_drain_work(&mut buf).expect("drain");
        assert_eq!(Work::parse(&buf[..used]).unwrap().items().next().unwrap().0, TAG_DRAIN);
        let used = build_adopt_work(4, &mut buf).expect("adopt");
        assert_eq!(Work::parse(&buf[..used]).unwrap().items().next().unwrap().0, TAG_ADOPT);
        assert!(build_adopt_work(0, &mut buf).is_err());
    }

    struct MockMvxSession;

    impl Session for MockMvxSession {
        fn run(&mut self, _work: &[u8]) -> Result<u32, CodecError> {
            Err(CodecError::Rejected("expected run_reading".into()))
        }

        fn run_reading(&mut self, work: &[u8], read_back: &mut [u8]) -> Result<u32, CodecError> {
            let parsed = Work::parse(work).expect("valid work");
            let (tag, _) = parsed.items().next().expect("item");
            match tag {
                TAG_SETUP => {
                    read_back[..SETUP_READ_BACK_BYTES].fill(0);
                    read_back[0..4].copy_from_slice(&FMT_NV12.to_le_bytes());
                    read_back[40..44].copy_from_slice(&FMT_H264.to_le_bytes());
                    read_back[80..84].copy_from_slice(&4u32.to_le_bytes());
                    read_back[84..88].copy_from_slice(&4u32.to_le_bytes());
                    Ok(SETUP_READ_BACK_BYTES as u32)
                }
                TAG_SOURCE => {
                    read_back[..SOURCE_READ_BACK_BYTES].fill(0);
                    read_back[4..8].copy_from_slice(&1u32.to_le_bytes());
                    read_back[8..16].copy_from_slice(&5_000u64.to_le_bytes());
                    Ok(SOURCE_READ_BACK_BYTES as u32)
                }
                TAG_DESTINATION => {
                    read_back[..DESTINATION_READ_BACK_BYTES].fill(0);
                    read_back[0..4].copy_from_slice(&BUF_FLAG_LAST.to_le_bytes());
                    read_back[4..8].copy_from_slice(&1u32.to_le_bytes());
                    read_back[8..16].copy_from_slice(&5_000u64.to_le_bytes());
                    read_back[16..20].copy_from_slice(&1u32.to_le_bytes());
                    read_back[20..24].copy_from_slice(&4096u32.to_le_bytes());
                    Ok(DESTINATION_READ_BACK_BYTES as u32)
                }
                TAG_DRAIN | TAG_STOP => Ok(0),
                TAG_EVENTS => {
                    read_back[..EVENTS_READ_BACK_BYTES].fill(0);
                    read_back[44..48].copy_from_slice(&4u32.to_le_bytes());
                    Ok(EVENTS_READ_BACK_BYTES as u32)
                }
                _ => Err(CodecError::Rejected("unexpected tag".into())),
            }
        }
    }

    #[test]
    fn runner_lifecycle_round_trip() {
        let mut runner = MvxEncoderRunner::new(|| Ok(Box::new(MockMvxSession)));
        assert_eq!(runner.state(), MvxState::Idle);
        let cfg = MvxEncoderConfig::new(MvxCodec::H264, MvxInputFormat::Nv12, 640, 480);
        let setup = runner.open_session(&cfg).expect("open");
        assert_eq!(setup.destination.pixelformat, FMT_H264);
        assert_eq!(runner.state(), MvxState::Open);

        let src = runner.queue_source(5_000, &[(0, 640 * 480), (1, 640 * 240)]).expect("src");
        assert_eq!(src.timestamp_ns, 5_000);
        assert_eq!(runner.state(), MvxState::Streaming);

        runner.drain().expect("drain");
        assert_eq!(runner.state(), MvxState::Draining);

        let dst = runner.queue_destination(&[2]).expect("dst");
        assert!(dst.is_last());
        assert_eq!(dst.bytes_used[0], 4096);
        assert_eq!(runner.state(), MvxState::Open);
    }
}
