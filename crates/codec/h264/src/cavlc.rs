//! CAVLC residual blocks (9.2): `coeff_token`, trailing-one signs, levels, `total_zeros`
//! and `run_before`, the level coding as OpenH264's `WriteBlockResidualCavlc` does it.

use core::mem::MaybeUninit;

#[cfg(test)]
use crate::bits::Bits;
use crate::bits::RawBits;
use crate::tables::{COEFF_TOKEN, NC_CLASS, RUN_BEFORE, TOTAL_ZEROS, TOTAL_ZEROS_CHROMA_DC, ZIGZAG};

/// Packed `(len << 8) | code` VLC tables so every symbol lookup is a single `u16` load.
const COEFF_TOKEN_U16: [[[u16; 4]; 17]; 5] = {
    let mut out = [[[0u16; 4]; 17]; 5];
    let mut c = 0;
    while c < 5 {
        let mut t = 0;
        while t < 17 {
            let mut o = 0;
            while o < 4 {
                let (code, len) = COEFF_TOKEN[c][t][o];
                out[c][t][o] = ((len as u16) << 8) | (code as u16);
                o += 1;
            }
            t += 1;
        }
        c += 1;
    }
    out
};

const TOTAL_ZEROS_U16: [[u16; 16]; 16] = {
    let mut out = [[0u16; 16]; 16];
    let mut t = 0;
    while t < 16 {
        let mut z = 0;
        while z < 16 {
            let (code, len) = TOTAL_ZEROS[t][z];
            out[t][z] = ((len as u16) << 8) | (code as u16);
            z += 1;
        }
        t += 1;
    }
    out
};

const TOTAL_ZEROS_CHROMA_DC_U16: [[u16; 4]; 4] = {
    let mut out = [[0u16; 4]; 4];
    let mut t = 0;
    while t < 4 {
        let mut z = 0;
        while z < 4 {
            let (code, len) = TOTAL_ZEROS_CHROMA_DC[t][z];
            out[t][z] = ((len as u16) << 8) | (code as u16);
            z += 1;
        }
        t += 1;
    }
    out
};

const RUN_BEFORE_U16: [[u16; 15]; 8] = {
    let mut out = [[0u16; 15]; 8];
    let mut zl = 0;
    while zl < 8 {
        let mut r = 0;
        while r < 15 {
            let (code, len) = RUN_BEFORE[zl][r];
            out[zl][r] = ((len as u16) << 8) | (code as u16);
            r += 1;
        }
        zl += 1;
    }
    out
};

/// Unpacked `(ptr, pos, acc, free)` cursor passed by value across blocks in `write_residual`
/// so LLVM keeps the entire bitwriter state in registers across all 27 blocks of a macroblock.
pub(super) struct Cursor {
    pub(super) ptr: *mut u8,
    pub(super) pos: usize,
    pub(super) acc: u64,
    pub(super) free: u32,
}

impl Cursor {
    #[inline(always)]
    pub(super) fn from_raw(raw: &RawBits<'_>) -> Self {
        let (ptr, pos, acc, free) = raw.snapshot();
        Self {
            ptr,
            pos,
            acc,
            free,
        }
    }

    #[inline(always)]
    pub(super) fn write_back(&self, raw: &mut RawBits<'_>) {
        raw.restore(self.pos, self.acc, self.free);
    }

    #[inline(always)]
    unsafe fn put(&mut self, v: u32, len: u32) {
        // SAFETY: caller ensures `self.ptr` came from a `RawBits` reserved via `begin_mb`.
        unsafe { RawBits::put_local(self.ptr, &mut self.pos, &mut self.acc, &mut self.free, v, len) }
    }

    #[inline(always)]
    unsafe fn put_vlc(&mut self, entry: u16) {
        let e = u32::from(entry);
        // SAFETY: forwarded from caller.
        unsafe { self.put(e & 0xFF, e >> 8) }
    }
}

