//! CAVLC residual blocks (9.2): `coeff_token`, trailing-one signs, levels, `total_zeros`
//! and `run_before`, the level coding as OpenH264's `WriteBlockResidualCavlc` does it.

use core::mem::MaybeUninit;

#[cfg(test)]
use crate::bits::Bits;
use crate::bits::RawBits;
use crate::tables::{COEFF_TOKEN, NC_CLASS, RUN_BEFORE, TOTAL_ZEROS, TOTAL_ZEROS_CHROMA_DC, ZIGZAG};

/// Writes one residual block into a pre-reserved `RawBits` cursor: `coeffs` in scan order
/// (16 for a 4x4 block, 15 for AC, 4 for chroma DC), `nc` the predicted count (-1 for chroma DC).
/// Returns `TotalCoeff`.
#[inline]
pub(super) fn block_raw(raw: &mut RawBits<'_>, coeffs: &[i32], nc: i32) -> u8 {
    let max = coeffs.len();
    // Nonzero levels from the highest frequency down, with the zeros below each.
    let mut level = [MaybeUninit::<i32>::uninit(); 16];
    let mut run = [MaybeUninit::<u8>::uninit(); 16];
    let mut total = 0usize;
    let mut total_zeros = 0u32;
    let mut z = 0u8;
    let mut idx = max;
    while idx > 0 {
        idx -= 1;
        let c = coeffs[idx];
        if c != 0 {
            if total > 0 {
                run[total - 1].write(z);
                z = 0;
            }
            level[total].write(c);
            total += 1;
        } else if total > 0 {
            z += 1;
            total_zeros += 1;
        }
    }
    // SAFETY: `level[..total]` and `run[..total.saturating_sub(1)]` were initialized above.
    unsafe { emit_block_raw(raw, &level, &run, total, total_zeros, max, nc) }
}

/// Writes one residual block: `coeffs` in scan order (16 for a 4x4 block, 15 for AC, 4 for
/// chroma DC), `nc` the predicted count (-1 for chroma DC). Returns `TotalCoeff`.
#[cfg(test)]
pub(super) fn block(bits: &mut Bits, coeffs: &[i32], nc: i32) -> u8 {
    let mut raw = bits.begin_mb(96);
    let n = block_raw(&mut raw, coeffs, nc);
    raw.finish();
    n
}

/// Zigzag scan indices indexed by reversed-zigzag bit position `0..16` (0 = zz 15, 15 = zz 0).
const ZIGZAG_REV: [u8; 16] = {
    let mut t = [0u8; 16];
    let mut i = 0;
    while i < 16 {
        t[i] = ZIGZAG[15 - i];
        i += 1;
    }
    t
};

