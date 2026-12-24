//! Register-job builder for the Allwinner A733 second video engine (`cedar-ve2` H.264 encoder,
//! `LEMNOS_REGJOB_PROFILE_A733_VE`) through Lemnos's `codec.block/1` contract (`a733-video` with
//! `route = "module"`).
//!
//! Register offsets, plain-write bitmasks, buffer slot order, 256-byte alignment, and buffer reach
//! formulas are taken verbatim from Lemnos `kernel/rs/regjob_ve.rs` and `drivers/a733-video/src/module.rs`.
//!
//! # Hardware / ABI status
//!
//! Every register allowed by `LEMNOS_REGJOB_PROFILE_A733_VE` is modelled below, and the work item
//! encoding (`TAG_WRITES = 2`, `TAG_START = 3`, `TAG_READ = 1`) matches `a733-video/src/module.rs`.
//! However, **one** register detail is still missing from `regjob_ve.rs` for full end-to-end
//! closed-loop H.264 encoding (see [`MISSING`]):
//! - `VE_AVC_VLE_LENGTH` (bitstream output length in bits, `0xb90` in jemk/cedrus) is not yet in
//!   `regjob_ve.rs`'s register table, so the encoder cannot yet read back the exact slice byte count
//!   without a kernel profile update.
//! - The `VE_AVC_PARAM` / `VE_AVC_MOTION_EST` sub-field encodings and `PUT_BITS` slice-header bit
//!   packing remain untested on board (tracked in Lemnos `testing/board-runs/H8a.md`).
//!
//! No `unsafe` code.

use lemnos_contract_codec_block::BufferRef;
use lemnos_contract_codec_block::work::Builder;
use styx_codec_api::CodecError;

/// Block name reported by `a733-video` under `codec.block/1`.
pub const BLOCK: &str = "cedar-ve2";

/// `codec.block/1` work item tag for reading back registers `(first_reg: u32, count: u32)`.
pub const TAG_READ: u32 = 1;
/// `codec.block/1` work item tag for writing register pairs `(offset: u32, value: u32)...`.
pub const TAG_WRITES: u32 = 2;
/// `codec.block/1` work item tag for starting a job `(trigger_value: u32, timeout_ms: u32)`.
pub const TAG_START: u32 = 3;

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

/// Exact missing details preventing closed-loop live A733 VE2 H.264 encode from replacing `sw-h264`.
pub const MISSING: [&str; 2] = [
    "VE_AVC_VLE_LENGTH (0xb90 bitstream output bit-length register) is absent from Lemnos kernel/rs/regjob_ve.rs",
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
    read[4..8].copy_from_slice(&1u32.to_le_bytes());
    builder.item(TAG_READ, &read).ok_or_else(full)?;

    Ok(builder.finish())
}

/// Decodes the read-back payload produced by `a733-video/src/module.rs` for a [`build_h264_work`]
/// job: `(irq_status, avc_status)`.
pub fn parse_read_back(read_back: &[u8]) -> Result<(u32, u32), CodecError> {
    if read_back.len() < 8 {
        return Err(CodecError::Failed(format!(
            "{BLOCK}: read-back of {} bytes too short (need >= 8)",
            read_back.len()
        )));
    }
    let irq = u32::from_le_bytes(read_back[0..4].try_into().expect("4 bytes"));
    let st = u32::from_le_bytes(read_back[4..8].try_into().expect("4 bytes"));
    Ok((irq, st))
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
        assert_eq!(items[2].0, TAG_READ);
        assert_eq!(u32::from_le_bytes(items[2].1[0..4].try_into().unwrap()), VE_AVC_STATUS);

        // Verify read-back parser.
        let mut rb = [0u8; 8];
        rb[0..4].copy_from_slice(&0x1u32.to_le_bytes());
        rb[4..8].copy_from_slice(&0x3u32.to_le_bytes());
        assert_eq!(parse_read_back(&rb).unwrap(), (1, 3));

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

        // Missing register detail explicitly documented.
        assert!(!MISSING.is_empty());
    }
}
