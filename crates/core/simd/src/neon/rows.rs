//! NEON row kernels. Each processes whole blocks of pixels from the start of the row and
//! returns how many pixels it wrote; slices must hold `width` pixels.

use core::arch::aarch64::*;

/// Reverse the 16 bytes of `v`.
#[inline(always)]
unsafe fn rev_u8x16(v: uint8x16_t) -> uint8x16_t {
    // SAFETY: NEON is part of the AArch64 baseline, and the rows are sized for `width` pixels.
    unsafe {
        let r = vrev64q_u8(v);
        vextq_u8::<8>(r, r)
    }
}

/// # Safety
/// NEON must be available (always on AArch64); `src` and `dst` hold `width` 3-byte pixels.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn swap_rb24(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let blocks = width / 16;
    for i in 0..blocks {
        // SAFETY: block `i` covers pixels 16i..16i+16, inside both rows.
        unsafe {
            let v = vld3q_u8(src.as_ptr().add(i * 48));
            vst3q_u8(dst.as_mut_ptr().add(i * 48), uint8x16x3_t(v.2, v.1, v.0));
        }
    }
    blocks * 16
}

/// # Safety
/// As [`swap_rb24`], with 4-byte pixels in both rows.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn swap_rb32(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let blocks = width / 16;
    for i in 0..blocks {
        // SAFETY: 16 pixels of each row.
        unsafe {
            let v = vld4q_u8(src.as_ptr().add(i * 64));
            vst4q_u8(
                dst.as_mut_ptr().add(i * 64),
                uint8x16x4_t(v.2, v.1, v.0, v.3),
            );
        }
    }
    blocks * 16
}

/// # Safety
/// As [`swap_rb24`]; `src` holds `width` 4-byte pixels.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn x32_to_rgb24(src: &[u8], dst: &mut [u8], width: usize, swap: bool) -> usize {
    let blocks = width / 16;
    for i in 0..blocks {
        // SAFETY: 16 pixels of each row.
        unsafe {
            let v = vld4q_u8(src.as_ptr().add(i * 64));
            let rgb = if swap {
                uint8x16x3_t(v.2, v.1, v.0)
            } else {
                uint8x16x3_t(v.0, v.1, v.2)
            };
            vst3q_u8(dst.as_mut_ptr().add(i * 48), rgb);
        }
    }
    blocks * 16
}

/// # Safety
/// As [`swap_rb24`]; `src` holds `width` pixels of `layout`, `dst` `width` bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn rgb_to_luma(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    layout: super::super::ColorLayout,
) -> usize {
    use super::super::ColorLayout::*;
    let blocks = width / 16;
    let bpp = layout.bytes_per_pixel();
    for i in 0..blocks {
        // SAFETY: 16 pixels of each row. 77 + 150 + 29 = 256, so the sums fit 16 bits.
        unsafe {
            let p = src.as_ptr().add(i * 16 * bpp);
            let (r, g, b) = match layout {
                Rgb24 => {
                    let v = vld3q_u8(p);
                    (v.0, v.1, v.2)
                }
                Bgr24 => {
                    let v = vld3q_u8(p);
                    (v.2, v.1, v.0)
                }
                Rgba32 => {
                    let v = vld4q_u8(p);
                    (v.0, v.1, v.2)
                }
                Bgra32 => {
                    let v = vld4q_u8(p);
                    (v.2, v.1, v.0)
                }
            };
            let (wr, wg, wb) = (vdup_n_u8(77), vdup_n_u8(150), vdup_n_u8(29));
            let lo = vmlal_u8(
                vmlal_u8(vmull_u8(vget_low_u8(r), wr), vget_low_u8(g), wg),
                vget_low_u8(b),
                wb,
            );
            let hi = vmlal_u8(
                vmlal_u8(vmull_u8(vget_high_u8(r), wr), vget_high_u8(g), wg),
                vget_high_u8(b),
                wb,
            );
            vst1q_u8(
                dst.as_mut_ptr().add(i * 16),
                vcombine_u8(vshrn_n_u16::<8>(lo), vshrn_n_u16::<8>(hi)),
            );
        }
    }
    blocks * 16
}

