//! Register-job builder and H.264 encoder for the Allwinner A733 second video engine (`cedar-ve2`
//! H.264 encoder, `LEMNOS_REGJOB_PROFILE_A733_VE`) through Lemnos's `codec.block/1` contract
//! (`a733-video` with `route = "module"`).
//!
//! Register offsets, plain-write bitmasks, buffer slot order, 256-byte alignment, and buffer reach
//! formulas are taken verbatim from Lemnos `kernel/rs/regjob_ve.rs` and `drivers/a733-video/src/module.rs`.
//!
//! # Hardware / ABI status
//!
//! Every register allowed by `LEMNOS_REGJOB_PROFILE_A733_VE` is modelled below, and the work item
//! encoding (`TAG_WRITES = 2`, `TAG_START = 3`, `TAG_READ_OFFSETS = 4`) matches Lemnos
//! `a733-video/src/module.rs` (`6827a3b`), reading back **both** `VE_AVC_STATUS` (`0xb1c`) and
//! `VE_AVC_VLE_LENGTH` (`0xb90`) in a single job.
//!
//! What remains untested on board (see [`MISSING`]):
//! - The `VE_AVC_PARAM` / `VE_AVC_MOTION_EST` sub-field encodings and `PUT_BITS` slice-header bit
//!   packing remain untested on board (tracked in Lemnos `testing/board-runs/H8a.md`).
//!
//! No `unsafe` code.

use lemnos_contract_codec_block::BufferRef;
use lemnos_contract_codec_block::work::Builder;
use styx_codec_api::{
    Backend, Codec, CodecDescriptor, CodecError, CodecKind, Encoder,
};
use styx_format::{FourCc, MediaFormat};
use styx_frame::{FrameEntry, FrameLease, Layouts, PlaneLayout};
use styx_h264::{ParameterSets, StyxH264, StyxH264Input};

use crate::decoder::Session;
use crate::link::Link;

/// Name under which the A733 VE2 encoder registers in `styx-codec-api`.
pub const NAME: &str = "h264-a733-ve2";

/// Block name reported by `a733-video` under `codec.block/1`.
pub const BLOCK: &str = "cedar-ve2";

/// `codec.block/1` work item tag for reading back consecutive registers `(first_reg: u32, count: u32)`.
pub const TAG_READ: u32 = 1;
/// `codec.block/1` work item tag for writing register pairs `(offset: u32, value: u32)...`.
pub const TAG_WRITES: u32 = 2;
/// `codec.block/1` work item tag for starting a job `(trigger_value: u32, timeout_ms: u32)`.
pub const TAG_START: u32 = 3;
/// `codec.block/1` work item tag for reading back arbitrary non-contiguous register offsets
/// (`u32` LE each), mutually exclusive with [`TAG_READ`].
pub const TAG_READ_OFFSETS: u32 = 4;

/// Maximum job timeout permitted by Lemnos `a733-video/src/module.rs`, in milliseconds.
pub const MAX_TIMEOUT_MS: u32 = 1000;

/// Register window size (4 KiB).
pub const VE_WINDOW: u32 = 0x1000;

/// Required alignment for every buffer address passed to `LEMNOS_REGJOB_PROFILE_A733_VE`.
pub const VE_ALIGN: u32 = 256;

// Register offsets (verbatim from Lemnos `kernel/rs/regjob_ve.rs`).
pub const VE_ENC_TOP_MODE: u32 = 0x800;
pub const VE_ENC_TOP_RESET: u32 = 0x804;

pub const VE_ISP_INPUT_SIZE: u32 = 0xa00;
pub const VE_ISP_INPUT_STRIDE: u32 = 0xa04;
pub const VE_ISP_CTRL: u32 = 0xa08;
pub const VE_ISP_INPUT_LUMA: u32 = 0xa78;
pub const VE_ISP_INPUT_CHROMA: u32 = 0xa7c;

pub const VE_AVC_PARAM: u32 = 0xb04;
pub const VE_AVC_QP: u32 = 0xb08;
pub const VE_AVC_MOTION_EST: u32 = 0xb10;
pub const VE_AVC_CTRL: u32 = 0xb14;
pub const VE_AVC_TRIGGER: u32 = 0xb18;
pub const VE_AVC_STATUS: u32 = 0xb1c;
pub const VE_AVC_BASIC_BITS: u32 = 0xb20;
pub const VE_AVC_UNK_BUF: u32 = 0xb60;
pub const VE_AVC_VLE_ADDR: u32 = 0xb80;
pub const VE_AVC_VLE_END: u32 = 0xb84;
pub const VE_AVC_VLE_OFFSET: u32 = 0xb88;
pub const VE_AVC_VLE_MAX: u32 = 0xb8c;
/// Encoded bitstream length in bits (read-only; readable via [`TAG_READ_OFFSETS`] since Lemnos `6827a3b`).
pub const VE_AVC_VLE_LENGTH: u32 = 0xb90;
pub const VE_AVC_REF_LUMA: u32 = 0xba0;
pub const VE_AVC_REF_CHROMA: u32 = 0xba4;
pub const VE_AVC_REC_LUMA: u32 = 0xbb0;
pub const VE_AVC_REC_CHROMA: u32 = 0xbb4;
pub const VE_AVC_REF_SLUMA: u32 = 0xbb8;
pub const VE_AVC_REC_SLUMA: u32 = 0xbbc;
pub const VE_AVC_MB_INFO: u32 = 0xbc0;

// Allowed bitfields / masks (verbatim from Lemnos `kernel/rs/regjob_ve.rs`).
pub const VE_MODE_ENC: u32 = 1 << 7;
pub const VE_TRIGGER_ENCODE: u32 = 0x8;
pub const VE_TRIGGER_PUT_BITS_MASK: u32 = 0x1f01;
pub const VE_FMT_SHIFT: u32 = 29;
pub const VE_FMT_NV12: u32 = 0;
pub const VE_FMT_NV16: u32 = 1;
pub const VE_MB_MASK: u32 = 0x3ff;