/// Writes one 4x4 residual block directly from raster order (`coeffs[ZIGZAG[from..16]]`) into
/// a pre-reserved `RawBits` cursor, iterating only over the nonzero bits in `mask` (reversed
/// zigzag order: bit `p` set iff `coeffs[ZIGZAG[15 - p]] != 0`, with bits for indices below
/// `from` already cleared) and using precomputed `total = mask.count_ones() as usize`.
#[inline]
pub(super) fn block_zigzag_raw(
    raw: &mut RawBits<'_>,
    coeffs: &[i32; 16],
    from: usize,
    mask: u16,
    total: usize,
    nc: i32,
) -> u8 {
    debug_assert_eq!(total, mask.count_ones() as usize);
    let class = usize::from(NC_CLASS[if nc < 0 { 17 } else { nc.min(16) as usize }]);
    if total == 0 {
        let (code, len) = COEFF_TOKEN[class][0][0];
        raw.put(u32::from(code), u32::from(len));
        return 0;
    }

    let max = 16 - from;
    let mut rem = u32::from(mask);
    let first_tz = rem.trailing_zeros();
    let total_zeros = (max as u32 - first_tz) - total as u32;

    if total == 1 {
        let v = coeffs[usize::from(ZIGZAG_REV[(first_tz & 15) as usize])];
        if v.unsigned_abs() == 1 {
            let (code, len) = COEFF_TOKEN[class][1][1];
            raw.put((u32::from(code) << 1) | u32::from(v < 0), u32::from(len) + 1);
        } else {
            let (code, len) = COEFF_TOKEN[class][1][0];
            raw.put(u32::from(code), u32::from(len));
            let lcode = (if v > 0 { 2 * v - 2 } else { -2 * v - 1 }) - 2;
            if lcode < 14 {
                raw.put(1, lcode as u32 + 1);
            } else if lcode < 30 {
                raw.put((1 << 4) | (lcode - 14) as u32, 14 + 1 + 4);
            } else {
                let suffix = lcode - 30;
                debug_assert!(suffix < 1 << 12, "level {v} too large for Baseline");
                raw.put((1 << 12) | suffix as u32, 15 + 1 + 12);
            }
        }
        if 1 < max {
            let (code, len) = TOTAL_ZEROS[1][total_zeros as usize];
            raw.put(u32::from(code), u32::from(len));
        }
        return 1;
    }

    // Extract nonzero levels and runs LSB->MSB (which is high->low zigzag order), tracking
    // trailing ones and signs in registers while levels are hot.
    let mut level = [MaybeUninit::<i32>::uninit(); 16];
    let mut run = [MaybeUninit::<u8>::uninit(); 16];
    let v0 = coeffs[usize::from(ZIGZAG_REV[(first_tz & 15) as usize])];
    level[0].write(v0);
    let mut t1s = 0usize;
    let mut signs = 0u32;
    let mut t1_open = true;
    if v0.unsigned_abs() == 1 {
        signs = u32::from(v0 < 0);
        t1s = 1;
    } else {
        t1_open = false;
    }
    rem &= rem - 1;
    let mut prev_tz = first_tz;
    let mut k = 1usize;
    while rem != 0 {
        let tz = rem.trailing_zeros();
        rem &= rem - 1;
        run[k - 1].write((tz - prev_tz - 1) as u8);
        prev_tz = tz;
        let v = coeffs[usize::from(ZIGZAG_REV[(tz & 15) as usize])];
        level[k].write(v);
        if t1_open && k < 3 {
            if v.unsigned_abs() == 1 {
                signs = (signs << 1) | u32::from(v < 0);
                t1s += 1;
            } else {
                t1_open = false;
            }
        }
        k += 1;
    }
    debug_assert_eq!(k, total);

    // SAFETY: `level[t1s..total]` and `run[..total - 1]` were all initialized above.
    unsafe {
        emit_block_body_raw(
            raw,
            &level,
            &run,
            total,
            t1s,
            signs,
            total_zeros,
            max,
            class,
        )
    }
}

/// Emits an extracted nonzero block into `raw`.
///
/// # Safety
/// `level[..total]` and `run[..total.saturating_sub(1)]` must be initialized.
#[inline(always)]
unsafe fn emit_block_raw(
    raw: &mut RawBits<'_>,
    level: &[MaybeUninit<i32>; 16],
    run: &[MaybeUninit<u8>; 16],
    total: usize,
    total_zeros: u32,
    max: usize,
    nc: i32,
) -> u8 {
    let class = usize::from(NC_CLASS[if nc < 0 { 17 } else { nc.min(16) as usize }]);
    if total == 0 {
        let (code, len) = COEFF_TOKEN[class][0][0];
        raw.put(u32::from(code), u32::from(len));
        return 0;
    }

    let mut t1s = 0usize;
    let mut signs = 0u32;
    let t1_lim = total.min(3);
    while t1s < t1_lim {
        // SAFETY: `t1s < total`.
        let v = unsafe { level[t1s].assume_init() };
        if v.unsigned_abs() != 1 {
            break;
        }
        signs = (signs << 1) | u32::from(v < 0);
        t1s += 1;
    }
    // SAFETY: caller guarantees `level[t1s..total]` and `run[..total - 1]` are initialized.
    unsafe {
        emit_block_body_raw(
            raw,
            level,
            run,
            total,
            t1s,
            signs,
            total_zeros,
            max,
            class,
        )
    }
}