/// # Safety
/// As [`swap_rb24`]; `src` holds `width` 3-byte pixels, `dst` `width` 4-byte pixels.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn rgb24_to_rgba(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let blocks = width / 16;
    for i in 0..blocks {
        // SAFETY: 16 pixels of each row.
        unsafe {
            let v = vld3q_u8(src.as_ptr().add(i * 48));
            vst4q_u8(
                dst.as_mut_ptr().add(i * 64),
                uint8x16x4_t(v.0, v.1, v.2, vdupq_n_u8(255)),
            );
        }
    }
    blocks * 16
}

/// # Safety
/// As [`swap_rb24`]; `src` holds `width` bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn gray8_to_rgb24(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let blocks = width / 16;
    for i in 0..blocks {
        // SAFETY: 16 pixels of each row.
        unsafe {
            let g = vld1q_u8(src.as_ptr().add(i * 16));
            vst3q_u8(dst.as_mut_ptr().add(i * 48), uint8x16x3_t(g, g, g));
        }
    }
    blocks * 16
}

/// # Safety
/// As [`swap_rb24`]; `src` holds `width` 2-byte pixels.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn gray16le_to_rgb24(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let blocks = width / 16;
    for i in 0..blocks {
        // SAFETY: 16 pixels of each row; `.1` holds the high (odd) bytes.
        unsafe {
            let g = vld2q_u8(src.as_ptr().add(i * 32)).1;
            vst3q_u8(dst.as_mut_ptr().add(i * 48), uint8x16x3_t(g, g, g));
        }
    }
    blocks * 16
}

/// # Safety
/// As [`swap_rb24`]; `src` holds `width` 6-byte pixels.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn rgb48le_to_rgb24(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    swap: bool,
) -> usize {
    let blocks = width / 16;
    for i in 0..blocks {
        // SAFETY: 16 pixels (96 source bytes) of each row. The odd bytes of the three 32-byte
        // loads are the channels' high bytes, already in RGB24 order.
        unsafe {
            let p = src.as_ptr().add(i * 96);
            let hi = [vld2q_u8(p).1, vld2q_u8(p.add(32)).1, vld2q_u8(p.add(64)).1];
            let out = dst.as_mut_ptr().add(i * 48);
            if swap {
                let mut rgb = [0u8; 48];
                vst1q_u8_x3(rgb.as_mut_ptr(), uint8x16x3_t(hi[0], hi[1], hi[2]));
                let v = vld3q_u8(rgb.as_ptr());
                vst3q_u8(out, uint8x16x3_t(v.2, v.1, v.0));
            } else {
                vst1q_u8_x3(out, uint8x16x3_t(hi[0], hi[1], hi[2]));
            }
        }
    }
    blocks * 16
}

/// # Safety
/// As [`swap_rb24`]; `src` holds `width` 2-byte pixels.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn yuyv_luma(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let blocks = width / 16;
    for i in 0..blocks {
        // SAFETY: 16 pixels of each row.
        unsafe {
            let yuv = vld2q_u8(src.as_ptr().add(i * 32));
            vst1q_u8(dst.as_mut_ptr().add(i * 16), yuv.0);
        }
    }
    blocks * 16
}

/// # Safety
/// As [`swap_rb24`]; `a` and `b` hold `width` 2-byte pixels, `dst` `width` bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn yuyv_chroma(a: &[u8], b: &[u8], dst: &mut [u8], width: usize) -> usize {
    let blocks = width / 16;
    for i in 0..blocks {
        // SAFETY: 16 pixels of each row; `vrhaddq` is (x + y + 1) >> 1 of the odd bytes.
        unsafe {
            let x = vld2q_u8(a.as_ptr().add(i * 32));
            let y = vld2q_u8(b.as_ptr().add(i * 32));
            vst1q_u8(dst.as_mut_ptr().add(i * 16), vrhaddq_u8(x.1, y.1));
        }
    }
    blocks * 16
}

/// How far ahead [`box2`] prefetches each source row. On a Cortex-A76 at 1280x800: 512 B
/// gives 0.110-0.114 ms, 1-2 KB 0.090-0.097 ms, 8 KB 0.116-0.128 ms.
const BOX2_PREFETCH: usize = 1024;