pub const MASK_AVC_PARAM: u32 = 0x8000_0110;
pub const MASK_AVC_QP: u32 = 0x00ff_3f3f;
pub const MASK_AVC_MOTION_EST: u32 = 0x0000_0104;

/// Exact ordered address-register slots required by `LEMNOS_REGJOB_PROFILE_A733_VE`.
pub const VE_SLOTS: [u32; 11] = [
    VE_ISP_INPUT_LUMA,
    VE_ISP_INPUT_CHROMA,
    VE_AVC_VLE_ADDR,
    VE_AVC_REF_LUMA,
    VE_AVC_REF_CHROMA,
    VE_AVC_REF_SLUMA,
    VE_AVC_REC_LUMA,
    VE_AVC_REC_CHROMA,
    VE_AVC_REC_SLUMA,
    VE_AVC_MB_INFO,
    VE_AVC_UNK_BUF,
];

/// Remaining hardware verification items tracked in Lemnos `testing/board-runs/H8a.md`.
///
/// `VE_AVC_VLE_LENGTH` (`0xb90`) read-back is now supported via [`TAG_READ_OFFSETS`] (`4`) in
/// Lemnos `6827a3b`.
pub const MISSING: [&str; 1] = [
    "VE_AVC_PARAM / VE_AVC_MOTION_EST sub-fields and PUT_BITS slice-header packing are untested on board (Lemnos H8a.md)",
];

/// Input chroma packing supported by `LEMNOS_REGJOB_PROFILE_A733_VE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VeInputFormat {
    Nv12,
    Nv16,
}

impl VeInputFormat {
    #[must_use]
    pub const fn ctrl_word(self) -> u32 {
        match self {
            Self::Nv12 => VE_FMT_NV12 << VE_FMT_SHIFT,
            Self::Nv16 => VE_FMT_NV16 << VE_FMT_SHIFT,
        }
    }
}

/// One buffer region inside the job stream (`buffer`, byte `offset`, byte `length`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VeBuffer {
    pub buffer: u32,
    pub offset: u32,
    pub length: u32,
}

/// Byte offset and size of one internal encoder scratch region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub offset: u32,
    pub bytes: u32,
}

/// 256-byte-aligned layout of all eight internal scratch buffers carved from one scratch buffer,
/// matching `check()` in Lemnos `kernel/rs/regjob_ve.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScratchLayout {
    pub ref_luma: Region,
    pub ref_chroma: Region,
    pub ref_sluma: Region,
    pub rec_luma: Region,
    pub rec_chroma: Region,
    pub rec_sluma: Region,
    pub mb_info: Region,
    pub unk_buf: Region,
    /// Total bytes required in the scratch buffer.
    pub total_bytes: u32,
}

const fn align_up_u64(v: u64, a: u64) -> u64 {
    (v + a - 1) & !(a - 1)
}

/// Computes the exact 256-byte-aligned scratch buffer layout for a `width` × `height` picture.
/// Returns `None` if dimensions are zero, exceed `VE_MB_MASK` macroblocks, or overflow `u32`.
#[must_use]
pub fn scratch_layout(width: u32, height: u32) -> Option<ScratchLayout> {
    if width == 0 || height == 0 {
        return None;
    }
    let mb_w = u64::from(width.div_ceil(16));
    let mb_h = u64::from(height.div_ceil(16));
    if mb_w == 0 || mb_h == 0 || mb_w > u64::from(VE_MB_MASK) || mb_h > u64::from(VE_MB_MASK) {
        return None;
    }
    let w32 = align_up_u64(mb_w * 16, 32);
    let luma = w32 * align_up_u64(mb_h * 16, 32);
    let chroma = w32 * align_up_u64(mb_h * 8, 32);
    let sluma = luma / 4;
    let mb_info = mb_w * 32;
    let unk_buf = align_up_u64(mb_w, 4) * mb_h * 8;

    let mut cursor = 0u64;
    let mut alloc = |bytes: u64| -> Option<Region> {
        let offset = u32::try_from(cursor).ok()?;
        let len = u32::try_from(bytes).ok()?;
        cursor = align_up_u64(cursor.checked_add(bytes)?, u64::from(VE_ALIGN));
        Some(Region { offset, bytes: len })
    };

    let ref_luma = alloc(luma)?;
    let ref_chroma = alloc(chroma)?;
    let ref_sluma = alloc(sluma)?;
    let rec_luma = alloc(luma)?;
    let rec_chroma = alloc(chroma)?;
    let rec_sluma = alloc(sluma)?;
    let mb_info = alloc(mb_info)?;
    let unk_buf = alloc(unk_buf)?;
    let total_bytes = u32::try_from(cursor).ok()?;

    Some(ScratchLayout {
        ref_luma,
        ref_chroma,
        ref_sluma,
        rec_luma,
        rec_chroma,
        rec_sluma,
        mb_info,
        unk_buf,
        total_bytes,
    })
}

/// Parameters for one A733 VE2 H.264 encode register job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VeJobSpec {
    pub width: u32,
    pub height: u32,
    /// Luma row stride in pixels (must be a multiple of 16 and `>= mb_w * 16`).
    pub stride_pixels: u32,
    pub format: VeInputFormat,
    /// Quantization parameter (0..=51).
    pub qp: u8,
    /// Masked with [`MASK_AVC_PARAM`].
    pub avc_param: u32,
    /// Masked with [`MASK_AVC_MOTION_EST`].
    pub avc_motion_est: u32,
    pub basic_bits: u32,
    /// Starting bit offset inside the bitstream buffer (`vle`).
    pub vle_offset_bits: u32,
    /// Input luma plane buffer.
    pub input_luma: VeBuffer,
    /// Input chroma plane buffer.
    pub input_chroma: VeBuffer,
    /// Output bitstream buffer (`VE_AVC_VLE_ADDR`).
    pub vle: VeBuffer,
    /// Stream buffer holding the 256-byte-aligned [`ScratchLayout`] regions.
    pub scratch: VeBuffer,
    /// Job timeout in milliseconds (`1..=MAX_TIMEOUT_MS`).
    pub timeout_ms: u32,
}

