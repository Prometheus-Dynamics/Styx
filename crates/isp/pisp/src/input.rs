//! The back end's raw input from a receiver's frame: the one pass that puts a raw frame into a
//! back-end input buffer, and what it costs.
//!
//! The back end reads 16-bit Bayer (and its own 10-bit and compressed forms), not CSI-2 packed
//! raw or uncompressed 8-bit Bayer (which stalls the back-end hardware): on the reference board
//! the front end does that decode. With the receiver feeding Styx directly, the pass into the
//! input buffer is also the conversion:
//!
//! - **8-bit Bayer** (`BA81`, `BGGR`, `GBRG`, `GRBG`, `RGGB`): each row widened into 16-bit
//!   samples in the top bits (`v << 8`, little-endian `[0, v]`).
//! - **16-bit Bayer** (a 16-bit container): rows copied as they are into a 16-bit input (the
//!   samples must already be in the top bits, as the back end reads them).
//! - **CSI-2 RAW10** (`pBAA` and its orders): each row unpacked with the soft ISP's own unpack
//!   (`styx_simd::isp::unpack_raw10_row`) into 16-bit samples moved to the top bits.
//!
//! Each pass is counted in [`PISP_BE_INPUT`] with the bytes it read and wrote.

use core::sync::atomic::{AtomicUsize, Ordering};

use styx_aaa::{BayerStats, BayerStatsConfig, Cfa};
use styx_format::{BitDepth, CfaOrder, FormatInfo, MediaFormat, PackedChannelOrder};
use styx_frame::FrameLease;
use styx_lemnos::pisp::format::{compute_stride_align, formats};
use styx_lemnos::pisp::uapi::{BayerOrder, ImageFormatConfig};

use crate::PispError;

/// Bytes each input row is aligned to.
const INPUT_ALIGN: u32 = 16;

/// The passes into a back-end input buffer: how many, and the bytes read from the raw frames and
/// written into the input buffers.
#[derive(Debug)]
pub struct InputCounter {
    passes: AtomicUsize,
    read: AtomicUsize,
    written: AtomicUsize,
}

impl InputCounter {
    const fn new() -> Self {
        Self {
            passes: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            written: AtomicUsize::new(0),
        }
    }

    fn record(&self, read: usize, written: usize) {
        self.passes.fetch_add(1, Ordering::Relaxed);
        self.read.fetch_add(read, Ordering::Relaxed);
        self.written.fetch_add(written, Ordering::Relaxed);
    }

    /// The site's name, as the service's `copy` lines give it.
    pub const fn site(&self) -> &'static str {
        "pisp-be-input"
    }

    pub fn passes(&self) -> usize {
        self.passes.load(Ordering::Relaxed)
    }

    pub fn bytes_read(&self) -> usize {
        self.read.load(Ordering::Relaxed)
    }

    pub fn bytes_written(&self) -> usize {
        self.written.load(Ordering::Relaxed)
    }
}

/// Every raw frame put into a back-end input buffer in this process.
pub static PISP_BE_INPUT: InputCounter = InputCounter::new();

/// How a raw frame becomes the back end's input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputForm {
    /// 8-bit Bayer rows widened to 16-bit, samples in the top bits.
    Bayer8,
    /// 16-bit Bayer rows copied.
    Bayer16,
    /// CSI-2 RAW10 rows unpacked to 16-bit, samples in the top bits.
    Raw10Unpacked,
    /// CSI-2 RAW12 rows unpacked to 16-bit, samples in the top bits.
    Raw12Unpacked,
}

/// Whether `info` describes a monochrome raw format (`GREY`, `R8`, `Y10P`, `Y12P`, `Y10`..`Y16`,
/// `R16`).
fn is_mono_raw(info: &FormatInfo) -> bool {
    info.cfa.is_none()
        && (info.csi2_bits.is_some()
            || info
                .packed
                .is_some_and(|p| p.order == PackedChannelOrder::Luma))
}

