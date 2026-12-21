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
/// `((u32::from(len) + (sym & 0xF)) << 27) | (u32::from(code) << (sym & 0xF))`,
/// fitting in one 1 KiB L1-resident array for zero-shift AC and DC symbol emission.
#[derive(Debug)]
pub(crate) struct HuffCodes {
    shifted: [u32; 256],
}

impl HuffCodes {
    pub(crate) fn new(spec: &HuffSpec) -> Self {
        let mut shifted = [0u32; 256];
        let (mut code, mut k) = (0u16, 0);
        for (len, &count) in (1u8..).zip(&spec.bits) {
            for _ in 0..count {
                let sym = usize::from(spec.vals[k]);
                let size = (sym & 0x0F) as u32;
                let total = u32::from(len) + size;
                debug_assert!(total <= 27 && size <= 11);
                shifted[sym] = (total << 27) | (u32::from(code) << size);
                code += 1;
                k += 1;
            }
            code <<= 1;
        }
        Self { shifted }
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

/// Row-byte to zigzag scan-mask LUT: `ROW_TO_SCAN[row][byte]` maps the 8 natural-order bits of
/// row `row` (skipping DC at `(row=0, col=0)`) directly into the 64-bit zigzag `scan` mask.
const ROW_TO_SCAN: [[u64; 256]; 8] = {
    let mut lut = [[0u64; 256]; 8];
    let mut row = 0;
    while row < 8 {
        let mut b = 0;
        while b < 256 {
            let mut scan = 0u64;
            let mut col = if row == 0 { 1 } else { 0 };
            while col < 8 {
                if (b & (1 << col)) != 0 {
                    scan |= 1u64 << PLACES[row * 8 + col];
                }
                col += 1;
            }
            lut[row][b] = scan;
            b += 1;
        }
        row += 1;
    }
    lut
};

/// Precomputed AC magnitude `(size << 10) | extra` for values `[-1023, 1023]`
/// indexed directly by two's-complement `(v as u16 & 2047) as usize` (eliminates `+ 1023` add;
/// slot `1024` = `-1024` unused; fits in 4 KiB L1-resident `u16`).
const MAG_LUT: [u16; 2048] = {
    let mut lut = [0u16; 2048];
    let mut idx = 0u32;
    while idx < 2048 {
        let v = if idx < 1024 {
            idx as i32
        } else {
            idx as i32 - 2048
        };
        let mask = v >> 31;
        let abs = ((v ^ mask) - mask) as u32;
        let size = abs.bit_width();
        let extra = (v.wrapping_add(mask) as u32) & ((1u32 << size) - 1);
        lut[idx as usize] = ((size << 10) | extra) as u16;
        idx += 1;
    }
    lut
};

/// Scratch buffer capacity in [`BitWriter`]. One worst-case 8x8 block (64 coeffs × 27 bits with
/// 100% 0xFF byte stuffing + EOB) emits at most 440 bytes; flushing once per block when
/// `pos >= SCRATCH_BLOCK_FLUSH` (3584) guarantees `pos + 16 <= SCRATCH_CAP` for every symbol in the
/// block with zero per-coefficient buffer-capacity branches.
pub(crate) const SCRATCH_CAP: usize = 4096;
const SCRATCH_BLOCK_FLUSH: usize = 3584;
/// Worst-case 4:2:0 MCU (6 blocks × 440 B = 2640 B) leaves 1456 B before `SCRATCH_CAP`.
const SCRATCH_MCU_FLUSH: usize = 1408;
/// Worst-case 8-block grayscale batch (8 × 440 B = 3520 B) leaves 576 B before `SCRATCH_CAP`.
const SCRATCH_GRAY_FLUSH: usize = 512;
const SCRATCH_FLUSH: usize = SCRATCH_CAP - 16;

/// Reusable byte scratch owned by [`JpegEncoder`](crate::JpegEncoder) so no per-frame stack buffer
/// is zero-initialized or heap-allocated.
pub(crate) struct BitScratch {
    buf: Box<[u8; SCRATCH_CAP]>,
}

impl BitScratch {
    pub(crate) fn new() -> Self {
        Self {
            buf: Box::new([0u8; SCRATCH_CAP]),
        }
    }
}

/// Bits written most significant first into a sink, a 0x00 after every 0xFF.
///
/// Stages encoded bytes in a reusable 4 KiB buffer so `block` keeps `acc`, `bits`, and `pos` in
/// registers across all 64 coefficients without aliasing through `&mut S` or checking flush bounds
/// per symbol.
pub(crate) struct BitWriter<'a, S: ByteSink> {
    out: &'a mut S,
    acc: u64,
    bits: u32,
    buf: &'a mut [u8; SCRATCH_CAP],
    pos: usize,
}

/// Cold byte-by-byte 0xFF stuffing path for a 64-bit word that contains at least one `0xFF` byte.
#[cold]
#[inline(never)]
fn stuff64_slow(buf: &mut [u8; SCRATCH_CAP], mut pos: usize, w: u64) -> usize {
    for byte in w.to_be_bytes() {
        let p = pos.min(SCRATCH_CAP - 1);
        buf[p] = byte;
        pos += 1;
        if byte == 0xFF {
            let p2 = pos.min(SCRATCH_CAP - 1);
            buf[p2] = 0;
            pos += 1;
        }
    }
    pos
}

/// Emits 8 big-endian bytes with JPEG `0xFF` byte stuffing into `buf[pos..]`.
#[inline(always)]
fn emit64_stuffed(buf: &mut [u8; SCRATCH_CAP], pos: usize, w: u64) -> usize {
    let has_ff = (!w).wrapping_sub(0x0101_0101_0101_0101) & w & 0x8080_8080_8080_8080;
    if has_ff != 0 {
        stuff64_slow(buf, pos, w)
    } else {
        debug_assert!(pos + 8 <= SCRATCH_CAP);
        // SAFETY: callers flush before entering each block/MCU/batch whenever `pos` exceeds the
        // matching `SCRATCH_*_FLUSH` threshold, leaving room for worst-case byte stuffing.
        unsafe {
            buf.as_mut_ptr()
                .add(pos)
                .cast::<u64>()
                .write_unaligned(w.to_be());
        }
        pos + 8
    }
}

/// Cold ZRL (`0xF0`, 16-zero run) emitter so the hot AC loop avoids a second inline copy of the
/// bit-packing and 0xFF-stuffing code. Takes `acc` and `free` by value so LLVM keeps them in
/// registers across the entire hot AC loop without stack spills.
#[cold]
#[inline(never)]
fn emit_zrl(
    buf: &mut [u8; SCRATCH_CAP],
    mut pos: usize,
    mut acc: u64,
    mut free: u32,
    ac: &HuffCodes,
    mut run: u32,
) -> (usize, u64, u32, u32) {
    let entry = ac.shifted[0xF0];
    let n = entry >> 27;
    let code = u64::from(entry & 0x07FF_FFFF);
    while run >= 16 {
        if n <= free {
            free -= n;
            acc |= code << free;
        } else {
            let spill = n - free;
            let full = acc | (code >> spill);
            pos = emit64_stuffed(buf, pos, full);
            free = 64 - spill;
            acc = code << free;
        }
        run -= 16;
    }
    (pos, acc, free, run)
}

impl<'a, S: ByteSink> BitWriter<'a, S> {
    pub(crate) fn new(out: &'a mut S, scratch: &'a mut BitScratch) -> Self {
        Self {
            out,
            acc: 0,
            bits: 0, // unused? We keep `bits` as `free` or `used`! Let's keep `bits` = used bits (0..=64) in MSB-aligned `acc`!
            buf: &mut scratch.buf,
            pos: 0,
        }
    }