/// # Safety
/// As [`swap_rb24`]; `top` and `bottom` hold `2 * width` bytes, `dst` `width`.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn box2(top: &[u8], bottom: &[u8], dst: &mut [u8], width: usize) -> usize {
    let blocks = width / 16;
    for i in 0..blocks {
        // SAFETY: 32 input bytes of each row, 16 outputs. Pairwise sums of the top row plus the
        // bottom row's, then (sum + 2) >> 2.
        unsafe {
            let (t, b) = (top.as_ptr().add(i * 32), bottom.as_ptr().add(i * 32));
            // The loop is memory-bound and the A76's prefetcher does not keep two interleaved
            // row streams ahead: one streaming hint per row, BOX2_PREFETCH bytes ahead (1 KB
            // measured best on a Cortex-A76: 0.093 ms against 0.145 for 1280x800 -> 640x400). A
            // hint reads nothing architecturally, and an address past the row or the buffer
            // does not fault.
            core::arch::asm!(
                "prfm pldl1strm, [{t}]",
                "prfm pldl1strm, [{b}]",
                t = in(reg) t.wrapping_add(BOX2_PREFETCH),
                b = in(reg) b.wrapping_add(BOX2_PREFETCH),
                options(nostack, readonly, preserves_flags),
            );
            let s0 = vpadalq_u8(vpaddlq_u8(vld1q_u8(t)), vld1q_u8(b));
            let s1 = vpadalq_u8(vpaddlq_u8(vld1q_u8(t.add(16))), vld1q_u8(b.add(16)));
            vst1q_u8(
                dst.as_mut_ptr().add(i * 16),
                vcombine_u8(vrshrn_n_u16::<2>(s0), vrshrn_n_u16::<2>(s1)),
            );
        }
    }
    blocks * 16
}

/// # Safety
/// As [`swap_rb24`]; `top` and `bottom` hold `4 * pairs` bytes, `dst` `2 * pairs` bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn box2_uv(top: &[u8], bottom: &[u8], dst: &mut [u8], pairs: usize) -> usize {
    let blocks = pairs / 16;
    for i in 0..blocks {
        // SAFETY: 64 input bytes (32 interleaved UV pairs) of each row -> 32 output bytes (16 UV
        // pairs). `vld2q_u8` separates U and V; pairwise widening sums + `(sum + 2) >> 2` match
        // the scalar oracle bit-for-bit.
        unsafe {
            let (t, b) = (top.as_ptr().add(i * 64), bottom.as_ptr().add(i * 64));
            core::arch::asm!(
                "prfm pldl1strm, [{t}]",
                "prfm pldl1strm, [{b}]",
                t = in(reg) t.wrapping_add(BOX2_PREFETCH),
                b = in(reg) b.wrapping_add(BOX2_PREFETCH),
                options(nostack, readonly, preserves_flags),
            );
            let t0 = vld2q_u8(t);
            let b0 = vld2q_u8(b);
            let u0 = vpadalq_u8(vpaddlq_u8(t0.0), b0.0);
            let v0 = vpadalq_u8(vpaddlq_u8(t0.1), b0.1);
            let t1 = vld2q_u8(t.add(32));
            let b1 = vld2q_u8(b.add(32));
            let u1 = vpadalq_u8(vpaddlq_u8(t1.0), b1.0);
            let v1 = vpadalq_u8(vpaddlq_u8(t1.1), b1.1);
            let u = vcombine_u8(vrshrn_n_u16::<2>(u0), vrshrn_n_u16::<2>(u1));
            let v = vcombine_u8(vrshrn_n_u16::<2>(v0), vrshrn_n_u16::<2>(v1));
            vst2q_u8(dst.as_mut_ptr().add(i * 32), uint8x16x2_t(u, v));
        }
    }
    blocks * 16
}

