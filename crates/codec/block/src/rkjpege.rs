//! Rockchip VPU720 hardware JPEG encoder runner (`rk-mpp:jpeg-encoder`) over `codec.block/1`.
//!
//! Register window bounds (`Window::main(79)`) and work item tags (`TAG_WRITE = 1`,
//! `TAG_READ = 2`) are cross-checked verbatim against Lemnos `drivers/rk-mpp/src/{block,codec}.rs`.
//!
//! Output validation reuses [`crate::v4l2_jpeg::trim_and_validate_jpeg`] to verify JPEG
//! `0xFF 0xD8 .. 0xFF 0xD9` markers and strip alignment padding.
//!
//! Hardware status: untested on board (vendor `rk-mpp` kernels). No `unsafe` code.

use lemnos_contract_codec_block::BufferRef;
use lemnos_contract_codec_block::work::Builder;
use styx_codec_api::{Backend, Codec, CodecDescriptor, CodecError, CodecKind, Encoder};
use styx_format::{FourCc, MediaFormat};
use styx_frame::{FrameEntry, FrameLease, Layouts, PlaneLayout};

use crate::decoder::Session;
use crate::link::Link;
use crate::v4l2_jpeg::trim_and_validate_jpeg;

/// Name under which the `rk-mpp:jpeg-encoder` registers in `styx-codec-api`.
pub const NAME: &str = "jpeg-rkjpege";

/// Block name advertised by Lemnos `rk-mpp` (`block_name(Block::JpegEncoder)`).
pub const BLOCK: &str = "rk-mpp:jpeg-encoder";

/// `rk-mpp` work item tags (`lemnos_driver_rk_mpp::codec::TAG_{WRITE,READ}`).
pub const TAG_WRITE: u32 = 1;
pub const TAG_READ: u32 = 2;

/// Register count for `Block::JpegEncoder` (`JPGENC_REG_NUM = 79` in `rk-mpp/src/block.rs`).
pub const REG_COUNT: u16 = 79;
pub const READ_BACK_FIRST: u16 = 0;
pub const READ_BACK_COUNT: u16 = REG_COUNT;
pub const READ_BACK_BYTES: usize = 4 * READ_BACK_COUNT as usize;
pub const WORK_BYTES: usize = 1024;

/// Hardware picture bounds and alignment.
pub const MAX_WIDTH: u32 = 8192;
pub const MAX_HEIGHT: u32 = 8192;
pub const ALIGN_DIM: u32 = 16;

/// Register word indices within `JPGENC_REG_NUM` (`0..79`).
pub mod reg {
    pub const ENC_START: usize = 0;
    pub const INT_MASK: usize = 1;
    pub const INT_STATUS: usize = 2;
    pub const PIC_SIZE: usize = 3;
    pub const SRC_FMT: usize = 4;
    pub const SRC_STRIDE: usize = 5;
    pub const SRC_Y_ADDR: usize = 6;
    pub const SRC_U_ADDR: usize = 7;
    pub const SRC_V_ADDR: usize = 8;
    pub const DST_ADDR: usize = 9;
    pub const DST_SIZE: usize = 10;
    pub const ROT_CFG: usize = 11;
    pub const QUALITY: usize = 12;
    pub const QTABLE_LUMA_START: usize = 14; // 16 words (64 bytes)
    pub const QTABLE_CHROMA_START: usize = 30; // 16 words (64 bytes)
    pub const BS_LENGTH: usize = 46;
}

/// Standard ISO/IEC 10918-1 Annex K luminance quantization table.
pub const STD_LUMA_QUANT: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

/// Standard ISO/IEC 10918-1 Annex K chrominance quantization table.
pub const STD_CHROMA_QUANT: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

/// Scales an Annex K quantization table by JPEG quality (`1..=99`).
#[must_use]
pub fn scale_quant_table(base: &[u8; 64], quality: u8) -> [u8; 64] {
    let q = u32::from(quality.clamp(1, 99));
    let scale = if q < 50 { 5000 / q } else { 200 - q * 2 };
    let mut out = [0u8; 64];
    for (dst, &b) in out.iter_mut().zip(base.iter()) {
        let v = (u32::from(b) * scale + 50) / 100;
        *dst = v.clamp(1, 255) as u8;
    }
    out
}

/// Supported input pixel formats for `rk-mpp:jpeg-encoder`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RkJpegFormat {
    Nv12,
    Yu12,
    Yuyv,
    Uyvy,
}