impl InputForm {
    /// The form for receiver frames of `raw`'s format, or why the back end cannot take them.
    pub fn of(raw: &MediaFormat) -> Result<Self, PispError> {
        let info = raw
            .code
            .info()
            .ok_or_else(|| PispError::Config(format!("raw format {} is unknown", raw.code)))?;
        if info.cfa.is_none() && !is_mono_raw(info) {
            return Err(PispError::Config(format!(
                "raw format {} is not Bayer or monochrome raw",
                raw.code
            )));
        }
        match (info.bit_depth, info.csi2_bits, info.sample_bits) {
            (BitDepth::U8, None, 8) => Ok(Self::Bayer8),
            (BitDepth::U16, None, 16) => Ok(Self::Bayer16),
            (BitDepth::Packed, Some(10), _) => Ok(Self::Raw10Unpacked),
            (BitDepth::Packed, Some(12), _) => Ok(Self::Raw12Unpacked),
            _ => Err(PispError::Config(format!(
                "raw format {} ({} significant bits) has no back-end input form here",
                raw.code, info.sample_bits
            ))),
        }
    }

    /// The name the status gives this form.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bayer8 => "bayer8-to-bayer16",
            Self::Bayer16 => "bayer16-copy",
            Self::Raw10Unpacked => "raw10-unpack-to-bayer16",
            Self::Raw12Unpacked => "raw12-unpack-to-bayer16",
        }
    }

    /// The back end's input image for frames of `raw`'s size, with its stride.
    pub fn image(self, raw: &MediaFormat) -> Result<ImageFormatConfig, PispError> {
        let r = raw.resolution;
        let dim = |v: u32, what| {
            u16::try_from(v).map_err(|_| PispError::Config(format!("raw {what} {v} is too large")))
        };
        let mut image = ImageFormatConfig {
            width: dim(r.width.get(), "width")?,
            height: dim(r.height.get(), "height")?,
            // Uncompressed 8-bit Bayer input stalls the PiSP back end (Lemnos prepare rejects it
            // and `set_input` lays out `BAYER16`), so all three forms feed 16-bit Bayer.
            format: formats::BAYER16,
            stride: 0,
            stride2: 0,
        };
        compute_stride_align(&mut image, INPUT_ALIGN);
        Ok(image)
    }

    /// The back end's Bayer order for `raw`'s mosaic (or [`BayerOrder::Greyscale`] for monochrome).
    pub fn bayer(raw: &MediaFormat) -> Result<BayerOrder, PispError> {
        let info = raw
            .code
            .info()
            .ok_or_else(|| PispError::Config(format!("raw format {} is unknown", raw.code)))?;
        if let Some(cfa) = info.cfa {
            return Ok(match cfa {
                CfaOrder::Rggb => BayerOrder::Rggb,
                CfaOrder::Grbg => BayerOrder::Grbg,
                CfaOrder::Gbrg => BayerOrder::Gbrg,
                CfaOrder::Bggr => BayerOrder::Bggr,
            });
        }
        if is_mono_raw(info) {
            return Ok(BayerOrder::Greyscale);
        }
        Err(PispError::Config(format!(
            "raw format {} is not Bayer or monochrome raw",
            raw.code
        )))
    }

    /// The raw statistics [`fill_with_stats`] can count for frames of `raw` in this form: the
    /// frame's size and mosaic (or [`Cfa::Mono`] for monochrome), with the bits the pass hands
    /// over (8, 16, or the 10 of an unpacked RAW10 row) and the default zones and sampling of
    /// [`BayerStatsConfig::new`].
    pub fn stats_config(self, raw: &MediaFormat) -> Result<BayerStatsConfig, PispError> {
        let info = raw
            .code
            .info()
            .ok_or_else(|| PispError::Config(format!("raw format {} is unknown", raw.code)))?;
        let cfa = if let Some(cfa) = info.cfa {
            match cfa {
                CfaOrder::Rggb => Cfa::Rggb,
                CfaOrder::Grbg => Cfa::Grbg,
                CfaOrder::Gbrg => Cfa::Gbrg,
                CfaOrder::Bggr => Cfa::Bggr,
            }
        } else if is_mono_raw(info) {
            Cfa::Mono
        } else {
            return Err(PispError::Config(format!(
                "raw format {} is not Bayer or monochrome raw",
                raw.code
            )));
        };
        let bits = match self {
            Self::Bayer8 => 8,
            Self::Bayer16 => 16,
            Self::Raw10Unpacked => 10,
            Self::Raw12Unpacked => 12,
        };
        let r = raw.resolution;
        Ok(BayerStatsConfig::new(
            r.width.get(),
            r.height.get(),
            cfa,
            bits,
        ))
    }
}

