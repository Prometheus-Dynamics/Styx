//! A frame's colour label, from the colour space libcamera settled on for its stream: its matrix,
//! range and transfer function.

use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution, Transfer};

/// What the stream's colour space says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Declared {
    /// The YUV matrix, `None` where it names none.
    pub(crate) matrix: Option<ColorSpace>,
    pub(crate) range: ColorRange,
    /// The transfer function libcamera names.
    pub(crate) transfer: Transfer,
}

/// The format of frames of `code` declared so (`None`: libcamera says nothing).
pub(crate) fn media(
    code: FourCc,
    resolution: Resolution,
    declared: Option<Declared>,
) -> MediaFormat {
    let mut media = MediaFormat::undeclared(code, resolution);
    let Some(declared) = declared else {
        return media;
    };
    let Some(info) = code.info() else {
        return media;
    };
    media.transfer = declared.transfer;
    if info.is_yuv() {
        // A YUV stream whose space names no matrix keeps the undeclared one.
        if let Some(matrix) = declared.matrix {
            media.color = matrix;
            media.range = declared.range;
        }
    } else if !code.is_compressed() && info.cfa.is_none() {
        media.range = declared.range;
    }
    media
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_labelled_as_libcamera_declares_it() {
        use {ColorRange as R, ColorSpace as C};
        let size = Resolution::new(640, 480).expect("a size");
        for (matrix, range, want) in [
            (Some(C::Bt601), R::Full, (C::Bt601, R::Full)),
            (Some(C::Bt601), R::Limited, (C::Bt601, R::Limited)),
            (Some(C::Bt709), R::Limited, (C::Bt709, R::Limited)),
            (Some(C::Bt2020), R::Limited, (C::Bt2020, R::Limited)),
            (None, R::Full, (C::Bt601, R::Limited)),
        ] {
            let m = media(
                FourCc::NV12,
                size,
                Some(Declared {
                    matrix,
                    range,
                    transfer: Transfer::Unknown,
                }),
            );
            assert_eq!((m.color, m.range), want, "{matrix:?} {range:?}");
            let jpeg = media(
                FourCc::MJPG,
                size,
                Some(Declared {
                    matrix,
                    range,
                    transfer: Transfer::Unknown,
                }),
            );
            assert_eq!((jpeg.color, jpeg.range), (C::Srgb, R::Full));
            let grey = media(
                FourCc::GREY,
                size,
                Some(Declared {
                    matrix,
                    range,
                    transfer: Transfer::Unknown,
                }),
            );
            assert_eq!(grey.range, range);
        }
        let nothing = media(FourCc::YUYV, size, None);
        assert_eq!((nothing.color, nothing.range), (C::Bt601, R::Limited));
    }

    /// The transfer libcamera names is the frame's, for every kind of format; with no colour space
    /// it is unknown.
    #[test]
    fn a_frame_carries_the_transfer_libcamera_names() {
        let size = Resolution::new(640, 480).expect("a size");
        for transfer in [
            Transfer::Linear,
            Transfer::Srgb,
            Transfer::Bt709,
            Transfer::Unknown,
        ] {
            let declared = Declared {
                matrix: Some(ColorSpace::Bt709),
                range: ColorRange::Limited,
                transfer,
            };
            for code in [FourCc::NV12, FourCc::GREY, FourCc::BG10, FourCc::RG24] {
                assert_eq!(
                    media(code, size, Some(declared)).transfer,
                    transfer,
                    "{code}"
                );
            }
        }
        assert_eq!(media(FourCc::NV12, size, None).transfer, Transfer::Unknown);
    }
}
