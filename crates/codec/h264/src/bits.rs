//! RBSP bit writing (fixed-width, Exp-Golomb) and NAL unit framing with emulation prevention.

/// An RBSP being written, MSB first, into a reused buffer.
#[derive(Debug, Default)]
pub(super) struct Bits {
    buf: Vec<u8>,
    acc: u64,
    n: u32,
}

/// A zero-check MSB-aligned 64-bit bit writer backed by reserved spare capacity in `Bits::buf`.
pub(super) struct RawBits<'a> {
    bits: &'a mut Bits,
    ptr: *mut u8,
    pos: usize,
    #[cfg(debug_assertions)]
    cap_end: usize,
    acc: u64,
    free: u32,
}

impl RawBits<'_> {
    /// Reads the hot cursor state into registers so a multi-symbol coder avoids reloading fields
    /// through `&mut RawBits`.
    #[inline(always)]
    pub(super) fn snapshot(&self) -> (*mut u8, usize, u64, u32) {
        (self.ptr, self.pos, self.acc, self.free)
    }

    /// Writes back cursor state modified via [`Self::put_local`].
    #[inline(always)]
    pub(super) fn restore(&mut self, pos: usize, acc: u64, free: u32) {
        self.pos = pos;
        self.acc = acc;
        self.free = free;
    }

    /// Writes the low `len` bits of `v` (`1 <= len <= 32`, `v >> len == 0`) using register locals.
    ///
    /// # Safety
    /// Caller must ensure `ptr` came from [`Self::snapshot`] on a `RawBits` with enough reserved
    /// spare capacity for the full macroblock.
    #[inline(always)]
    pub(super) unsafe fn put_local(
        ptr: *mut u8,
        pos: &mut usize,
        acc: &mut u64,
        free: &mut u32,
        v: u32,
        len: u32,
    ) {
        debug_assert!((1..=32).contains(&len) && (len == 32 || v >> len == 0));
        if len <= *free {
            *free -= len;
            *acc |= u64::from(v) << *free;
        } else {
            let spill = len - *free;
            let full = *acc | (u64::from(v) >> spill);
            // SAFETY: guaranteed by caller's `begin_mb` reservation.
            unsafe {
                ptr.add(*pos).cast::<u64>().write_unaligned(full.to_be());
            }
            *pos += 8;
            *free = 64 - spill;
            *acc = u64::from(v) << *free;
        }
    }

    /// Writes the low `len` bits of `v` (`1 <= len <= 32`, `v >> len == 0`).
    #[inline(always)]
    pub(super) fn put(&mut self, v: u32, len: u32) {
        debug_assert!((1..=32).contains(&len) && (len == 32 || v >> len == 0));
        if len <= self.free {
            self.free -= len;
            self.acc |= u64::from(v) << self.free;
        } else {
            let spill = len - self.free;
            let full = self.acc | (u64::from(v) >> spill);
            #[cfg(debug_assertions)]
            debug_assert!(self.pos + 8 <= self.cap_end);
            // SAFETY: caller reserved enough spare capacity for the entire macroblock via `begin_mb`,
            // and `self.ptr` points to `self.bits.buf.as_mut_ptr()` without reallocating.
            unsafe {
                self.ptr
                    .add(self.pos)
                    .cast::<u64>()
                    .write_unaligned(full.to_be());
            }
            self.pos += 8;
            self.free = 64 - spill;
            self.acc = u64::from(v) << self.free;
        }
    }

    /// Commits written bytes and writes back accumulator state into `Bits`.
    #[inline]
    pub(super) fn finish(self) {
        let mut used = 64 - self.free;
        let mut acc = self.acc;
        let mut pos = self.pos;
        if used >= 32 {
            let word = (acc >> 32) as u32;
            #[cfg(debug_assertions)]
            debug_assert!(pos + 4 <= self.cap_end);
            // SAFETY: `used >= 32` implies at least 4 bytes remain inside the reserved block margin.
            unsafe {
                self.ptr
                    .add(pos)
                    .cast::<u32>()
                    .write_unaligned(word.to_be());
            }
            pos += 4;
            acc <<= 32;
            used -= 32;
        }
        // SAFETY: `self.bits.buf[..pos]` has been fully initialized by `put` and the tail flush above.
        unsafe {
            self.bits.buf.set_len(pos);
        }
        self.bits.n = used;
        self.bits.acc = if used == 0 { 0 } else { acc >> (64 - used) };
    }
}

impl Bits {
    /// Starts a new RBSP (the buffer's capacity kept).
    pub(super) fn clear(&mut self) {
        self.buf.clear();
        self.acc = 0;
        self.n = 0;
    }

    /// The low `n` (at most 32) bits of `v`.
    #[inline]
    pub(super) fn put(&mut self, v: u32, n: u32) {
        debug_assert!(n <= 32 && (n == 32 || v >> n == 0));
        if n == 0 {
            return;
        }
        self.acc = (self.acc << n) | u64::from(v);
        self.n += n;
        if self.n >= 32 {
            self.n -= 32;
            let word = (self.acc >> self.n) as u32;
            self.buf.extend_from_slice(&word.to_be_bytes());
        }
    }

