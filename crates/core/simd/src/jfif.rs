//! A frame's YCbCr to a JPEG's. JFIF's YCbCr is full-range BT.601 and nothing in the file can say
//! otherwise, so the YCbCr of any other matrix or range is converted before it is coded.
//!
//! In Q14, rounding half up, with `o` the source's black level:
//!
//! ```text
//! Y'  = (y[0]·(Y - o) + y[1]·(Cb - 128) + y[2]·(Cr - 128) + 2^13) >> 14
//! Cb' = 128 + ((cb[0]·(Cb - 128) + cb[1]·(Cr - 128) + 2^13) >> 14)
//! Cr' = 128 + ((cr[0]·(Cb - 128) + cr[1]·(Cr - 128) + 2^13) >> 14)
//! ```
//!
//! clamped to a byte. The scalar rows are the oracle; the x86 and AArch64 leaves give the same
//! bytes, and other targets run the scalar.

use styx_format::{ColorRange, ColorSpace};

use super::{SimdBackend, YuvMatrix, finish};

/// The red and blue weights of a luma equation (ITU-R BT.601, BT.709 and BT.2020).
type Luma = (f64, f64);
const BT601: Luma = (0.299, 0.114);
const BT709: Luma = (0.2126, 0.0722);
const BT2020: Luma = (0.2627, 0.0593);

/// The conversion of one labelled YCbCr to JFIF's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JfifMatrix {
    /// The source's black level.
    pub offset: u8,
    /// `Y'` from `Y`, `Cb`, `Cr`, in Q14.
    pub y: [i16; 3],
    /// `Cb'` from `Cb`, `Cr`.
    pub cb: [i16; 2],
    /// `Cr'` from `Cb`, `Cr`.
    pub cr: [i16; 2],
}

impl JfifMatrix {
    const BT601_LIMITED: Self = Self::of(BT601, true);
    const BT709_LIMITED: Self = Self::of(BT709, true);
    const BT709_FULL: Self = Self::of(BT709, false);
    const BT2020_LIMITED: Self = Self::of(BT2020, true);
    const BT2020_FULL: Self = Self::of(BT2020, false);

    /// What a frame labelled `color` and `range` needs, `None` for one that is JFIF's already. A
    /// label means what [`YuvMatrix::for_color`] takes it to mean.
    pub fn for_color(color: ColorSpace, range: ColorRange) -> Option<Self> {
        match YuvMatrix::for_color(color, range) {
            YuvMatrix::BT601_FULL => None,
            YuvMatrix::BT709 => Some(Self::BT709_LIMITED),
            YuvMatrix::BT709_FULL => Some(Self::BT709_FULL),
            YuvMatrix::BT2020 => Some(Self::BT2020_LIMITED),
            YuvMatrix::BT2020_FULL => Some(Self::BT2020_FULL),
            _ => Some(Self::BT601_LIMITED),
        }
    }

    /// What a grey frame of `range` needs: full range unless the label says limited.
    pub fn for_grey(range: ColorRange) -> Option<Self> {
        matches!(range, ColorRange::Limited).then_some(Self::BT601_LIMITED)
    }

    /// Whether `Y'` depends on the chroma (a change of matrix, not only of range).
    pub const fn luma_needs_chroma(&self) -> bool {
        self.y[1] != 0 || self.y[2] != 0
    }

    /// From the luma equation `(kr, kb)`, limited or full range, to full-range BT.601.
    const fn of((kr, kb): Luma, limited: bool) -> Self {
        let kg = 1.0 - kr - kb;
        // R, G and B from the source's Y, Cb and Cr (each taken to -0.5..0.5 of its range).
        let (rv, bu) = (2.0 - 2.0 * kr, 2.0 - 2.0 * kb);
        let (gu, gv) = (-kb * bu / kg, -kr * rv / kg);
        // BT.601's Y, Cb and Cr from those. Y keeps its weight of 1: grey stays grey.
        let (tr, tb) = BT601;
        let tg = 1.0 - tr - tb;
        let (yu, yv) = (tg * gu + tb * bu, tr * rv + tg * gv);
        let (cbu, cbv) = ((bu - yu) / (2.0 - 2.0 * tb), -yv / (2.0 - 2.0 * tb));
        let (cru, crv) = (-yu / (2.0 - 2.0 * tr), (rv - yv) / (2.0 - 2.0 * tr));
        // Full range over the source's.
        let (ys, cs) = if limited {
            (255.0 / 219.0, 255.0 / 224.0)
        } else {
            (1.0, 1.0)
        };
        Self {
            offset: if limited { 16 } else { 0 },
            y: [q14(ys), q14(yu * cs), q14(yv * cs)],
            cb: [q14(cbu * cs), q14(cbv * cs)],
            cr: [q14(cru * cs), q14(crv * cs)],
        }
    }
}

