//! Scalar kernels: the correctness oracle every SIMD leaf is tested against, and the tails the
//! leaves leave over. Working values are 12-bit (0..=4095) in `u16`.

use super::{RowKind, YuvCoeffs};
use styx_format::CfaOrder;

/// The largest working value (12 bits).
pub const WORK_MAX: u16 = 4095;

/// CSI-2 packed RAW10: four pixels in five bytes, the first four holding bits 9..2 of each
/// pixel and the fifth their bits 1..0 (pixel 0 in bits 1..0).
pub fn unpack_raw10_row(src: &[u8], dst: &mut [u16], width: usize) {
    for (x, d) in dst[..width].iter_mut().enumerate() {
        let group = x / 4 * 5;
        let lane = x % 4;
        let high = src[group + lane] as u16;
        let low = (src[group + 4] >> (2 * lane)) as u16 & 3;
        *d = high << 2 | low;
    }
}

/// CSI-2 packed RAW10 unpacked directly to top-aligned little-endian 16-bit bytes
/// (`(sample << 6).to_le_bytes()`), as the PiSP back end reads 16-bit Bayer input.
pub fn unpack_raw10_hi_le_row(src: &[u8], dst: &mut [u8], width: usize) {
    for (x, pair) in dst[..width * 2]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .enumerate()
    {
        let group = x / 4 * 5;
        let lane = x % 4;
        let high = src[group + lane];
        let low = ((src[group + 4] >> (2 * lane)) & 3) << 6;
        *pair = [low, high];
    }
}

/// 8-bit samples widened into top-aligned little-endian 16-bit bytes (`[0, v]`, i.e.
/// `(u16::from(v) << 8).to_le_bytes()`).
pub fn widen_u8_hi_row(src: &[u8], dst: &mut [u8], width: usize) {
    for (pair, &v) in dst[..width * 2]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(&src[..width])
    {
        *pair = [0, v];
    }
}

/// 16-bit samples shifted left by `shift` bits and stored as little-endian bytes.
pub fn shl_u16_le_row(src: &[u16], dst: &mut [u8], shift: u32, width: usize) {
    for (pair, &v) in dst[..width * 2]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(&src[..width])
    {
        *pair = v.wrapping_shl(shift).to_le_bytes();
    }
}

/// CSI-2 packed RAW12: two pixels in three bytes, the first two holding bits 11..4 and the
/// third their bits 3..0 (pixel 0 in the low nibble).
pub fn unpack_raw12_row(src: &[u8], dst: &mut [u16], width: usize) {
    for (x, d) in dst[..width].iter_mut().enumerate() {
        let pair = x / 2 * 3;
        let lane = x % 2;
        let high = src[pair + lane] as u16;
        let low = (src[pair + 2] >> (4 * lane)) as u16 & 0xF;
        *d = high << 4 | low;
    }
}

/// Black level, gain and clamp in place: `min(((v -sat black) << shift) * gain >> 16, 4095)`.
/// `black[0]` applies to even columns, `black[1]` to odd ones; `gains` holds one Q12 gain per
/// column (with `shift = 16 - bit depth`, a gain of 4096 maps full scale to 4095).
pub fn front_row(row: &mut [u16], black: [u16; 2], gains: &[u16], shift: u32, width: usize) {
    for (x, (v, &g)) in row[..width].iter_mut().zip(&gains[..width]).enumerate() {
        let d = v.saturating_sub(black[x & 1]) << shift;
        *v = ((d as u32 * g as u32) >> 16).min(WORK_MAX as u32) as u16;
    }
}

/// Fused CSI-2 RAW10 unpack + [`front_row`] (`shift = 6`) into `dst[..width]`.
pub fn front_raw10_row(
    src: &[u8],
    dst: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    width: usize,
) {
    unpack_raw10_row(src, dst, width);
    front_row(dst, black, gains, 6, width);
}

/// Fused 8-bit unpack + [`front_row`] (`shift = 8`) into `dst[..width]`.
pub fn front_u8_row(
    src: &[u8],
    dst: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    width: usize,
) {
    for (x, ((&s, d), &g)) in src[..width]
        .iter()
        .zip(&mut dst[..width])
        .zip(&gains[..width])
        .enumerate()
    {
        let v = (s as u16).saturating_sub(black[x & 1]) << 8;
        *d = ((v as u32 * g as u32) >> 16).min(WORK_MAX as u32) as u16;
    }
}

/// Bilinear demosaic of one row. `up`, `cur` and `dn` hold the rows above, at and below, from
/// column -1 to column `width` (so index `x + 1` is column `x`); outputs are planar.
pub fn demosaic_bilinear_row(rows: [&[u16]; 3], out: [&mut [u16]; 3], width: usize, kind: RowKind) {
    let [up, cur, dn] = rows;
    let [r, g, b] = out;
    for x in 0..width {
        let c = cur[x + 1] as u32;
        let h = cur[x] as u32 + cur[x + 2] as u32;
        let v = up[x + 1] as u32 + dn[x + 1] as u32;
        let (gv, xv, yv) = if kind.is_green(x) {
            (c, (h + 1) >> 1, (v + 1) >> 1)
        } else {
            let d = up[x] as u32 + up[x + 2] as u32 + dn[x] as u32 + dn[x + 2] as u32;
            ((h + v + 2) >> 2, c, (d + 2) >> 2)
        };
        let (rv, bv) = if kind.x_is_red { (xv, yv) } else { (yv, xv) };
        r[x] = rv as u16;
        g[x] = gv as u16;
        b[x] = bv as u16;
    }
}