/// 2x2 box average of two interleaved UV rows straight into separate `u_dst` and `v_dst` planes
/// (avoids re-interleaving with `vst2q_u8` when the consumer wants planar Cb/Cr).
///
/// # Safety
/// NEON must be available (always on AArch64); `top` and `bottom` hold `4 * pairs` bytes,
/// `u_dst` and `v_dst` each hold `pairs` bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn box2_uv_planar(
    top: &[u8],
    bottom: &[u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) -> usize {
    let blocks = pairs / 16;
    for i in 0..blocks {
        // SAFETY: 64 input bytes (32 interleaved UV pairs) of each row -> 16 bytes each of `u_dst`
        // and `v_dst`.
        unsafe {
            let (t, b) = (top.as_ptr().add(i * 64), bottom.as_ptr().add(i * 64));
            core::arch::asm!(
                "prfm pldl1strm, [{t}]",
                "prfm pldl1strm, [{b}]",
                t = in(reg) t.wrapping_add(BOX2_PREFETCH),
                b = in(reg) b.wrapping_add(BOX2_PREFETCH),
                options(nostack, readonly, preserves_flags),
            );
            let t0 = vld2q_u8(t);
            let b0 = vld2q_u8(b);
            let u0 = vpadalq_u8(vpaddlq_u8(t0.0), b0.0);
            let v0 = vpadalq_u8(vpaddlq_u8(t0.1), b0.1);
            let t1 = vld2q_u8(t.add(32));
            let b1 = vld2q_u8(b.add(32));
            let u1 = vpadalq_u8(vpaddlq_u8(t1.0), b1.0);
            let v1 = vpadalq_u8(vpaddlq_u8(t1.1), b1.1);
            let u = vcombine_u8(vrshrn_n_u16::<2>(u0), vrshrn_n_u16::<2>(u1));
            let v = vcombine_u8(vrshrn_n_u16::<2>(v0), vrshrn_n_u16::<2>(v1));
            vst1q_u8(u_dst.as_mut_ptr().add(i * 16), u);
            vst1q_u8(v_dst.as_mut_ptr().add(i * 16), v);
        }
    }
    blocks * 16
}

/// 2x2 box average of even (Y) bytes across two YUYV rows (`4 * width` bytes each) directly into
/// `dst[..width]`.
///
/// # Safety
/// NEON must be available (always on AArch64); `top` and `bottom` hold `4 * width` bytes, `dst`
/// holds `width` bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn yuyv_box2_luma(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
) -> usize {
    let blocks = width / 16;
    for i in 0..blocks {
        // SAFETY: 64 bytes (32 YUYV pixels) of each row -> 16 output Y bytes. `vld2q_u8` isolates
        // even Y bytes in `.0`; pairwise widening sum + `(sum + 2) >> 2` matches scalar rounding.
        unsafe {
            let (t, b) = (top.as_ptr().add(i * 64), bottom.as_ptr().add(i * 64));
            core::arch::asm!(
                "prfm pldl1strm, [{t}]",
                "prfm pldl1strm, [{b}]",
                t = in(reg) t.wrapping_add(BOX2_PREFETCH),
                b = in(reg) b.wrapping_add(BOX2_PREFETCH),
                options(nostack, readonly, preserves_flags),
            );
            let t0 = vld2q_u8(t);
            let b0 = vld2q_u8(b);
            let s0 = vpadalq_u8(vpaddlq_u8(t0.0), b0.0);
            let t1 = vld2q_u8(t.add(32));
            let b1 = vld2q_u8(b.add(32));
            let s1 = vpadalq_u8(vpaddlq_u8(t1.0), b1.0);
            vst1q_u8(
                dst.as_mut_ptr().add(i * 16),
                vcombine_u8(vrshrn_n_u16::<2>(s0), vrshrn_n_u16::<2>(s1)),
            );
        }
    }
    blocks * 16
}

