//! Raw input formats: colour filter pattern, sample packing, frame geometry.

use serde::{Deserialize, Serialize};
use styx_format::FourCc;

use crate::simd::{raw10_bytes, raw12_bytes};

/// The colour filter array's top-left 2x2 quad, row by row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CfaPattern {
    Rggb,
    Bggr,
    Grbg,
    Gbrg,
}

impl From<CfaPattern> for styx_format::CfaOrder {
    fn from(pattern: CfaPattern) -> Self {
        match pattern {
            CfaPattern::Rggb => Self::Rggb,
            CfaPattern::Bggr => Self::Bggr,
            CfaPattern::Grbg => Self::Grbg,
            CfaPattern::Gbrg => Self::Gbrg,
        }
    }
}

/// A colour channel of the mosaic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Channel {
    Red,
    Green,
    Blue,
}

impl Channel {
    /// Its index into `[red, green, blue]` arrays.
    pub const fn index(self) -> usize {
        match self {
            Self::Red => 0,
            Self::Green => 1,
            Self::Blue => 2,
        }
    }
}

impl CfaPattern {
    /// The colour at column `x`, row `y`.
    pub fn channel_at(self, x: usize, y: usize) -> Channel {
        let quad = match self {
            Self::Rggb => [Channel::Red, Channel::Green, Channel::Green, Channel::Blue],
            Self::Bggr => [Channel::Blue, Channel::Green, Channel::Green, Channel::Red],
            Self::Grbg => [Channel::Green, Channel::Red, Channel::Blue, Channel::Green],
            Self::Gbrg => [Channel::Green, Channel::Blue, Channel::Red, Channel::Green],
        };
        quad[(y & 1) * 2 + (x & 1)]
    }

    /// Index into a `[red, green-on-red-row, green-on-blue-row, blue]` array (the order of
    /// per-channel black levels) for column `x`, row `y`.
    pub fn cell_at(self, x: usize, y: usize) -> usize {
        match self.channel_at(x, y) {
            Channel::Red => 0,
            Channel::Blue => 3,
            Channel::Green => {
                // A green shares its row with red or with blue.
                if self.channel_at(x ^ 1, y) == Channel::Red {
                    1
                } else {
                    2
                }
            }
        }
    }
}

/// How samples are stored in a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawPacking {
    /// One byte per sample.
    U8,
    /// Little-endian 16-bit words holding `bits`-bit samples (`bits` 9 to 16).
    U16Le { bits: u8 },
    /// MIPI CSI-2 packed RAW10: four samples in five bytes (V4L2 `pBAA` and relatives).
    Csi2Raw10,
    /// MIPI CSI-2 packed RAW12: two samples in three bytes (V4L2 `pBCC` and relatives).
    Csi2Raw12,
}

impl RawPacking {
    /// Significant bits per sample.
    pub fn bit_depth(self) -> u8 {
        match self {
            Self::U8 => 8,
            Self::U16Le { bits } => bits,
            Self::Csi2Raw10 => 10,
            Self::Csi2Raw12 => 12,
        }
    }

    /// Bytes holding a row of `width` samples.
    pub fn row_bytes(self, width: usize) -> usize {
        match self {
            Self::U8 => width,
            Self::U16Le { .. } => width * 2,
            Self::Csi2Raw10 => raw10_bytes(width),
            Self::Csi2Raw12 => raw12_bytes(width),
        }
    }
}

/// A raw frame's layout (Bayer mosaic or monochrome).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RawFormat {
    pub width: u32,
    pub height: u32,
    pub pattern: CfaPattern,
    pub packing: RawPacking,
    /// True for a monochrome sensor (no colour filter array): bypasses Bayer demosaic,
    /// white balance chroma gains, and colour correction matrix.
    #[serde(default)]
    pub monochrome: bool,
}

impl RawFormat {
    pub fn new(width: u32, height: u32, pattern: CfaPattern, packing: RawPacking) -> Self {
        Self {
            width,
            height,
            pattern,
            packing,
            monochrome: false,
        }
    }

    /// A monochrome raw frame (no colour filter array).
    pub fn mono(width: u32, height: u32, packing: RawPacking) -> Self {
        Self {
            width,
            height,
            pattern: CfaPattern::Rggb,
            packing,
            monochrome: true,
        }
    }