/// Malvar-He-Cutler gradient-corrected demosaic of one row. `rows` are the five rows from two
/// above to two below, from column -2 to column `width + 1` (index `x + 2` is column `x`).
pub fn demosaic_mhc_row(rows: [&[u16]; 5], out: [&mut [u16]; 3], width: usize, kind: RowKind) {
    let [u2, u1, c0, d1, d2] = rows;
    let [r, g, b] = out;
    for x in 0..width {
        let i = x + 2;
        let p = |row: &[u16], dx: isize| row[(i as isize + dx) as usize] as i32;
        let c = p(c0, 0);
        // Same-colour ring at distance two, and the four cross / diagonal neighbours.
        let far_h = p(c0, -2) + p(c0, 2);
        let far_v = p(u2, 0) + p(d2, 0);
        let near_h = p(c0, -1) + p(c0, 1);
        let near_v = p(u1, 0) + p(d1, 0);
        let diag = p(u1, -1) + p(u1, 1) + p(d1, -1) + p(d1, 1);
        let (gv, xv, yv) = if kind.is_green(x) {
            // Green site: X from the horizontal neighbours, Y from the vertical ones.
            let xs = 10 * c + 8 * near_h - 2 * (far_h + diag) + far_v;
            let ys = 10 * c + 8 * near_v - 2 * (far_v + diag) + far_h;
            (c as u16, mhc_round(xs), mhc_round(ys))
        } else {
            let gs = 8 * c + 4 * (near_h + near_v) - 2 * (far_h + far_v);
            let ys = 12 * c + 4 * diag - 3 * (far_h + far_v);
            (mhc_round(gs), c as u16, mhc_round(ys))
        };
        let (rv, bv) = if kind.x_is_red { (xv, yv) } else { (yv, xv) };
        r[x] = rv;
        g[x] = gv;
        b[x] = bv;
    }
}

/// `Demosaic::EdgeDirected`: Hamilton-Adams style, in quarter units (the gradient
/// corrections are on the centre's own colour at distance two, which is why the rows are five).
///
/// At a green site the red and blue are the horizontal (red or blue, by the row) and vertical
/// averages of their neighbours, each corrected by the centre's second difference. At a red or
/// blue site, green is the horizontal or vertical estimate with the smaller Hamilton-Adams
/// gradient (`|d2| + |d2| + |d1|` along the axis); the opposite colour is the diagonal pair with
/// the smaller gradient, corrected the same way. A flat field stays exact. Rows as in
/// [`demosaic_mhc_row`].
pub fn demosaic_edge_row(rows: [&[u16]; 5], out: [&mut [u16]; 3], width: usize, kind: RowKind) {
    let [u2, u1, c0, d1, d2] = rows;
    let [r, g, b] = out;
    // Quarter units to a sample.
    let quarter = |v4: i32| ((v4 + 2) >> 2).clamp(0, WORK_MAX as i32) as u16;
    // Column `x` of each row is its window's centre (index 2) of five.
    let windows = u2
        .windows(5)
        .zip(u1.windows(5))
        .zip(c0.windows(5))
        .zip(d1.windows(5))
        .zip(d2.windows(5));
    for (x, ((((n2, nw), row), sw), s2)) in windows.take(width).enumerate() {
        let c = row[2] as i32;
        let (w2, w1, e1, e2) = (row[0] as i32, row[1] as i32, row[3] as i32, row[4] as i32);
        let (n1, s1) = (nw[2] as i32, sw[2] as i32);
        let (n2, s2) = (n2[2] as i32, s2[2] as i32);
        if kind.is_green(x) {
            // Horizontal and vertical colours of a green site (red and blue, by the row).
            let h4 = 2 * (w1 + e1) + (2 * c - w2 - e2);
            let v4 = 2 * (n1 + s1) + (2 * c - n2 - s2);
            let (hv, vv) = (quarter(h4), quarter(v4));
            let (rv, bv) = if kind.x_is_red { (hv, vv) } else { (vv, hv) };
            r[x] = rv;
            g[x] = c as u16;
            b[x] = bv;
            continue;
        }
        // Green: the axis with the smaller gradient.
        let gh4 = 2 * (w1 + e1) + (2 * c - w2 - e2);
        let gv4 = 2 * (n1 + s1) + (2 * c - n2 - s2);
        let dh = (w2 - c).abs() + (e2 - c).abs() + (w1 - e1).abs();
        let dv = (n2 - c).abs() + (s2 - c).abs() + (n1 - s1).abs();
        let g4 = match dh.cmp(&dv) {
            core::cmp::Ordering::Less => gh4,
            core::cmp::Ordering::Greater => gv4,
            core::cmp::Ordering::Equal => (gh4 + gv4) >> 1,
        };
        // The opposite colour as colour differences: the diagonal pair's mean, corrected by the
        // centre's green against the mean of the four green neighbours (whose own values lie
        // inside the window). The diagonal with the smaller gradient (north-west to south-east,
        // or north-east to south-west) decides.
        let (nw1, se1) = (nw[1] as i32, sw[3] as i32);
        let (ne1, sw1) = (nw[3] as i32, sw[1] as i32);
        let g_sum = w1 + e1 + n1 + s1;
        let y1 = g4 + 2 * (nw1 + se1) - g_sum;
        let y2 = g4 + 2 * (ne1 + sw1) - g_sum;
        let d_1 = 2 * (nw1 - se1).abs() + (w1 + n1 - e1 - s1).abs();
        let d_2 = 2 * (ne1 - sw1).abs() + (e1 + n1 - w1 - s1).abs();
        let y4 = match d_1.cmp(&d_2) {
            core::cmp::Ordering::Less => y1,
            core::cmp::Ordering::Greater => y2,
            core::cmp::Ordering::Equal => (y1 + y2) >> 1,
        };
        let yv = quarter(y4);
        let gv = quarter(g4);
        if kind.x_is_red {
            r[x] = c as u16;
            b[x] = yv;
        } else {
            b[x] = c as u16;
            r[x] = yv;
        }
        g[x] = gv;
    }
}