    #[inline(never)]
    fn flush_buf(&mut self, pos: usize) -> usize {
        self.out.push_bytes(&self.buf[..pos]);
        0
    }

    /// Emits any remaining whole bytes (less than 8) from MSB-aligned `self.acc`.
    #[inline]
    fn drain_bytes(&mut self) {
        let mut pos = self.pos;
        if pos >= SCRATCH_FLUSH {
            pos = self.flush_buf(pos);
        }
        while self.bits >= 8 {
            let byte = (self.acc >> 56) as u8;
            self.acc <<= 8;
            self.bits -= 8;
            let p = pos.min(SCRATCH_CAP - 1);
            self.buf[p] = byte;
            pos += 1;
            if byte == 0xFF {
                let p2 = pos.min(SCRATCH_CAP - 1);
                self.buf[p2] = 0;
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
            self.acc |= u64::from((1u32 << pad) - 1) << (64 - 8);
            self.bits = 8;
            self.drain_bytes();
        }
        self.acc = 0;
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
    pub(crate) fn block(&mut self, coefs: &[i16], pred: &mut i16, pair: &[HuffCodes; 2]) {
        let coefs: &[i16; 64] = coefs.try_into().expect("an 8x8 block has 64 coefficients");
        let nat_mask = styx_simd::jpeg::nonzero_mask_64(coefs);
        self.block_with_mask(coefs, nat_mask, pred, pair);
    }

    /// Encodes a full 4:2:0 MCU row of precomputed zig-zag blocks, keeping `pos`, `acc`, and
    /// `free` in locals across all 6 blocks per MCU and checking scratch flush once per MCU.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn zigzag_row_420(
        &mut self,
        lh: &[HuffCodes; 2],
        ch: &[HuffCodes; 2],
        preds: &mut [i16; 3],
        top: &[i16],
        top_m: &[u64],
        bottom: &[i16],
        bottom_m: &[u64],
        cb: &[i16],
        cb_m: &[u64],
        cr: &[i16],
        cr_m: &[u64],
        bw: usize,
    ) {
        let mcus = bw / 2;
        let top_b = top.as_chunks::<64>().0;
        let bot_b = bottom.as_chunks::<64>().0;
        let cb_b = cb.as_chunks::<64>().0;
        let cr_b = cr.as_chunks::<64>().0;
        assert!(
            top_b.len() >= bw
                && bot_b.len() >= bw
                && top_m.len() >= bw
                && bottom_m.len() >= bw
                && cb_b.len() >= mcus
                && cr_b.len() >= mcus
                && cb_m.len() >= mcus
                && cr_m.len() >= mcus
        );
        let mut pos = self.pos;
        let mut acc = self.acc;
        let mut free = 64 - self.bits;
        for x in 0..mcus {
            if pos >= SCRATCH_MCU_FLUSH {
                pos = self.flush_buf(pos);
            }
            let buf = &mut *self.buf;
            let x2 = 2 * x;
            (pos, free, acc) = block_zigzag_raw(
                buf,
                pos,
                free,
                acc,
                &top_b[x2],
                top_m[x2],
                &mut preds[0],
                lh,
            );
            (pos, free, acc) = block_zigzag_raw(
                buf,
                pos,
                free,
                acc,
                &top_b[x2 + 1],
                top_m[x2 + 1],
                &mut preds[0],
                lh,
            );
            (pos, free, acc) = block_zigzag_raw(
                buf,
                pos,
                free,
                acc,
                &bot_b[x2],
                bottom_m[x2],
                &mut preds[0],
                lh,
            );
            (pos, free, acc) = block_zigzag_raw(
                buf,
                pos,
                free,
                acc,
                &bot_b[x2 + 1],
                bottom_m[x2 + 1],
                &mut preds[0],
                lh,
            );
            (pos, free, acc) = block_zigzag_raw(
                buf,
                pos,
                free,
                acc,
                &cb_b[x],
                cb_m[x],
                &mut preds[1],
                ch,
            );
            (pos, free, acc) = block_zigzag_raw(
                buf,
                pos,
                free,
                acc,
                &cr_b[x],
                cr_m[x],
                &mut preds[2],
                ch,
            );
        }
        self.acc = acc;
        self.bits = 64 - free;
        self.pos = pos;
    }

    /// Encodes a full grayscale MCU row of precomputed zig-zag blocks, keeping `pos`, `acc`, and
    /// `free` in locals across 8-block batches and checking scratch flush once per batch.
    pub(crate) fn zigzag_row_gray(
        &mut self,
        lh: &[HuffCodes; 2],
        pred: &mut i16,
        coefs: &[i16],
        masks: &[u64],
        bw: usize,
    ) {
        let blocks = coefs.as_chunks::<64>().0;
        assert!(blocks.len() >= bw && masks.len() >= bw);
        let mut pos = self.pos;
        let mut acc = self.acc;
        let mut free = 64 - self.bits;
        for chunk_start in (0..bw).step_by(8) {
            if pos >= SCRATCH_GRAY_FLUSH {
                pos = self.flush_buf(pos);
            }
            let buf = &mut *self.buf;
            let end = (chunk_start + 8).min(bw);
            for (x, &mask) in (chunk_start..end).zip(&masks[chunk_start..end]) {
                (pos, free, acc) =
                    block_zigzag_raw(buf, pos, free, acc, &blocks[x], mask, pred, lh);
            }
        }
        self.acc = acc;
        self.bits = 64 - free;
        self.pos = pos;
    }

    /// One block of quantised coefficients (natural order) with its precomputed 64-bit natural
    /// non-zero mask (`(nat_mask >> k) & 1 == 1` iff `coefs[k] != 0`).
    #[inline]
    pub(crate) fn block_with_mask(
        &mut self,
        coefs: &[i16; 64],
        nat_mask: u64,
        pred: &mut i16,
        pair: &[HuffCodes; 2],
    ) {
        let [dc, ac] = pair;
        let mut pos = self.pos;
        if pos >= SCRATCH_BLOCK_FLUSH {
            pos = self.flush_buf(pos);
        }
        let mut acc = self.acc;
        let mut free = 64 - self.bits;
        let buf = &mut *self.buf;

        macro_rules! emit_shifted {
            ($table:expr, $sym:expr, $extra:expr) => {{
                let entry = $table.shifted[usize::from($sym)];
                let n = entry >> 27;
                let code_bits = u64::from((entry & 0x07FF_FFFF) | $extra);
                if n <= free {
                    free -= n;
                    acc |= code_bits << free;
                } else {
                    let spill = n - free;
                    let full = acc | (code_bits >> spill);
                    pos = emit64_stuffed(buf, pos, full);
                    free = 64 - spill;
                    acc = code_bits << free;
                }
            }};
        }

        // Baseline: DC differences fit 11 bits, AC values 10.
        let value = i32::from(coefs[0]).clamp(-2047, 2047);
        let diff = value - i32::from(*pred);
        *pred = value as i16;
        let (size, extra) = magnitude(diff);
        emit_shifted!(dc, size as u8, extra);

        // Fast path for DC-only blocks (very common in chroma and flat luma): never touch
        // `coefs[1..64]` or run the zigzag scan loop.
        if (nat_mask & !1) == 0 {
            emit_shifted!(ac, 0x00u8, 0u32);
            self.acc = acc;
            self.bits = 64 - free;
            self.pos = pos;
            return;
        }

        // Map all 8 rows of natural-order non-zero bits into the 64-bit zigzag scan mask via
        // 8 independent L1-resident byte lookups (no serial bit-scatter loop).
        let mut scan = ROW_TO_SCAN[0][(nat_mask as u8) as usize]
            | ROW_TO_SCAN[1][((nat_mask >> 8) as u8) as usize]
            | ROW_TO_SCAN[2][((nat_mask >> 16) as u8) as usize]
            | ROW_TO_SCAN[3][((nat_mask >> 24) as u8) as usize]
            | ROW_TO_SCAN[4][((nat_mask >> 32) as u8) as usize]
            | ROW_TO_SCAN[5][((nat_mask >> 40) as u8) as usize]
            | ROW_TO_SCAN[6][((nat_mask >> 48) as u8) as usize]
            | ROW_TO_SCAN[7][((nat_mask >> 56) as u8) as usize];

        let mut last = 0;
        while scan != 0 {
            let place = scan.trailing_zeros();
            scan &= scan - 1;
            let mut run = place - last - 1;
            last = place;
            let v = i32::from(coefs[usize::from(ZIGZAG[(place & 63) as usize])]).clamp(-1023, 1023);
            if run >= 16 {
                (pos, acc, free, run) = emit_zrl(buf, pos, acc, free, ac, run);
            }
            let mag = u32::from(MAG_LUT[(v as u16 & 2047) as usize]);
            let size = mag >> 10;
            let extra = mag & 0x3FF;
            emit_shifted!(ac, ((run << 4) | size) as u8, extra);
        }
        if last < 63 {
            emit_shifted!(ac, 0x00u8, 0u32);
        }

        self.acc = acc;
        self.bits = 64 - free;
        self.pos = pos;
    }
}

/// Fast zig-zag block encoder taking unpacked `(pos, free, acc)` directly in registers.
/// Uses a single moving output pointer `ptr` inside the AC loop to relieve x86_64 GPR pressure
/// so `ac.shifted` and `MAG_LUT` stay pinned in registers.
#[inline]
#[allow(clippy::too_many_arguments)]
fn block_zigzag_raw(
    buf: &mut [u8; SCRATCH_CAP],
    pos: usize,
    mut free: u32,
    mut acc: u64,
    coefs: &[i16; 64],
    scan_mask: u64,
    pred: &mut i16,
    pair: &[HuffCodes; 2],
) -> (usize, u32, u64) {
    let [dc, ac] = pair;
    let buf_base = buf.as_mut_ptr();
    // SAFETY: caller ensures `pos` leaves worst-case space for this block in `buf`.
    let mut ptr = unsafe { buf_base.add(pos) };

    macro_rules! emit_ptr {
        ($w:expr) => {{
            let w: u64 = $w;
            let has_ff = (!w).wrapping_sub(0x0101_0101_0101_0101) & w & 0x8080_8080_8080_8080;
            if has_ff != 0 {
                let cur_pos = (ptr as usize) - (buf_base as usize);
                let new_pos = stuff64_slow(buf, cur_pos, w);
                // SAFETY: `new_pos <= SCRATCH_CAP`.
                ptr = unsafe { buf_base.add(new_pos) };
            } else {
                // SAFETY: caller flushed before block if near `SCRATCH_CAP`.
                unsafe {
                    ptr.cast::<u64>().write_unaligned(w.to_be());
                    ptr = ptr.add(8);
                }
            }
        }};
    }

    macro_rules! emit_shifted {
        ($shifted:expr, $sym:expr, $extra:expr) => {{
            // SAFETY: `$sym < 256`.
            let entry = unsafe { *$shifted.get_unchecked($sym) };
            let n = entry >> 27;
            let code_bits = u64::from((entry & 0x07FF_FFFF) | $extra);
            if n <= free {
                free -= n;
                acc |= code_bits << free;
            } else {
                let spill = n - free;
                let full = acc | (code_bits >> spill);
                emit_ptr!(full);
                free = 64 - spill;
                acc = code_bits << free;
            }
        }};
    }

    // Baseline: DC differences fit 11 bits, AC values 10.
    let value = i32::from(coefs[0]);
    debug_assert!((-2047..=2047).contains(&value));
    let diff = value - i32::from(*pred);
    *pred = value as i16;
    let (size, extra) = magnitude(diff);
    emit_shifted!(&dc.shifted, size as usize, extra);

    let ac_shifted = &ac.shifted;
    let mut scan = scan_mask & !1;
    if scan == 0 {
        emit_shifted!(ac_shifted, 0usize, 0u32);
        return ((ptr as usize) - (buf_base as usize), free, acc);
    }

    let mag_ptr = MAG_LUT.as_ptr();
    let coef_ptr = coefs.as_ptr();
    let mut last = 0u32;
    while scan != 0 {
        let place = scan.trailing_zeros();
        scan &= scan - 1;
        let mut run = place - last - 1;
        last = place;
        // SAFETY: `place < 64` because `scan` is non-zero `u64`.
        let v = unsafe { *coef_ptr.add((place & 63) as usize) };
        debug_assert!((-1023..=1023).contains(&v));
        if run >= 16 {
            let cur_pos = (ptr as usize) - (buf_base as usize);
            let (new_pos, new_acc, new_free, new_run) =
                emit_zrl(buf, cur_pos, acc, free, ac, run);
            // SAFETY: `new_pos <= SCRATCH_CAP`.
            ptr = unsafe { buf_base.add(new_pos) };
            acc = new_acc;
            free = new_free;
            run = new_run;
        }
        // SAFETY: `(v as u16 & 2047) < 2048`.
        let mag = u32::from(unsafe { *mag_ptr.add((v as u16 & 2047) as usize) });
        let size = mag >> 10;
        let extra = mag & 0x3FF;
        emit_shifted!(ac_shifted, ((run << 4) | size) as usize, extra);
    }
    if last < 63 {
        emit_shifted!(ac_shifted, 0usize, 0u32);
    }

    ((ptr as usize) - (buf_base as usize), free, acc)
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