/// Writes one residual block using register cursor `cur`: `coeffs` in scan order
/// (16 for a 4x4 block, 15 for AC, 4 for chroma DC), `nc` the predicted count (-1 for chroma DC).
/// Returns `TotalCoeff`.
///
/// # Safety
/// `cur` must come from a `RawBits` reserved for the macroblock via `begin_mb`.
#[inline]
pub(super) unsafe fn block_cur(cur: &mut Cursor, coeffs: &[i32], nc: i32) -> u8 {
    let max = coeffs.len();
    // Nonzero levels from the highest frequency down, with the 4-bit runs packed into `u64`.
    let mut level = [MaybeUninit::<i32>::uninit(); 16];
    let mut runs = 0u64;
    let mut run_shift = 0u32;
    let mut total = 0usize;
    let mut total_zeros = 0u32;
    let mut z = 0u64;
    let mut idx = max;
    while idx > 0 {
        idx -= 1;
        let c = coeffs[idx];
        if c != 0 {
            if total > 0 {
                runs |= z << run_shift;
                run_shift += 4;
                z = 0;
            }
            level[total].write(c);
            total += 1;
        } else if total > 0 {
            z += 1;
            total_zeros += 1;
        }
    }
    let class = usize::from(NC_CLASS[if nc < 0 { 17 } else { nc.min(16) as usize }]);
    if total == 0 {
        // SAFETY: `class < 5` and `cur` has reserved capacity.
        unsafe {
            cur.put_vlc(*COEFF_TOKEN_U16.get_unchecked(class).get_unchecked(0).get_unchecked(0));
        }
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
    // SAFETY: `level[t1s..total]` and `total - 1` packed runs are initialized above.
    unsafe {
        emit_block_body(
            cur,
            level.as_ptr().add(t1s),
            total - t1s,
            runs,
            total,
            t1s,
            signs,
            total_zeros,
            max,
            class,
        )
    }
}

/// Writes one residual block: `coeffs` in scan order (16 for a 4x4 block, 15 for AC, 4 for
/// chroma DC), `nc` the predicted count (-1 for chroma DC). Returns `TotalCoeff`.
#[cfg(test)]
pub(super) fn block(bits: &mut Bits, coeffs: &[i32], nc: i32) -> u8 {
    let mut raw = bits.begin_mb(96);
    let mut cur = Cursor::from_raw(&raw);
    // SAFETY: `raw` was reserved with 96 bytes for a single block.
    let n = unsafe { block_cur(&mut cur, coeffs, nc) };
    cur.write_back(&mut raw);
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

/// Writes one 4x4 residual block directly from raster order (`coeffs[ZIGZAG[from..16]]`) using
/// register cursor `cur`, iterating only over nonzero bits in `mask` (reversed zigzag order:
/// bit `p` set iff `coeffs[ZIGZAG[15 - p]] != 0`, bits below `from` already cleared) and using
/// precomputed `total = mask.count_ones() as usize`.
///
/// # Safety
/// `cur` must come from a `RawBits` reserved for the macroblock via `begin_mb`.
#[inline]
pub(super) unsafe fn block_zigzag_cur(
    cur: &mut Cursor,
    coeffs: &[i32; 16],
    from: usize,
    mask: u16,
    total: usize,
    nc: i32,
) -> u8 {
    debug_assert_eq!(total, mask.count_ones() as usize);
    let class = usize::from(NC_CLASS[if nc < 0 { 17 } else { nc.min(16) as usize }]);
    if total == 0 {
        // SAFETY: `class < 5` and `cur` has reserved capacity.
        unsafe {
            cur.put_vlc(*COEFF_TOKEN_U16.get_unchecked(class).get_unchecked(0).get_unchecked(0));
        }
        return 0;
    }

    let max = 16 - from;
    let mut rem = u32::from(mask);
    let first_tz = rem.trailing_zeros();
    let total_zeros = (max as u32 - first_tz) - total as u32;

    if total == 1 {
        // SAFETY: `first_tz & 15 < 16` and `ZIGZAG_REV[i] < 16`.
        let v = unsafe {
            *coeffs.get_unchecked(usize::from(*ZIGZAG_REV.get_unchecked((first_tz & 15) as usize)))
        };
        // SAFETY: `class < 5`, `total == 1`, `total_zeros < 16`.
        unsafe {
            if v.unsigned_abs() == 1 {
                let entry = u32::from(
                    *COEFF_TOKEN_U16
                        .get_unchecked(class)
                        .get_unchecked(1)
                        .get_unchecked(1),
                );
                cur.put(((entry & 0xFF) << 1) | u32::from(v < 0), (entry >> 8) + 1);
            } else {
                let entry = *COEFF_TOKEN_U16
                    .get_unchecked(class)
                    .get_unchecked(1)
                    .get_unchecked(0);
                cur.put_vlc(entry);
                let lcode = (if v > 0 { 2 * v - 2 } else { -2 * v - 1 }) - 2;
                if lcode < 14 {
                    cur.put(1, lcode as u32 + 1);
                } else if lcode < 30 {
                    cur.put((1 << 4) | (lcode - 14) as u32, 14 + 1 + 4);
                } else {
                    let suffix = lcode - 30;
                    debug_assert!(suffix < 1 << 12, "level {v} too large for Baseline");
                    cur.put((1 << 12) | suffix as u32, 15 + 1 + 12);
                }
            }
            if 1 < max {
                cur.put_vlc(
                    *TOTAL_ZEROS_U16
                        .get_unchecked(1)
                        .get_unchecked((total_zeros & 15) as usize),
                );
            }
        }
        return 1;
    }

    // Single-pass walk over set bits LSB->MSB (high->low zigzag order).
    // Trailing ones are tracked directly in registers and NEVER stored to `level[]`;
    // 4-bit runs (0..=14, at most 15 runs = 60 bits) are packed in a single `u64` register.
    let mut level = [MaybeUninit::<i32>::uninit(); 16];
    let mut n_lev = 0usize;
    let mut t1s = 0usize;
    let mut signs = 0u32;
    let mut runs = 0u64;
    let mut run_shift = 0u32;

    // SAFETY: `first_tz & 15 < 16` and `ZIGZAG_REV[i] < 16`.
    let v0 = unsafe {
        *coeffs.get_unchecked(usize::from(*ZIGZAG_REV.get_unchecked((first_tz & 15) as usize)))
    };
    let mut t1_open = if v0.unsigned_abs() == 1 {
        signs = u32::from(v0 < 0);
        t1s = 1;
        true
    } else {
        level[0].write(v0);
        n_lev = 1;
        false
    };

    rem &= rem - 1;
    let mut prev_tz = first_tz;

    // Up to 2 more coefficients can still be trailing ones.
    if t1_open && rem != 0 {
        let tz = rem.trailing_zeros();
        rem &= rem - 1;
        runs = u64::from(tz - prev_tz - 1);
        run_shift = 4;
        prev_tz = tz;
        // SAFETY: `tz & 15 < 16` and `ZIGZAG_REV[i] < 16`.
        let v = unsafe {
            *coeffs.get_unchecked(usize::from(*ZIGZAG_REV.get_unchecked((tz & 15) as usize)))
        };
        if v.unsigned_abs() == 1 {
            signs = (signs << 1) | u32::from(v < 0);
            t1s = 2;
        } else {
            level[0].write(v);
            n_lev = 1;
            t1_open = false;
        }
    }
    if t1_open && rem != 0 {
        let tz = rem.trailing_zeros();
        rem &= rem - 1;
        runs |= u64::from(tz - prev_tz - 1) << run_shift;
        run_shift += 4;
        prev_tz = tz;
        // SAFETY: `tz & 15 < 16` and `ZIGZAG_REV[i] < 16`.
        let v = unsafe {
            *coeffs.get_unchecked(usize::from(*ZIGZAG_REV.get_unchecked((tz & 15) as usize)))
        };
        if v.unsigned_abs() == 1 {
            signs = (signs << 1) | u32::from(v < 0);
            t1s = 3;
        } else {
            level[0].write(v);
            n_lev = 1;
        }
    }

    // Tight branch-free loop for all remaining non-T1 coefficients (no `t1_open` or `k < 3` check).
    while rem != 0 {
        let tz = rem.trailing_zeros();
        rem &= rem - 1;
        runs |= u64::from(tz - prev_tz - 1) << run_shift;
        run_shift += 4;
        prev_tz = tz;
        // SAFETY: `tz & 15 < 16`, `ZIGZAG_REV[i] < 16`, and `n_lev < total <= 16`.
        unsafe {
            let v = *coeffs.get_unchecked(usize::from(*ZIGZAG_REV.get_unchecked((tz & 15) as usize)));
            level.get_unchecked_mut(n_lev).write(v);
        }
        n_lev += 1;
    }

    debug_assert_eq!(t1s + n_lev, total);

    // SAFETY: `level[..n_lev]` and `total - 1` 4-bit runs in `runs` are initialized above.
    unsafe {
        emit_block_body(
            cur,
            level.as_ptr(),
            n_lev,
            runs,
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
/// non-empty block whose `t1s`, `signs`, non-T1 `levels[..n_lev]`, and 4-bit-packed `runs`
/// have already been computed.
///
/// # Safety
/// `levels[..n_lev]` must be initialized; `total == t1s + n_lev` in `1..=16`; `t1s <= total.min(3)`.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
unsafe fn emit_block_body(
    cur: &mut Cursor,
    levels: *const MaybeUninit<i32>,
    n_lev: usize,
    mut runs: u64,
    total: usize,
    t1s: usize,
    signs: u32,
    total_zeros: u32,
    max: usize,
    class: usize,
) -> u8 {
    // SAFETY: `class < 5`, `total <= 16`, `t1s <= 3`, and `cur` has reserved capacity.
    unsafe {
        let entry = u32::from(
            *COEFF_TOKEN_U16
                .get_unchecked(class)
                .get_unchecked(total)
                .get_unchecked(t1s),
        );
        cur.put(((entry & 0xFF) << t1s) | signs, (entry >> 8) + t1s as u32);
    }

    if n_lev > 0 {
        let mut suffix_len = u32::from(total > 10 && t1s < 3);
        // Peel the first non-T1 level: this is the ONLY iteration where `t1s < 3` subtracts 2
        // and the ONLY iteration where `suffix_len` can be 0.
        // SAFETY: `n_lev > 0`.
        let v0 = unsafe { (*levels).assume_init() };
        let mut code0 = if v0 > 0 { 2 * v0 - 2 } else { -2 * v0 - 1 };
        if t1s < 3 {
            code0 -= 2;
        }
        // SAFETY: `cur` has reserved capacity.
        unsafe {
            if suffix_len == 0 {
                if code0 < 14 {
                    cur.put(1, code0 as u32 + 1);
                } else if code0 < 30 {
                    cur.put((1 << 4) | (code0 - 14) as u32, 14 + 1 + 4);
                } else {
                    let suffix = code0 - 30;
                    debug_assert!(suffix < 1 << 12, "level {v0} too large for Baseline");
                    cur.put((1 << 12) | suffix as u32, 15 + 1 + 12);
                }
                suffix_len = 1;
            } else {
                let prefix = code0 >> 1;
                if prefix < 15 {
                    cur.put((1 << 1) | (code0 as u32 & 1), prefix as u32 + 2);
                } else {
                    let suffix = code0 - (15 << 1);
                    debug_assert!(suffix < 1 << 12, "level {v0} too large for Baseline");
                    cur.put((1 << 12) | suffix as u32, 15 + 1 + 12);
                }
            }
        }
        if v0.unsigned_abs() > (3 << (suffix_len - 1)) && suffix_len < 6 {
            suffix_len += 1;
        }

        // Remaining levels: `suffix_len` is guaranteed in `1..=6`, no `t1s` bias, no `suffix_len == 0`.
        let mut i = 1usize;
        while i < n_lev {
            // SAFETY: `i < n_lev`.
            let v = unsafe { (*levels.add(i)).assume_init() };
            let code = if v > 0 { 2 * v - 2 } else { -2 * v - 1 };
            let prefix = code >> suffix_len;
            // SAFETY: `cur` has reserved capacity.
            unsafe {
                if prefix < 15 {
                    let suffix = code as u32 & ((1u32 << suffix_len) - 1);
                    cur.put((1u32 << suffix_len) | suffix, prefix as u32 + 1 + suffix_len);
                } else {
                    let suffix = code - (15 << suffix_len);
                    debug_assert!(suffix < 1 << 12, "level {v} too large for Baseline");
                    cur.put((1 << 12) | suffix as u32, 15 + 1 + 12);
                }
            }
            if v.unsigned_abs() > (3 << (suffix_len - 1)) && suffix_len < 6 {
                suffix_len += 1;
            }
            i += 1;
        }
    }

    if total < max {
        // SAFETY: `total < max <= 16` and `total_zeros <= max - total`.
        let tz_entry = unsafe {
            if max == 4 {
                *TOTAL_ZEROS_CHROMA_DC_U16
                    .get_unchecked(total)
                    .get_unchecked((total_zeros & 3) as usize)
            } else {
                *TOTAL_ZEROS_U16
                    .get_unchecked(total)
                    .get_unchecked((total_zeros & 15) as usize)
            }
        };
        // SAFETY: `cur` has reserved capacity.
        unsafe { cur.put_vlc(tz_entry) };
    }
    if total_zeros > 0 && total > 1 {
        let mut zeros_left = total_zeros as usize;
        let mut rem_runs = total - 1;
        while rem_runs > 0 {
            let r = (runs & 0xF) as usize;
            runs >>= 4;
            // SAFETY: `zeros_left.min(7) < 8` and `r < 15`.
            let rb_entry = unsafe {
                *RUN_BEFORE_U16
                    .get_unchecked(zeros_left.min(7))
                    .get_unchecked(r)
            };
            // SAFETY: `cur` has reserved capacity.
            unsafe { cur.put_vlc(rb_entry) };
            zeros_left -= r;
            if zeros_left == 0 {
                break;
            }
            rem_runs -= 1;
        }
    }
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
