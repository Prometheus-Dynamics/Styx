//! Baseline Huffman coding of quantised blocks (T.81 F.1.2) into a byte-stuffed bit stream, and
//! the byte sinks the encoder writes to: a `Vec` that grows, or a caller's fixed buffer that
//! refuses what does not fit.

use crate::tables::{HuffSpec, ZIGZAG};

/// Where encoded bytes go.
pub(crate) trait ByteSink {
    fn push_bytes(&mut self, bytes: &[u8]);
}

impl ByteSink for Vec<u8> {
    #[inline]
    fn push_bytes(&mut self, bytes: &[u8]) {
        self.extend_from_slice(bytes);
    }
}

/// A caller's buffer. Bytes past its end are counted as an overflow, not written.
pub(crate) struct Fixed<'a> {
    buf: &'a mut [u8],
    len: usize,
    overflow: bool,
}

impl<'a> Fixed<'a> {
    pub(crate) fn new(buf: &'a mut [u8]) -> Self {
        Self {
            buf,
            len: 0,
            overflow: false,
        }
    }

    /// Bytes written, `None` when the data did not fit.
    pub(crate) fn written(&self) -> Option<usize> {
        (!self.overflow).then_some(self.len)
    }
}

impl ByteSink for Fixed<'_> {
    #[inline]
    fn push_bytes(&mut self, bytes: &[u8]) {
        match self.buf.get_mut(self.len..self.len + bytes.len()) {
            Some(dst) => dst.copy_from_slice(bytes),
            None => self.overflow = true,
        }
        self.len += bytes.len();
    }
}

/// Packed code and length of every symbol of one table (T.81 Annex C):
/// `(u32::from(len) << 16) | u32::from(code)` fits in one 1 KiB L1-resident array.
#[derive(Debug)]
pub(crate) struct HuffCodes {
    packed: [u32; 256],
}

impl HuffCodes {
    pub(crate) fn new(spec: &HuffSpec) -> Self {
        let mut packed = [0u32; 256];
        let (mut code, mut k) = (0u16, 0);
        for (len, &count) in (1u8..).zip(&spec.bits) {
            for _ in 0..count {
                let sym = usize::from(spec.vals[k]);
                packed[sym] = (u32::from(len) << 16) | u32::from(code);
                code += 1;
                k += 1;
            }
            code <<= 1;
        }
        Self { packed }
    }
}

/// The place in the zigzag scan of each coefficient in natural order: [`ZIGZAG`] the other way.
const PLACES: [u8; 64] = {
    let mut places = [0; 64];
    let mut place = 0;
    while place < 64 {
        places[ZIGZAG[place] as usize] = place as u8;
        place += 1;
    }
    places
};

/// Scratch buffer capacity in [`BitWriter`]. One worst-case 8x8 block (64 coeffs × 27 bits with
/// 100% 0xFF byte stuffing + EOB) emits at most 440 bytes; flushing once per block when
/// `pos >= SCRATCH_BLOCK_FLUSH` (512) guarantees `pos + 8 <= SCRATCH_CAP` for every symbol in the
/// block with zero per-coefficient buffer-capacity branches.
const SCRATCH_CAP: usize = 1024;
const SCRATCH_BLOCK_FLUSH: usize = 512;
const SCRATCH_FLUSH: usize = SCRATCH_CAP - 16;

/// Bits written most significant first into a sink, a 0x00 after every 0xFF.
///
/// Stages encoded bytes in a 1024-byte stack buffer so `block` keeps `acc`, `bits`, and `pos` in
/// registers across all 64 coefficients without aliasing through `&mut S` or checking flush bounds
/// per symbol.
pub(crate) struct BitWriter<'a, S: ByteSink> {
    out: &'a mut S,
    acc: u64,
    bits: u32,
    buf: [u8; SCRATCH_CAP],
    pos: usize,
}

/// Writes 4 big-endian bytes with JPEG 0xFF byte-stuffing into `buf[pos..]`, returning the new
/// position. Caller ensures `pos + 8 <= buf.len()`.
#[inline(always)]
fn emit32_stuffed(buf: &mut [u8; SCRATCH_CAP], mut pos: usize, w: u32) -> usize {
    let inv = !w;
    if (inv.wrapping_sub(0x0101_0101) & w & 0x8080_8080) == 0 {
        if let Some(dst) = buf.get_mut(pos..pos + 4) {
            dst.copy_from_slice(&w.to_be_bytes());
        }
        pos + 4
    } else {
        for byte in w.to_be_bytes() {
            buf[pos] = byte;
            pos += 1;
            if byte == 0xFF {
                buf[pos] = 0;
                pos += 1;
            }
        }
        pos
    }
}

impl<'a, S: ByteSink> BitWriter<'a, S> {
    pub(crate) fn new(out: &'a mut S) -> Self {
        Self {
            out,
            acc: 0,
            bits: 0,
            buf: [0u8; SCRATCH_CAP],
            pos: 0,
        }
    }

    #[inline(never)]
    fn flush_buf(&mut self, pos: usize) -> usize {
        self.out.push_bytes(&self.buf[..pos]);
        0
    }