/// `v` in Q14, to the nearest.
const fn q14(v: f64) -> i16 {
    let v = v * 16384.0;
    (if v < 0.0 { v - 0.5 } else { v + 0.5 }) as i16
}

pub(crate) fn luma_into_scalar(src: &[u8], dst: &mut [u8], cb: &[u8], cr: &[u8], m: &JfifMatrix) {
    let [k, ku, kv] = m.y.map(i32::from);
    let one = |s: u8, c: i32| {
        let v = (k * (i32::from(s) - i32::from(m.offset)) + c + (1 << 13)) >> 14;
        v.clamp(0, 255) as u8
    };
    if !m.luma_needs_chroma() {
        for (d, &s) in dst.iter_mut().zip(src) {
            *d = one(s, 0);
        }
        return;
    }
    for (((dp, sp), &u), &v) in dst.chunks_mut(2).zip(src.chunks(2)).zip(cb).zip(cr) {
        let c = ku * (i32::from(u) - 128) + kv * (i32::from(v) - 128);
        for (d, &s) in dp.iter_mut().zip(sp) {
            *d = one(s, c);
        }
    }
}

pub(crate) fn luma_scalar(y: &mut [u8], cb: &[u8], cr: &[u8], m: &JfifMatrix) {
    let [k, ku, kv] = m.y.map(i32::from);
    let one = |y: &mut u8, c: i32| {
        let v = (k * (i32::from(*y) - i32::from(m.offset)) + c + (1 << 13)) >> 14;
        *y = v.clamp(0, 255) as u8;
    };
    if !m.luma_needs_chroma() {
        y.iter_mut().for_each(|y| one(y, 0));
        return;
    }
    for ((pair, &u), &v) in y.chunks_mut(2).zip(cb).zip(cr) {
        let c = ku * (i32::from(u) - 128) + kv * (i32::from(v) - 128);
        pair.iter_mut().for_each(|y| one(y, c));
    }
}

pub(crate) fn chroma_into_scalar(
    u_src: &[u8],
    v_src: &[u8],
    cb_dst: &mut [u8],
    cr_dst: &mut [u8],
    m: &JfifMatrix,
) {
    for (((&u, &v), du), dv) in u_src
        .iter()
        .zip(v_src)
        .zip(cb_dst.iter_mut())
        .zip(cr_dst.iter_mut())
    {
        let (d, e) = (i32::from(u) - 128, i32::from(v) - 128);
        let to = |[a, b]: [i16; 2]| {
            let sum = i32::from(a) * d + i32::from(b) * e + (1 << 13);
            (128 + (sum >> 14)).clamp(0, 255) as u8
        };
        (*du, *dv) = (to(m.cb), to(m.cr));
    }
}

pub(crate) fn chroma_scalar(cb: &mut [u8], cr: &mut [u8], m: &JfifMatrix) {
    for (u, v) in cb.iter_mut().zip(cr) {
        let (d, e) = (i32::from(*u) - 128, i32::from(*v) - 128);
        let to = |[a, b]: [i16; 2]| {
            let sum = i32::from(a) * d + i32::from(b) * e + (1 << 13);
            (128 + (sum >> 14)).clamp(0, 255) as u8
        };
        (*u, *v) = (to(m.cb), to(m.cr));
    }
}