fn rejected(msg: impl std::fmt::Display) -> CodecError {
    CodecError::Rejected(format!("{BLOCK}: {msg}"))
}

fn check_buf(name: &str, buf: VeBuffer, min_bytes: u32) -> Result<(), CodecError> {
    if !buf.offset.is_multiple_of(VE_ALIGN) {
        return Err(rejected(format!(
            "{name} offset {} is not {VE_ALIGN}-byte aligned",
            buf.offset
        )));
    }
    if buf.length == 0 || buf.length < min_bytes {
        return Err(rejected(format!(
            "{name} length {} is below required {min_bytes}",
            buf.length
        )));
    }
    Ok(())
}

/// Encodes one A733 VE2 H.264 `codec.block/1` work payload into `out`, returning the encoded length.
///
/// Validates every invariant enforced by Lemnos `kernel/rs/regjob_ve.rs` and
/// `drivers/a733-video/src/module.rs` before writing.
pub fn build_h264_work(spec: &VeJobSpec, out: &mut [u8]) -> Result<usize, CodecError> {
    if spec.qp > 51 {
        return Err(rejected(format!("QP {} exceeds 51", spec.qp)));
    }
    if spec.timeout_ms == 0 || spec.timeout_ms > MAX_TIMEOUT_MS {
        return Err(rejected(format!(
            "timeout {} ms out of range 1..={MAX_TIMEOUT_MS}",
            spec.timeout_ms
        )));
    }
    if !spec.stride_pixels.is_multiple_of(16) {
        return Err(rejected(format!(
            "stride {} is not a multiple of 16",
            spec.stride_pixels
        )));
    }
    let mb_w = spec.width.div_ceil(16);
    let mb_h = spec.height.div_ceil(16);
    let mb_stride = spec.stride_pixels / 16;
    if mb_w == 0 || mb_h == 0 || mb_w > VE_MB_MASK || mb_h > VE_MB_MASK || mb_stride < mb_w {
        return Err(rejected(format!(
            "invalid macroblock geometry {mb_w}x{mb_h} stride {mb_stride}"
        )));
    }
    let scratch = scratch_layout(spec.width, spec.height)
        .ok_or_else(|| rejected("scratch layout overflow"))?;

    let in_luma_need = mb_stride
        .checked_mul(16)
        .and_then(|v| v.checked_mul(mb_h * 16))
        .ok_or_else(|| rejected("input luma size overflow"))?;
    let in_chroma_need = match spec.format {
        VeInputFormat::Nv12 => in_luma_need / 2,
        VeInputFormat::Nv16 => in_luma_need,
    };

    check_buf("input_luma", spec.input_luma, in_luma_need)?;
    check_buf("input_chroma", spec.input_chroma, in_chroma_need)?;
    check_buf("vle", spec.vle, 1)?;
    check_buf("scratch", spec.scratch, scratch.total_bytes)?;

    let vle_bits = u64::from(spec.vle.length) * 8;
    if vle_bits > u64::from(u32::MAX) || u64::from(spec.vle_offset_bits) >= vle_bits {
        return Err(rejected(format!(
            "vle_offset_bits {} out of range for {vle_bits} bits",
            spec.vle_offset_bits
        )));
    }

    let full = || rejected("work buffer too small");
    let mut builder = Builder::new(out).ok_or_else(full)?;

    let scratch_ref = |slot: u32, r: Region| -> Result<BufferRef, CodecError> {
        let offset = spec
            .scratch
            .offset
            .checked_add(r.offset)
            .ok_or_else(|| rejected("scratch region offset overflow"))?;
        Ok(BufferRef {
            slot,
            buffer: spec.scratch.buffer,
            offset,
            length: r.bytes,
        })
    };

    let refs = [
        BufferRef {
            slot: VE_ISP_INPUT_LUMA,
            buffer: spec.input_luma.buffer,
            offset: spec.input_luma.offset,
            length: in_luma_need,
        },
        BufferRef {
            slot: VE_ISP_INPUT_CHROMA,
            buffer: spec.input_chroma.buffer,
            offset: spec.input_chroma.offset,
            length: in_chroma_need,
        },
        BufferRef {
            slot: VE_AVC_VLE_ADDR,
            buffer: spec.vle.buffer,
            offset: spec.vle.offset,
            length: spec.vle.length,
        },
        scratch_ref(VE_AVC_REF_LUMA, scratch.ref_luma)?,
        scratch_ref(VE_AVC_REF_CHROMA, scratch.ref_chroma)?,
        scratch_ref(VE_AVC_REF_SLUMA, scratch.ref_sluma)?,
        scratch_ref(VE_AVC_REC_LUMA, scratch.rec_luma)?,
        scratch_ref(VE_AVC_REC_CHROMA, scratch.rec_chroma)?,
        scratch_ref(VE_AVC_REC_SLUMA, scratch.rec_sluma)?,
        scratch_ref(VE_AVC_MB_INFO, scratch.mb_info)?,
        scratch_ref(VE_AVC_UNK_BUF, scratch.unk_buf)?,
    ];
    for r in refs {
        builder.reference(r).ok_or_else(full)?;
    }

    let qp = u32::from(spec.qp);
    let qp_word = (qp | (qp << 8)) & MASK_AVC_QP;
    let writes: [(u32, u32); 9] = [
        (VE_ENC_TOP_MODE, VE_MODE_ENC),
        (VE_ISP_INPUT_SIZE, (mb_w << 16) | mb_h),
        (VE_ISP_INPUT_STRIDE, mb_stride << 16),
        (VE_ISP_CTRL, spec.format.ctrl_word()),
        (VE_AVC_PARAM, spec.avc_param & MASK_AVC_PARAM),
        (VE_AVC_QP, qp_word),
        (VE_AVC_MOTION_EST, spec.avc_motion_est & MASK_AVC_MOTION_EST),
        (VE_AVC_BASIC_BITS, spec.basic_bits),
        (VE_AVC_VLE_OFFSET, spec.vle_offset_bits),
    ];
    let mut write_bytes = [0u8; 9 * 8];
    for (i, &(off, val)) in writes.iter().enumerate() {
        write_bytes[i * 8..i * 8 + 4].copy_from_slice(&off.to_le_bytes());
        write_bytes[i * 8 + 4..i * 8 + 8].copy_from_slice(&val.to_le_bytes());
    }
    builder.item(TAG_WRITES, &write_bytes).ok_or_else(full)?;

    let mut start = [0u8; 8];
    start[..4].copy_from_slice(&VE_TRIGGER_ENCODE.to_le_bytes());
    start[4..8].copy_from_slice(&spec.timeout_ms.to_le_bytes());
    builder.item(TAG_START, &start).ok_or_else(full)?;

    let mut read = [0u8; 8];
    read[..4].copy_from_slice(&VE_AVC_STATUS.to_le_bytes());
    read[4..8].copy_from_slice(&VE_AVC_VLE_LENGTH.to_le_bytes());
    builder.item(TAG_READ_OFFSETS, &read).ok_or_else(full)?;

    Ok(builder.finish())
}