impl RkJpegFormat {
    #[must_use]
    pub const fn hw_code(self) -> u32 {
        match self {
            Self::Nv12 => 0,
            Self::Yu12 => 1,
            Self::Yuyv => 2,
            Self::Uyvy => 3,
        }
    }

    #[must_use]
    pub const fn plane_count(self) -> usize {
        match self {
            Self::Nv12 => 2,
            Self::Yu12 => 3,
            Self::Yuyv | Self::Uyvy => 1,
        }
    }
}

/// Hardware rotation angle for `rk-mpp:jpeg-encoder`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RkJpegRotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl RkJpegRotation {
    #[must_use]
    pub const fn hw_code(self) -> u32 {
        match self {
            Self::Deg0 => 0,
            Self::Deg90 => 1,
            Self::Deg180 => 2,
            Self::Deg270 => 3,
        }
    }
}

/// Complete job parameters for one `rk-mpp:jpeg-encoder` frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RkJpegParams {
    pub width: u32,
    pub height: u32,
    pub hor_stride: u32,
    pub ver_stride: u32,
    pub format: RkJpegFormat,
    pub quality: u8,
    pub rotation: RkJpegRotation,
    /// `(buffer_index, byte_offset)` for up to 3 source planes.
    pub input_planes: [(u32, u32); 3],
    pub output_buffer: u32,
    pub output_offset: u32,
    pub output_len: u32,
    pub quant_luma: [u8; 64],
    pub quant_chroma: [u8; 64],
}

impl RkJpegParams {
    /// Creates parameters using standard Annex K quantization tables scaled to `quality` (`1..=99`).
    #[must_use]
    pub fn new(width: u32, height: u32, format: RkJpegFormat, quality: u8) -> Self {
        let q = quality.clamp(1, 99);
        Self {
            width,
            height,
            hor_stride: width.next_multiple_of(ALIGN_DIM),
            ver_stride: height.next_multiple_of(ALIGN_DIM),
            format,
            quality: q,
            rotation: RkJpegRotation::Deg0,
            input_planes: [(0, 0); 3],
            output_buffer: 1,
            output_offset: 0,
            output_len: 0,
            quant_luma: scale_quant_table(&STD_LUMA_QUANT, q),
            quant_chroma: scale_quant_table(&STD_CHROMA_QUANT, q),
        }
    }

    /// Validates dimensions, stride, quality, and output room before building a job.
    pub fn validate(&self) -> Result<(), CodecError> {
        if self.width == 0 || self.height == 0 {
            return Err(rejected("zero picture dimensions"));
        }
        if self.width > MAX_WIDTH || self.height > MAX_HEIGHT {
            return Err(rejected(format!(
                "dimensions {}x{} exceed max {MAX_WIDTH}x{MAX_HEIGHT}",
                self.width, self.height
            )));
        }
        if self.hor_stride < self.width || self.ver_stride < self.height {
            return Err(rejected(format!(
                "stride {}x{} smaller than dimensions {}x{}",
                self.hor_stride, self.ver_stride, self.width, self.height
            )));
        }
        if !(1..=99).contains(&self.quality) {
            return Err(rejected(format!(
                "quality {} out of range 1..=99",
                self.quality
            )));
        }
        if self.output_len == 0 {
            return Err(rejected("output buffer length must be > 0"));
        }
        Ok(())
    }
}

/// Parsed read-back status and validated byte length from `rk-mpp:jpeg-encoder`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RkJpegStatus {
    pub irq_status: u32,
    pub bs_bytes: usize,
}

fn rejected(msg: impl std::fmt::Display) -> CodecError {
    CodecError::Rejected(format!("{NAME}: {msg}"))
}

fn pack_quant_words(dst: &mut [u32], table: &[u8; 64]) {
    for (i, word) in dst.iter_mut().take(16).enumerate() {
        let base = i * 4;
        *word = u32::from_le_bytes([table[base], table[base + 1], table[base + 2], table[base + 3]]);
    }
}

