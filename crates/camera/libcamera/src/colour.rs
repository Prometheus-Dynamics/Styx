//! A frame's colour label, from the colour space libcamera settled on for its stream.

use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};

/// What the stream's colour space says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Declared {
    /// The YUV matrix, `None` where it names none.
    pub(crate) matrix: Option<ColorSpace>,
    pub(crate) range: ColorRange,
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
            let m = media(FourCc::NV12, size, Some(Declared { matrix, range }));
            assert_eq!((m.color, m.range), want, "{matrix:?} {range:?}");
            let jpeg = media(FourCc::MJPG, size, Some(Declared { matrix, range }));
            assert_eq!((jpeg.color, jpeg.range), (C::Srgb, R::Full));
            let grey = media(FourCc::GREY, size, Some(Declared { matrix, range }));
            assert_eq!(grey.range, range);
        }
        let nothing = media(FourCc::YUYV, size, None);
        assert_eq!((nothing.color, nothing.range), (C::Bt601, R::Limited));
    }
}