    /// Emits any remaining whole bytes (less than 4).
    #[inline]
    fn drain_bytes(&mut self) {
        let mut pos = self.pos;
        if pos >= SCRATCH_FLUSH {
            pos = self.flush_buf(pos);
        }
        while self.bits >= 8 {
            self.bits -= 8;
            let byte = (self.acc >> self.bits) as u8;
            self.buf[pos] = byte;
            pos += 1;
            if byte == 0xFF {
                self.buf[pos] = 0;
                pos += 1;
            }
        }
        self.pos = pos;
    }

    /// Pads the last byte with one bits (T.81 F.1.2.3), leaving the stream on a byte boundary.
    pub(crate) fn flush(&mut self) {
        self.drain_bytes();
        if self.bits > 0 {
            let pad = 8 - self.bits;
            self.acc = (self.acc << pad) | u64::from((1u32 << pad) - 1);
            self.bits += pad;
            self.drain_bytes();
        }
        if self.pos > 0 {
            self.out.push_bytes(&self.buf[..self.pos]);
            self.pos = 0;
        }
    }

    /// A marker, written as it is (after [`Self::flush`]).
    pub(crate) fn marker(&mut self, marker: u8) {
        debug_assert_eq!(self.bits, 0, "a marker on a byte boundary only");
        debug_assert_eq!(self.pos, 0, "scratch flushed before marker");
        self.out.push_bytes(&[0xFF, marker]);
    }

    /// One block of quantised coefficients (natural order), its DC coded against `pred`
    /// (updated). Computes the non-zero mask via SIMD first.
    #[inline]
    pub(crate) fn block(&mut self, coefs: &[i16], pred: &mut i16, dc: &HuffCodes, ac: &HuffCodes) {
        let coefs: &[i16; 64] = coefs.try_into().expect("an 8x8 block has 64 coefficients");
        let nat_mask = styx_simd::jpeg::nonzero_mask_64(coefs);
        self.block_with_mask(coefs, nat_mask, pred, dc, ac);
    }

    /// One block of quantised coefficients (natural order) with its precomputed 64-bit natural
    /// non-zero mask (`(nat_mask >> k) & 1 == 1` iff `coefs[k] != 0`).
    #[inline]
    pub(crate) fn block_with_mask(
        &mut self,
        coefs: &[i16; 64],
        nat_mask: u64,
        pred: &mut i16,
        dc: &HuffCodes,
        ac: &HuffCodes,
    ) {
        let mut pos = self.pos;
        if pos >= SCRATCH_BLOCK_FLUSH {
            pos = self.flush_buf(pos);
        }
        let mut acc = self.acc;
        let mut bits = self.bits;

        macro_rules! emit_sym {
            ($table:expr, $sym:expr, $extra:expr, $size:expr) => {{
                let entry = $table.packed[usize::from($sym)];
                let hlen = entry >> 16;
                let hcode = entry & 0xFFFF;
                let n = hlen + $size;
                acc = (acc << n) | u64::from((hcode << $size) | $extra);
                bits += n;
                if bits >= 32 {
                    bits -= 32;
                    let w = (acc >> bits) as u32;
                    pos = emit32_stuffed(&mut self.buf, pos, w);
                }
            }};
        }

        // Baseline: DC differences fit 11 bits, AC values 10.
        let value = i32::from(coefs[0]).clamp(-2047, 2047);
        let diff = value - i32::from(*pred);
        *pred = value as i16;
        let (size, extra) = magnitude(diff);
        emit_sym!(dc, size as u8, extra, size);

        // Fast path for DC-only blocks (very common in chroma and flat luma): never touch
        // `coefs[1..64]` or run the zigzag scan loop.
        let mut ac_nat = nat_mask & !1;
        if ac_nat == 0 {
            emit_sym!(ac, 0x00u8, 0u32, 0u32);
            self.acc = acc;
            self.bits = bits;
            self.pos = pos;
            return;
        }

        // Map only the non-zero natural-order positions into the 64-bit zigzag scan mask.
        let mut scan = 0u64;
        while ac_nat != 0 {
            let k = ac_nat.trailing_zeros() as usize;
            ac_nat &= ac_nat - 1;
            scan |= 1u64 << PLACES[k];
        }

        let mut last = 0;
        while scan != 0 {
            let place = scan.trailing_zeros();
            scan &= scan - 1;
            let mut run = place - last - 1;
            last = place;
            let v = i32::from(coefs[usize::from(ZIGZAG[(place & 63) as usize])]);
            let v = v.clamp(-1023, 1023);
            while run >= 16 {
                emit_sym!(ac, 0xF0u8, 0u32, 0u32);
                run -= 16;
            }
            let (size, extra) = magnitude(v);
            emit_sym!(ac, ((run << 4) | size) as u8, extra, size);
        }
        if last < 63 {
            emit_sym!(ac, 0x00u8, 0u32, 0u32);
        }

        self.acc = acc;
        self.bits = bits;
        self.pos = pos;
    }
}

/// Branchless size category of `v` and its extra bits (negative values one less, T.81 F.1.2.1).
#[inline(always)]
fn magnitude(v: i32) -> (u32, u32) {
    let mask = v >> 31;
    let abs = ((v ^ mask) - mask) as u32;
    let size = abs.bit_width();
    let extra = v.wrapping_add(mask) as u32 & ((1u32 << size) - 1);
    (size, extra)
}
