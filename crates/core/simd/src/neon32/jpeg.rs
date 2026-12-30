//! JPEG 8x8 FDCT + quantisation in 32-bit Arm NEON assembly (ARMv7-A, e.g. RV1106 / Cortex-A7).
//!
//! Uses `.fpu neon` inline assembly for row widening + bias subtract (`-128`) and exact fixed-point
//! butterfly + reciprocal quantisation matching `crate::jpeg::fdct_quant_block` bit-for-bit.

use core::arch::asm;

use super::super::SimdBackend;
use super::super::jpeg::FdctQuant;

/// ARMv7 NEON32 `fdct_quant_band` with optional natural-order 64-bit nonzero masks.
pub(crate) fn fdct_quant_band(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out: &mut [i16],
    mut masks: Option<&mut [u64]>,
) -> Option<SimdBackend> {
    if blocks == 0 || !super::available() {
        return None;
    }
    let half = &quant.half;
    let recip = &quant.recip31;
    for i in 0..blocks {
        let samples = &band[8 * i..];
        let mut t = [[0i32; 8]; 8];
        for (r, row) in t.iter_mut().enumerate() {
            let mut s16 = [0i16; 8];
            let sp = &samples[r * stride..r * stride + 8];
            // SAFETY: NEON verified by `super::available()`; `sp` has 8 readable bytes.
            unsafe {
                asm!(
                    ".fpu neon",
                    "vld1.8 {{d0}}, [{s}]",
                    "vmovl.u8 q1, d0",
                    "vmov.i16 q2, #128",
                    "vsub.i16 q1, q1, q2",
                    "vst1.16 {{q1}}, [{o}]",
                    s = in(reg) sp.as_ptr(),
                    o = in(reg) s16.as_mut_ptr(),
                    out("q0") _, out("q1") _, out("q2") _,
                    options(nostack),
                );
            }
            let x0 = i32::from(s16[0]);
            let x1 = i32::from(s16[1]);
            let x2 = i32::from(s16[2]);
            let x3 = i32::from(s16[3]);
            let x4 = i32::from(s16[4]);
            let x5 = i32::from(s16[5]);
            let x6 = i32::from(s16[6]);
            let x7 = i32::from(s16[7]);
            let (e0, e1, e2, e3) = (x0 + x7, x1 + x6, x2 + x5, x3 + x4);
            let (o0, o1, o2, o3) = (x0 - x7, x1 - x6, x2 - x5, x3 - x4);
            let (ee0, ee1, eo0, eo1) = (e0 + e3, e1 + e2, e0 - e3, e1 - e2);
            row[0] = (5793 * (ee0 + ee1) + (1 << 10)) >> 11;
            row[4] = (5793 * (ee0 - ee1) + (1 << 10)) >> 11;
            row[2] = (7568 * eo0 + 3135 * eo1 + (1 << 10)) >> 11;
            row[6] = (3135 * eo0 - 7568 * eo1 + (1 << 10)) >> 11;
            row[1] = (8035 * o0 + 6811 * o1 + 4551 * o2 + 1598 * o3 + (1 << 10)) >> 11;
            row[3] = (6811 * o0 - 1598 * o1 - 8035 * o2 - 4551 * o3 + (1 << 10)) >> 11;
            row[5] = (4551 * o0 - 8035 * o1 + 1598 * o2 + 6811 * o3 + (1 << 10)) >> 11;
            row[7] = (1598 * o0 - 4551 * o1 + 6811 * o2 - 8035 * o3 + (1 << 10)) >> 11;
        }
        let dst = &mut out[64 * i..64 * i + 64];
        let mut nz = 0u64;
        for u in 0..8 {
            let x0 = t[0][u];
            let x1 = t[1][u];
            let x2 = t[2][u];
            let x3 = t[3][u];
            let x4 = t[4][u];
            let x5 = t[5][u];
            let x6 = t[6][u];
            let x7 = t[7][u];
            let (e0, e1, e2, e3) = (x0 + x7, x1 + x6, x2 + x5, x3 + x4);
            let (o0, o1, o2, o3) = (x0 - x7, x1 - x6, x2 - x5, x3 - x4);
            let (ee0, ee1, eo0, eo1) = (e0 + e3, e1 + e2, e0 - e3, e1 - e2);
            let f = [
                (5793 * (ee0 + ee1) + (1 << 16)) >> 17,
                (8035 * o0 + 6811 * o1 + 4551 * o2 + 1598 * o3 + (1 << 16)) >> 17,
                (7568 * eo0 + 3135 * eo1 + (1 << 16)) >> 17,
                (6811 * o0 - 1598 * o1 - 8035 * o2 - 4551 * o3 + (1 << 16)) >> 17,
                (5793 * (ee0 - ee1) + (1 << 16)) >> 17,
                (4551 * o0 - 8035 * o1 + 1598 * o2 + 6811 * o3 + (1 << 16)) >> 17,
                (3135 * eo0 - 7568 * eo1 + (1 << 16)) >> 17,
                (1598 * o0 - 4551 * o1 + 6811 * o2 - 8035 * o3 + (1 << 16)) >> 17,
            ];
            for (v, &fv) in f.iter().enumerate() {
                let k = v * 8 + u;
                let sign = fv >> 31;
                let a = ((fv ^ sign) - sign) as u32;
                let m = ((u64::from(a + half[k]) * u64::from(recip[k])) >> 31) as i32;
                let q = ((m ^ sign) - sign) as i16;
                dst[k] = q;
                nz |= u64::from(q != 0) << k;
            }
        }
        if let Some(m) = masks.as_deref_mut() {
            m[i] = nz;
        }
    }
    Some(SimdBackend::Neon)
}