/// Decodes the read-back payload produced by `a733-video/src/module.rs` for a [`build_h264_work`]
/// job using [`TAG_READ_OFFSETS`]: `(irq_status, avc_status, vle_length_bits)`.
pub fn parse_read_back(read_back: &[u8]) -> Result<(u32, u32, u32), CodecError> {
    if read_back.len() < 12 {
        return Err(CodecError::Failed(format!(
            "{BLOCK}: read-back of {} bytes too short (need >= 12 for irq, avc_status, vle_length)",
            read_back.len()
        )));
    }
    let irq = u32::from_le_bytes(read_back[0..4].try_into().expect("4 bytes"));
    let st = u32::from_le_bytes(read_back[4..8].try_into().expect("4 bytes"));
    let vle_bits = u32::from_le_bytes(read_back[8..12].try_into().expect("4 bytes"));
    Ok((irq, st, vle_bits))
}

/// Result of a single A733 `cedar-ve2` hardware encode job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct A733HwResult {
    pub irq_status: u32,
    pub avc_status: u32,
    pub vle_length_bits: u32,
    /// Annex-B SPS/PPS followed by the hardware-coded slice bytes.
    pub annexb: Vec<u8>,
}

/// Descriptor for the A733 `cedar-ve2` H.264 encoder (`NV12` -> `H264`).
#[must_use]
pub fn descriptor() -> CodecDescriptor {
    CodecDescriptor {
        kind: CodecKind::Encoder,
        input: FourCc::NV12,
        output: FourCc::H264,
        backend: Backend::Native,
        name: NAME,
    }
}

/// Aligns `v` up to `VE_ALIGN` (256 bytes).
#[must_use]
pub const fn align_ve(v: usize) -> usize {
    (v + VE_ALIGN as usize - 1) & !(VE_ALIGN as usize - 1)
}