/// Emits `coeff_token`, trailing-one signs, levels, `total_zeros`, and `run_before` for a
/// non-empty block whose `t1s` and `signs` have already been computed.
///
/// # Safety
/// `level[t1s..total]` and `run[..total - 1]` must be initialized; `total` must be `1..=16`
/// and `t1s <= total.min(3)`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
unsafe fn emit_block_body_raw(
    raw: &mut RawBits<'_>,
    level: &[MaybeUninit<i32>; 16],
    run: &[MaybeUninit<u8>; 16],
    total: usize,
    t1s: usize,
    signs: u32,
    total_zeros: u32,
    max: usize,
    class: usize,
) -> u8 {
    let (ptr, mut pos, mut acc, mut free) = raw.snapshot();
    macro_rules! put {
        ($v:expr, $len:expr) => {
            // SAFETY: `raw` was created with enough spare capacity via `begin_mb`.
            unsafe { RawBits::put_local(ptr, &mut pos, &mut acc, &mut free, $v, $len) }
        };
    }

    let (code, len) = COEFF_TOKEN[class][total][t1s];
    put!((u32::from(code) << t1s) | signs, u32::from(len) + t1s as u32);

    if t1s < total {
        let mut suffix_len = u32::from(total > 10 && t1s < 3);
        let mut i = t1s;
        while i < total {
            // SAFETY: `i < total`.
            let v = unsafe { level[i].assume_init() };
            let mut code = if v > 0 { 2 * v - 2 } else { -2 * v - 1 };
            if i == t1s && t1s < 3 {
                code -= 2;
            }
            if suffix_len == 0 && code < 14 {
                put!(1, code as u32 + 1);
                suffix_len = 1;
            } else {
                let mut prefix = code >> suffix_len;
                let mut suffix_size = suffix_len;
                let mut suffix = code - (prefix << suffix_len);
                if (14..30).contains(&prefix) && suffix_len == 0 {
                    prefix = 14;
                    suffix = code - 14;
                    suffix_size = 4;
                } else if prefix >= 15 {
                    prefix = 15;
                    suffix = code - (15 << suffix_len);
                    if suffix_len == 0 {
                        suffix -= 15;
                    }
                    // Levels are clamped so Baseline's 12-bit escape always fits.
                    debug_assert!(suffix < 1 << 12, "level {v} too large for Baseline");
                    suffix_size = 12;
                }
                put!(
                    (1 << suffix_size) | suffix as u32,
                    prefix as u32 + 1 + suffix_size
                );
                if suffix_len == 0 {
                    suffix_len = 1;
                }
            }
            if v.unsigned_abs() > (3 << (suffix_len - 1)) && suffix_len < 6 {
                suffix_len += 1;
            }
            i += 1;
        }
    }

    if total < max {
        let (code, len) = if max == 4 {
            TOTAL_ZEROS_CHROMA_DC[total][total_zeros as usize]
        } else {
            TOTAL_ZEROS[total][total_zeros as usize]
        };
        put!(u32::from(code), u32::from(len));
    }
    if total_zeros > 0 && total > 1 {
        let mut zeros_left = total_zeros as usize;
        for entry in run.iter().take(total - 1) {
            // SAFETY: entries in `run[..total - 1]` are initialized by the callers.
            let r = usize::from(unsafe { entry.assume_init() });
            let (code, len) = RUN_BEFORE[zeros_left.min(7)][r];
            put!(u32::from(code), u32::from(len));
            zeros_left -= r;
            if zeros_left == 0 {
                break;
            }
        }
    }
    raw.restore(pos, acc, free);
    total as u8
}

/// The predicted coefficient count from the left (`a`) and top (`b`) blocks' counts.
pub(super) fn predict_nc(a: Option<u8>, b: Option<u8>) -> i32 {
    match (a, b) {
        (Some(a), Some(b)) => (i32::from(a) + i32::from(b) + 1) >> 1,
        (Some(n), None) | (None, Some(n)) => i32::from(n),
        (None, None) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits_of(coeffs: &[i32], nc: i32) -> String {
        let mut b = Bits::default();
        block(&mut b, coeffs, nc);
        b.trailing();
        let s: String = b.bytes().iter().map(|x| format!("{x:08b}")).collect();
        // Drop the trailing one and its padding.
        s[..s.rfind('1').unwrap()].to_string()
    }

    #[test]
    fn the_standard_example() {
        // The textbook 4x4 example (Richardson): 0 3 -1 0 / 0 -1 1 0 / 1 0 0 0 / 0 0 0 0 in
        // zig-zag order is 0,3,0,1,-1,-1,0,1,0..., nC 0: coeff_token 0000100 (5 coeffs, 3
        // trailing ones), signs 0 1 1, levels 1 (+1) and 0010 (+3), total_zeros 111 (3),
        // run_before 10 1 1 01.
        let z = [0, 3, 0, 1, -1, -1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(bits_of(&z, 0), "000010001110010111101101");
    }

    #[test]
    fn empty_and_chroma_dc() {
        assert_eq!(bits_of(&[0; 16], 0), "1");
        assert_eq!(bits_of(&[0; 16], 4), "1111");
        assert_eq!(bits_of(&[0; 4], -1), "01");
    }
}