/// Builds a `codec.block/1` work payload for `rk-mpp:jpeg-encoder` (`Window::main(79)`).
pub fn build_jpeg_work(params: &RkJpegParams, out: &mut [u8]) -> Result<usize, CodecError> {
    params.validate()?;
    let mut regs = [0u32; REG_COUNT as usize];
    regs[reg::ENC_START] = 1;
    regs[reg::INT_MASK] = 0;
    regs[reg::PIC_SIZE] = ((params.width - 1) & 0xffff) | (((params.height - 1) & 0xffff) << 16);
    regs[reg::SRC_FMT] = params.format.hw_code();
    regs[reg::SRC_STRIDE] = (params.hor_stride & 0xffff) | ((params.ver_stride & 0xffff) << 16);
    regs[reg::DST_SIZE] = params.output_len;
    regs[reg::ROT_CFG] = params.rotation.hw_code();
    regs[reg::QUALITY] = u32::from(params.quality);
    pack_quant_words(&mut regs[reg::QTABLE_LUMA_START..], &params.quant_luma);
    pack_quant_words(&mut regs[reg::QTABLE_CHROMA_START..], &params.quant_chroma);

    let full = || rejected("work buffer too small");
    let mut builder = Builder::new(out).ok_or_else(full)?;

    let src_regs = [reg::SRC_Y_ADDR as u32, reg::SRC_U_ADDR as u32, reg::SRC_V_ADDR as u32];
    for i in 0..params.format.plane_count() {
        let (buffer, offset) = params.input_planes[i];
        builder
            .reference(BufferRef {
                slot: src_regs[i],
                buffer,
                offset,
                length: 0,
            })
            .ok_or_else(full)?;
    }
    builder
        .reference(BufferRef {
            slot: reg::DST_ADDR as u32,
            buffer: params.output_buffer,
            offset: params.output_offset,
            length: params.output_len,
        })
        .ok_or_else(full)?;

    let mut write_item = [0u8; 4 + 4 * REG_COUNT as usize];
    write_item[0..4].copy_from_slice(&0u32.to_le_bytes());
    for (i, &w) in regs.iter().enumerate() {
        let off = 4 + i * 4;
        write_item[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }
    builder.item(TAG_WRITE, &write_item).ok_or_else(full)?;

    let mut read_item = [0u8; 8];
    read_item[0..4].copy_from_slice(&u32::from(READ_BACK_FIRST).to_le_bytes());
    read_item[4..8].copy_from_slice(&u32::from(READ_BACK_COUNT).to_le_bytes());
    builder.item(TAG_READ, &read_item).ok_or_else(full)?;

    Ok(builder.finish())
}

/// Parses the `rk-mpp:jpeg-encoder` read-back window and validates the encoded JPEG markers.
pub fn parse_jpeg_read_back(
    read_back: &[u8],
    output_bytes: &[u8],
) -> Result<RkJpegStatus, CodecError> {
    let status_off = reg::INT_STATUS * 4;
    let len_off = reg::BS_LENGTH * 4;
    if read_back.len() < len_off + 4 {
        return Err(CodecError::Failed(format!(
            "{NAME}: read-back too short ({} bytes, need >= {})",
            read_back.len(),
            len_off + 4
        )));
    }
    let irq_status = u32::from_le_bytes(
        read_back[status_off..status_off + 4]
            .try_into()
            .expect("four bytes"),
    );
    let raw_len = u32::from_le_bytes(
        read_back[len_off..len_off + 4]
            .try_into()
            .expect("four bytes"),
    ) as usize;
    if raw_len == 0 || raw_len > output_bytes.len() {
        return Err(CodecError::Failed(format!(
            "{NAME}: invalid JPEG output length {raw_len} (room {}, irq=0x{irq_status:x})",
            output_bytes.len()
        )));
    }
    let trimmed = trim_and_validate_jpeg(&output_bytes[..raw_len])?;
    Ok(RkJpegStatus {
        irq_status,
        bs_bytes: trimmed,
    })
}

/// Descriptor for the `rk-mpp:jpeg-encoder` (`NV12` -> `JPEG`).
#[must_use]
pub fn descriptor() -> CodecDescriptor {
    CodecDescriptor {
        kind: CodecKind::Encoder,
        input: FourCc::NV12,
        output: FourCc::JPEG,
        backend: Backend::Native,
        name: NAME,
    }
}

/// Hardware JPEG encoder running jobs on a Lemnos `rk-mpp:jpeg-encoder` `codec.block/1` session.
pub struct RkJpegEncoder {
    descriptor: CodecDescriptor,
    link: Link,
    quality: u8,
    rotation: RkJpegRotation,
    work: Vec<u8>,
    read_back: Vec<u8>,
    last_status: Option<RkJpegStatus>,
}

impl std::fmt::Debug for RkJpegEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RkJpegEncoder")
            .field("quality", &self.quality)
            .field("rotation", &self.rotation)
            .field("last_status", &self.last_status)
            .finish_non_exhaustive()
    }
}

