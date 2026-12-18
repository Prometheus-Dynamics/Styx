//! Scalar kernels: the correctness oracle every SIMD leaf is tested against, and the fallback
//! where no leaf applies. Row kernels take `width` pixels; slices must hold at least that many.

/// BGR ↔ RGB: swap bytes 0 and 2 of each 3-byte pixel. `src` and `dst` may be the same row.
pub fn swap_rb24_row(src: &[u8], dst: &mut [u8], width: usize) {
    for (d, s) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(src[..width * 3].as_chunks::<3>().0)
    {
        let (r, g, b) = (s[2], s[1], s[0]);
        d[0] = r;
        d[1] = g;
        d[2] = b;
    }
}

/// BGRA ↔ RGBA: swap bytes 0 and 2 of each 4-byte pixel, keeping byte 3.
pub fn swap_rb32_row(src: &[u8], dst: &mut [u8], width: usize) {
    for (d, s) in dst[..width * 4]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src[..width * 4].as_chunks::<4>().0)
    {
        d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
    }
}

/// 4-byte pixels to 3-byte pixels, dropping byte 3; `swap` also exchanges bytes 0 and 2
/// (BGRA/BGRX → RGB).
pub fn x32_to_rgb24_row(src: &[u8], dst: &mut [u8], width: usize, swap: bool) {
    for (d, s) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(src[..width * 4].as_chunks::<4>().0)
    {
        let (a, c) = if swap { (s[2], s[0]) } else { (s[0], s[2]) };
        d[0] = a;
        d[1] = s[1];
        d[2] = c;
    }
}

/// Byte order of the colour pixels [`rgb_to_luma_row`] reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorLayout {
    Rgb24,
    Bgr24,
    Rgba32,
    Bgra32,
}

impl ColorLayout {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb24 | Self::Bgr24 => 3,
            Self::Rgba32 | Self::Bgra32 => 4,
        }
    }

    /// Offsets of R, G and B within a pixel.
    pub const fn rgb_offsets(self) -> [usize; 3] {
        match self {
            Self::Rgb24 | Self::Rgba32 => [0, 1, 2],
            Self::Bgr24 | Self::Bgra32 => [2, 1, 0],
        }
    }
}

/// Luma from colour pixels: `(77 R + 150 G + 29 B) >> 8`.
pub fn rgb_to_luma_row(src: &[u8], dst: &mut [u8], width: usize, layout: ColorLayout) {
    let bpp = layout.bytes_per_pixel();
    let [r, g, b] = layout.rgb_offsets();
    for (d, s) in dst[..width]
        .iter_mut()
        .zip(src[..width * bpp].chunks_exact(bpp))
    {
        *d = ((77 * s[r] as u32 + 150 * s[g] as u32 + 29 * s[b] as u32) >> 8) as u8;
    }
}

/// RGB24 to RGBA with alpha 255.
pub fn rgb24_to_rgba_row(src: &[u8], dst: &mut [u8], width: usize) {
    for (d, s) in dst[..width * 4]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src[..width * 3].as_chunks::<3>().0)
    {
        d.copy_from_slice(&[s[0], s[1], s[2], 255]);
    }
}

/// Grey to RGB: each byte three times.
pub fn gray8_to_rgb24_row(src: &[u8], dst: &mut [u8], width: usize) {
    for (d, &g) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(&src[..width])
    {
        d.fill(g);
    }
}

/// Little-endian 16-bit grey to RGB: the high byte three times.
pub fn gray16le_to_rgb24_row(src: &[u8], dst: &mut [u8], width: usize) {
    for (d, s) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(src[..width * 2].as_chunks::<2>().0)
    {
        d.fill(s[1]);
    }
}

/// Little-endian 16-bit RGB (or BGR with `swap`) to RGB24: the high byte of each channel.
pub fn rgb48le_to_rgb24_row(src: &[u8], dst: &mut [u8], width: usize, swap: bool) {
    for (d, s) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(src[..width * 6].as_chunks::<6>().0)
    {
        let (a, c) = if swap { (s[5], s[1]) } else { (s[1], s[5]) };
        d[0] = a;
        d[1] = s[3];
        d[2] = c;
    }
}