/// 4-row x 2-macropixel chroma box average across four YUYV rows (`8 * pairs` bytes each) into
/// `u_dst[..pairs]` and `v_dst[..pairs]`.
///
/// # Safety
/// NEON must be available (always on AArch64); each input row holds `8 * pairs` bytes, `u_dst`
/// and `v_dst` hold `pairs` bytes.
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn yuyv_box2_chroma(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) -> usize {
    let blocks = pairs / 16;
    for i in 0..blocks {
        // SAFETY: 128 bytes (16 8-byte chroma blocks) of each row -> 16 bytes each of `u_dst` and
        // `v_dst`. `vld4q_u8` separates Y0 (.0), U (.1), Y1 (.2), V (.3); summing pairs gives 8-way
        // sums rounded by `vrshrn_n_u16::<3>`.
        unsafe {
            let off = i * 128;
            let (p0, p1, p2, p3) = (
                r0.as_ptr().add(off),
                r1.as_ptr().add(off),
                r2.as_ptr().add(off),
                r3.as_ptr().add(off),
            );
            let half = |d: usize| {
                let a0 = vld4q_u8(p0.add(d));
                let a1 = vld4q_u8(p1.add(d));
                let a2 = vld4q_u8(p2.add(d));
                let a3 = vld4q_u8(p3.add(d));
                let u = vpadalq_u8(vpadalq_u8(vpadalq_u8(vpaddlq_u8(a0.1), a1.1), a2.1), a3.1);
                let v = vpadalq_u8(vpadalq_u8(vpadalq_u8(vpaddlq_u8(a0.3), a1.3), a2.3), a3.3);
                (vrshrn_n_u16::<3>(u), vrshrn_n_u16::<3>(v))
            };
            let (u0, v0) = half(0);
            let (u1, v1) = half(64);
            vst1q_u8(u_dst.as_mut_ptr().add(i * 16), vcombine_u8(u0, u1));
            vst1q_u8(v_dst.as_mut_ptr().add(i * 16), vcombine_u8(v0, v1));
        }
    }
    blocks * 16
}

/// Deinterleaves `pairs` `(U, V)` pairs (`2 * pairs` bytes) into `u` and `v` via `vld2q_u8`.
///
/// # Safety
/// NEON must be available (always on AArch64); `src` holds `2 * pairs` bytes and `u`/`v` each hold
/// `pairs` bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn deinterleave_uv(
    src: &[u8],
    u: &mut [u8],
    v: &mut [u8],
    pairs: usize,
) -> usize {
    let blocks = pairs / 16;
    for i in 0..blocks {
        // SAFETY: block `i` covers 16 pairs (32 bytes of `src`, 16 bytes each of `u` and `v`).
        unsafe {
            let uv = vld2q_u8(src.as_ptr().add(i * 32));
            vst1q_u8(u.as_mut_ptr().add(i * 16), uv.0);
            vst1q_u8(v.as_mut_ptr().add(i * 16), uv.1);
        }
    }
    blocks * 16
}

/// Reverse whole blocks from the start of the source row into the end of `dst`; returns the
/// source pixels done.
///
/// # Safety
/// As [`swap_rb24`]; both rows hold `width` pixels of `bpp` bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn reverse(src: &[u8], dst: &mut [u8], width: usize, bpp: usize) -> usize {
    let blocks = width / 16;
    let (s, d) = (src.as_ptr(), dst.as_mut_ptr());
    // Source block `i` (pixels 16i..16i+16) lands at destination pixels width-16(i+1).. .
    let out = |i: usize| (width - 16 * (i + 1)) * bpp;
    for i in 0..blocks {
        // SAFETY: 16 pixels of each row; the destination block is inside the row.
        unsafe {
            match bpp {
                1 => vst1q_u8(d.add(out(i)), rev_u8x16(vld1q_u8(s.add(i * 16)))),
                2 => {
                    let v = vld2q_u8(s.add(i * 32));
                    vst2q_u8(d.add(out(i)), uint8x16x2_t(rev_u8x16(v.0), rev_u8x16(v.1)));
                }
                3 => {
                    let v = vld3q_u8(s.add(i * 48));
                    let r = uint8x16x3_t(rev_u8x16(v.0), rev_u8x16(v.1), rev_u8x16(v.2));
                    vst3q_u8(d.add(out(i)), r);
                }
                _ => {
                    let v = vld4q_u8(s.add(i * 64));
                    let r = uint8x16x4_t(
                        rev_u8x16(v.0),
                        rev_u8x16(v.1),
                        rev_u8x16(v.2),
                        rev_u8x16(v.3),
                    );
                    vst4q_u8(d.add(out(i)), r);
                }
            }
        }
    }
    blocks * 16
}