/// One pass of `raw` into `dst` (an input buffer laid out as [`InputForm::image`]), with `row` a
/// scratch row of at least the frame's width (sized once by the caller). Counted in
/// [`PISP_BE_INPUT`]. Returns the bytes read and written.
pub fn fill<M, N>(
    form: InputForm,
    raw: &FrameLease<M>,
    dst: &mut FrameLease<N>,
    row: &mut [u16],
) -> Result<(usize, usize), PispError> {
    fill_with_stats(form, raw, dst, row, None)
}

/// [`fill`], handing the rows `stats` counts to it on the way (the samples as the pass has them:
/// the unpacked RAW10 row, the 8-bit row as it is, or the 16-bit row read once more from the
/// input just written, still in cache). The frame's statistics come from the one pass, with no second read of the
/// frame. `stats` is not reset here: the caller resets it per frame and finishes it after.
pub fn fill_with_stats<M, N>(
    form: InputForm,
    raw: &FrameLease<M>,
    dst: &mut FrameLease<N>,
    row: &mut [u16],
    stats: Option<&mut BayerStats>,
) -> Result<(usize, usize), PispError> {
    let width = raw.format().resolution.width.get() as usize;
    let height = raw.format().resolution.height.get() as usize;
    let src = raw
        .read()
        .ok_or_else(|| PispError::Job("the raw frame is not mapped for the CPU".into()))?;
    let from = src
        .plane(0)
        .ok_or_else(|| PispError::Job("the raw frame has no plane".into()))?;
    let mut out = dst
        .write()
        .ok_or_else(|| PispError::Job("the input buffer is not writable".into()))?;
    let to = out
        .plane(0)
        .ok_or_else(|| PispError::Job("the input buffer has no plane".into()))?;
    let short = || PispError::Job("a row runs past its buffer".into());
    let (row_in, row_out) = match form {
        InputForm::Bayer8 => (width, width * 2),
        InputForm::Bayer16 => (width * 2, width * 2),
        InputForm::Raw10Unpacked => (width.div_ceil(4) * 5, width * 2),
        InputForm::Raw12Unpacked => (width.div_ceil(2) * 3, width * 2),
    };
    if row.len() < width {
        return Err(PispError::Job(
            "the scratch row is shorter than the frame".into(),
        ));
    }
    if height > 0 {
        if from.stride < row_in
            || from.data.len() < (height - 1) * from.stride + row_in
            || to.stride < row_out
            || to.data.len() < (height - 1) * to.stride + row_out
        {
            return Err(short());
        }
        let from_data = from.data;
        let from_stride = from.stride;
        let to_data = &mut *to.data;
        let to_stride = to.stride;
        match stats {
            None => {
                for y in 0..height {
                    let a = &from_data[y * from_stride..y * from_stride + row_in];
                    let b = &mut to_data[y * to_stride..y * to_stride + row_out];
                    match form {
                        InputForm::Bayer8 => {
                            styx_simd::isp::widen_u8_hi_row(a, b, width);
                        }
                        InputForm::Bayer16 => {
                            b.copy_from_slice(a);
                        }
                        InputForm::Raw10Unpacked => {
                            styx_simd::isp::unpack_raw10_hi_le_row(a, b, width);
                        }
                        InputForm::Raw12Unpacked => {
                            styx_simd::isp::unpack_raw12_row(a, row, width);
                            styx_simd::isp::shl_u16_le_row(row, b, 4, width);
                        }
                    }
                }
            }
            Some(s) => {
                for y in 0..height {
                    let a = &from_data[y * from_stride..y * from_stride + row_in];
                    let b = &mut to_data[y * to_stride..y * to_stride + row_out];
                    let counted = s.wants(y);
                    match form {
                        InputForm::Bayer8 => {
                            styx_simd::isp::widen_u8_hi_row(a, b, width);
                            if counted {
                                s.add_row_u8(y, &a[..width]);
                            }
                        }
                        InputForm::Bayer16 => {
                            b.copy_from_slice(a);
                            if counted {
                                for (v, pair) in row[..width].iter_mut().zip(a.as_chunks::<2>().0) {
                                    *v = u16::from_le_bytes(*pair);
                                }
                                s.add_row(y, &row[..width]);
                            }
                        }
                        InputForm::Raw10Unpacked => {
                            if counted {
                                styx_simd::isp::unpack_raw10_row(a, row, width);
                                styx_simd::isp::shl_u16_le_row(row, b, 6, width);
                                s.add_row(y, &row[..width]);
                            } else {
                                styx_simd::isp::unpack_raw10_hi_le_row(a, b, width);
                            }
                        }
                        InputForm::Raw12Unpacked => {
                            styx_simd::isp::unpack_raw12_row(a, row, width);
                            styx_simd::isp::shl_u16_le_row(row, b, 4, width);
                            if counted {
                                s.add_row(y, &row[..width]);
                            }
                        }
                    }
                }
            }
        }
    }
    let (read, written) = (row_in * height, row_out * height);
    PISP_BE_INPUT.record(read, written);
    Ok((read, written))
}