    /// The layout of a V4L2 Bayer or monochrome raw pixel format of the given size, `None` for
    /// other formats.
    pub fn from_fourcc(code: FourCc, width: u32, height: u32) -> Option<Self> {
        if let Some((pattern, packing)) = bayer_fourcc(code) {
            return Some(Self::new(width, height, pattern, packing));
        }
        let packing = mono_fourcc(code)?;
        Some(Self::mono(width, height, packing))
    }

    /// The smallest row stride.
    pub fn min_stride(&self) -> usize {
        self.packing.row_bytes(self.width as usize)
    }
}

/// Packing of V4L2 monochrome raw formats (`GREY`, `R8`, `Y10`..`Y16`, `R16`, `Y10P`, `Y12P`).
pub fn mono_fourcc(code: FourCc) -> Option<RawPacking> {
    use RawPacking::*;
    let le = |bits| U16Le { bits };
    Some(match &code.to_u32().to_le_bytes() {
        b"GREY" | b"R8  " => U8,
        b"Y10 " => le(10),
        b"Y12 " => le(12),
        b"Y14 " => le(14),
        b"Y16 " | b"R16 " => le(16),
        b"Y10P" => Csi2Raw10,
        b"Y12P" => Csi2Raw12,
        _ => return None,
    })
}

/// Pattern and packing of the V4L2 Bayer formats.
pub fn bayer_fourcc(code: FourCc) -> Option<(CfaPattern, RawPacking)> {
    use CfaPattern::*;
    use RawPacking::*;
    let le = |bits| U16Le { bits };
    Some(match &code.to_u32().to_le_bytes() {
        b"BA81" | b"BGGR" => (Bggr, U8),
        b"GBRG" => (Gbrg, U8),
        b"GRBG" => (Grbg, U8),
        b"RGGB" => (Rggb, U8),
        b"BG10" => (Bggr, le(10)),
        b"GB10" => (Gbrg, le(10)),
        b"BA10" | b"GR10" => (Grbg, le(10)),
        b"RG10" => (Rggb, le(10)),
        b"BG12" => (Bggr, le(12)),
        b"GB12" => (Gbrg, le(12)),
        b"BA12" | b"GR12" => (Grbg, le(12)),
        b"RG12" => (Rggb, le(12)),
        b"BG14" => (Bggr, le(14)),
        b"GB14" => (Gbrg, le(14)),
        b"BA14" | b"GR14" => (Grbg, le(14)),
        b"RG14" => (Rggb, le(14)),
        b"BG16" | b"BYR2" => (Bggr, le(16)),
        b"GB16" => (Gbrg, le(16)),
        b"GR16" => (Grbg, le(16)),
        b"RG16" => (Rggb, le(16)),
        b"pBAA" => (Bggr, Csi2Raw10),
        b"pGAA" => (Gbrg, Csi2Raw10),
        b"pgAA" => (Grbg, Csi2Raw10),
        b"pRAA" => (Rggb, Csi2Raw10),
        b"pBCC" => (Bggr, Csi2Raw12),
        b"pGCC" => (Gbrg, Csi2Raw12),
        b"pgCC" => (Grbg, Csi2Raw12),
        b"pRCC" => (Rggb, Csi2Raw12),
        _ => return None,
    })
}