impl RkJpegEncoder {
    /// Creates a new `rk-mpp:jpeg-encoder` runner at `quality` (`1..=99`).
    pub fn new(
        open: impl FnMut() -> Result<Box<dyn Session>, CodecError> + Send + 'static,
        quality: u8,
    ) -> Result<Self, CodecError> {
        if !(1..=99).contains(&quality) {
            return Err(rejected(format!("quality {quality} out of range 1..=99")));
        }
        Ok(Self {
            descriptor: descriptor(),
            link: Link::new(Box::new(open)),
            quality,
            rotation: RkJpegRotation::Deg0,
            work: vec![0u8; WORK_BYTES],
            read_back: vec![0u8; READ_BACK_BYTES],
            last_status: None,
        })
    }

    #[must_use]
    pub fn with_rotation(mut self, rotation: RkJpegRotation) -> Self {
        self.rotation = rotation;
        self
    }

    #[must_use]
    pub fn last_status(&self) -> Option<RkJpegStatus> {
        self.last_status
    }
}

impl<M> Codec<M> for RkJpegEncoder {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Encoder<M> for RkJpegEncoder {
    fn encode(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        let format = *input.format();
        if format.code != FourCc::NV12 {
            return Err(rejected(format!("encodes NV12, not {}", format.code)));
        }
        let (width, height) = (
            format.resolution.width.get(),
            format.resolution.height.get(),
        );
        let planes = &input.entry().layouts;
        let (Some(&luma), Some(&chroma)) = (planes.first(), planes.get(1)) else {
            return Err(rejected("an NV12 input has two planes"));
        };
        let room = *output
            .entry()
            .layouts
            .first()
            .ok_or_else(|| rejected("the output has no plane"))?;
        let in_buf =
            u32::try_from(input.buffer_index()).map_err(|_| rejected("input buffer index"))?;
        let out_buf =
            u32::try_from(output.buffer_index()).map_err(|_| rejected("output buffer index"))?;

        let mut params = RkJpegParams::new(width, height, RkJpegFormat::Nv12, self.quality);
        params.hor_stride = luma.stride as u32;
        params.ver_stride = height;
        params.rotation = self.rotation;
        params.input_planes[0] = (
            in_buf,
            u32::try_from(luma.offset).map_err(|_| rejected("luma offset"))?,
        );
        params.input_planes[1] = (
            in_buf,
            u32::try_from(chroma.offset).map_err(|_| rejected("chroma offset"))?,
        );
        params.output_buffer = out_buf;
        params.output_offset =
            u32::try_from(room.offset).map_err(|_| rejected("output offset"))?;
        params.output_len = u32::try_from(room.len).map_err(|_| rejected("output length"))?;

        let len = build_jpeg_work(&params, &mut self.work)?;
        let work = std::mem::take(&mut self.work);
        let mut rb = std::mem::take(&mut self.read_back);
        let ran = self.link.run_reading(&work[..len], &mut rb);
        self.work = work;
        self.read_back = rb;
        let count = ran?;

        let read = output
            .read()
            .ok_or_else(|| rejected("output is not readable"))?;
        let data = read.plane(0).ok_or_else(|| rejected("output has no plane"))?.data;
        let status = parse_jpeg_read_back(&self.read_back[..count as usize], data)?;
        drop(read);
        self.last_status = Some(status);

        let layouts = Layouts::new(&[PlaneLayout::new(room.offset, status.bs_bytes, status.bs_bytes)])
            .ok_or_else(|| CodecError::Failed("one plane does not fit a layout".into()))?;
        let entry = FrameEntry::new(
            input.id(),
            input.timestamp_ns(),
            MediaFormat::new(FourCc::JPEG, format.resolution, format.color, format.range),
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
    use styx_frame::{BufferSize, FramePool, packed_layouts};

    #[test]
    fn params_packing_validation_and_quant_scaling() {
        let mut params = RkJpegParams::new(640, 480, RkJpegFormat::Nv12, 80);
        params.input_planes[0] = (0, 0);
        params.input_planes[1] = (0, 640 * 480);
        params.output_buffer = 1;
        params.output_len = 65536;

        let mut buf = [0u8; WORK_BYTES];
        let used = build_jpeg_work(&params, &mut buf).expect("build work");
        let work = Work::parse(&buf[..used]).expect("parse work");
        let refs: Vec<_> = work.refs().collect();
        // NV12 uses 2 source planes + 1 destination buffer.
        assert_eq!(refs.len(), 3);
        assert_eq!(refs[0].slot, reg::SRC_Y_ADDR as u32);
        assert_eq!(refs[1].slot, reg::SRC_U_ADDR as u32);
        assert_eq!(refs[2].slot, reg::DST_ADDR as u32);
        assert_eq!(refs[2].length, 65536);

        let items: Vec<_> = work.items().collect();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].0, TAG_WRITE);
        assert_eq!(items[0].1.len(), 4 + 4 * REG_COUNT as usize);
        assert_eq!(u32::from_le_bytes(items[0].1[0..4].try_into().unwrap()), 0);
        assert_eq!(items[1].0, TAG_READ);
        assert_eq!(
            u32::from_le_bytes(items[1].1[4..8].try_into().unwrap()),
            u32::from(REG_COUNT)
        );

        // High quality produces smaller quant values than low quality.
        let low = scale_quant_table(&STD_LUMA_QUANT, 20);
        let high = scale_quant_table(&STD_LUMA_QUANT, 95);
        assert!(high[0] < low[0]);

        // Validation catches bad params.
        let mut bad = params.clone();
        bad.width = 0;
        assert!(build_jpeg_work(&bad, &mut buf).is_err());
        let mut bad = params.clone();
        bad.quality = 100;
        assert!(build_jpeg_work(&bad, &mut buf).is_err());
        let mut bad = params;
        bad.output_len = 0;
        assert!(build_jpeg_work(&bad, &mut buf).is_err());
    }