#[cfg(test)]
mod tests {
    use styx_format::{FourCc, Resolution};
    use styx_frame::{BufferSize, FrameEntry, FramePool, packed_layouts};

    use super::*;

    const W: u32 = 8;
    const H: u32 = 2;

    fn lease(pool: &FramePool<()>, code: FourCc, bytes: &[u8]) -> FrameLease<()> {
        let format = MediaFormat::with_defaults(code, Resolution::new(W, H).expect("non-empty"));
        let layouts = packed_layouts(code, W, H, Some(16), None).expect("layout");
        let mut lease = pool
            .acquire(FrameEntry::new(1, 0, format, layouts))
            .expect("a free buffer");
        {
            let mut planes = lease.write().expect("writable");
            let dst = planes.bytes();
            dst[..bytes.len()].copy_from_slice(bytes);
        }
        lease
    }

    fn input(pool: &FramePool<()>, _form: InputForm) -> FrameLease<()> {
        lease(pool, FourCc::RG16, &[])
    }

    #[test]
    fn eight_bit_bayer_is_widened_to_top_bits_and_counted() {
        let pool = FramePool::host(2, BufferSize::new(4096, 0)).expect("pool");
        // Rows at a 16-byte stride: 8 samples then padding.
        let mut raw = vec![0u8; 32];
        for y in 0..2 {
            for x in 0..8 {
                raw[y * 16 + x] = (y * 8 + x) as u8 + 1;
            }
        }
        let format =
            MediaFormat::with_defaults(FourCc::RGGB, Resolution::new(W, H).expect("non-empty"));
        let form = InputForm::of(&format).expect("a form");
        assert_eq!(form, InputForm::Bayer8);
        assert_eq!(form.name(), "bayer8-to-bayer16");
        assert_eq!(form.image(&format).expect("image").format, formats::BAYER16);
        let src = lease(&pool, FourCc::RGGB, &raw);
        let mut dst = input(&pool, form);
        let before = (
            PISP_BE_INPUT.passes(),
            PISP_BE_INPUT.bytes_read(),
            PISP_BE_INPUT.bytes_written(),
        );
        let mut row = vec![0u16; 8];
        assert_eq!(
            fill(form, &src, &mut dst, &mut row).expect("filled"),
            (16, 32)
        );
        assert!(PISP_BE_INPUT.passes() > before.0);
        assert!(PISP_BE_INPUT.bytes_read() >= before.1 + 16);
        assert!(PISP_BE_INPUT.bytes_written() >= before.2 + 32);
        let read = dst.read().expect("readable");
        let plane = read.plane(0).expect("plane");
        for y in 0..2 {
            let got = plane.row_bytes(y, 16).expect("row");
            let want: Vec<u8> = raw[y * 16..y * 16 + 8]
                .iter()
                .flat_map(|&v| [0, v])
                .collect();
            assert_eq!(got, want.as_slice(), "row {y}");
        }
    }