/// The MHC kernels sum to 16: `(s + 8) >> 4` clamped to the working range.
#[inline(always)]
pub fn mhc_round(s: i32) -> u16 {
    ((s + 8) >> 4).clamp(0, WORK_MAX as i32) as u16
}

/// Full-resolution luma straight from the mosaic: the 3x3 binomial filter `[1 2 1]^T [1 2 1] / 16`
/// weighs every Bayer position as `(R + 2G + B) / 4`. Rows as in [`demosaic_bilinear_row`].
pub fn bayer_luma_row(rows: [&[u16]; 3], dst: &mut [u16], width: usize) {
    let [up, cur, dn] = rows;
    let vs = |i: usize| up[i] as u32 + 2 * cur[i] as u32 + dn[i] as u32;
    for (x, d) in dst[..width].iter_mut().enumerate() {
        let s = vs(x) + 2 * vs(x + 1) + vs(x + 2);
        *d = ((s + 8) >> 4) as u16;
    }
}

/// Column or row `i` mirrored into `0..n` (the front end's rule at a frame's edges).
#[inline(always)]
fn mirror(i: isize, n: usize) -> usize {
    let n = n as isize;
    let r = if i < 0 {
        -i
    } else if i >= n {
        2 * n - 2 - i
    } else {
        i
    };
    r.clamp(0, n - 1) as usize
}

/// The luma of mosaic column `x` of 8-bit rows (`up`, `cur`, `dn`, `width` bytes each), scaled
/// as [`bayer_luma_u8_row`] scales it; columns outside the frame mirror.
#[inline(always)]
pub fn bayer_luma_u8_one(rows: [&[u8]; 3], x: usize, width: usize) -> u16 {
    let [up, cur, dn] = rows;
    let vs = |c: usize| up[c] as u32 + 2 * cur[c] as u32 + dn[c] as u32;
    let l = mirror(x as isize - 1, width);
    let r = mirror(x as isize + 1, width);
    (vs(l) + 2 * vs(x) + vs(r)) as u16
}

/// [`bayer_luma_u8_row`] for output columns `base .. base + dst.len()` whose neighbours all lie
/// in the frame (`base >= 1`, `base + dst.len() < width`): no mirror, so the leaves' loop shape.
pub fn bayer_luma_u8_interior(rows: [&[u8]; 3], base: usize, dst: &mut [u16]) {
    let m = dst.len();
    let [up, cur, dn] = rows;
    // Nine slices of the three rows: the left, centre and right neighbour of each output.
    fn at(row: &[u8], start: usize, m: usize) -> &[u8] {
        &row[start..][..m]
    }
    let (ul, uc, ur) = (at(up, base - 1, m), at(up, base, m), at(up, base + 1, m));
    let (cl, cc, cr) = (at(cur, base - 1, m), at(cur, base, m), at(cur, base + 1, m));
    let (dl, dc, dr) = (at(dn, base - 1, m), at(dn, base, m), at(dn, base + 1, m));
    for (i, o) in dst.iter_mut().enumerate() {
        let left = ul[i] as u32 + 2 * cl[i] as u32 + dl[i] as u32;
        let centre = uc[i] as u32 + 2 * cc[i] as u32 + dc[i] as u32;
        let right = ur[i] as u32 + 2 * cr[i] as u32 + dr[i] as u32;
        *o = (left + 2 * centre + right) as u16;
    }
}