    /// Reserves `max_bytes` of spare capacity for one macroblock's residual and returns a
    /// zero-check MSB-aligned 64-bit writer.
    #[inline]
    pub(super) fn begin_mb(&mut self, max_bytes: usize) -> RawBits<'_> {
        // +8 ensures the optional 4-byte tail flush in `finish` always fits.
        let need = max_bytes + 8;
        self.buf.reserve(need);
        let pos = self.buf.len();
        let ptr = self.buf.as_mut_ptr();
        let free = 64 - self.n;
        let acc = if self.n == 0 { 0 } else { self.acc << free };
        RawBits {
            bits: self,
            ptr,
            pos,
            #[cfg(debug_assertions)]
            cap_end: pos + need,
            acc,
            free,
        }
    }

    pub(super) fn flag(&mut self, b: bool) {
        self.put(u32::from(b), 1);
    }

    /// `ue(v)`.
    #[inline]
    pub(super) fn ue(&mut self, v: u32) {
        let x = u64::from(v) + 1;
        let len = x.bit_width();
        if len <= 16 {
            self.put(x as u32, 2 * len - 1);
            return;
        }
        self.put(0, len - 1);
        if len > 32 {
            self.put((x >> 32) as u32, len - 32);
            self.put(x as u32, 32);
        } else {
            self.put(x as u32, len);
        }
    }

    /// `se(v)`.
    pub(super) fn se(&mut self, v: i32) {
        let k = if v > 0 {
            2 * v.unsigned_abs() - 1
        } else {
            2 * v.unsigned_abs()
        };
        self.ue(k);
    }

    /// `rbsp_trailing_bits()`: a one, then zeros to the byte.
    pub(super) fn trailing(&mut self) {
        self.put(1, 1);
        let pad = (8 - self.n % 8) % 8;
        self.put(0, pad);
        while self.n >= 8 {
            self.n -= 8;
            self.buf.push((self.acc >> self.n) as u8);
        }
    }

    /// The bytes so far (whole bytes only; call after [`Self::trailing`]).
    pub(super) fn bytes(&self) -> &[u8] {
        debug_assert_eq!(self.n, 0);
        &self.buf
    }
}

/// Appends a NAL unit to `out`: a four-byte start code, the header (`nal_ref_idc`,
/// `nal_unit_type`), then `rbsp` with an emulation prevention byte before any 0..=3 that
/// follows two zeros.
pub(super) fn nal(out: &mut Vec<u8>, ref_idc: u8, kind: u8, rbsp: &[u8]) {
    out.reserve(rbsp.len() + 5 + rbsp.len() / 64);
    out.extend_from_slice(&[0, 0, 0, 1, ref_idc << 5 | kind]);
    let mut zeros = 0usize;
    let mut i = 0usize;
    let mut start = 0usize;
    while i < rbsp.len() {
        if zeros == 0 && i + 8 <= rbsp.len() {
            let w = u64::from_ne_bytes(rbsp[i..i + 8].try_into().unwrap());
            if w.wrapping_sub(0x0101_0101_0101_0101) & !w & 0x8080_8080_8080_8080 == 0 {
                i += 8;
                continue;
            }
        }
        let b = rbsp[i];
        if b == 0 {
            if zeros >= 2 {
                out.extend_from_slice(&rbsp[start..i]);
                out.push(3);
                start = i;
                zeros = 1;
            } else {
                zeros += 1;
            }
        } else if zeros >= 2 && b <= 3 {
            out.extend_from_slice(&rbsp[start..i]);
            out.push(3);
            start = i;
            zeros = 0;
        } else {
            zeros = 0;
        }
        i += 1;
    }
    if start < rbsp.len() {
        out.extend_from_slice(&rbsp[start..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb_codes() {
        let mut b = Bits::default();
        // ue: 0 → 1, 1 → 010, 2 → 011, 3 → 00100; se: 1 → 010, -1 → 011.
        for v in [0, 1, 2, 3] {
            b.ue(v);
        }
        b.se(1);
        b.se(-1);
        b.trailing();
        // 1 010 011 00100 010 011 1 + pad: 1010 0110 0100 0100 1110 0000
        assert_eq!(b.bytes(), &[0xa6, 0x44, 0xe0]);
        b.clear();
        b.ue(u32::MAX - 1);
        b.trailing();
        assert_eq!(b.bytes().len(), 8);
    }

    #[test]
    fn emulation_prevention() {
        let mut out = Vec::new();
        nal(&mut out, 3, 7, &[0, 0, 1, 0, 0, 0, 0, 0, 4]);
        assert_eq!(out, [0, 0, 0, 1, 0x67, 0, 0, 3, 1, 0, 0, 3, 0, 0, 3, 0, 4]);
    }
}