/// One row's luma made JFIF's, in place. `cb` and `cr` are the row's chroma as the source has it,
/// a sample for each two of luma; they are not read when the luma does not depend on them
/// ([`JfifMatrix::luma_needs_chroma`]).
pub fn jfif_luma_row(y: &mut [u8], cb: &[u8], cr: &[u8], m: &JfifMatrix) -> SimdBackend {
    let width = y.len();
    let half = if m.luma_needs_chroma() {
        width.div_ceil(2)
    } else {
        0
    };
    let (cb, cr) = (&cb[..half], &cr[..half]);
    #[allow(unused_mut, unused_assignments)]
    let mut outcome: Option<(SimdBackend, usize)> = None;
    if super::vector_enabled() {
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            outcome = super::neon::jfif_luma_row(y, cb, cr, m);
        }
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        {
            outcome = super::x86::jfif_luma_row(y, cb, cr, m);
        }
    }
    // The leaves do an even number of pixels.
    finish(outcome, width, |d, _| {
        let c = (d / 2).min(half);
        luma_scalar(&mut y[d..], &cb[c..], &cr[c..], m)
    })
}

/// One row's luma made JFIF's from `src` into `dst` (avoids copying `src` into a strip first).
pub fn jfif_luma_row_into(
    src: &[u8],
    dst: &mut [u8],
    cb: &[u8],
    cr: &[u8],
    m: &JfifMatrix,
) -> SimdBackend {
    let width = src.len();
    let dst = &mut dst[..width];
    let half = if m.luma_needs_chroma() {
        width.div_ceil(2)
    } else {
        0
    };
    let (cb, cr) = (&cb[..half], &cr[..half]);
    #[allow(unused_mut, unused_assignments)]
    let mut outcome: Option<(SimdBackend, usize)> = None;
    if super::vector_enabled() {
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            outcome = super::neon::jfif_luma_row_into(src, dst, cb, cr, m);
        }
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        {
            outcome = super::x86::jfif_luma_row_into(src, dst, cb, cr, m);
        }
    }
    finish(outcome, width, |d, _| {
        let c = (d / 2).min(half);
        luma_into_scalar(&src[d..], &mut dst[d..], &cb[c..], &cr[c..], m)
    })
}

/// One row's chroma made JFIF's from `(u_src, v_src)` into `(cb_dst, cr_dst)`.
pub fn jfif_chroma_row_into(
    u_src: &[u8],
    v_src: &[u8],
    cb_dst: &mut [u8],
    cr_dst: &mut [u8],
    m: &JfifMatrix,
) -> SimdBackend {
    let n = u_src.len();
    let v_src = &v_src[..n];
    let cb_dst = &mut cb_dst[..n];
    let cr_dst = &mut cr_dst[..n];
    #[allow(unused_mut, unused_assignments)]
    let mut outcome: Option<(SimdBackend, usize)> = None;
    if super::vector_enabled() {
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            outcome = super::neon::jfif_chroma_row_into(u_src, v_src, cb_dst, cr_dst, m);
        }
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        {
            outcome = super::x86::jfif_chroma_row_into(u_src, v_src, cb_dst, cr_dst, m);
        }
    }
    finish(outcome, n, |d, _| {
        chroma_into_scalar(
            &u_src[d..],
            &v_src[d..],
            &mut cb_dst[d..],
            &mut cr_dst[d..],
            m,
        )
    })
}