/// The weighted byte sums of [`bayer_luma_u8_row`] for output columns `x0 .. x0 + n`, each passed
/// to `put(i, sum)`: the mirrored edge columns one by one, the interior in slices.
#[inline(always)]
fn bayer_each(
    rows: [&[u8]; 3],
    x0: usize,
    n: usize,
    width: usize,
    mut put: impl FnMut(usize, u16),
) {
    // Columns whose neighbours lie in the frame, without a mirror: the rest are one by one.
    let lo = usize::from(x0 == 0).min(n);
    let hi = if x0 + n == width {
        n.saturating_sub(1).max(lo)
    } else {
        n
    };
    for i in (0..lo).chain(hi..n) {
        put(i, bayer_luma_u8_one(rows, x0 + i, width));
    }
    let m = hi - lo;
    if m == 0 {
        return;
    }
    let base = x0 + lo;
    let [up, cur, dn] = rows;
    fn at(row: &[u8], start: usize, m: usize) -> &[u8] {
        &row[start..][..m]
    }
    let (ul, uc, ur) = (at(up, base - 1, m), at(up, base, m), at(up, base + 1, m));
    let (cl, cc, cr) = (at(cur, base - 1, m), at(cur, base, m), at(cur, base + 1, m));
    let (dl, dc, dr) = (at(dn, base - 1, m), at(dn, base, m), at(dn, base + 1, m));
    for i in 0..m {
        let left = ul[i] as u32 + 2 * cl[i] as u32 + dl[i] as u32;
        let centre = uc[i] as u32 + 2 * cc[i] as u32 + dc[i] as u32;
        let right = ur[i] as u32 + 2 * cr[i] as u32 + dr[i] as u32;
        put(lo + i, (left + 2 * centre + right) as u16);
    }
}

/// [`bayer_luma_row`] of samples that are 16 times a byte (8-bit packing, unit gains, zero black
/// level, no lens shading): the same values, straight from the bytes. `rows` are the frame's
/// rows above, at and below the output row, `width` bytes each; output `i` is mosaic column
/// `x0 + i`, and columns outside the frame mirror. Each output is the weighted sum of the bytes
/// (weights total 16), which is exactly the 12-bit result: `(16 S + 8) >> 4 = S`.
pub fn bayer_luma_u8_row(rows: [&[u8]; 3], x0: usize, dst: &mut [u16], n: usize, width: usize) {
    let dst = &mut dst[..n];
    bayer_each(rows, x0, n, width, |i, v| dst[i] = v);
}

/// [`bayer_luma_u8_row`] followed by the tone table, in one pass: `table[S]` for each sum `S`
/// (at most 4080, so the 4096-entry table covers it). The same value as the 12-bit path's
/// `lut_row` of the luma row.
pub fn bayer_tone_u8_row(
    rows: [&[u8]; 3],
    x0: usize,
    dst: &mut [u8],
    n: usize,
    width: usize,
    table: &[u8; 4096],
) {
    let dst = &mut dst[..n];
    bayer_each(rows, x0, n, width, |i, v| dst[i] = table[v as usize]);
}

/// [`quad_luma_row`] of samples that are 16 times a byte: `4 V` for the byte sum `V` of each
/// quad, which is the 12-bit mean `(16 V + 2) >> 2`. `top` and `bottom` hold `2 * width` bytes.
pub fn quad_luma_u8_row(top: &[u8], bottom: &[u8], dst: &mut [u16], width: usize) {
    for (i, d) in dst[..width].iter_mut().enumerate() {
        *d = quad_sum(top, bottom, i) * 4;
    }
}

/// [`quad_luma_u8_row`] followed by the tone table: `table[4 V]` per quad, the same value as
/// `lut_row` of the 12-bit quad luma (`4 V` is at most 4080).
pub fn quad_tone_u8_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    table: &[u8; 4096],
) {
    for (i, d) in dst[..width].iter_mut().enumerate() {
        *d = table[(quad_sum(top, bottom, i) * 4) as usize];
    }
}

/// The byte sum `V` of quad `i` (columns `2 i`, `2 i + 1` of two rows).
#[inline(always)]
fn quad_sum(top: &[u8], bottom: &[u8], i: usize) -> u16 {
    top[2 * i] as u16 + top[2 * i + 1] as u16 + bottom[2 * i] as u16 + bottom[2 * i + 1] as u16
}

/// One RGB pixel per 2x2 quad of rows `top` and `bottom` (`2 * width` samples each): the red
/// and blue samples, and the rounded mean of the two greens.
pub fn quad_rgb_row(
    top: &[u16],
    bottom: &[u16],
    out: [&mut [u16]; 3],
    width: usize,
    pattern: CfaOrder,
) {
    let [r, g, b] = out;
    for i in 0..width {
        let q = [top[2 * i], top[2 * i + 1], bottom[2 * i], bottom[2 * i + 1]];
        let (rv, gv, bv) = quad_colours(q, pattern);
        r[i] = rv;
        g[i] = gv;
        b[i] = bv;
    }
}