/// Runs a single A733 `cedar-ve2` hardware H.264 IDR job on a [`crate::LiveSession`]'s job-stream
/// pool, staging NV12 input into the pool with 256-byte alignment and returning the parsed
/// `(irq_status, avc_status, vle_length_bits)` and Annex-B output (SPS/PPS + slice) or the exact
/// hardware error.
pub fn encode_live_idr(
    session: &mut crate::LiveSession,
    y: &[u8],
    uv: &[u8],
    width: u32,
    height: u32,
    y_stride: usize,
    uv_stride: usize,
    qp: u8,
    timeout_ms: u32,
) -> Result<A733HwResult, CodecError> {
    let mb_w = width.div_ceil(16);
    let mb_h = height.div_ceil(16);
    let stride_px = mb_w * 16;
    let in_luma_bytes = (stride_px * mb_h * 16) as usize;
    let in_chroma_bytes = in_luma_bytes / 2;
    let scratch = scratch_layout(width, height)
        .ok_or_else(|| rejected("invalid picture dimensions for scratch layout"))?;
    let vle_cap = ((width as usize) * (height as usize)).max(64 * 1024);

    let pool = session.pool();
    let count = pool.buffers();
    if count < 5 {
        return Err(CodecError::Unavailable(format!(
            "{BLOCK}: job stream has {count} buffers (need >= 5: input, vle, scratch, work, result)"
        )));
    }
    let fmt = MediaFormat::with_defaults(
        FourCc::NV12,
        styx_format::Resolution::new(width, height)
            .ok_or_else(|| rejected("zero resolution"))?,
    );

    let chroma_off = align_ve(in_luma_bytes);
    let in_total = chroma_off + in_chroma_bytes;
    let in_layout = Layouts::new(&[PlaneLayout::new(0, in_total, in_total)])
        .ok_or_else(|| rejected("invalid input reservation layout"))?;
    let vle_layout = Layouts::new(&[PlaneLayout::new(0, vle_cap, vle_cap)])
        .ok_or_else(|| rejected("invalid vle reservation layout"))?;
    let scratch_layout_res =
        Layouts::new(&[PlaneLayout::new(0, scratch.total_bytes as usize, scratch.total_bytes as usize)])
            .ok_or_else(|| rejected("invalid scratch reservation layout"))?;

    let mut in_lease = pool
        .acquire_at(0, FrameEntry::new(1, 0, fmt, in_layout))
        .map_err(|e| CodecError::Failed(format!("{BLOCK}: acquire input buf 0: {e:?}")))?;
    {
        let mut w = in_lease
            .write()
            .ok_or_else(|| CodecError::Failed(format!("{BLOCK}: input buf 0 not writable")))?;
        let dst = w.bytes();
        if dst.len() < in_total {
            return Err(CodecError::Failed(format!(
                "{BLOCK}: input buf 0 too small ({} < {in_total})",
                dst.len()
            )));
        }
        let rows_y = (height as usize).min(mb_h as usize * 16);
        let copy_w = (width as usize).min(stride_px as usize);
        if y.len() < y_stride * rows_y.saturating_sub(1) + copy_w {
            return Err(CodecError::Rejected("Y plane too short".into()));
        }
        for r in 0..rows_y {
            dst[r * stride_px as usize..r * stride_px as usize + copy_w]
                .copy_from_slice(&y[r * y_stride..r * y_stride + copy_w]);
        }
        let rows_uv = (height as usize / 2).min(mb_h as usize * 8);
        if uv.len() < uv_stride * rows_uv.saturating_sub(1) + copy_w {
            return Err(CodecError::Rejected("UV plane too short".into()));
        }
        for r in 0..rows_uv {
            let d = chroma_off + r * stride_px as usize;
            dst[d..d + copy_w].copy_from_slice(&uv[r * uv_stride..r * uv_stride + copy_w]);
        }
    }

    let vle_lease = pool
        .acquire_at(1, FrameEntry::new(2, 0, fmt, vle_layout))
        .map_err(|e| CodecError::Failed(format!("{BLOCK}: acquire vle buf 1: {e:?}")))?;
    let _scratch_lease = pool
        .acquire_at(2, FrameEntry::new(3, 0, fmt, scratch_layout_res))
        .map_err(|e| CodecError::Failed(format!("{BLOCK}: acquire scratch buf 2: {e:?}")))?;

    let spec = VeJobSpec {
        width,
        height,
        stride_pixels: stride_px,
        format: VeInputFormat::Nv12,
        qp,
        avc_param: 0,
        avc_motion_est: 0,
        basic_bits: 0,
        vle_offset_bits: 0,
        input_luma: VeBuffer {
            buffer: 0,
            offset: 0,
            length: in_luma_bytes as u32,
        },
        input_chroma: VeBuffer {
            buffer: 0,
            offset: chroma_off as u32,
            length: in_chroma_bytes as u32,
        },
        vle: VeBuffer {
            buffer: 1,
            offset: 0,
            length: vle_cap as u32,
        },
        scratch: VeBuffer {
            buffer: 2,
            offset: 0,
            length: scratch.total_bytes,
        },
        timeout_ms,
    };

    let mut work = [0u8; 2048];
    let used = build_h264_work(&spec, &mut work)?;
    let mut read_back = [0u8; 16];
    let count = session.run_reading(&work[..used], &mut read_back)?;
    let (irq_status, avc_status, vle_length_bits) =
        parse_read_back(&read_back[..count as usize])?;
    let slice_bytes = (vle_length_bits as usize).div_ceil(8);
    if slice_bytes == 0 || slice_bytes > vle_cap {
        return Err(CodecError::Failed(format!(
            "{BLOCK}: invalid VLE length {vle_length_bits} bits (irq=0x{irq_status:x}, avc=0x{avc_status:x}, cap={vle_cap})"
        )));
    }

    let mut sets = ParameterSets::new();
    let header = sets.write(width as usize, height as usize)?;
    let mut annexb = Vec::with_capacity(header.len() + slice_bytes);
    annexb.extend_from_slice(header);
    {
        let read = vle_lease
            .read()
            .ok_or_else(|| CodecError::Failed(format!("{BLOCK}: vle buf 1 not readable")))?;
        let data = read.bytes().get(..slice_bytes).ok_or_else(|| {
            CodecError::Failed(format!(
                "{BLOCK}: vle buf 1 shorter than {slice_bytes} slice bytes"
            ))
        })?;
        annexb.extend_from_slice(data);
    }

    Ok(A733HwResult {
        irq_status,
        avc_status,
        vle_length_bits,
        annexb,
    })
}

/// Allwinner A733 `cedar-ve2` H.264 encoder implementing [`styx_codec_api::Encoder`].
///
/// Emits Annex-B SPS/PPS + hardware IDR slice via a [`Session`] (typically [`crate::LiveSession`])
/// using [`TAG_READ_OFFSETS`] to read back `VE_AVC_STATUS` (`0xb1c`) and `VE_AVC_VLE_LENGTH`
/// (`0xb90`), with optional transparent fallback to software [`StyxH264`] if the hardware session
/// or job fails.
pub struct A733VeH264Encoder {
    descriptor: CodecDescriptor,
    link: Link,
    scratch: Option<(u32, u32)>,
    qp: u8,
    timeout_ms: u32,
    fallback_sw: bool,
    sw_h264: Option<StyxH264>,
    sets: ParameterSets,
    work: Vec<u8>,
    read_back: [u8; 16],
    last_status: Option<(u32, u32, u32)>,
    last_fallback: Option<String>,
    hw_frames: u64,
    sw_frames: u64,
}

impl std::fmt::Debug for A733VeH264Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("A733VeH264Encoder")
            .field("qp", &self.qp)
            .field("scratch", &self.scratch)
            .field("timeout_ms", &self.timeout_ms)
            .field("fallback_sw", &self.fallback_sw)
            .field("last_status", &self.last_status)
            .field("hw_frames", &self.hw_frames)
            .field("sw_frames", &self.sw_frames)
            .finish_non_exhaustive()
    }
}

