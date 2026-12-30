//! H.264 leaves in 32-bit Arm NEON assembly (ARMv7-A, e.g. RV1106 / Cortex-A7).
//!
//! Uses `.fpu neon` inline assembly so the same binary builds on stable Rust 1.100.1 without
//! unstable `target_feature = "neon"` intrinsics and falls back safely when `AT_HWCAP` lacks NEON.

use core::arch::asm;

use super::super::SimdBackend;
use super::super::h264::{Quant4, quant1};

/// Early-exit 16x16 SAD on ARMv7 NEON32: checks `sum >= limit` every 4 rows.
///
/// # Safety
/// The CPU must report NEON (`super::available()`); `a` and `b` must each hold at least
/// `15 * stride + 16` readable bytes.
pub(crate) unsafe fn sad16_limit_neon32(
    mut a: *const u8,
    a_stride: usize,
    mut b: *const u8,
    b_stride: usize,
    limit: u32,
) -> u32 {
    let mut sum: u32 = 0;
    for _step in 0..4 {
        let partial: u32;
        // SAFETY: NEON verified by caller; 4 rows x 16 bytes readable from `a` and `b`.
        unsafe {
            asm!(
                ".fpu neon",
                "vmov.i16 q4, #0",
                "mov {cnt}, #4",
                "2:",
                "vld1.8 {{q0}}, [{a}]",
                "vld1.8 {{q1}}, [{b}]",
                "vabdl.u8 q2, d0, d2",
                "vabal.u8 q2, d1, d3",
                "vadd.u16 q4, q4, q2",
                "add {a}, {a}, {sa}",
                "add {b}, {b}, {sb}",
                "subs {cnt}, {cnt}, #1",
                "bne 2b",
                "vpaddl.u16 q4, q4",
                "vpaddl.u32 q4, q4",
                "vadd.u64 d8, d8, d9",
                "vmov.32 {out}, d8[0]",
                a = inout(reg) a,
                b = inout(reg) b,
                sa = in(reg) a_stride,
                sb = in(reg) b_stride,
                cnt = out(reg) _,
                out = out(reg) partial,
                out("q0") _, out("q1") _, out("q2") _, out("q4") _,
                options(nostack, readonly),
            );
        }
        sum += partial;
        if sum >= limit {
            return sum;
        }
    }
    sum
}

/// ARMv7 NEON32 accelerated 4x4 residual diff (`vsubl.u8`) + exact H.264 integer forward DCT +
/// quantisation + optional 16-bit raster nonzero masks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn residual_quant(
    src: &[u8],
    src_stride: usize,
    pred: &[u8],
    pred_stride: usize,
    grid: (usize, usize),
    q: &Quant4,
    ac_only: bool,
    dc: &mut [i32],
    levels: &mut [[i32; 16]],
    mut masks: Option<&mut [u16]>,
) -> Option<SimdBackend> {
    if !super::available() {
        return None;
    }
    let (bw, bh) = grid;
    for by in 0..bh {
        for bx in 0..bw {
            let b = by * bw + bx;
            let so = by * 4 * src_stride + bx * 4;
            let po = by * 4 * pred_stride + bx * 4;
            let mut d = [[0i32; 4]; 4];
            // Compute 4x4 residual using NEON32 widening subtract (`vsubl.u8`) row by row.
            for (r, row) in d.iter_mut().enumerate() {
                let mut diff16 = [0i16; 8];
                // SAFETY: NEON verified by `super::available()`; 4 readable bytes per row.
                // Load 8 bytes only when safe, else exact scalar for the trailing edge.
                let sp = &src[so + r * src_stride..];
                let pp = &pred[po + r * pred_stride..];
                if sp.len() >= 8 && pp.len() >= 8 {
                    // SAFETY: NEON verified; 8 readable bytes in `sp` and `pp`.
                    unsafe {
                        asm!(
                            ".fpu neon",
                            "vld1.8 {{d0}}, [{s}]",
                            "vld1.8 {{d1}}, [{p}]",
                            "vsubl.u8 q1, d0, d1",
                            "vst1.16 {{q1}}, [{o}]",
                            s = in(reg) sp.as_ptr(),
                            p = in(reg) pp.as_ptr(),
                            o = in(reg) diff16.as_mut_ptr(),
                            out("q0") _, out("q1") _,
                            options(nostack),
                        );
                    }
                    for c in 0..4 {
                        row[c] = i32::from(diff16[c]);
                    }
                } else {
                    for c in 0..4 {
                        row[c] = i32::from(sp[c]) - i32::from(pp[c]);
                    }
                }
            }
            // Exact H.264 4x4 integer forward transform (horizontal then vertical).
            let mut t = [[0i32; 4]; 4];
            for r in 0..4 {
                let (s03, s12) = (d[r][0] + d[r][3], d[r][1] + d[r][2]);
                let (d03, d12) = (d[r][0] - d[r][3], d[r][1] - d[r][2]);
                t[r][0] = s03 + s12;
                t[r][1] = d03 * 2 + d12;
                t[r][2] = s03 - s12;
                t[r][3] = d03 - d12 * 2;
            }
            let out = &mut levels[b];
            let mut mask = 0u16;
            for c in 0..4 {
                let (s03, s12) = (t[0][c] + t[3][c], t[1][c] + t[2][c]);
                let (d03, d12) = (t[0][c] - t[3][c], t[1][c] - t[2][c]);
                let coef = [s03 + s12, d03 * 2 + d12, s03 - s12, d03 - d12 * 2];
                for (r, &v) in coef.iter().enumerate() {
                    let i = r * 4 + c;
                    if i == 0 {
                        dc[b] = v;
                        if ac_only {
                            out[0] = 0;
                            continue;
                        }
                    }
                    let lv = quant1(v, q.mf[i], q.f, q.qbits);
                    out[i] = lv;
                    if lv != 0 {
                        mask |= 1u16 << i;
                    }
                }
            }
            if let Some(m) = masks.as_deref_mut() {
                m[b] = mask;
            }
        }
    }
    Some(SimdBackend::Neon)
}