/// YUYV (Y0 U Y1 V) to luma: the even bytes.
pub fn yuyv_luma_row(src: &[u8], dst: &mut [u8], width: usize) {
    for (d, s) in dst[..width]
        .iter_mut()
        .zip(src[..width * 2].as_chunks::<2>().0)
    {
        *d = s[0];
    }
}

/// YUYV (Y0 U Y1 V) chroma of two rows averaged, rounding half up: `width` bytes of UV pairs
/// (NV12's chroma row) from the odd bytes.
pub fn yuyv_chroma_row(a: &[u8], b: &[u8], dst: &mut [u8], width: usize) {
    for ((d, x), y) in dst[..width]
        .iter_mut()
        .zip(a[..width * 2].as_chunks::<2>().0)
        .zip(b[..width * 2].as_chunks::<2>().0)
    {
        *d = (u16::from(x[1]) + u16::from(y[1])).div_ceil(2) as u8;
    }
}

/// Fused 2-row YUYV (`Y0 U Y1 V`) to I420: extracts two luma rows (`2 * pairs` bytes each)
/// and averages/deinterleaves one U/V chroma row (`pairs` bytes each) in a single pass.
pub fn yuyv_to_i420_pair_row(
    r0: &[u8],
    r1: &[u8],
    y0_dst: &mut [u8],
    y1_dst: &mut [u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) {
    for (((((s0, s1), y0), y1), du), dv) in r0[..pairs * 4]
        .as_chunks::<4>()
        .0
        .iter()
        .zip(r1[..pairs * 4].as_chunks::<4>().0)
        .zip(y0_dst[..pairs * 2].as_chunks_mut::<2>().0)
        .zip(y1_dst[..pairs * 2].as_chunks_mut::<2>().0)
        .zip(&mut u_dst[..pairs])
        .zip(&mut v_dst[..pairs])
    {
        y0[0] = s0[0];
        y0[1] = s0[2];
        y1[0] = s1[0];
        y1[1] = s1[2];
        *du = (u16::from(s0[1]) + u16::from(s1[1])).div_ceil(2) as u8;
        *dv = (u16::from(s0[3]) + u16::from(s1[3])).div_ceil(2) as u8;
    }
}

/// Averages one 32-bit little-endian word from `top` (`[a0, a1, a2, a3]`) and `bottom`
/// (`[c0, c1, c2, c3]`) into two output bytes `[out0, out1]` in bits `0..16` (bits `16..32`
/// are unspecified; mask with `0xFFFF` or shift left by 16). Bit-exact with
/// `((t0 + t1 + b0 + b1 + 2) >> 2)` because each 16-bit lane sum is at most `4 * 255 + 2 = 1022`.
#[inline(always)]
const fn box2_pair_u32(t: u32, b: u32) -> u32 {
    const MASK: u32 = 0x00FF_00FF;
    const ROUND: u32 = 0x0002_0002;
    let sum = (t & MASK)
        .wrapping_add(b & MASK)
        .wrapping_add((t >> 8) & MASK)
        .wrapping_add((b >> 8) & MASK)
        .wrapping_add(ROUND);
    let avg = (sum >> 2) & MASK;
    // `avg` is `[out0, 0, out1, 0]` (LE); `avg >> 8` puts `out1` at byte 1 and `0` at byte 0.
    avg | (avg >> 8)
}

/// 2x2 box average of two rows into `width` outputs, rounding half up.
///
/// Uses a 32-bit SWAR path (4 output pixels per iteration: 4 word loads + 1 word store instead of
/// 16 byte loads + 4 byte stores) with an aligned word fast path for 32-bit MCUs (RV32 / Xtensa)
/// and an unaligned + tail fallback.
pub fn box2_row(top: &[u8], bottom: &[u8], dst: &mut [u8], width: usize) {
    let top = &top[..width * 2];
    let bottom = &bottom[..width * 2];
    let dst = &mut dst[..width];

    let quads = width / 4;
    let mut done = 0;
    if quads > 0
        && (top.as_ptr() as usize | bottom.as_ptr() as usize | dst.as_ptr() as usize) & 3 == 0
    {
        // SAFETY: all three pointers were verified 4-byte aligned above, slice lengths are at least
        // `quads * 8` (`top`/`bottom`) and `quads * 4` (`dst`), and every bit pattern is a valid
        // `u32`.
        let t_words = unsafe { core::slice::from_raw_parts(top.as_ptr().cast::<u32>(), quads * 2) };
        // SAFETY: same alignment, length, and validity invariants as `t_words`.
        let b_words =
            unsafe { core::slice::from_raw_parts(bottom.as_ptr().cast::<u32>(), quads * 2) };
        // SAFETY: same alignment, length, and validity invariants, and `dst` is uniquely borrowed.
        let d_words =
            unsafe { core::slice::from_raw_parts_mut(dst.as_mut_ptr().cast::<u32>(), quads) };

        for ((d, t), b) in d_words
            .iter_mut()
            .zip(t_words.as_chunks::<2>().0)
            .zip(b_words.as_chunks::<2>().0)
        {
            let p01 = box2_pair_u32(u32::from_le(t[0]), u32::from_le(b[0])) & 0xFFFF;
            let p23 = box2_pair_u32(u32::from_le(t[1]), u32::from_le(b[1]));
            *d = (p01 | (p23 << 16)).to_le();
        }
        done = quads * 4;
    }

    for ((d, t), b) in dst[done..]
        .iter_mut()
        .zip(top[done * 2..].as_chunks::<2>().0)
        .zip(bottom[done * 2..].as_chunks::<2>().0)
    {
        let sum = t[0] as u16 + t[1] as u16 + b[0] as u16 + b[1] as u16;
        *d = ((sum + 2) >> 2) as u8;
    }
}

/// Averages one 32-bit little-endian word of interleaved UV pairs (`[u0, v0, u1, v1]`) from `top`
/// and `bottom` into one output `[u, v]` pair in bits `0..16`, rounding half up.
#[inline(always)]
const fn box2_uv_one_u32(t: u32, b: u32) -> u32 {
    const MASK: u32 = 0x00FF_00FF;
    let tu = (t & MASK).wrapping_add(b & MASK);
    let tv = ((t >> 8) & MASK).wrapping_add((b >> 8) & MASK);
    let u = (((tu & 0xFFFF) + (tu >> 16) + 2) >> 2) & 0xFF;
    let v = (((tv & 0xFFFF) + (tv >> 16) + 2) >> 2) & 0xFF;
    u | (v << 8)
}

/// 2x2 box average of two rows of interleaved 2-byte `(U, V)` pairs into `pairs` output pairs
/// (`pairs * 2` bytes), rounding half up.
///
/// Uses a 32-bit SWAR path (2 output pairs / 4 bytes per aligned `u32` store) with an unaligned +
/// tail fallback.
pub fn box2_uv_row(top: &[u8], bottom: &[u8], dst: &mut [u8], pairs: usize) {
    let top = &top[..pairs * 4];
    let bottom = &bottom[..pairs * 4];
    let dst = &mut dst[..pairs * 2];

    let quads = pairs / 2;
    let mut done = 0;
    if quads > 0
        && (top.as_ptr() as usize | bottom.as_ptr() as usize | dst.as_ptr() as usize) & 3 == 0
    {
        // SAFETY: all three pointers were verified 4-byte aligned above, slice lengths are at least
        // `quads * 8` (`top`/`bottom`) and `quads * 4` (`dst`), and every bit pattern is a valid
        // `u32`.
        let t_words = unsafe { core::slice::from_raw_parts(top.as_ptr().cast::<u32>(), quads * 2) };
        // SAFETY: same alignment, length, and validity invariants as `t_words`.
        let b_words =
            unsafe { core::slice::from_raw_parts(bottom.as_ptr().cast::<u32>(), quads * 2) };
        // SAFETY: same alignment, length, and validity invariants, and `dst` is uniquely borrowed.
        let d_words =
            unsafe { core::slice::from_raw_parts_mut(dst.as_mut_ptr().cast::<u32>(), quads) };

        for ((d, t), b) in d_words
            .iter_mut()
            .zip(t_words.as_chunks::<2>().0)
            .zip(b_words.as_chunks::<2>().0)
        {
            let p0 = box2_uv_one_u32(u32::from_le(t[0]), u32::from_le(b[0]));
            let p1 = box2_uv_one_u32(u32::from_le(t[1]), u32::from_le(b[1]));
            *d = (p0 | (p1 << 16)).to_le();
        }
        done = quads * 2;
    }

    for ((d, t), b) in dst[done * 2..]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(top[done * 4..].as_chunks::<4>().0)
        .zip(bottom[done * 4..].as_chunks::<4>().0)
    {
        let u = t[0] as u16 + t[2] as u16 + b[0] as u16 + b[2] as u16;
        let v = t[1] as u16 + t[3] as u16 + b[1] as u16 + b[3] as u16;
        d[0] = ((u + 2) >> 2) as u8;
        d[1] = ((v + 2) >> 2) as u8;
    }
}

/// 2x2 box average of two rows of interleaved 2-byte `(U, V)` pairs into separate `u_dst[..pairs]`
/// and `v_dst[..pairs]` planes, rounding half up.
pub fn box2_uv_planar_row(
    top: &[u8],
    bottom: &[u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) {
    let top = &top[..pairs * 4];
    let bottom = &bottom[..pairs * 4];
    let u_dst = &mut u_dst[..pairs];
    let v_dst = &mut v_dst[..pairs];
    for (((du, dv), t), b) in u_dst
        .iter_mut()
        .zip(v_dst.iter_mut())
        .zip(top.as_chunks::<4>().0)
        .zip(bottom.as_chunks::<4>().0)
    {
        let u = t[0] as u16 + t[2] as u16 + b[0] as u16 + b[2] as u16;
        let v = t[1] as u16 + t[3] as u16 + b[1] as u16 + b[3] as u16;
        *du = ((u + 2) >> 2) as u8;
        *dv = ((v + 2) >> 2) as u8;
    }
}

/// 2x2 box average of the luma (even) bytes of two YUYV rows (`4 * width` bytes each) directly
/// into `dst[..width]`, rounding half up.
pub fn yuyv_box2_luma_row(top: &[u8], bottom: &[u8], dst: &mut [u8], width: usize) {
    let top = &top[..width * 4];
    let bottom = &bottom[..width * 4];
    let dst = &mut dst[..width];
    for ((d, t), b) in dst
        .iter_mut()
        .zip(top.as_chunks::<4>().0)
        .zip(bottom.as_chunks::<4>().0)
    {
        let sum = t[0] as u16 + t[2] as u16 + b[0] as u16 + b[2] as u16;
        *d = ((sum + 2) >> 2) as u8;
    }
}

/// 4-row x 2-macropixel chroma box average across four YUYV rows (`8 * pairs` bytes each) into
/// `u_dst[..pairs]` and `v_dst[..pairs]`, computing `(sum + 4) >> 3`.
#[allow(clippy::too_many_arguments)]
pub fn yuyv_box2_chroma_row(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) {
    let row_bytes = pairs * 8;
    let (r0, r1, r2, r3) = (
        &r0[..row_bytes],
        &r1[..row_bytes],
        &r2[..row_bytes],
        &r3[..row_bytes],
    );
    let u_dst = &mut u_dst[..pairs];
    let v_dst = &mut v_dst[..pairs];
    for (((((du, dv), s0), s1), s2), s3) in u_dst
        .iter_mut()
        .zip(v_dst.iter_mut())
        .zip(r0.as_chunks::<8>().0)
        .zip(r1.as_chunks::<8>().0)
        .zip(r2.as_chunks::<8>().0)
        .zip(r3.as_chunks::<8>().0)
    {
        let sum_u = s0[1] as u16
            + s0[5] as u16
            + s1[1] as u16
            + s1[5] as u16
            + s2[1] as u16
            + s2[5] as u16
            + s3[1] as u16
            + s3[5] as u16;
        let sum_v = s0[3] as u16
            + s0[7] as u16
            + s1[3] as u16
            + s1[7] as u16
            + s2[3] as u16
            + s2[7] as u16
            + s3[3] as u16
            + s3[7] as u16;
        *du = ((sum_u + 4) >> 3) as u8;
        *dv = ((sum_v + 4) >> 3) as u8;
    }
}

/// Fused 4-row YUYV 2x2 box downscale directly to two I420 luma rows and one U/V chroma row.
#[allow(clippy::too_many_arguments)]
pub fn yuyv_box2_i420_quad_row(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    y0_dst: &mut [u8],
    y1_dst: &mut [u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) {
    yuyv_box2_luma_row(r0, r1, y0_dst, pairs * 2);
    yuyv_box2_luma_row(r2, r3, y1_dst, pairs * 2);
    yuyv_box2_chroma_row(r0, r1, r2, r3, u_dst, v_dst, pairs);
}

/// Splits `pairs` interleaved `(U, V)` pairs (`2 * pairs` bytes) into separate `u[..pairs]` and
/// `v[..pairs]` planes.
pub fn deinterleave_uv_row(src: &[u8], u: &mut [u8], v: &mut [u8], pairs: usize) {
    for ((du, dv), &[su, sv]) in u[..pairs]
        .iter_mut()
        .zip(&mut v[..pairs])
        .zip(src[..pairs * 2].as_chunks::<2>().0)
    {
        *du = su;
        *dv = sv;
    }
}

/// Pixel order reversed: `dst[i] = src[width - 1 - i]` for `bpp`-byte pixels.
pub fn reverse_row(src: &[u8], dst: &mut [u8], width: usize, bpp: usize) {
    for (i, d) in dst[..width * bpp].chunks_exact_mut(bpp).enumerate() {
        let s = (width - 1 - i) * bpp;
        d.copy_from_slice(&src[s..s + bpp]);
    }
}

/// Integer YUV → RGB in 8-bit fixed point: `c = max(y - y_offset, 0)`, `d = u - 128`,
/// `e = v - 128`; red `y_scale·c + r_v·e`, green `y_scale·c - g_u·d - g_v·e`, blue
/// `y_scale·c + b_u·d`, each plus 128, shifted right by 8 and clamped to 0..=255.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct YuvMatrix {
    pub y_offset: u8,
    pub y_scale: u16,
    pub r_v: u16,
    pub g_u: u16,
    pub g_v: u16,
    pub b_u: u16,
}

impl YuvMatrix {
    /// Limited-range Rec.709.
    pub const BT709: Self = Self::limited(459, 55, 136, 541);
    /// Limited-range Rec.2020.
    pub const BT2020: Self = Self::limited(430, 48, 166, 549);
    /// Full-range Rec.709.
    pub const BT709_FULL: Self = Self::full(403, 48, 120, 475);
    /// Full-range Rec.2020.
    pub const BT2020_FULL: Self = Self::full(377, 42, 146, 482);
    /// Limited-range Rec.601 (a USB camera's YUV, OpenCV's).
    pub const BT601_LIMITED: Self = Self::limited(409, 100, 208, 516);
    /// Full-range Rec.601 (sYCC, JFIF).
    pub const BT601_FULL: Self = Self::full(359, 88, 183, 454);

    const fn full(r_v: u16, g_u: u16, g_v: u16, b_u: u16) -> Self {
        Self {
            y_offset: 0,
            y_scale: 256,
            r_v,
            g_u,
            g_v,
            b_u,
        }
    }

    const fn limited(r_v: u16, g_u: u16, g_v: u16, b_u: u16) -> Self {
        Self {
            y_offset: 16,
            y_scale: 298,
            r_v,
            g_u,
            g_v,
            b_u,
        }
    }

    /// The matrix for a frame labelled `color` and `range`. `Srgb` YUV is sYCC: BT.601, full
    /// range unless the label says limited. `Unknown` colour is BT.601, as OpenCV and cscore take
    /// it, and an unknown range is limited; Styx's own cameras label every frame, so those are
    /// other makers' frames.
    pub const fn for_color(color: styx_format::ColorSpace, range: styx_format::ColorRange) -> Self {
        use styx_format::{ColorRange, ColorSpace};
        match (color, range) {
            (ColorSpace::Bt709, ColorRange::Full) => Self::BT709_FULL,
            (ColorSpace::Bt709, _) => Self::BT709,
            (ColorSpace::Bt2020, ColorRange::Full) => Self::BT2020_FULL,
            (ColorSpace::Bt2020, _) => Self::BT2020,
            (ColorSpace::Srgb, ColorRange::Limited) => Self::BT601_LIMITED,
            (ColorSpace::Srgb, _) => Self::BT601_FULL,
            (ColorSpace::Bt601 | ColorSpace::Unknown, ColorRange::Full) => Self::BT601_FULL,
            (ColorSpace::Bt601 | ColorSpace::Unknown, _) => Self::BT601_LIMITED,
        }
    }

    /// The matrix that gives blue, green, red when `u` and `v` are given the other way round.
    pub(crate) const fn for_bgr(self) -> Self {
        Self {
            r_v: self.b_u,
            g_u: self.g_v,
            g_v: self.g_u,
            b_u: self.r_v,
            ..self
        }
    }

    /// One pixel.
    #[inline(always)]
    pub fn rgb(&self, y: u8, u: u8, v: u8) -> [u8; 3] {
        let c = i32::from(self.y_scale) * i32::from(y.saturating_sub(self.y_offset)) + 128;
        let (d, e) = (i32::from(u) - 128, i32::from(v) - 128);
        let r = c + i32::from(self.r_v) * e;
        let g = c - i32::from(self.g_u) * d - i32::from(self.g_v) * e;
        let b = c + i32::from(self.b_u) * d;
        [r, g, b].map(|x| (x >> 8).clamp(0, 255) as u8)
    }
}

/// NV12 → RGB24: `width` luma bytes, `width.div_ceil(2)` UV pairs.
pub fn nv12_rgb_row(y: &[u8], uv: &[u8], dst: &mut [u8], width: usize, m: &YuvMatrix) {
    for (i, (d, &l)) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(&y[..width])
        .enumerate()
    {
        *d = m.rgb(l, uv[i / 2 * 2], uv[i / 2 * 2 + 1]);
    }
}

/// NV21 (NV12 with each pair the other way round) → RGB24.
pub fn nv21_rgb_row(y: &[u8], vu: &[u8], dst: &mut [u8], width: usize, m: &YuvMatrix) {
    for (i, (d, &l)) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(&y[..width])
        .enumerate()
    {
        *d = m.rgb(l, vu[i / 2 * 2 + 1], vu[i / 2 * 2]);
    }
}

/// I420 (or YV12 with `u` and `v` swapped) → RGB24: `width` luma bytes, `width.div_ceil(2)`
/// of each chroma.
pub fn i420_rgb_row(y: &[u8], u: &[u8], v: &[u8], dst: &mut [u8], width: usize, m: &YuvMatrix) {
    for (i, (d, &l)) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(&y[..width])
        .enumerate()
    {
        *d = m.rgb(l, u[i / 2], v[i / 2]);
    }
}

/// YUYV → RGB24: `width.div_ceil(2)` 4-byte Y0 U Y1 V groups.
pub fn yuyv_rgb_row(src: &[u8], dst: &mut [u8], width: usize, m: &YuvMatrix) {
    for (i, d) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .enumerate()
    {
        let g = &src[i / 2 * 4..][..4];
        *d = m.rgb(g[i % 2 * 2], g[1], g[3]);
    }
}

/// YVYU → RGB24: `width.div_ceil(2)` 4-byte Y0 V Y1 U groups.
pub fn yvyu_rgb_row(src: &[u8], dst: &mut [u8], width: usize, m: &YuvMatrix) {
    for (i, d) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .enumerate()
    {
        let g = &src[i / 2 * 4..][..4];
        *d = m.rgb(g[i % 2 * 2], g[3], g[1]);
    }
}