    #[test]
    fn eight_bit_bggr_builds_a_valid_pisp_back_end_geometry() {
        let raw = MediaFormat::with_defaults(
            FourCc::BGGR,
            Resolution::new(1280, 800).expect("non-empty"),
        );
        let form = InputForm::of(&raw).expect("BGGR is Bayer8");
        assert_eq!(form, InputForm::Bayer8);
        let input = form.image(&raw).expect("input image");
        assert_eq!(input.format, formats::BAYER16);
        assert_eq!(input.stride, 2560);
        let out0 = crate::Output {
            media: MediaFormat::with_defaults(
                FourCc::NV12,
                Resolution::new(1280, 800).expect("non-empty"),
            ),
            stride_align: 16,
        };
        let out1 = crate::Output {
            media: MediaFormat::with_defaults(
                FourCc::NV12,
                Resolution::new(640, 400).expect("non-empty"),
            ),
            stride_align: 16,
        };
        let geometry = crate::Geometry {
            input,
            bayer: InputForm::bayer(&raw).expect("bayer order"),
            outputs: [out0, out1],
            tdn: None,
            slice_at: None,
        };
        let builder = crate::BackEndBuilder::new(&geometry)
            .expect("8-bit BGGR widened to BAYER16 must prepare cleanly on PiSP BE");
        assert_eq!(
            builder.config().config.input_format.format,
            formats::BAYER16
        );
        assert_eq!(builder.config().config.input_format.stride, 2560);
    }