/// R, mean G and B of a quad `[top-left, top-right, bottom-left, bottom-right]`.
#[inline(always)]
pub fn quad_colours(q: [u16; 4], pattern: CfaOrder) -> (u16, u16, u16) {
    let avg = |a: u16, b: u16| ((a as u32 + b as u32 + 1) >> 1) as u16;
    match pattern {
        CfaOrder::Rggb => (q[0], avg(q[1], q[2]), q[3]),
        CfaOrder::Bggr => (q[3], avg(q[1], q[2]), q[0]),
        CfaOrder::Grbg => (q[1], avg(q[0], q[3]), q[2]),
        CfaOrder::Gbrg => (q[2], avg(q[0], q[3]), q[1]),
    }
}

/// Half-resolution luma: the rounded mean of each quad, `(R + 2G + B) / 4`.
pub fn quad_luma_row(top: &[u16], bottom: &[u16], dst: &mut [u16], width: usize) {
    for (i, d) in dst[..width].iter_mut().enumerate() {
        let s = top[2 * i] as u32
            + top[2 * i + 1] as u32
            + bottom[2 * i] as u32
            + bottom[2 * i + 1] as u32;
        *d = ((s + 2) >> 2) as u16;
    }
}

/// One colour-matrix term: `round(x c / 4096)` as the rounding high-half multiply
/// `(8x c + 2^14) >> 15` (x86 `pmulhrsw`, NEON `sqrdmulh`).
#[inline(always)]
pub fn ccm_term(x: u16, c: i16) -> i16 {
    ((((x as i32) << 3) * c as i32 + (1 << 14)) >> 15) as i16
}

/// Colour correction in place with a Q12 matrix (coefficients within ±4, so no term
/// overflows): `out_k = clamp(t(R, m[3k]) +sat t(G, m[3k+1]) +sat t(B, m[3k+2]), 0, 4095)` with
/// [`ccm_term`] and 16-bit saturating adds, on 12-bit inputs.
pub fn ccm_row(planes: [&mut [u16]; 3], m: &[i16; 9], width: usize) {
    let [r, g, b] = planes;
    for x in 0..width {
        let px = [r[x], g[x], b[x]];
        let out = |k: usize| {
            let s = ccm_term(px[0], m[3 * k])
                .saturating_add(ccm_term(px[1], m[3 * k + 1]))
                .saturating_add(ccm_term(px[2], m[3 * k + 2]));
            s.clamp(0, WORK_MAX as i16) as u16
        };
        let (a, c, e) = (out(0), out(1), out(2));
        r[x] = a;
        g[x] = c;
        b[x] = e;
    }
}

/// 12-bit to 8-bit by truncation (saturating, for out-of-range inputs).
pub fn narrow_row(src: &[u16], dst: &mut [u8], width: usize) {
    for (d, &s) in dst[..width].iter_mut().zip(&src[..width]) {
        *d = (s >> 4).min(255) as u8;
    }
}

/// 12-bit to 8-bit through a 4096-entry table (inputs clamped to 4095).
pub fn lut_row(src: &[u16], dst: &mut [u8], lut: &[u8; 4096], width: usize) {
    for (d, &s) in dst[..width].iter_mut().zip(&src[..width]) {
        *d = lut[s.min(WORK_MAX) as usize];
    }
}

/// Planar 8-bit R, G, B to packed RGB24.
pub fn interleave_rgb_row(planes: [&[u8]; 3], dst: &mut [u8], width: usize) {
    let [r, g, b] = planes;
    for (x, px) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .enumerate()
    {
        px[0] = r[x];
        px[1] = g[x];
        px[2] = b[x];
    }
}

/// Luma from planar 8-bit RGB: `min(((cr R + cg G + cb B + 128) >> 8) + offset, 255)`.
pub fn rgb_to_y_row(planes: [&[u8]; 3], dst: &mut [u8], width: usize, c: &YuvCoeffs) {
    let [r, g, b] = planes;
    for (x, d) in dst[..width].iter_mut().enumerate() {
        let s =
            c.y[0] as u32 * r[x] as u32 + c.y[1] as u32 * g[x] as u32 + c.y[2] as u32 * b[x] as u32;
        *d = (((s + 128) >> 8) + c.y_offset as u32).min(255) as u8;
    }
}

/// The rounded mean of a 2x2 block of one channel.
#[inline(always)]
fn mean4(top: &[u8], bottom: &[u8], i: usize) -> i32 {
    (top[2 * i] as i32
        + top[2 * i + 1] as i32
        + bottom[2 * i] as i32
        + bottom[2 * i + 1] as i32
        + 2)
        >> 2
}

/// One chroma component from a Q7 row of coefficients.
#[inline(always)]
pub fn chroma(k: &[i16; 3], r: i32, g: i32, b: i32) -> u8 {
    let s = k[0] as i32 * r + k[1] as i32 * g + k[2] as i32 * b;
    (128 + ((s + 64) >> 7)).clamp(0, 255) as u8
}