/// # Safety
/// NEON must be available (always on AArch64); `r0`/`r1` hold `pairs * 4` bytes,
/// `y0_dst`/`y1_dst` hold `pairs * 2` bytes, `u_dst`/`v_dst` hold `pairs` bytes.
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn yuyv_to_i420_pair(
    r0: &[u8],
    r1: &[u8],
    y0_dst: &mut [u8],
    y1_dst: &mut [u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) -> usize {
    let blocks = pairs / 16;
    for i in 0..blocks {
        // SAFETY: 64 bytes of `r0`/`r1` -> 32 bytes each of `y0_dst`/`y1_dst`, 16 bytes each of `u_dst`/`v_dst`.
        unsafe {
            let off = i * 64;
            let q0 = vld4q_u8(r0.as_ptr().add(off));
            let q1 = vld4q_u8(r1.as_ptr().add(off));
            vst2q_u8(y0_dst.as_mut_ptr().add(i * 32), uint8x16x2_t(q0.0, q0.2));
            vst2q_u8(y1_dst.as_mut_ptr().add(i * 32), uint8x16x2_t(q1.0, q1.2));
            vst1q_u8(u_dst.as_mut_ptr().add(i * 16), vrhaddq_u8(q0.1, q1.1));
            vst1q_u8(v_dst.as_mut_ptr().add(i * 16), vrhaddq_u8(q0.3, q1.3));
        }
    }
    blocks * 16
}

/// Fused 4-row YUYV 2x2 box downscale directly to two I420 luma rows (`2 * pairs` bytes each)
/// and one U/V chroma row (`pairs` bytes each), reading each input row once.
///
/// # Safety
/// NEON must be available (always on AArch64); each input row holds `pairs * 8` bytes,
/// `y0_dst`/`y1_dst` hold `pairs * 2` bytes, `u_dst`/`v_dst` hold `pairs` bytes.
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn yuyv_box2_i420_quad(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    y0_dst: &mut [u8],
    y1_dst: &mut [u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) -> usize {
    let blocks = pairs / 8;
    for i in 0..blocks {
        // SAFETY: 64 bytes (8 8-byte chroma blocks = 16 output Y pixels) of each row.
        unsafe {
            let off = i * 64;
            let a0 = vld4q_u8(r0.as_ptr().add(off));
            let a1 = vld4q_u8(r1.as_ptr().add(off));
            let a2 = vld4q_u8(r2.as_ptr().add(off));
            let a3 = vld4q_u8(r3.as_ptr().add(off));

            let luma_pair = |x: uint8x16x4_t, y: uint8x16x4_t| {
                let lo = vaddq_u16(
                    vaddl_u8(vget_low_u8(x.0), vget_low_u8(x.2)),
                    vaddl_u8(vget_low_u8(y.0), vget_low_u8(y.2)),
                );
                let hi = vaddq_u16(
                    vaddl_u8(vget_high_u8(x.0), vget_high_u8(x.2)),
                    vaddl_u8(vget_high_u8(y.0), vget_high_u8(y.2)),
                );
                vcombine_u8(vrshrn_n_u16::<2>(lo), vrshrn_n_u16::<2>(hi))
            };

            vst1q_u8(y0_dst.as_mut_ptr().add(i * 16), luma_pair(a0, a1));
            vst1q_u8(y1_dst.as_mut_ptr().add(i * 16), luma_pair(a2, a3));

            let u = vpadalq_u8(vpadalq_u8(vpadalq_u8(vpaddlq_u8(a0.1), a1.1), a2.1), a3.1);
            let v = vpadalq_u8(vpadalq_u8(vpadalq_u8(vpaddlq_u8(a0.3), a1.3), a2.3), a3.3);
            vst1_u8(u_dst.as_mut_ptr().add(i * 8), vrshrn_n_u16::<3>(u));
            vst1_u8(v_dst.as_mut_ptr().add(i * 8), vrshrn_n_u16::<3>(v));
        }
    }
    blocks * 8
}