    struct MockJpegSession {
        out_len: u32,
    }

    impl Session for MockJpegSession {
        fn run(&mut self, _work: &[u8]) -> Result<u32, CodecError> {
            Err(CodecError::Rejected("expected run_reading".into()))
        }

        fn run_reading(&mut self, _work: &[u8], read_back: &mut [u8]) -> Result<u32, CodecError> {
            read_back[..READ_BACK_BYTES].fill(0);
            let s = reg::INT_STATUS * 4;
            let l = reg::BS_LENGTH * 4;
            read_back[s..s + 4].copy_from_slice(&1u32.to_le_bytes());
            read_back[l..l + 4].copy_from_slice(&self.out_len.to_le_bytes());
            Ok(READ_BACK_BYTES as u32)
        }
    }

    #[test]
    fn encoder_validates_soi_eoi_markers() {
        let (w, h) = (64u32, 32u32);
        let room = 4096usize;
        let pool: FramePool<()> = FramePool::host(2, BufferSize::new(room, 0)).expect("pool");
        let fmt = MediaFormat::with_defaults(
            FourCc::NV12,
            styx_format::Resolution::new(w, h).unwrap(),
        );
        let in_lease = pool
            .acquire_at(
                0,
                FrameEntry::new(1, 0, fmt, packed_layouts(FourCc::NV12, w, h, None, None).unwrap()),
            )
            .unwrap();
        let mut out_lease = pool
            .acquire_at(
                1,
                FrameEntry::new(
                    2,
                    0,
                    MediaFormat::with_defaults(FourCc::JPEG, fmt.resolution),
                    Layouts::new(&[PlaneLayout::new(0, room, room)]).unwrap(),
                ),
            )
            .unwrap();

        let fake_jpeg = [0xFFu8, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9, 0x00, 0x00];
        out_lease.write().unwrap().plane(0).unwrap().data[..fake_jpeg.len()]
            .copy_from_slice(&fake_jpeg);

        let fake_len = fake_jpeg.len() as u32;
        let mut enc = RkJpegEncoder::new(
            move || Ok(Box::new(MockJpegSession { out_len: fake_len })),
            85,
        )
        .expect("enc");
        enc.encode(&in_lease, &mut out_lease).expect("encode");
        assert_eq!(out_lease.entry().layouts[0].len, 8);
        assert_eq!(enc.last_status().unwrap().bs_bytes, 8);

        // Corrupt EOI rejected.
        out_lease.write().unwrap().plane(0).unwrap().data[..4]
            .copy_from_slice(&[0xFF, 0xD8, 0x01, 0x02]);
        let mut bad_enc =
            RkJpegEncoder::new(|| Ok(Box::new(MockJpegSession { out_len: 4 })), 85).unwrap();
        assert!(bad_enc.encode(&in_lease, &mut out_lease).is_err());
    }
}