/// 4:2:0 chroma from two rows of planar 8-bit RGB (`2 * width` pixels each): each 2x2 block is
/// averaged, then converted. With `interleaved`, `u` receives `width` UV pairs (NV12) and `v`
/// is unused; otherwise `u` and `v` get `width` samples each.
pub fn rgb_to_uv_row(
    top: [&[u8]; 3],
    bottom: [&[u8]; 3],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
    interleaved: bool,
) {
    for i in 0..width {
        let r = mean4(top[0], bottom[0], i);
        let g = mean4(top[1], bottom[1], i);
        let b = mean4(top[2], bottom[2], i);
        let (cu, cv) = (chroma(&c.u, r, g, b), chroma(&c.v, r, g, b));
        if interleaved {
            u[2 * i] = cu;
            u[2 * i + 1] = cv;
        } else {
            u[i] = cu;
            v[i] = cv;
        }
    }
}

/// Fused 4:2:0 output for two planar 8-bit RGB rows (`width` even pixels per row):
/// [`rgb_to_y_row`] for both rows + [`rgb_to_uv_row`] in one pass.
#[allow(clippy::too_many_arguments)]
pub fn rgb8_pair_to_yuv420_rows(
    top: [&[u8]; 3],
    bottom: [&[u8]; 3],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
    interleaved: bool,
) {
    let [tr, tg, tb] = top;
    let [br, bg, bb] = bottom;
    for pair in 0..width / 2 {
        let mut rs = 0i32;
        let mut gs = 0i32;
        let mut bs = 0i32;
        for k in 0..2 {
            let x = 2 * pair + k;
            let (r0, g0, b0) = (tr[x] as u32, tg[x] as u32, tb[x] as u32);
            let s0 = c.y[0] as u32 * r0 + c.y[1] as u32 * g0 + c.y[2] as u32 * b0;
            y0[x] = (((s0 + 128) >> 8) + c.y_offset as u32).min(255) as u8;

            let (r1, g1, b1) = (br[x] as u32, bg[x] as u32, bb[x] as u32);
            let s1 = c.y[0] as u32 * r1 + c.y[1] as u32 * g1 + c.y[2] as u32 * b1;
            y1[x] = (((s1 + 128) >> 8) + c.y_offset as u32).min(255) as u8;

            rs += r0 as i32 + r1 as i32;
            gs += g0 as i32 + g1 as i32;
            bs += b0 as i32 + b1 as i32;
        }
        let (rm, gm, bm) = ((rs + 2) >> 2, (gs + 2) >> 2, (bs + 2) >> 2);
        let (cu, cv) = (chroma(&c.u, rm, gm, bm), chroma(&c.v, rm, gm, bm));
        if interleaved {
            u[2 * pair] = cu;
            u[2 * pair + 1] = cv;
        } else {
            u[pair] = cu;
            v[pair] = cv;
        }
    }
}

/// Fused half-scale 4:2:0 output for two quad rows (`width` even output pixels per row):
/// [`quad_rgb_row`] + [`narrow_row`] + [`rgb_to_y_row`] + [`rgb_to_uv_row`].
#[allow(clippy::too_many_arguments)]
pub fn quad_rgb_narrow_yuv_rows(
    top0: &[u16],
    bot0: &[u16],
    top1: &[u16],
    bot1: &[u16],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    c: &YuvCoeffs,
    interleaved: bool,
) {
    for pair in 0..width / 2 {
        let mut rs = 0i32;
        let mut gs = 0i32;
        let mut bs = 0i32;
        for k in 0..2 {
            let x = 2 * pair + k;
            let (r0, g0, b0) = quad_colours(
                [top0[2 * x], top0[2 * x + 1], bot0[2 * x], bot0[2 * x + 1]],
                pattern,
            );
            let (r0, g0, b0) = ((r0 >> 4).min(255), (g0 >> 4).min(255), (b0 >> 4).min(255));
            let s0 = c.y[0] as u32 * r0 as u32
                + c.y[1] as u32 * g0 as u32
                + c.y[2] as u32 * b0 as u32;
            y0[x] = (((s0 + 128) >> 8) + c.y_offset as u32).min(255) as u8;

            let (r1, g1, b1) = quad_colours(
                [top1[2 * x], top1[2 * x + 1], bot1[2 * x], bot1[2 * x + 1]],
                pattern,
            );
            let (r1, g1, b1) = ((r1 >> 4).min(255), (g1 >> 4).min(255), (b1 >> 4).min(255));
            let s1 = c.y[0] as u32 * r1 as u32
                + c.y[1] as u32 * g1 as u32
                + c.y[2] as u32 * b1 as u32;
            y1[x] = (((s1 + 128) >> 8) + c.y_offset as u32).min(255) as u8;

            rs += r0 as i32 + r1 as i32;
            gs += g0 as i32 + g1 as i32;
            bs += b0 as i32 + b1 as i32;
        }
        let (rm, gm, bm) = ((rs + 2) >> 2, (gs + 2) >> 2, (bs + 2) >> 2);
        let (cu, cv) = (chroma(&c.u, rm, gm, bm), chroma(&c.v, rm, gm, bm));
        if interleaved {
            u[2 * pair] = cu;
            u[2 * pair + 1] = cv;
        } else {
            u[pair] = cu;
            v[pair] = cv;
        }
    }
}

