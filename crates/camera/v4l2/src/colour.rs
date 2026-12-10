//! A frame's colour label, from what the driver declares for its format (`struct v4l2_pix_format`'s
//! colorspace, encoding and quantization). Where the driver leaves one to its default, V4L2's own
//! rule decides it (`V4L2_MAP_YCBCR_ENC_DEFAULT`, `V4L2_MAP_QUANTIZATION_DEFAULT`): YUV is
//! limited-range BT.601, which is also UVC's default.

use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};

/// `enum v4l2_colorspace`.
const SMPTE240M: u32 = 2;
const REC709: u32 = 3;
const JPEG: u32 = 7;
const BT2020: u32 = 10;
const DCI_P3: u32 = 12;

/// What the driver declares, in V4L2's own codes (0: the default).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Declared {
    /// `enum v4l2_colorspace`.
    pub(crate) colorspace: u32,
    /// `enum v4l2_ycbcr_encoding`.
    pub(crate) encoding: u32,
    /// `enum v4l2_quantization`.
    pub(crate) quantization: u32,
}

impl Declared {
    /// The format of frames of `code` declared so.
    pub(crate) fn media(self, code: FourCc, resolution: Resolution) -> MediaFormat {
        let mut media = MediaFormat::undeclared(code, resolution);
        let Some(info) = code.info() else {
            return media;
        };
        if info.is_yuv() {
            media.color = self.matrix();
            media.range = self.range(match self.colorspace {
                JPEG => ColorRange::Full,
                _ => ColorRange::Limited,
            });
        } else if !code.is_compressed() && info.cfa.is_none() {
            // RGB and grey: no matrix, full range unless the driver says limited. A JPEG's colour
            // is its own (JFIF: full-range BT.601), and a mosaic has none yet.
            media.range = self.range(ColorRange::Full);
        }
        media
    }

    /// The matrix of a YUV format. SMPTE 240M, which Styx has no name for, is nearest BT.709.
    fn matrix(self) -> ColorSpace {
        match self.encoding {
            1 | 3 | 5 => ColorSpace::Bt601,
            2 | 4 | 8 => ColorSpace::Bt709,
            6 | 7 => ColorSpace::Bt2020,
            _ => match self.colorspace {
                REC709 | DCI_P3 | SMPTE240M => ColorSpace::Bt709,
                BT2020 => ColorSpace::Bt2020,
                _ => ColorSpace::Bt601,
            },
        }
    }

    fn range(self, default: ColorRange) -> ColorRange {
        match self.quantization {
            1 => ColorRange::Full,
            2 => ColorRange::Limited,
            _ => default,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What each declaration is labelled. The declarations are (colorspace, encoding,
    /// quantization).
    #[test]
    fn a_frame_is_labelled_as_its_driver_declares_it() {
        use {ColorRange as R, ColorSpace as C};
        let size = Resolution::new(640, 480).expect("a size");
        let yuv = [FourCc::YUYV, FourCc::UYVY, FourCc::NV12, FourCc::I420];
        for (declared, want, why) in [
            ((0, 0, 0), (C::Bt601, R::Limited), "nothing declared"),
            (
                (8, 0, 0),
                (C::Bt601, R::Limited),
                "sRGB, as most UVC cameras",
            ),
            ((8, 1, 2), (C::Bt601, R::Limited), "sRGB, all spelled out"),
            ((1, 0, 0), (C::Bt601, R::Limited), "SMPTE 170M"),
            ((3, 0, 0), (C::Bt709, R::Limited), "Rec. 709"),
            (
                (8, 2, 0),
                (C::Bt709, R::Limited),
                "sRGB with the 709 matrix",
            ),
            (
                (3, 1, 0),
                (C::Bt601, R::Limited),
                "Rec. 709 with the 601 matrix",
            ),
            ((7, 0, 0), (C::Bt601, R::Full), "JPEG"),
            ((7, 0, 2), (C::Bt601, R::Limited), "JPEG, limited"),
            ((8, 0, 1), (C::Bt601, R::Full), "sRGB, full"),
            ((10, 0, 0), (C::Bt2020, R::Limited), "BT.2020"),
            ((2, 0, 0), (C::Bt709, R::Limited), "SMPTE 240M"),
            (
                (99, 99, 99),
                (C::Bt601, R::Limited),
                "codes nobody has defined",
            ),
        ] {
            let (colorspace, encoding, quantization) = declared;
            let d = Declared {
                colorspace,
                encoding,
                quantization,
            };
            for code in yuv {
                let m = d.media(code, size);
                assert_eq!((m.color, m.range), want, "{code}: {why}");
            }
            // MJPEG's colour is its own, whatever the node says.
            for code in [FourCc::MJPG, FourCc::JPEG] {
                let m = d.media(code, size);
                assert_eq!((m.color, m.range), (C::Srgb, R::Full), "{code}: {why}");
            }
            let rgb = d.media(FourCc::RG24, size);
            let full = if quantization == 2 {
                R::Limited
            } else {
                R::Full
            };
            assert_eq!((rgb.color, rgb.range), (C::Srgb, full), "{why}");
            assert_eq!(d.media(FourCc::GREY, size).range, full, "{why}");
            assert_eq!(
                d.media(FourCc::BG10, size),
                MediaFormat::with_defaults(FourCc::BG10, size),
                "{why}"
            );
        }
    }
}
