//! A frame's colour label, from what the driver declares for its format (`struct v4l2_pix_format`'s
//! colorspace, encoding and quantization). Where the driver leaves one to its default, V4L2's own
//! rule decides it (`V4L2_MAP_YCBCR_ENC_DEFAULT`, `V4L2_MAP_QUANTIZATION_DEFAULT`): YUV is
//! limited-range BT.601, which is also UVC's default. The transfer is the format's `xfer_func`,
//! or where that is the default, `V4L2_MAP_XFER_FUNC_DEFAULT`'s rule; a sensor's raw mosaic with
//! no transfer declared is linear.

use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution, Transfer};

/// `enum v4l2_colorspace`.
const SMPTE240M: u32 = 2;
const REC709: u32 = 3;
const JPEG: u32 = 7;
const SRGB: u32 = 8;
const OPRGB: u32 = 9;
const BT2020: u32 = 10;
const RAW: u32 = 11;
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
    /// `enum v4l2_xfer_func`.
    pub(crate) transfer: u32,
}

impl Declared {
    /// The format of frames of `code` declared so.
    pub(crate) fn media(self, code: FourCc, resolution: Resolution) -> MediaFormat {
        let mut media = MediaFormat::undeclared(code, resolution);
        let Some(info) = code.info() else {
            return media;
        };
        media.transfer = self.transfer(info.cfa.is_some());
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

    /// The transfer: the declared one, or the colorspace's default (`V4L2_MAP_XFER_FUNC_DEFAULT`).
    /// A mosaic with none declared is a sensor's raw values, linear whatever the colorspace says.
    /// opRGB, SMPTE 240M, DCI-P3 and SMPTE 2084, which Styx has no name for, are unknown.
    fn transfer(self, mosaic: bool) -> Transfer {
        match self.transfer {
            1 => Transfer::Bt709,
            2 => Transfer::Srgb,
            5 => Transfer::Linear,
            0 if mosaic => Transfer::Linear,
            0 => match self.colorspace {
                0 | OPRGB | SMPTE240M | DCI_P3 => Transfer::Unknown,
                RAW => Transfer::Linear,
                SRGB | JPEG => Transfer::Srgb,
                _ => Transfer::Bt709,
            },
            _ => Transfer::Unknown,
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
                transfer: 0,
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
                MediaFormat::with_defaults(FourCc::BG10, size).with_transfer(Transfer::Linear),
                "{why}"
            );
        }
    }

    /// The transfer each declaration gives: the declared one, else the colorspace's default; a
    /// mosaic with none declared is linear. The declarations are (colorspace, xfer_func).
    #[test]
    fn a_frame_carries_the_transfer_its_driver_declares() {
        use Transfer as T;
        let size = Resolution::new(640, 480).expect("a size");
        for ((colorspace, transfer), yuv, mosaic, why) in [
            ((8, 0), T::Srgb, T::Linear, "sRGB, default transfer"),
            ((7, 0), T::Srgb, T::Linear, "JPEG, default transfer"),
            ((3, 0), T::Bt709, T::Linear, "Rec. 709, default transfer"),
            ((1, 0), T::Bt709, T::Linear, "SMPTE 170M, default transfer"),
            ((10, 0), T::Bt709, T::Linear, "BT.2020, default transfer"),
            ((11, 0), T::Linear, T::Linear, "raw"),
            ((0, 0), T::Unknown, T::Linear, "nothing declared"),
            ((9, 0), T::Unknown, T::Linear, "opRGB"),
            ((12, 0), T::Unknown, T::Linear, "DCI-P3"),
            ((8, 1), T::Bt709, T::Bt709, "BT.709 declared"),
            ((3, 2), T::Srgb, T::Srgb, "sRGB declared"),
            ((8, 5), T::Linear, T::Linear, "none: linear"),
            ((8, 7), T::Unknown, T::Unknown, "SMPTE 2084"),
            ((8, 99), T::Unknown, T::Unknown, "a code nobody has defined"),
        ] {
            let d = Declared {
                colorspace,
                transfer,
                ..Declared::default()
            };
            assert_eq!(d.media(FourCc::YUYV, size).transfer, yuv, "YUYV: {why}");
            assert_eq!(d.media(FourCc::GREY, size).transfer, yuv, "GREY: {why}");
            assert_eq!(d.media(FourCc::BG10, size).transfer, mosaic, "BG10: {why}");
        }
    }
}