/// Fused full-scale bilinear demosaic + 4096-entry tone LUT + 4:2:0 YUV output for a pair of
/// rows (`rows` are the four consecutive padded mosaic rows covering row 0 `[r0,r1,r2]` and
/// row 1 `[r1,r2,r3]`, each holding `width + 2` samples).
#[allow(clippy::too_many_arguments)]
pub fn bilinear_lut_yuv420_rows(
    rows: [&[u16]; 4],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    kind0: RowKind,
    lut: &[u8; 4096],
    c: &YuvCoeffs,
    interleaved: bool,
) {
    let [r0, r1, r2, r3] = rows;
    let kind1 = RowKind {
        green_even: !kind0.green_even,
        x_is_red: !kind0.x_is_red,
    };
    let sample_rgb = |up: &[u16], cur: &[u16], dn: &[u16], kind: RowKind, x: usize| {
        let cc = cur[x + 1] as u32;
        let h = cur[x] as u32 + cur[x + 2] as u32;
        let vv = up[x + 1] as u32 + dn[x + 1] as u32;
        let (gv, xv, yv) = if kind.is_green(x) {
            (cc, (h + 1) >> 1, (vv + 1) >> 1)
        } else {
            let d = up[x] as u32 + up[x + 2] as u32 + dn[x] as u32 + dn[x + 2] as u32;
            ((h + vv + 2) >> 2, cc, (d + 2) >> 2)
        };
        let (rv, bv) = if kind.x_is_red { (xv, yv) } else { (yv, xv) };
        (
            lut[(rv as u16).min(WORK_MAX) as usize],
            lut[(gv as u16).min(WORK_MAX) as usize],
            lut[(bv as u16).min(WORK_MAX) as usize],
        )
    };
    for pair in 0..width / 2 {
        let mut rs = 0i32;
        let mut gs = 0i32;
        let mut bs = 0i32;
        for k in 0..2 {
            let x = 2 * pair + k;
            let (ra, ga, ba) = sample_rgb(r0, r1, r2, kind0, x);
            let s0 = c.y[0] as u32 * ra as u32
                + c.y[1] as u32 * ga as u32
                + c.y[2] as u32 * ba as u32;
            y0[x] = (((s0 + 128) >> 8) + c.y_offset as u32).min(255) as u8;

            let (rb, gb, bb) = sample_rgb(r1, r2, r3, kind1, x);
            let s1 = c.y[0] as u32 * rb as u32
                + c.y[1] as u32 * gb as u32
                + c.y[2] as u32 * bb as u32;
            y1[x] = (((s1 + 128) >> 8) + c.y_offset as u32).min(255) as u8;

            rs += ra as i32 + rb as i32;
            gs += ga as i32 + gb as i32;
            bs += ba as i32 + bb as i32;
        }
        let (rm, gm, bm) = ((rs + 2) >> 2, (gs + 2) >> 2, (bs + 2) >> 2);
        let (cu, cv) = (chroma(&c.u, rm, gm, bm), chroma(&c.v, rm, gm, bm));
        if interleaved {
            u[2 * pair] = cu;
            u[2 * pair + 1] = cv;
        } else {
            u[pair] = cu;
            v[pair] = cv;
        }
    }
}

/// Fused half-scale 4:2:0 output for two quad rows with a 4096-entry tone LUT (no CCM):
/// [`quad_rgb_row`] + [`lut_row`] + [`rgb_to_y_row`] + [`rgb_to_uv_row`].
#[allow(clippy::too_many_arguments)]
pub fn quad_rgb_lut_yuv_rows(
    top0: &[u16],
    bot0: &[u16],
    top1: &[u16],
    bot1: &[u16],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    lut: &[u8; 4096],
    c: &YuvCoeffs,
    interleaved: bool,
) {
    for pair in 0..width / 2 {
        let mut rs = 0i32;
        let mut gs = 0i32;
        let mut bs = 0i32;
        for k in 0..2 {
            let x = 2 * pair + k;
            let (r0, g0, b0) = quad_colours(
                [top0[2 * x], top0[2 * x + 1], bot0[2 * x], bot0[2 * x + 1]],
                pattern,
            );
            let (r0, g0, b0) = (
                lut[r0.min(WORK_MAX) as usize],
                lut[g0.min(WORK_MAX) as usize],
                lut[b0.min(WORK_MAX) as usize],
            );
            let s0 = c.y[0] as u32 * r0 as u32
                + c.y[1] as u32 * g0 as u32
                + c.y[2] as u32 * b0 as u32;
            y0[x] = (((s0 + 128) >> 8) + c.y_offset as u32).min(255) as u8;

            let (r1, g1, b1) = quad_colours(
                [top1[2 * x], top1[2 * x + 1], bot1[2 * x], bot1[2 * x + 1]],
                pattern,
            );
            let (r1, g1, b1) = (
                lut[r1.min(WORK_MAX) as usize],
                lut[g1.min(WORK_MAX) as usize],
                lut[b1.min(WORK_MAX) as usize],
            );
            let s1 = c.y[0] as u32 * r1 as u32
                + c.y[1] as u32 * g1 as u32
                + c.y[2] as u32 * b1 as u32;
            y1[x] = (((s1 + 128) >> 8) + c.y_offset as u32).min(255) as u8;

            rs += r0 as i32 + r1 as i32;
            gs += g0 as i32 + g1 as i32;
            bs += b0 as i32 + b1 as i32;
        }
        let (rm, gm, bm) = ((rs + 2) >> 2, (gs + 2) >> 2, (bs + 2) >> 2);
        let (cu, cv) = (chroma(&c.u, rm, gm, bm), chroma(&c.v, rm, gm, bm));
        if interleaved {
            u[2 * pair] = cu;
            u[2 * pair + 1] = cv;
        } else {
            u[pair] = cu;
            v[pair] = cv;
        }
    }
}