impl A733VeH264Encoder {
    /// Creates a new A733 VE2 H.264 encoder backed by `open` (`Session` factory).
    ///
    /// When `fallback_sw` is `true`, hardware session/job errors transparently fall back to pure
    /// Rust [`StyxH264`].
    pub fn new(
        open: impl FnMut() -> Result<Box<dyn Session>, CodecError> + Send + 'static,
        scratch: Option<(u32, u32)>,
        qp: u8,
        timeout_ms: u32,
        fallback_sw: bool,
    ) -> Result<Self, CodecError> {
        if qp > 51 {
            return Err(rejected(format!("QP {qp} exceeds 51")));
        }
        if timeout_ms == 0 || timeout_ms > MAX_TIMEOUT_MS {
            return Err(rejected(format!(
                "timeout {timeout_ms} ms out of range 1..={MAX_TIMEOUT_MS}"
            )));
        }
        Ok(Self {
            descriptor: descriptor(),
            link: Link::new(Box::new(open)),
            scratch,
            qp,
            timeout_ms,
            fallback_sw,
            sw_h264: None,
            sets: ParameterSets::new(),
            work: vec![0u8; 2048],
            read_back: [0u8; 16],
            last_status: None,
            last_fallback: None,
            hw_frames: 0,
            sw_frames: 0,
        })
    }

    /// Last hardware `(irq_status, avc_status, vle_length_bits)` returned by `cedar-ve2`.
    #[must_use]
    pub fn last_status(&self) -> Option<(u32, u32, u32)> {
        self.last_status
    }

    /// Reason the last frame fell back to software `styx-h264`, if any.
    #[must_use]
    pub fn last_fallback(&self) -> Option<&str> {
        self.last_fallback.as_deref()
    }

    /// `(hw_frames, sw_frames)` encoded since construction.
    #[must_use]
    pub fn counts(&self) -> (u64, u64) {
        (self.hw_frames, self.sw_frames)
    }