/// Every V4L2 Bayer format [`bayer_fourcc`] knows.
pub const BAYER_FOURCCS: [[u8; 4]; 33] = [
    *b"BA81", *b"BGGR", *b"GBRG", *b"GRBG", *b"RGGB", *b"BG10", *b"GB10", *b"BA10", *b"GR10",
    *b"RG10", *b"BG12", *b"GB12", *b"BA12", *b"GR12", *b"RG12", *b"BG14", *b"GB14", *b"BA14",
    *b"GR14", *b"RG14", *b"BG16", *b"BYR2", *b"GB16", *b"GR16", *b"RG16", *b"pBAA", *b"pGAA",
    *b"pgAA", *b"pRAA", *b"pBCC", *b"pGCC", *b"pgCC", *b"pRCC",
];

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::{ColorMatrix, IspParams, OutputBuffers, Scale, SoftIsp, StatsConfig, WhiteBalance};

    #[test]
    fn monochrome_fourccs_parse_and_soft_isp_bypasses_demosaic_and_chroma() {
        let f_y10p = RawFormat::from_fourcc(FourCc::Y10P, 1280, 800).expect("Y10P");
        assert!(f_y10p.monochrome);
        assert_eq!(f_y10p.packing, RawPacking::Csi2Raw10);
        assert!(bayer_fourcc(FourCc::Y10P).is_none());

        let f_grey = RawFormat::from_fourcc(FourCc::GREY, 16, 16).expect("GREY");
        assert!(f_grey.monochrome);
        assert_eq!(f_grey.packing, RawPacking::U8);

        // Single bright pixel impulse in an 8-bit monochrome frame must NOT be blurred by Bayer demosaic.
        let mut raw = vec![20u8; 16 * 16];
        raw[5 * 16 + 7] = 240;

        let params = IspParams {
            tone: None,
            white_balance: Some(WhiteBalance {
                r: 2.0,
                g: 1.0,
                b: 0.5,
            }),
            ccm: Some(ColorMatrix {
                m: [[1.5, -0.3, -0.2], [-0.2, 1.4, -0.2], [-0.1, -0.3, 1.4]],
            }),
            stats: Some(StatsConfig {
                zones_x: 2,
                zones_y: 2,
                histogram_bins: 16,
                row_step: 1,
                ..StatsConfig::default()
            }),
            ..IspParams::default()
        };
        let mut isp = SoftIsp::new(f_grey, params).expect("mono SoftIsp");

        let mut luma = vec![0u8; 16 * 16];
        let stats = isp
            .process(
                &raw,
                16,
                Scale::Full,
                OutputBuffers::Luma {
                    data: &mut luma,
                    stride: 16,
                },
            )
            .expect("mono luma")
            .expect("mono stats");
        assert_eq!(luma[5 * 16 + 7], 240, "impulse kept sharp");
        assert_eq!(luma[5 * 16 + 6], 20, "left neighbour unblurred");
        assert_eq!(luma[5 * 16 + 8], 20, "right neighbour unblurred");
        assert_eq!(luma[4 * 16 + 7], 20, "top neighbour unblurred");
        assert_eq!(luma[6 * 16 + 7], 20, "bottom neighbour unblurred");
        assert!(stats.zones.iter().all(|z| z.count > 0));
        assert!(
            stats
                .zones
                .iter()
                .all(|z| z.r_sum == z.g_sum && z.b_sum == z.g_sum),
            "mono stats stay neutral"
        );

        let mut rgb = vec![0u8; 16 * 16 * 3];
        isp.process(
            &raw,
            16,
            Scale::Full,
            OutputBuffers::Rgb24 {
                data: &mut rgb,
                stride: 16 * 3,
            },
        )
        .expect("mono rgb24");
        assert!(
            rgb.as_chunks::<3>()
                .0
                .iter()
                .all(|p| p[0] == p[1] && p[1] == p[2])
        );
        assert_eq!(&rgb[(5 * 16 + 7) * 3..][..3], &[240, 240, 240]);

        let mut y = vec![0u8; 16 * 16];
        let mut uv = vec![0u8; 16 * 8];
        isp.process(
            &raw,
            16,
            Scale::Full,
            OutputBuffers::Nv12 {
                y: &mut y,
                y_stride: 16,
                uv: &mut uv,
                uv_stride: 16,
            },
        )
        .expect("mono nv12");
        assert_eq!(y[5 * 16 + 7], 240);
        assert!(uv.iter().all(|&c| c == 128), "NV12 chroma is neutral 128");
    }

    #[test]
    fn ov4688_4mp_bggr10_builds_and_processes_in_soft_isp() {
        let fmt = RawFormat::from_fourcc(FourCc::BGGR10P, 2688, 1520).expect("BGGR10P 4MP");
        assert!(!fmt.monochrome);
        assert_eq!(fmt.pattern, CfaPattern::Bggr);
        assert_eq!(fmt.packing, RawPacking::Csi2Raw10);
        assert_eq!(fmt.min_stride(), 2688 * 5 / 4);
        let mut isp = SoftIsp::new(fmt, IspParams::default()).expect("4MP SoftIsp");
        let raw = vec![0x80u8; fmt.min_stride() * 1520];
        let mut luma = vec![0u8; 1344 * 760];
        isp.process(
            &raw,
            fmt.min_stride(),
            Scale::Half,
            OutputBuffers::Luma {
                data: &mut luma,
                stride: 1344,
            },
        )
        .expect("4MP half-scale luma");
        assert!(luma.iter().all(|&v| v > 0));
    }
}