    #[test]
    fn csi2_raw10_is_unpacked_with_its_samples_in_the_top_bits() {
        let pool = FramePool::host(2, BufferSize::new(4096, 0)).expect("pool");
        // One row of 8 samples in two 5-byte groups: samples 0x3ff, 0x001, 0x200, 0x155, then
        // 0..3 shifted.
        let samples: [u16; 8] = [0x3ff, 0x001, 0x200, 0x155, 0, 1, 2, 3];
        let mut row_bytes = [0u8; 10];
        for (g, group) in samples.chunks(4).enumerate() {
            for (lane, &s) in group.iter().enumerate() {
                row_bytes[g * 5 + lane] = (s >> 2) as u8;
                row_bytes[g * 5 + 4] |= ((s & 3) as u8) << (2 * lane);
            }
        }
        let mut raw = vec![0u8; 32];
        raw[..10].copy_from_slice(&row_bytes);
        raw[16..26].copy_from_slice(&row_bytes);
        let format =
            MediaFormat::with_defaults(FourCc::RGGB10P, Resolution::new(W, H).expect("non-empty"));
        let form = InputForm::of(&format).expect("a form");
        assert_eq!(form, InputForm::Raw10Unpacked);
        assert_eq!(form.image(&format).expect("image").format, formats::BAYER16);
        let src = lease(&pool, FourCc::RGGB10P, &raw);
        let mut dst = input(&pool, form);
        let mut row = vec![0u16; 8];
        // 10 bytes read and 16 written per row.
        assert_eq!(
            fill(form, &src, &mut dst, &mut row).expect("filled"),
            (20, 32)
        );
        let read = dst.read().expect("readable");
        let plane = read.plane(0).expect("plane");
        for y in 0..2 {
            let got: Vec<u16> = plane
                .row_bytes(y, 16)
                .expect("row")
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| u16::from_le_bytes(*p))
                .collect();
            let want: Vec<u16> = samples.iter().map(|s| s << 6).collect();
            assert_eq!(got, want, "row {y}");
        }
    }

    #[test]
    fn csi2_raw12_is_unpacked_with_its_samples_in_the_top_bits() {
        let pool = FramePool::host(2, BufferSize::new(4096, 0)).expect("pool");
        let samples: [u16; 8] = [0xfff, 0x001, 0x800, 0x555, 0, 1, 2, 3];
        let mut row_bytes = [0u8; 12];
        for (g, pair) in samples.as_chunks::<2>().0.iter().enumerate() {
            let (s0, s1) = (pair[0], pair[1]);
            row_bytes[g * 3] = (s0 >> 4) as u8;
            row_bytes[g * 3 + 1] = (s1 >> 4) as u8;
            row_bytes[g * 3 + 2] = ((s0 & 0x0f) as u8) | (((s1 & 0x0f) as u8) << 4);
        }
        let mut raw = vec![0u8; 32];
        raw[..12].copy_from_slice(&row_bytes);
        raw[16..28].copy_from_slice(&row_bytes);
        let format =
            MediaFormat::with_defaults(FourCc::GBRG12P, Resolution::new(W, H).expect("non-empty"));
        let form = InputForm::of(&format).expect("a form");
        assert_eq!(form, InputForm::Raw12Unpacked);
        assert_eq!(form.image(&format).expect("image").format, formats::BAYER16);
        let src = lease(&pool, FourCc::GBRG12P, &raw);
        let mut dst = input(&pool, form);
        let mut row = vec![0u16; 8];
        // 12 bytes read and 16 written per row.
        assert_eq!(
            fill(form, &src, &mut dst, &mut row).expect("filled"),
            (24, 32)
        );
        let read = dst.read().expect("readable");
        let plane = read.plane(0).expect("plane");
        for y in 0..2 {
            let got: Vec<u16> = plane
                .row_bytes(y, 16)
                .expect("row")
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| u16::from_le_bytes(*p))
                .collect();
            let want: Vec<u16> = samples.iter().map(|s| s << 4).collect();
            assert_eq!(got, want, "row {y}");
        }
    }

    #[test]
    fn the_pass_counts_the_statistics_of_the_rows_it_copies_in_each_form() {
        let pool = FramePool::host(4, BufferSize::new(4096, 0)).expect("pool");
        let r = Resolution::new(W, H).expect("non-empty");
        // RGGB at R 400, G 200, B 100 (10-bit), as RAW10 packed and as 8-bit (divided by 4).
        let samples: [u16; 8] = [400, 200, 400, 200, 400, 200, 400, 200];
        let lower: [u16; 8] = [200, 100, 200, 100, 200, 100, 200, 100];
        let pack = |row: &[u16; 8]| {
            let mut bytes = [0u8; 10];
            for (g, group) in row.chunks(4).enumerate() {
                for (lane, &s) in group.iter().enumerate() {
                    bytes[g * 5 + lane] = (s >> 2) as u8;
                    bytes[g * 5 + 4] |= ((s & 3) as u8) << (2 * lane);
                }
            }
            bytes
        };
        let mut raw10 = vec![0u8; 32];
        raw10[..10].copy_from_slice(&pack(&samples));
        raw10[16..26].copy_from_slice(&pack(&lower));
        let mut raw8 = vec![0u8; 32];
        for x in 0..8 {
            raw8[x] = (samples[x] / 4) as u8;
            raw8[16 + x] = (lower[x] / 4) as u8;
        }
        for (code, bytes, scale) in [
            (FourCc::RGGB10P, raw10, 1023.0),
            (FourCc::RGGB, raw8, 255.0 * 4.0),
        ] {
            let format = MediaFormat::with_defaults(code, r);
            let form = InputForm::of(&format).expect("a form");
            let mut config = form.stats_config(&format).expect("stats");
            (config.zones, config.row_step, config.col_step) = ((1, 1), 1, 1);
            let mut stats = BayerStats::new(config, 0);
            let src = lease(&pool, code, &bytes);
            let mut dst = input(&pool, form);
            let mut row = vec![0u16; 8];
            fill_with_stats(form, &src, &mut dst, &mut row, Some(&mut stats)).expect("filled");
            assert_eq!(stats.quads(), 4, "{code}");
            let mut out = styx_aaa::Statistics::new(
                styx_aaa::ZoneGrid::new(0, 0),
                None,
                Default::default(),
                None,
            );
            stats.finish_into(&mut out);
            let (r, g, b) = out.colour.zones[0].mean();
            assert!((r - 400.0 / scale).abs() < 1e-3, "{code} r {r}");
            assert!((g - 200.0 / scale).abs() < 1e-3, "{code} g {g}");
            assert!((b - 100.0 / scale).abs() < 1e-3, "{code} b {b}");
        }
    }

    #[test]
    fn formats_the_back_end_cannot_take_are_refused_by_name() {
        let r = Resolution::new(W, H).expect("non-empty");
        let err = InputForm::of(&MediaFormat::with_defaults(FourCc::NV12, r)).unwrap_err();
        assert!(err.to_string().contains("not Bayer"), "{err}");
    }

    #[test]
    #[ignore = "timed: run with --release --ignored --nocapture"]
    fn pisp_input_pass_cost() {
        use std::time::Instant;
        let (w, h) = (1280u32, 800u32);
        let r = Resolution::new(w, h).expect("non-empty");
        let raw_pool: FramePool<()> =
            FramePool::host(2, BufferSize::new(3 * 1024 * 1024, 0)).expect("raw pool");
        let dst_pool: FramePool<()> =
            FramePool::host(2, BufferSize::new(3 * 1024 * 1024, 0)).expect("dst pool");
        let mut dst = dst_pool
            .acquire(FrameEntry::new(
                1,
                0,
                MediaFormat::with_defaults(FourCc::BG16, r),
                packed_layouts(FourCc::BG16, w, h, Some(16), None).expect("layout"),
            ))
            .expect("dst");
        let mut row = vec![0u16; w as usize];

        let report = |label: &str, mut samples_ns: Vec<u64>| {
            samples_ns.sort_unstable();
            let n = samples_ns.len();
            let avg = samples_ns.iter().sum::<u64>() as f64 / n as f64;
            let pct = |p: usize| samples_ns[(n - 1) * p / 100] as f64;
            println!(
                "{label}: AVG {:.1} us | P50 {:.1} us | P90 {:.1} us | P99 {:.1} us | MAX {:.1} us (n={n})",
                avg / 1e3,
                pct(50) / 1e3,
                pct(90) / 1e3,
                pct(99) / 1e3,
                samples_ns[n - 1] as f64 / 1e3,
            );
        };

        for (name, code) in [
            ("BGGR8 (144fps)", FourCc::BGGR),
            ("pBAA10 (120fps)", FourCc::BGGR10P),
        ] {
            let fmt = MediaFormat::with_defaults(code, r);
            let form = InputForm::of(&fmt).expect("form");
            let layouts = packed_layouts(code, w, h, Some(16), None).expect("layout");
            let mut src = raw_pool
                .acquire(FrameEntry::new(1, 0, fmt, layouts))
                .expect("src");
            {
                let mut p = src.write().expect("w");
                for (i, b) in p.bytes().iter_mut().enumerate() {
                    *b = (i.wrapping_mul(2_654_435_761) >> 13) as u8;
                }
            }
            let mut cfg = form.stats_config(&fmt).expect("stats");
            cfg.row_step = 4;
            cfg.col_step = 2;
            let mut stats = BayerStats::new(cfg, 16);

            // Warmup + timed uncounted (3 of 4 frames with aaa_stats_every=4, or 100% with aaa=off)
            for _ in 0..20 {
                let _ = fill_with_stats(form, &src, &mut dst, &mut row, None).expect("fill");
            }
            let mut times = Vec::with_capacity(200);
            for _ in 0..200 {
                let t0 = Instant::now();
                std::hint::black_box(
                    fill_with_stats(form, &src, &mut dst, &mut row, None).expect("fill"),
                );
                times.push(t0.elapsed().as_nanos() as u64);
            }
            report(&format!("{name} uncounted"), times);

            // Warmup + timed counted (1 of 4 frames with aaa_stats_every=4, row_step=4)
            for _ in 0..20 {
                stats.reset();
                let _ = fill_with_stats(form, &src, &mut dst, &mut row, Some(&mut stats))
                    .expect("fill");
            }
            let mut times = Vec::with_capacity(200);
            for _ in 0..200 {
                stats.reset();
                let t0 = Instant::now();
                std::hint::black_box(
                    fill_with_stats(form, &src, &mut dst, &mut row, Some(&mut stats))
                        .expect("fill"),
                );
                times.push(t0.elapsed().as_nanos() as u64);
            }
            report(&format!("{name} counted(4x2)"), times);
        }
    }
}