    fn try_hw_encode<M>(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<usize, CodecError> {
        let (scratch_buf, scratch_len) = self
            .scratch
            .ok_or_else(|| CodecError::Unavailable(format!("{BLOCK}: no scratch buffer configured")))?;
        let format = *input.format();
        let (width, height) = (
            format.resolution.width.get(),
            format.resolution.height.get(),
        );
        let planes = &input.entry().layouts;
        let (Some(&luma), Some(&chroma)) = (planes.first(), planes.get(1)) else {
            return Err(rejected("an NV12 input has two planes"));
        };
        let stride_pixels = u32::try_from(luma.stride).map_err(|_| rejected("stride overflow"))?;
        let room = *output
            .entry()
            .layouts
            .first()
            .ok_or_else(|| rejected("the output has no plane"))?;
        let header = self.sets.write(width as usize, height as usize)?;
        let header_len = header.len();
        {
            let mut w = output
                .write()
                .ok_or_else(|| rejected("the output is not writable"))?;
            let plane = w
                .plane(0)
                .ok_or_else(|| rejected("the output has no plane"))?;
            plane
                .data
                .get_mut(..header_len)
                .ok_or_else(|| rejected("the output is smaller than SPS/PPS"))?
                .copy_from_slice(header);
        }

        let input_buf =
            u32::try_from(input.buffer_index()).map_err(|_| rejected("input buffer index"))?;
        let output_buf =
            u32::try_from(output.buffer_index()).map_err(|_| rejected("output buffer index"))?;
        let room_offset = u32::try_from(room.offset).map_err(|_| rejected("output offset"))?;
        let room_len = u32::try_from(room.len).map_err(|_| rejected("output length"))?;
        let luma_offset = u32::try_from(luma.offset).map_err(|_| rejected("luma offset"))?;
        let luma_len = u32::try_from(luma.len).map_err(|_| rejected("luma length"))?;
        let chroma_offset = u32::try_from(chroma.offset).map_err(|_| rejected("chroma offset"))?;
        let chroma_len = u32::try_from(chroma.len).map_err(|_| rejected("chroma length"))?;

        let spec = VeJobSpec {
            width,
            height,
            stride_pixels,
            format: VeInputFormat::Nv12,
            qp: self.qp,
            avc_param: 0,
            avc_motion_est: 0,
            basic_bits: 0,
            vle_offset_bits: (header_len * 8) as u32,
            input_luma: VeBuffer {
                buffer: input_buf,
                offset: luma_offset,
                length: luma_len,
            },
            input_chroma: VeBuffer {
                buffer: input_buf,
                offset: chroma_offset,
                length: chroma_len,
            },
            vle: VeBuffer {
                buffer: output_buf,
                offset: room_offset,
                length: room_len,
            },
            scratch: VeBuffer {
                buffer: scratch_buf,
                offset: 0,
                length: scratch_len,
            },
            timeout_ms: self.timeout_ms,
        };

        let len = build_h264_work(&spec, &mut self.work)?;
        let work = std::mem::take(&mut self.work);
        let mut rb = self.read_back;
        let ran = self.link.run_reading(&work[..len], &mut rb);
        self.work = work;
        self.read_back = rb;
        let count = ran?;
        let (irq, st, vle_bits) = parse_read_back(&self.read_back[..count as usize])?;
        let slice_bytes = (vle_bits as usize).div_ceil(8);
        if slice_bytes == 0 {
            return Err(CodecError::Failed(format!(
                "{BLOCK}: zero-length bitstream (irq=0x{irq:x}, avc=0x{st:x})"
            )));
        }
        let total = header_len + slice_bytes;
        if total > room.len {
            return Err(CodecError::Failed(format!(
                "{BLOCK}: output ({total} bytes) exceeds room ({} bytes)",
                room.len
            )));
        }
        self.last_status = Some((irq, st, vle_bits));
        self.last_fallback = None;
        self.hw_frames += 1;
        Ok(total)
    }

    fn sw_fallback_encode<M>(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
        reason: String,
    ) -> Result<usize, CodecError> {
        self.last_fallback = Some(reason);
        let enc = self.sw_h264.get_or_insert_with(|| StyxH264::new(self.qp, 30));
        let read = input
            .read()
            .ok_or_else(|| CodecError::Failed("input frame is not readable".into()))?;
        let y = read
            .plane(0)
            .ok_or_else(|| rejected("missing Y plane"))?;
        let uv = read
            .plane(1)
            .ok_or_else(|| rejected("missing UV plane"))?;
        let res = input.format().resolution;
        let mut tmp = Vec::new();
        enc.encode(
            &StyxH264Input::Nv12 {
                y: y.data,
                uv: uv.data,
                width: res.width.get() as usize,
                height: res.height.get() as usize,
                y_stride: y.stride,
                uv_stride: uv.stride,
            },
            &mut tmp,
        )
        .map_err(|e| CodecError::Failed(format!("sw-h264 fallback: {e}")))?;
        drop(read);
        let mut write = output
            .write()
            .ok_or_else(|| CodecError::Failed("output frame is not writable".into()))?;
        let plane = write
            .plane(0)
            .ok_or_else(|| rejected("output has no plane"))?;
        let room_len = plane.data.len();
        let dst = plane.data.get_mut(..tmp.len()).ok_or_else(|| {
            CodecError::Failed(format!(
                "sw-h264 fallback ({} bytes) exceeds output room ({room_len} bytes)",
                tmp.len()
            ))
        })?;
        dst.copy_from_slice(&tmp);
        self.sw_frames += 1;
        Ok(tmp.len())
    }
}

impl<M> Codec<M> for A733VeH264Encoder {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Encoder<M> for A733VeH264Encoder {
    fn encode(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        let format = *input.format();
        if format.code != FourCc::NV12 {
            return Err(rejected(format!("encodes NV12, not {}", format.code)));
        }
        let room = *output
            .entry()
            .layouts
            .first()
            .ok_or_else(|| rejected("the output has no plane"))?;
        let total = match self.try_hw_encode(input, output) {
            Ok(n) => n,
            Err(err) if self.fallback_sw => {
                self.sw_fallback_encode(input, output, err.to_string())?
            }
            Err(err) => return Err(err),
        };
        let layouts = Layouts::new(&[PlaneLayout::new(room.offset, total, total)])
            .ok_or_else(|| CodecError::Failed("one plane does not fit a layout".into()))?;
        let entry = FrameEntry::new(
            input.id(),
            input.timestamp_ns(),
            MediaFormat::new(FourCc::H264, format.resolution, format.color, format.range),
            layouts,
        );
        output
            .set_entry(entry)
            .map_err(|e| rejected(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_contract_codec_block::work::Work;

    #[test]
    fn builds_valid_regjob_ve_work_matching_lemnos_profile() {
        let scratch = scratch_layout(640, 480).expect("layout");
        assert!(scratch.total_bytes > 0);
        assert_eq!(scratch.total_bytes % VE_ALIGN, 0);

        let spec = VeJobSpec {
            width: 640,
            height: 480,
            stride_pixels: 640,
            format: VeInputFormat::Nv12,
            qp: 26,
            avc_param: 0xffff_ffff,
            avc_motion_est: 0xffff_ffff,
            basic_bits: 0,
            vle_offset_bits: 0,
            input_luma: VeBuffer {
                buffer: 0,
                offset: 0,
                length: 640 * 480,
            },
            input_chroma: VeBuffer {
                buffer: 0,
                offset: ((640 * 480) + 255) & !255,
                length: 640 * 240,
            },
            vle: VeBuffer {
                buffer: 1,
                offset: 0,
                length: 65536,
            },
            scratch: VeBuffer {
                buffer: 2,
                offset: 0,
                length: scratch.total_bytes,
            },
            timeout_ms: 500,
        };
        let mut buf = [0u8; 2048];
        let used = build_h264_work(&spec, &mut buf).expect("build work");
        let parsed = Work::parse(&buf[..used]).expect("parse work");
        let refs: Vec<_> = parsed.refs().collect();
        assert_eq!(refs.len(), VE_SLOTS.len());
        for (r, &slot) in refs.iter().zip(&VE_SLOTS) {
            assert_eq!(r.slot, slot);
            assert_eq!(r.offset % VE_ALIGN, 0);
            assert!(r.length > 0);
        }
        let items: Vec<_> = parsed.items().collect();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].0, TAG_WRITES);
        assert_eq!(items[0].1.len(), 9 * 8);
        assert_eq!(items[1].0, TAG_START);
        assert_eq!(u32::from_le_bytes(items[1].1[0..4].try_into().unwrap()), VE_TRIGGER_ENCODE);
        assert_eq!(u32::from_le_bytes(items[1].1[4..8].try_into().unwrap()), 500);
        assert_eq!(items[2].0, TAG_READ_OFFSETS);
        assert_eq!(items[2].1.len(), 8);
        assert_eq!(
            u32::from_le_bytes(items[2].1[0..4].try_into().unwrap()),
            VE_AVC_STATUS
        );
        assert_eq!(
            u32::from_le_bytes(items[2].1[4..8].try_into().unwrap()),
            VE_AVC_VLE_LENGTH
        );

        // Verify 3-word read-back parser: (irq_status, avc_status, vle_length_bits).
        let mut rb = [0u8; 12];
        rb[0..4].copy_from_slice(&0x1u32.to_le_bytes());
        rb[4..8].copy_from_slice(&0x3u32.to_le_bytes());
        rb[8..12].copy_from_slice(&1280u32.to_le_bytes());
        assert_eq!(parse_read_back(&rb).unwrap(), (1, 3, 1280));
        assert!(parse_read_back(&rb[..8]).is_err());

        // Unaligned offset rejected.
        let bad = VeJobSpec {
            vle: VeBuffer {
                buffer: 1,
                offset: 16,
                length: 4096,
            },
            ..spec
        };
        assert!(build_h264_work(&bad, &mut buf).is_err());

        // Remaining board verification items explicitly documented.
        assert!(!MISSING.is_empty());
    }

    struct MockVeSession {
        fail: bool,
        vle_bits: u32,
        seen_read_offsets: Option<(u32, u32)>,
    }

    impl Session for MockVeSession {
        fn run(&mut self, _work: &[u8]) -> Result<u32, CodecError> {
            Err(CodecError::Rejected("expected run_reading".into()))
        }

        fn run_reading(&mut self, work: &[u8], read_back: &mut [u8]) -> Result<u32, CodecError> {
            if self.fail {
                return Err(CodecError::Failed("simulated VE timeout".into()));
            }
            let parsed = Work::parse(work).expect("valid work");
            for (tag, bytes) in parsed.items() {
                if tag == TAG_READ_OFFSETS && bytes.len() == 8 {
                    let a = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                    let b = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
                    self.seen_read_offsets = Some((a, b));
                }
            }
            assert_eq!(self.seen_read_offsets, Some((VE_AVC_STATUS, VE_AVC_VLE_LENGTH)));
            read_back[0..4].copy_from_slice(&1u32.to_le_bytes());
            read_back[4..8].copy_from_slice(&1u32.to_le_bytes());
            read_back[8..12].copy_from_slice(&self.vle_bits.to_le_bytes());
            Ok(12)
        }
    }

    #[test]
    fn encoder_emits_sps_pps_plus_hw_slice_and_falls_back_on_error() {
        use styx_frame::{BufferSize, FramePool, packed_layouts};

        let (w, h) = (64u32, 48u32);
        let scratch = scratch_layout(w, h).expect("scratch");
        let in_luma = (w * h) as usize;
        let chroma_off = align_ve(in_luma);
        let in_chroma = (w * h / 2) as usize;
        let in_layouts = Layouts::new(&[
            PlaneLayout::new(0, w as usize, in_luma),
            PlaneLayout::new(chroma_off, w as usize, in_chroma),
        ])
        .expect("aligned nv12 layouts");
        let out_room = 16 * 1024usize;
        let pool: FramePool<()> =
            FramePool::host(2, BufferSize::new((chroma_off + in_chroma).max(out_room), 0))
                .expect("pool");
        let fmt = MediaFormat::with_defaults(
            FourCc::NV12,
            styx_format::Resolution::new(w, h).expect("res"),
        );
        let in_lease = pool
            .acquire_at(0, FrameEntry::new(1, 0, fmt, in_layouts))
            .expect("in lease");
        let out_layouts = Layouts::new(&[PlaneLayout::new(0, out_room, out_room)]).expect("out");
        let mut out_lease = pool
            .acquire_at(1, FrameEntry::new(2, 0, fmt, out_layouts))
            .expect("out lease");

        // 1. Hardware success path.
        let mut enc = A733VeH264Encoder::new(
            || {
                Ok(Box::new(MockVeSession {
                    fail: false,
                    vle_bits: 120,
                    seen_read_offsets: None,
                }))
            },
            Some((2, scratch.total_bytes)),
            28,
            500,
            true,
        )
        .expect("encoder");
        enc.encode(&in_lease, &mut out_lease).expect("hw encode");
        assert_eq!(enc.counts(), (1, 0));
        assert_eq!(enc.last_status(), Some((1, 1, 120)));
        assert!(enc.last_fallback().is_none());
        let out_bytes = out_lease.read().expect("read").plane(0).expect("p0").data.to_vec();
        assert_eq!(&out_bytes[..5], &[0, 0, 0, 1, 0x67]); // SPS
        assert!(out_bytes.windows(5).any(|w| w == [0, 0, 0, 1, 0x68])); // PPS
        let mut sets = ParameterSets::new();
        let hdr_len = sets.write(w as usize, h as usize).unwrap().len();
        assert_eq!(out_lease.entry().layouts[0].len, hdr_len + 15);

        // 2. Hardware failure path transparently falls back to styx-h264.
        let packed = packed_layouts(FourCc::NV12, w, h, None, None).expect("packed");
        drop(in_lease);
        drop(out_lease);
        let in_lease = pool
            .acquire_at(0, FrameEntry::new(3, 0, fmt, packed))
            .expect("in lease 2");
        let mut out_lease = pool
            .acquire_at(1, FrameEntry::new(4, 0, fmt, out_layouts))
            .expect("out lease 2");
        let mut enc_fb = A733VeH264Encoder::new(
            || {
                Ok(Box::new(MockVeSession {
                    fail: true,
                    vle_bits: 0,
                    seen_read_offsets: None,
                }))
            },
            Some((2, scratch.total_bytes)),
            28,
            500,
            true,
        )
        .expect("encoder fb");
        enc_fb
            .encode(&in_lease, &mut out_lease)
            .expect("sw fallback encode");
        assert_eq!(enc_fb.counts(), (0, 1));
        assert!(enc_fb.last_fallback().is_some());
        let fb_bytes = out_lease.read().expect("read").plane(0).expect("p0").data.to_vec();
        assert_eq!(&fb_bytes[..5], &[0, 0, 0, 1, 0x67]);
        assert!(fb_bytes.len() > hdr_len);

        // 3. Hardware failure with fallback_sw = false returns the exact error.
        let mut enc_strict = A733VeH264Encoder::new(
            || {
                Ok(Box::new(MockVeSession {
                    fail: true,
                    vle_bits: 0,
                    seen_read_offsets: None,
                }))
            },
            Some((2, scratch.total_bytes)),
            28,
            500,
            false,
        )
        .expect("strict encoder");
        assert!(enc_strict.encode(&in_lease, &mut out_lease).is_err());
    }
}