/// Sums over quads (R, G, B rows of `width`): `[R, G, B, count]` of the quads whose channels
/// are all below `sat`, and the sum of every quad's luma `(R + 2G + B + 2) >> 2`.
pub fn zone_sums(rgb: [&[u16]; 3], width: usize, sat: u16) -> [u32; 5] {
    let mut s = [0u32; 5];
    let [r, g, b] = rgb.map(|p| &p[..width]);
    for ((&r, &g), &b) in r.iter().zip(g).zip(b) {
        let (r, g, b) = (r as u32, g as u32, b as u32);
        let keep = (r.max(g).max(b) < sat as u32) as u32;
        s[0] += r * keep;
        s[1] += g * keep;
        s[2] += b * keep;
        s[3] += keep;
        s[4] += (r + 2 * g + b + 2) >> 2;
    }
    s
}

/// Fused [`zone_sums`] + [`luma_bins_row`]: loads each quad once and computes luma once.
pub fn zone_sums_and_bins(
    rgb: [&[u16]; 3],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> [u32; 5] {
    let mut s = [0u32; 5];
    let bins = bins as u32;
    let [r, g, b] = rgb.map(|p| &p[..width]);
    for (((&r, &g), &b), d) in r.iter().zip(g).zip(b).zip(&mut dst_bins[..width]) {
        let (r, g, b) = (r as u32, g as u32, b as u32);
        let keep = (r.max(g).max(b) < sat as u32) as u32;
        s[0] += r * keep;
        s[1] += g * keep;
        s[2] += b * keep;
        s[3] += keep;
        let y = (r + 2 * g + b + 2) >> 2;
        s[4] += y;
        *d = ((y * bins) >> 12) as u16;
    }
    s
}

/// Histogram bins of quad luma: `((R + 2G + B + 2) >> 2) * bins >> 12` for 12-bit R, G, B
/// rows of `width` quads (`bins` at most 4096).
pub fn luma_bins_row(rgb: [&[u16]; 3], dst: &mut [u16], bins: u16, width: usize) {
    let [r, g, b] = rgb.map(|p| &p[..width]);
    for (i, d) in dst[..width].iter_mut().enumerate() {
        let y = (r[i] as u32 + 2 * g[i] as u32 + b[i] as u32 + 2) >> 2;
        *d = ((y * bins as u32) >> 12) as u16;
    }
}

/// Sums over monochrome quads (`luma` of `width` 12-bit samples): `[kept_sum, count, luma_sum]`,
/// counting samples strictly below `sat`.
pub fn mono_zone_sums(luma: &[u16], width: usize, sat: u16) -> [u32; 3] {
    let mut s = [0u32; 3];
    for &y in &luma[..width] {
        let y32 = y as u32;
        let keep = (y32 < sat as u32) as u32;
        s[0] += y32 * keep;
        s[1] += keep;
        s[2] += y32;
    }
    s
}

/// Fused [`mono_zone_sums`] + [`mono_luma_bins_row`]: loads `luma` once.
pub fn mono_zone_sums_and_bins(
    luma: &[u16],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> [u32; 3] {
    let mut s = [0u32; 3];
    let bins = bins as u32;
    for (&y, d) in luma[..width].iter().zip(&mut dst_bins[..width]) {
        let y32 = y as u32;
        let keep = (y32 < sat as u32) as u32;
        s[0] += y32 * keep;
        s[1] += keep;
        s[2] += y32;
        *d = ((y32 * bins) >> 12) as u16;
    }
    s
}

/// Histogram bins of monochrome quad luma: `(y * bins) >> 12` for 12-bit samples (`bins <= 4096`).
pub fn mono_luma_bins_row(luma: &[u16], dst: &mut [u16], bins: u16, width: usize) {
    let bins = bins as u32;
    for (d, &y) in dst[..width].iter_mut().zip(&luma[..width]) {
        *d = ((y as u32 * bins) >> 12) as u16;
    }
}

/// Q15 vertical linear interpolation of lens-shading gain rows:
/// `a[i] + (((b[i] - a[i]) * f_q15) >> 15)` for `f_q15 <= 32767`.
pub fn lsc_lerp_row(a: &[u16], b: &[u16], dst: &mut [u16], f_q15: u16, width: usize) {
    let f = f_q15 as i32;
    for ((d, &a), &b) in dst[..width].iter_mut().zip(&a[..width]).zip(&b[..width]) {
        *d = (a as i32 + (((b as i32 - a as i32) * f) >> 15)) as u16;
    }
}