/// One row's chroma made JFIF's, in place: as many samples of each.
pub fn jfif_chroma_row(cb: &mut [u8], cr: &mut [u8], m: &JfifMatrix) -> SimdBackend {
    let n = cb.len();
    let cr = &mut cr[..n];
    #[allow(unused_mut, unused_assignments)]
    let mut outcome: Option<(SimdBackend, usize)> = None;
    if super::vector_enabled() {
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            outcome = super::neon::jfif_chroma_row(cb, cr, m);
        }
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        {
            outcome = super::x86::jfif_chroma_row(cb, cr, m);
        }
    }
    finish(outcome, n, |d, _| {
        chroma_scalar(&mut cb[d..], &mut cr[d..], m)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    const ALL: [JfifMatrix; 5] = [
        JfifMatrix::BT601_LIMITED,
        JfifMatrix::BT709_LIMITED,
        JfifMatrix::BT709_FULL,
        JfifMatrix::BT2020_LIMITED,
        JfifMatrix::BT2020_FULL,
    ];

    fn bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    /// The leaf that runs here gives the scalar's bytes, at every width and for every value.
    #[test]
    fn the_rows_match_the_scalar() {
        let leaf = cfg!(target_arch = "aarch64")
            || (cfg!(any(target_arch = "x86", target_arch = "x86_64"))
                && super::super::X86FeatureSet::detect().avx2);
        for m in &ALL {
            for width in (0..=100usize).chain([127, 640, 1279, 1280, 4096]) {
                let half = width.div_ceil(2);
                let (y, u, v) = (
                    bytes(width, 3 + width as u64),
                    bytes(half, 7 + width as u64),
                    bytes(half, 11 + width as u64),
                );
                let (mut got, mut want) = (y.clone(), y.clone());
                let backend = jfif_luma_row(&mut got, &u, &v, m);
                luma_scalar(&mut want, &u, &v, m);
                assert_eq!(got, want, "luma, width {width}, {m:?}");
                assert_eq!(backend != SimdBackend::Scalar, leaf && width >= 16);

                let mut got_into = vec![0xAAu8; width];
                let backend_into = jfif_luma_row_into(&y, &mut got_into, &u, &v, m);
                assert_eq!(got_into, want, "luma_into, width {width}, {m:?}");
                assert_eq!(backend_into != SimdBackend::Scalar, leaf && width >= 16);

                let (mut gu, mut gv) = (u.clone(), v.clone());
                let (mut wu, mut wv) = (u.clone(), v.clone());
                let backend = jfif_chroma_row(&mut gu, &mut gv, m);
                chroma_scalar(&mut wu, &mut wv, m);
                assert_eq!((&gu, &gv), (&wu, &wv), "chroma, {half} samples, {m:?}");
                assert_eq!(backend != SimdBackend::Scalar, leaf && half >= 16);

                let (mut gu_into, mut gv_into) = (vec![0xBBu8; half], vec![0xCCu8; half]);
                let backend_c_into = jfif_chroma_row_into(&u, &v, &mut gu_into, &mut gv_into, m);
                assert_eq!(
                    (gu_into, gv_into),
                    (wu, wv),
                    "chroma_into, {half} samples, {m:?}"
                );
                assert_eq!(backend_c_into != SimdBackend::Scalar, leaf && half >= 16);
            }
        }
    }

    /// Every value of luma against the corners of chroma, where the sums are largest.
    #[test]
    fn the_rows_match_the_scalar_at_the_ends() {
        let y: Vec<u8> = (0..=255).collect();
        for m in &ALL {
            for u in [0, 1, 127, 128, 129, 254, 255] {
                for v in [0, 1, 127, 128, 129, 254, 255] {
                    let (us, vs) = (vec![u; 128], vec![v; 128]);
                    let (mut got, mut want) = (y.clone(), y.clone());
                    jfif_luma_row(&mut got, &us, &vs, m);
                    luma_scalar(&mut want, &us, &vs, m);
                    assert_eq!(got, want, "{u} {v} {m:?}");
                }
            }
        }
    }

    /// The label JFIF has itself needs nothing; every other YCbCr is converted.
    #[test]
    fn only_full_range_bt601_is_left_alone() {
        use {ColorRange as R, ColorSpace as C};
        assert_eq!(JfifMatrix::for_color(C::Bt601, R::Full), None);
        assert_eq!(JfifMatrix::for_color(C::Srgb, R::Full), None);
        assert_eq!(JfifMatrix::for_grey(R::Full), None);
        assert_eq!(JfifMatrix::for_grey(R::Unknown), None);
        for (color, range, want) in [
            (C::Bt601, R::Limited, JfifMatrix::BT601_LIMITED),
            (C::Unknown, R::Unknown, JfifMatrix::BT601_LIMITED),
            (C::Bt709, R::Limited, JfifMatrix::BT709_LIMITED),
            (C::Bt709, R::Full, JfifMatrix::BT709_FULL),
            (C::Bt2020, R::Limited, JfifMatrix::BT2020_LIMITED),
        ] {
            assert_eq!(JfifMatrix::for_color(color, range), Some(want));
        }
        // A change of range alone leaves the luma apart from the chroma.
        assert!(!JfifMatrix::BT601_LIMITED.luma_needs_chroma());
        assert!(JfifMatrix::BT709_LIMITED.luma_needs_chroma());
    }
}
