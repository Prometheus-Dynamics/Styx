//! Compact, zero-allocation `#![no_std]` pure-integer baseline JPEG (JFIF) encoder.
//!
//! Uses a 32-bit integer Loeffler 8x8 forward DCT, per-frame precomputed 32-bit reciprocal
//! quantisation (zero division in the block loop), compile-time T.81 Annex K Huffman encode
//! tables, and a 32-bit byte-stuffing bitstream writer with no heap allocation, no floating-point
//! operations, no 64-bit arithmetic helpers, and no formatting machinery.

/// Natural (row-major) index of each zig-zag position `0..64` (ITU-T T.81 Figure A.6).
const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// ITU-T T.81 Annex K.1 luminance quantisation table (natural order).
const LUMA_QUANT_NATURAL: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

/// ITU-T T.81 Annex K.1 chrominance quantisation table (natural order).
const CHROMA_QUANT_NATURAL: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

/// Annex K.3 Table K.3 (luminance DC).
const DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_LUMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

/// Annex K.3 Table K.5 (luminance AC).
const AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7D];
const AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7,
    0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5,
    0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2,
    0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];

/// Annex K.3 Table K.4 (chrominance DC).
const DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_CHROMA_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

/// Annex K.3 Table K.6 (chrominance AC).
const AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const AC_CHROMA_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0,
    0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26,
    0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5,
    0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3,
    0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA,
    0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];

/// Compile-time Huffman encoder lookup builder: each entry packs `(len << 16) | code`.
const fn build_huff_lut<const N: usize>(bits: &[u8; 16], vals: &[u8]) -> [u32; N] {
    let mut table = [0u32; N];
    let mut code = 0u32;
    let mut k = 0usize;
    let mut bit_len = 1u32;
    while bit_len <= 16 {
        let count = bits[(bit_len - 1) as usize] as usize;
        let mut i = 0usize;
        while i < count {
            let sym = vals[k] as usize;
            if sym < N {
                table[sym] = (bit_len << 16) | code;
            }
            code += 1;
            k += 1;
            i += 1;
        }
        code <<= 1;
        bit_len += 1;
    }
    table
}

const DC_LUMA_LUT: [u32; 12] = build_huff_lut(&DC_LUMA_BITS, &DC_LUMA_VALS);
const AC_LUMA_LUT: [u32; 256] = build_huff_lut(&AC_LUMA_BITS, &AC_LUMA_VALS);
const DC_CHROMA_LUT: [u32; 12] = build_huff_lut(&DC_CHROMA_BITS, &DC_CHROMA_VALS);
const AC_CHROMA_LUT: [u32; 256] = build_huff_lut(&AC_CHROMA_BITS, &AC_CHROMA_VALS);

/// Bit-length of `0..256` without calling `leading_zeros` (avoids `__clzsi2` on RV32IMC).
const MAG_LUT: [u8; 256] = {
    let mut lut = [0u8; 256];
    let mut i = 1usize;
    while i < 256 {
        let mut x = i;
        let mut n = 0u8;
        while x != 0 {
            n += 1;
            x >>= 1;
        }
        lut[i] = n;
        i += 1;
    }
    lut
};

/// Quality-scaled quantisation table stored in zig-zag order with exact 32-bit reciprocal
/// multipliers for dividing Loeffler outputs (`8 * F(v, u)`) by `8 * Q` with zero divisions.
struct QuantTable {
    /// Packed `(shift << 8) | q` where `q ∈ 1..=255` and `shift = 18 + bit_len(q) ∈ 19..=26`.
    q_shift: [u32; 64],
    /// Exact reciprocal `ceil(2^(15 + bit_len(q)) / q) ∈ 32769..=65536`.
    mul: [u32; 64],
}

impl QuantTable {
    #[inline(never)]
    fn from_natural(base_natural: &[u8; 64], quality: u8) -> Self {
        let q = u32::from(quality.clamp(1, 100));
        let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };
        let mut q_shift = [0u32; 64];
        let mut mul = [0u32; 64];
        for i in 0..64 {
            let base = u32::from(base_natural[usize::from(ZIGZAG[i])]);
            let qv = ((base * scale + 50) / 100).clamp(1, 255);
            let k = u32::from(MAG_LUT[qv as usize]);
            let num = 1u32 << (15 + k);
            let m = num.div_ceil(qv);
            let shift = 18 + k;
            q_shift[i] = (shift << 8) | qv;
            mul[i] = m;
        }
        Self { q_shift, mul }
    }

    /// Quantises `c = 8 * F(v, u)` at zig-zag index `i` as `sign(c) * ((|c| + 4*Q) / (8*Q))`.
    #[inline(always)]
    fn quantize(&self, i: usize, c: i32) -> i32 {
        let sign = c >> 31;
        let abs = ((c ^ sign) - sign) as u32;
        let qs = self.q_shift[i];
        let qv = qs & 0xFF;
        let shift = qs >> 8;
        let mag = ((abs + (qv << 2)) * self.mul[i]) >> shift;
        ((mag as i32) ^ sign) - sign
    }
}

/// Pure 32-bit byte-stuffing JPEG bitstream writer into a caller-owned slice.
struct BitWriter<'a> {
    out: &'a mut [u8],
    pos: usize,
    acc: u32,
    bits: u32,
    overflow: u32,
}

impl<'a> BitWriter<'a> {
    fn new(out: &'a mut [u8]) -> Self {
        Self {
            out,
            pos: 0,
            acc: 0,
            bits: 0,
            overflow: 0,
        }
    }

    #[inline(always)]
    fn is_overflow(&self) -> bool {
        self.overflow != 0
    }

    #[inline(always)]
    fn push_byte(&mut self, b: u8) {
        if let Some(slot) = self.out.get_mut(self.pos) {
            *slot = b;
            self.pos += 1;
        } else {
            self.overflow = 1;
        }
    }

    #[inline(never)]
    fn push_bytes(&mut self, bytes: &[u8]) {
        let Some(end) = self.pos.checked_add(bytes.len()) else {
            self.overflow = 1;
            return;
        };
        if let Some(dst) = self.out.get_mut(self.pos..end) {
            for (d, &s) in dst.iter_mut().zip(bytes) {
                *d = s;
            }
            self.pos = end;
        } else {
            self.overflow = 1;
        }
    }

    fn push_u16_be(&mut self, v: u16) {
        self.push_byte((v >> 8) as u8);
        self.push_byte(v as u8);
    }

    /// Writes the low `len` bits (`len <= 16`) of `value` MSB-first, stuffing `0x00` after `0xFF`.
    #[inline(always)]
    fn put_bits(&mut self, value: u32, len: u32) {
        self.acc = (self.acc << len) | value;
        self.bits += len;
        while self.bits >= 8 {
            self.bits -= 8;
            let byte = (self.acc >> self.bits) as u8;
            self.push_byte(byte);
            if byte == 0xFF {
                self.push_byte(0x00);
            }
        }
    }

    /// Pads any remaining partial byte with `1` bits per ITU-T T.81 F.1.2.3.
    fn flush_bits(&mut self) {
        if self.bits > 0 {
            let pad = 8 - self.bits;
            self.put_bits((1u32 << pad) - 1, pad);
        }
    }

    fn finish(mut self) -> Option<usize> {
        self.flush_bits();
        self.push_byte(0xFF);
        self.push_byte(0xD9);
        if self.overflow == 0 {
            Some(self.pos)
        } else {
            None
        }
    }
}

/// Writes JFIF 1.01 headers (SOI, APP0, DQT, SOF0, DHT, SOS) for grayscale (`color == false`)
/// or YCbCr 4:2:0 (`color == true`).
fn write_headers(
    w: &mut BitWriter<'_>,
    width: u16,
    height: u16,
    qt_y: &QuantTable,
    qt_c: Option<&QuantTable>,
) {
    let color = qt_c.is_some();
    // SOI + APP0 JFIF 1.01 (no density, no thumbnail).
    w.push_bytes(&[
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00,
    ]);

    // DQT: 1 table (65 B) for grayscale, 2 tables (130 B) for color.
    let dqt_len: u16 = if color { 2 + 130 } else { 2 + 65 };
    w.push_byte(0xFF);
    w.push_byte(0xDB);
    w.push_u16_be(dqt_len);
    w.push_byte(0x00);
    for i in 0..64 {
        w.push_byte((qt_y.q_shift[i] & 0xFF) as u8);
    }
    if let Some(qt_c) = qt_c {
        w.push_byte(0x01);
        for i in 0..64 {
            w.push_byte((qt_c.q_shift[i] & 0xFF) as u8);
        }
    }

    // SOF0: baseline DCT, 8-bit sample precision.
    let comps: u8 = if color { 3 } else { 1 };
    w.push_byte(0xFF);
    w.push_byte(0xC0);
    w.push_u16_be(8 + 3 * u16::from(comps));
    w.push_byte(8);
    w.push_u16_be(height);
    w.push_u16_be(width);
    w.push_byte(comps);
    if color {
        w.push_bytes(&[1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
    } else {
        w.push_bytes(&[1, 0x11, 0]);
    }

    // DHT: DC0 + AC0 (+ DC1 + AC1 for color).
    let dht_payload: u16 = if color {
        2 * (17 + 12 + 17 + 162)
    } else {
        17 + 12 + 17 + 162
    };
    w.push_byte(0xFF);
    w.push_byte(0xC4);
    w.push_u16_be(2 + dht_payload);
    w.push_byte(0x00);
    w.push_bytes(&DC_LUMA_BITS);
    w.push_bytes(&DC_LUMA_VALS);
    w.push_byte(0x10);
    w.push_bytes(&AC_LUMA_BITS);
    w.push_bytes(&AC_LUMA_VALS);
    if color {
        w.push_byte(0x01);
        w.push_bytes(&DC_CHROMA_BITS);
        w.push_bytes(&DC_CHROMA_VALS);
        w.push_byte(0x11);
        w.push_bytes(&AC_CHROMA_BITS);
        w.push_bytes(&AC_CHROMA_VALS);
    }

    // SOS: single interleaved baseline scan.
    w.push_byte(0xFF);
    w.push_byte(0xDA);
    w.push_u16_be(6 + 2 * u16::from(comps));
    w.push_byte(comps);
    if color {
        w.push_bytes(&[1, 0x00, 2, 0x11, 3, 0x11]);
    } else {
        w.push_bytes(&[1, 0x00]);
    }
    w.push_bytes(&[0x00, 0x3F, 0x00]);
}

/// In-place 32-bit integer Loeffler 8x8 forward DCT (Q13 constants, `PASS1_BITS = 2`).
///
/// Expects level-shifted samples in `[-128, 127]` and produces `8 * F(v, u)` in natural
/// (row-major) order without overflowing `i32`.
pub(crate) fn fdct_8x8_loeffler(block: &mut [i32; 64]) {
    // Pass 1: rows (output scaled by 4).
    for r in 0..8 {
        let base = r * 8;
        let s0 = block[base];
        let s1 = block[base + 1];
        let s2 = block[base + 2];
        let s3 = block[base + 3];
        let s4 = block[base + 4];
        let s5 = block[base + 5];
        let s6 = block[base + 6];
        let s7 = block[base + 7];

        let tmp0 = s0 + s7;
        let tmp7 = s0 - s7;
        let tmp1 = s1 + s6;
        let tmp6 = s1 - s6;
        let tmp2 = s2 + s5;
        let tmp5 = s2 - s5;
        let tmp3 = s3 + s4;
        let tmp4 = s3 - s4;

        let tmp10 = tmp0 + tmp3;
        let tmp13 = tmp0 - tmp3;
        let tmp11 = tmp1 + tmp2;
        let tmp12 = tmp1 - tmp2;

        block[base] = (tmp10 + tmp11) << 2;
        block[base + 4] = (tmp10 - tmp11) << 2;

        let z1 = (tmp12 + tmp13) * 4433;
        block[base + 2] = (z1 + tmp13 * 6270 + (1 << 10)) >> 11;
        block[base + 6] = (z1 - tmp12 * 15137 + (1 << 10)) >> 11;

        let z1 = tmp4 + tmp7;
        let z2 = tmp5 + tmp6;
        let z3 = tmp4 + tmp6;
        let z4 = tmp5 + tmp7;
        let z5 = (z3 + z4) * 9633;

        let t4 = tmp4 * 2446;
        let t5 = tmp5 * 16819;
        let t6 = tmp6 * 25172;
        let t7 = tmp7 * 12299;
        let z1 = z1 * -7373;
        let z2 = z2 * -20995;
        let z3 = z3 * -16069 + z5;
        let z4 = z4 * -3196 + z5;

        block[base + 7] = (t4 + z1 + z3 + (1 << 10)) >> 11;
        block[base + 5] = (t5 + z2 + z4 + (1 << 10)) >> 11;
        block[base + 3] = (t6 + z2 + z3 + (1 << 10)) >> 11;
        block[base + 1] = (t7 + z1 + z4 + (1 << 10)) >> 11;
    }

    // Pass 2: columns (output scaled by 8 * orthonormal DCT-II).
    for c in 0..8 {
        let s0 = block[c];
        let s1 = block[c + 8];
        let s2 = block[c + 16];
        let s3 = block[c + 24];
        let s4 = block[c + 32];
        let s5 = block[c + 40];
        let s6 = block[c + 48];
        let s7 = block[c + 56];

        let tmp0 = s0 + s7;
        let tmp7 = s0 - s7;
        let tmp1 = s1 + s6;
        let tmp6 = s1 - s6;
        let tmp2 = s2 + s5;
        let tmp5 = s2 - s5;
        let tmp3 = s3 + s4;
        let tmp4 = s3 - s4;

        let tmp10 = tmp0 + tmp3;
        let tmp13 = tmp0 - tmp3;
        let tmp11 = tmp1 + tmp2;
        let tmp12 = tmp1 - tmp2;

        block[c] = (tmp10 + tmp11 + 2) >> 2;
        block[c + 32] = (tmp10 - tmp11 + 2) >> 2;

        let z1 = (tmp12 + tmp13) * 4433;
        block[c + 16] = (z1 + tmp13 * 6270 + (1 << 14)) >> 15;
        block[c + 48] = (z1 - tmp12 * 15137 + (1 << 14)) >> 15;

        let z1 = tmp4 + tmp7;
        let z2 = tmp5 + tmp6;
        let z3 = tmp4 + tmp6;
        let z4 = tmp5 + tmp7;
        let z5 = (z3 + z4) * 9633;

        let t4 = tmp4 * 2446;
        let t5 = tmp5 * 16819;
        let t6 = tmp6 * 25172;
        let t7 = tmp7 * 12299;
        let z1 = z1 * -7373;
        let z2 = z2 * -20995;
        let z3 = z3 * -16069 + z5;
        let z4 = z4 * -3196 + z5;

        block[c + 56] = (t4 + z1 + z3 + (1 << 14)) >> 15;
        block[c + 40] = (t5 + z2 + z4 + (1 << 14)) >> 15;
        block[c + 24] = (t6 + z2 + z3 + (1 << 14)) >> 15;
        block[c + 8] = (t7 + z1 + z4 + (1 << 14)) >> 15;
    }
}

/// Computes `(category, extra_bits)` for a signed JPEG coefficient (`|v| <= 2047`) without `__clz`.
#[inline(always)]
fn magnitude_bits(v: i32) -> (u32, u32) {
    let sign = v >> 31;
    let abs = ((v ^ sign) - sign) as u32;
    let size = if abs < 256 {
        u32::from(MAG_LUT[abs as usize])
    } else {
        8 + u32::from(MAG_LUT[(abs >> 8) as usize])
    };
    let mask = (1u32 << size) - 1;
    let extra = ((v + sign) as u32) & mask;
    (size, extra)
}

/// Runs FDCT, reciprocal quantisation in zig-zag order, and Huffman entropy coding on one 8x8 block.
fn encode_block(
    w: &mut BitWriter<'_>,
    block: &mut [i32; 64],
    qt: &QuantTable,
    dc_lut: &[u32; 12],
    ac_lut: &[u32; 256],
    dc_pred: &mut i32,
) {
    // Fast flat-block bypass: constant block `v` has exact Loeffler output `DC = 64 * v`, all AC = 0.
    let first = block[0];
    let mut diff_or = 0i32;
    for &v in &block[1..] {
        diff_or |= v ^ first;
    }
    let is_flat = diff_or == 0;
    let dc_raw = if is_flat {
        first << 6
    } else {
        fdct_8x8_loeffler(block);
        block[0]
    };

    // DC coefficient (clamped to [-1024, 1023] so diff stays within [-2047, 2047] -> size <= 11).
    let dc = qt.quantize(0, dc_raw).clamp(-1024, 1023);
    let diff = dc - *dc_pred;
    *dc_pred = dc;
    let (dc_size, dc_extra) = magnitude_bits(diff);
    let dc_entry = dc_lut[dc_size as usize];
    w.put_bits(dc_entry & 0xFFFF, dc_entry >> 16);
    if dc_size != 0 {
        w.put_bits(dc_extra, dc_size);
    }

    if is_flat {
        let eob_entry = ac_lut[0x00];
        w.put_bits(eob_entry & 0xFFFF, eob_entry >> 16);
        return;
    }

    // AC coefficients in zig-zag order (clamped to [-1023, 1023] -> size <= 10).
    let zrl_entry = ac_lut[0xF0];
    let zrl_code = zrl_entry & 0xFFFF;
    let zrl_len = zrl_entry >> 16;
    let mut run = 0u32;
    for k in 1..64 {
        let c = block[usize::from(ZIGZAG[k])];
        let qv = qt.q_shift[k] & 0xFF;
        // Exact zero check: `(|c| + 4*Q) / (8*Q) == 0` iff `|c| < 4*Q`.
        if (c.wrapping_add(((qv << 2) as i32) - 1) as u32) < ((qv << 3) - 1) {
            run += 1;
            continue;
        }
        let coef = qt.quantize(k, c).clamp(-1023, 1023);
        while run >= 16 {
            w.put_bits(zrl_code, zrl_len);
            run -= 16;
        }
        let (ac_size, ac_extra) = magnitude_bits(coef);
        let sym = ((run << 4) | ac_size) as usize;
        let ac_entry = ac_lut[sym];
        w.put_bits(ac_entry & 0xFFFF, ac_entry >> 16);
        w.put_bits(ac_extra, ac_size);
        run = 0;
    }
    if run > 0 {
        let eob_entry = ac_lut[0x00];
        w.put_bits(eob_entry & 0xFFFF, eob_entry >> 16);
    }
}

/// Validates 2D slice dimensions (`1..=65535`) and minimum element length without panicking.
#[inline(always)]
fn check_dims(len: usize, width: usize, height: usize, stride: usize, min_row: usize) -> bool {
    if width == 0 || height == 0 || width > 65535 || height > 65535 || stride < min_row {
        return false;
    }
    match (height - 1)
        .checked_mul(stride)
        .and_then(|n| n.checked_add(min_row))
    {
        Some(req) => len >= req,
        None => false,
    }
}

/// Encodes an 8-bit grayscale (`R8`) image as a baseline JFIF grayscale JPEG (1-component `SOF0`).
///
/// Partial 8x8 edge blocks are padded by repeating the last valid pixel horizontally and
/// vertically. `quality` is clamped to `1..=100`.
///
/// Returns `Some(written_bytes)` on success, or `None` if `width`/`height` are outside
/// `1..=65535`, `src` is smaller than `(height - 1) * stride + width`, or `out` is too small.
pub fn r8_to_jpeg(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    quality: u8,
    out: &mut [u8],
) -> Option<usize> {
    if !check_dims(src.len(), width, height, stride, width) {
        return None;
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    write_headers(&mut w, width as u16, height as u16, &qt_y, None);
    if w.is_overflow() {
        return None;
    }

    let mut dc_pred = 0i32;
    let mut block = [0i32; 64];
    let last_x = width - 1;
    let last_y = height - 1;

    let mut by = 0usize;
    while by < height {
        let full_y = by + 8 <= height;
        let mut bx = 0usize;
        while bx < width {
            if full_y && bx + 8 <= width {
                for r in 0..8 {
                    let row_off = (by + r) * stride + bx;
                    let srow = &src[row_off..row_off + 8];
                    let dst = &mut block[r * 8..r * 8 + 8];
                    for c in 0..8 {
                        dst[c] = i32::from(srow[c]) - 128;
                    }
                }
            } else {
                for r in 0..8 {
                    let sy = (by + r).min(last_y);
                    let row_off = sy * stride;
                    let dst_off = r * 8;
                    for c in 0..8 {
                        let sx = (bx + c).min(last_x);
                        block[dst_off + c] = i32::from(src[row_off + sx]) - 128;
                    }
                }
            }
            encode_block(
                &mut w,
                &mut block,
                &qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut dc_pred,
            );
            if w.is_overflow() {
                return None;
            }
            bx += 8;
        }
        by += 8;
    }

    w.finish()
}

/// Unpacks one little-endian `RGB565` pixel into 8-bit `(R, G, B)` via bit replication.
#[inline(always)]
fn unpack_rgb565_le(px: u16) -> (u32, u32, u32) {
    let p = u32::from(px);
    let r5 = (p >> 11) & 0x1F;
    let g6 = (p >> 5) & 0x3F;
    let b5 = p & 0x1F;
    let r = (r5 << 3) | (r5 >> 2);
    let g = (g6 << 2) | (g6 >> 4);
    let b = (b5 << 3) | (b5 >> 2);
    (r, g, b)
}

/// Level-shifted full-range BT.601 luma (`Y - 128 ∈ [-128, 127]`).
#[inline(always)]
fn luma_shifted(r: u32, g: u32, b: u32) -> i32 {
    (((19595 * r + 38470 * g + 7471 * b + (1 << 15)) >> 16) as i32) - 128
}

/// Level-shifted full-range BT.601 `(Cb - 128, Cr - 128)` from a 2x2 pixel sum (`rs, gs, bs <= 1020`).
#[inline(always)]
fn chroma_shifted(rs: u32, gs: u32, bs: u32) -> (i32, i32) {
    let (r, g, b) = (rs as i32, gs as i32, bs as i32);
    let bias = (1 << 17) - 1;
    let cb = (-11059 * r - 21709 * g + 32768 * b + bias) >> 18;
    let cr = (32768 * r - 27439 * g - 5329 * b + bias) >> 18;
    (cb, cr)
}

/// Loads one 8-row half of a 16x16 `RGB565` MCU into `y_left`, `y_right`, and the corresponding
/// 4 rows of `cb`/`cr` (`c_row_base` is `0` for top half, `4` for bottom half).
#[allow(clippy::too_many_arguments)]
fn load_rgb565_mcu_half(
    src: &[u16],
    stride_px: usize,
    last_x: usize,
    last_y: usize,
    bx: usize,
    by: usize,
    interior: bool,
    y_left: &mut [i32; 64],
    y_right: &mut [i32; 64],
    cb: &mut [i32; 64],
    cr: &mut [i32; 64],
    c_row_base: usize,
) {
    for cr_off in 0..4 {
        let r0 = cr_off * 2;
        let r1 = r0 + 1;
        let c_idx = (c_row_base + cr_off) * 8;
        if interior {
            let off0 = (by + r0) * stride_px + bx;
            let off1 = (by + r1) * stride_px + bx;
            let row0 = &src[off0..off0 + 16];
            let row1 = &src[off1..off1 + 16];
            for cc in 0..8 {
                let x0 = cc * 2;
                let (r00, g00, b00) = unpack_rgb565_le(row0[x0]);
                let (r01, g01, b01) = unpack_rgb565_le(row0[x0 + 1]);
                let (r10, g10, b10) = unpack_rgb565_le(row1[x0]);
                let (r11, g11, b11) = unpack_rgb565_le(row1[x0 + 1]);

                let y00 = luma_shifted(r00, g00, b00);
                let y01 = luma_shifted(r01, g01, b01);
                let y10 = luma_shifted(r10, g10, b10);
                let y11 = luma_shifted(r11, g11, b11);

                if cc < 4 {
                    let lx = cc * 2;
                    y_left[r0 * 8 + lx] = y00;
                    y_left[r0 * 8 + lx + 1] = y01;
                    y_left[r1 * 8 + lx] = y10;
                    y_left[r1 * 8 + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) * 2;
                    y_right[r0 * 8 + rx] = y00;
                    y_right[r0 * 8 + rx + 1] = y01;
                    y_right[r1 * 8 + rx] = y10;
                    y_right[r1 * 8 + rx + 1] = y11;
                }

                let (cb_v, cr_v) = chroma_shifted(
                    r00 + r01 + r10 + r11,
                    g00 + g01 + g10 + g11,
                    b00 + b01 + b10 + b11,
                );
                cb[c_idx + cc] = cb_v;
                cr[c_idx + cc] = cr_v;
            }
        } else {
            let off0 = (by + r0).min(last_y) * stride_px;
            let off1 = (by + r1).min(last_y) * stride_px;
            for cc in 0..8 {
                let sx0 = (bx + cc * 2).min(last_x);
                let sx1 = (bx + cc * 2 + 1).min(last_x);
                let (r00, g00, b00) = unpack_rgb565_le(src[off0 + sx0]);
                let (r01, g01, b01) = unpack_rgb565_le(src[off0 + sx1]);
                let (r10, g10, b10) = unpack_rgb565_le(src[off1 + sx0]);
                let (r11, g11, b11) = unpack_rgb565_le(src[off1 + sx1]);

                let y00 = luma_shifted(r00, g00, b00);
                let y01 = luma_shifted(r01, g01, b01);
                let y10 = luma_shifted(r10, g10, b10);
                let y11 = luma_shifted(r11, g11, b11);

                if cc < 4 {
                    let lx = cc * 2;
                    y_left[r0 * 8 + lx] = y00;
                    y_left[r0 * 8 + lx + 1] = y01;
                    y_left[r1 * 8 + lx] = y10;
                    y_left[r1 * 8 + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) * 2;
                    y_right[r0 * 8 + rx] = y00;
                    y_right[r0 * 8 + rx + 1] = y01;
                    y_right[r1 * 8 + rx] = y10;
                    y_right[r1 * 8 + rx + 1] = y11;
                }

                let (cb_v, cr_v) = chroma_shifted(
                    r00 + r01 + r10 + r11,
                    g00 + g01 + g10 + g11,
                    b00 + b01 + b10 + b11,
                );
                cb[c_idx + cc] = cb_v;
                cr[c_idx + cc] = cr_v;
            }
        }
    }
}

/// Encodes a little-endian `RGB565` image as a baseline YCbCr 4:2:0 JFIF JPEG (3-component
/// `SOF0`, 16x16 MCUs).
///
/// Partial 16x16 edge MCUs are padded by repeating the last valid pixel horizontally and
/// vertically. `quality` is clamped to `1..=100`.
///
/// Returns `Some(written_bytes)` on success, or `None` if `width`/`height` are outside
/// `1..=65535`, `src` is smaller than `(height - 1) * stride_px + width`, or `out` is too small.
pub fn rgb565_le_to_jpeg(
    src: &[u16],
    width: usize,
    height: usize,
    stride_px: usize,
    quality: u8,
    out: &mut [u8],
) -> Option<usize> {
    if !check_dims(src.len(), width, height, stride_px, width) {
        return None;
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    write_headers(&mut w, width as u16, height as u16, &qt_y, Some(&qt_c));
    if w.is_overflow() {
        return None;
    }

    let mut preds = [0i32; 3];
    let mut y_left = [0i32; 64];
    let mut y_right = [0i32; 64];
    let mut cb = [0i32; 64];
    let mut cr = [0i32; 64];
    let last_x = width - 1;
    let last_y = height - 1;

    let mut by = 0usize;
    while by < height {
        let full_y = by + 16 <= height;
        let mut bx = 0usize;
        while bx < width {
            let interior = full_y && bx + 16 <= width;

            // Top half of 16x16 MCU -> Y(0,0), Y(1,0) and rows 0..4 of Cb/Cr.
            load_rgb565_mcu_half(
                src,
                stride_px,
                last_x,
                last_y,
                bx,
                by,
                interior,
                &mut y_left,
                &mut y_right,
                &mut cb,
                &mut cr,
                0,
            );
            encode_block(
                &mut w,
                &mut y_left,
                &qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );
            encode_block(
                &mut w,
                &mut y_right,
                &qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );

            // Bottom half of 16x16 MCU -> Y(0,1), Y(1,1) and rows 4..8 of Cb/Cr.
            load_rgb565_mcu_half(
                src,
                stride_px,
                last_x,
                last_y,
                bx,
                by + 8,
                interior,
                &mut y_left,
                &mut y_right,
                &mut cb,
                &mut cr,
                4,
            );
            encode_block(
                &mut w,
                &mut y_left,
                &qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );
            encode_block(
                &mut w,
                &mut y_right,
                &qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );

            // Chroma 8x8 blocks: Cb then Cr.
            encode_block(
                &mut w,
                &mut cb,
                &qt_c,
                &DC_CHROMA_LUT,
                &AC_CHROMA_LUT,
                &mut preds[1],
            );
            encode_block(
                &mut w,
                &mut cr,
                &qt_c,
                &DC_CHROMA_LUT,
                &AC_CHROMA_LUT,
                &mut preds[2],
            );
            if w.is_overflow() {
                return None;
            }
            bx += 16;
        }
        by += 16;
    }

    w.finish()
}

/// Reads one `UYVY` pixel `(sx, sy)` as `(Y, U, V)`.
#[inline(always)]
fn sample_uyvy_1x(src: &[u8], row_off: usize, sx: usize) -> (u32, u32, u32) {
    let mp = row_off + (sx >> 1) * 4;
    let u = u32::from(src[mp]);
    let y = u32::from(src[mp + 1 + ((sx & 1) << 1)]);
    let v = u32::from(src[mp + 2]);
    (y, u, v)
}

/// Loads one 8-row half of a 16x16 MCU directly from `UYVY` at `decimation == 1`.
#[allow(clippy::too_many_arguments)]
fn load_uyvy_1x_mcu_half(
    src: &[u8],
    stride_bytes: usize,
    last_x: usize,
    last_y: usize,
    bx: usize,
    by: usize,
    interior: bool,
    y_left: &mut [i32; 64],
    y_right: &mut [i32; 64],
    cb: &mut [i32; 64],
    cr: &mut [i32; 64],
    c_row_base: usize,
) {
    for cr_off in 0..4 {
        let r0 = cr_off * 2;
        let r1 = r0 + 1;
        let c_idx = (c_row_base + cr_off) * 8;
        if interior {
            let a_off = (by + r0) * stride_bytes + bx * 2;
            let b_off = (by + r1) * stride_bytes + bx * 2;
            let row0 = src[a_off..a_off + 32].as_chunks::<4>().0;
            let row1 = src[b_off..b_off + 32].as_chunks::<4>().0;
            for cc in 0..8 {
                let w0 = u32::from_le_bytes(row0[cc]);
                let w1 = u32::from_le_bytes(row1[cc]);
                let u0 = w0 & 0xFF;
                let y00 = ((w0 >> 8) & 0xFF) as i32 - 128;
                let v0 = (w0 >> 16) & 0xFF;
                let y01 = (w0 >> 24) as i32 - 128;
                let u1 = w1 & 0xFF;
                let y10 = ((w1 >> 8) & 0xFF) as i32 - 128;
                let v1 = (w1 >> 16) & 0xFF;
                let y11 = (w1 >> 24) as i32 - 128;

                if cc < 4 {
                    let lx = cc * 2;
                    y_left[r0 * 8 + lx] = y00;
                    y_left[r0 * 8 + lx + 1] = y01;
                    y_left[r1 * 8 + lx] = y10;
                    y_left[r1 * 8 + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) * 2;
                    y_right[r0 * 8 + rx] = y00;
                    y_right[r0 * 8 + rx + 1] = y01;
                    y_right[r1 * 8 + rx] = y10;
                    y_right[r1 * 8 + rx + 1] = y11;
                }
                cb[c_idx + cc] = (((u0 + u1 + 1) >> 1) as i32) - 128;
                cr[c_idx + cc] = (((v0 + v1 + 1) >> 1) as i32) - 128;
            }
        } else {
            let row0 = (by + r0).min(last_y) * stride_bytes;
            let row1 = (by + r1).min(last_y) * stride_bytes;
            for cc in 0..8 {
                let sx0 = (bx + cc * 2).min(last_x);
                let sx1 = (bx + cc * 2 + 1).min(last_x);
                let (y00, u00, v00) = sample_uyvy_1x(src, row0, sx0);
                let (y01, u01, v01) = sample_uyvy_1x(src, row0, sx1);
                let (y10, u10, v10) = sample_uyvy_1x(src, row1, sx0);
                let (y11, u11, v11) = sample_uyvy_1x(src, row1, sx1);

                if cc < 4 {
                    let lx = cc * 2;
                    y_left[r0 * 8 + lx] = (y00 as i32) - 128;
                    y_left[r0 * 8 + lx + 1] = (y01 as i32) - 128;
                    y_left[r1 * 8 + lx] = (y10 as i32) - 128;
                    y_left[r1 * 8 + lx + 1] = (y11 as i32) - 128;
                } else {
                    let rx = (cc - 4) * 2;
                    y_right[r0 * 8 + rx] = (y00 as i32) - 128;
                    y_right[r0 * 8 + rx + 1] = (y01 as i32) - 128;
                    y_right[r1 * 8 + rx] = (y10 as i32) - 128;
                    y_right[r1 * 8 + rx + 1] = (y11 as i32) - 128;
                }
                cb[c_idx + cc] = (((u00 + u01 + u10 + u11 + 2) >> 2) as i32) - 128;
                cr[c_idx + cc] = (((v00 + v01 + v10 + v11 + 2) >> 2) as i32) - 128;
            }
        }
    }
}

/// Box-averages one decimated output pixel `(ox, oy)` from `UYVY` at `decimation = 2` or `4`.
/// Returns `(y_shifted, u_sum, v_sum)` where `u_sum`/`v_sum` sum 2 samples (`decim=2`) or 8
/// samples (`decim=4`).
fn sample_uyvy_decim(
    src: &[u8],
    stride_bytes: usize,
    ox: usize,
    oy: usize,
    decimation: usize,
) -> (i32, u32, u32) {
    if decimation == 2 {
        let r0 = (oy * 2) * stride_bytes + ox * 4;
        let r1 = r0 + stride_bytes;
        let u_sum = u32::from(src[r0]) + u32::from(src[r1]);
        let v_sum = u32::from(src[r0 + 2]) + u32::from(src[r1 + 2]);
        let y_sum = u32::from(src[r0 + 1])
            + u32::from(src[r0 + 3])
            + u32::from(src[r1 + 1])
            + u32::from(src[r1 + 3]);
        ((((y_sum + 2) >> 2) as i32) - 128, u_sum, v_sum)
    } else {
        let mut r = (oy * 4) * stride_bytes + ox * 8;
        let mut y_sum = 0u32;
        let mut u_sum = 0u32;
        let mut v_sum = 0u32;
        for _ in 0..4 {
            u_sum += u32::from(src[r]) + u32::from(src[r + 4]);
            v_sum += u32::from(src[r + 2]) + u32::from(src[r + 6]);
            y_sum += u32::from(src[r + 1])
                + u32::from(src[r + 3])
                + u32::from(src[r + 5])
                + u32::from(src[r + 7]);
            r += stride_bytes;
        }
        ((((y_sum + 8) >> 4) as i32) - 128, u_sum, v_sum)
    }
}

/// SWAR 4x4 box average of one output pixel from `UYVY` (`base` points to top-left byte of the
/// 4x4 source block, 8 bytes per row across 4 rows). Returns `(y_shifted, uv_packed_sum)` where
/// `uv_packed_sum` packs 8-sample `u_sum` in low 16 bits and `v_sum` in high 16 bits.
#[inline(always)]
fn box4x4_uyvy_swar(src: &[u8], base: usize, stride_bytes: usize) -> (i32, u32) {
    const MASK: u32 = 0x00FF_00FF;
    let mut y_acc = 0u32;
    let mut uv_acc = 0u32;
    let mut off = base;
    for _ in 0..4 {
        let s = &src[off..off + 8];
        let w0 = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
        let w1 = u32::from_le_bytes([s[4], s[5], s[6], s[7]]);
        y_acc += ((w0 >> 8) & MASK) + ((w1 >> 8) & MASK);
        uv_acc += (w0 & MASK) + (w1 & MASK);
        off += stride_bytes;
    }
    let y = ((((y_acc & 0xFFFF) + (y_acc >> 16) + 8) >> 4) as i32) - 128;
    (y, uv_acc)
}

/// SWAR 2x2 box average of one output pixel from `UYVY` (4 bytes per row across 2 rows).
#[inline(always)]
fn box2x2_uyvy_swar(src: &[u8], base: usize, stride_bytes: usize) -> (i32, u32) {
    const MASK: u32 = 0x00FF_00FF;
    let s0 = &src[base..base + 4];
    let s1 = &src[base + stride_bytes..base + stride_bytes + 4];
    let w0 = u32::from_le_bytes([s0[0], s0[1], s0[2], s0[3]]);
    let w1 = u32::from_le_bytes([s1[0], s1[1], s1[2], s1[3]]);
    let y_acc = ((w0 >> 8) & MASK) + ((w1 >> 8) & MASK);
    let uv_acc = (w0 & MASK) + (w1 & MASK);
    let y = ((((y_acc & 0xFFFF) + (y_acc >> 16) + 2) >> 2) as i32) - 128;
    (y, uv_acc)
}

/// Fast register-only SWAR interior loader for one 8-row half of a 16x16 MCU from `UYVY` at
/// `decimation = 4`.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn load_uyvy_decim4_interior_half(
    src: &[u8],
    stride_bytes: usize,
    bx: usize,
    by: usize,
    y_left: &mut [i32; 64],
    y_right: &mut [i32; 64],
    cb: &mut [i32; 64],
    cr: &mut [i32; 64],
    c_row_base: usize,
) {
    let x_off = bx * 8;
    for cr_off in 0..4 {
        let r0 = cr_off * 2;
        let r1 = r0 + 1;
        let base0 = (by + r0) * 4 * stride_bytes + x_off;
        let base1 = (by + r1) * 4 * stride_bytes + x_off;
        let c_idx = (c_row_base + cr_off) * 8;
        for cc in 0..8 {
            let cx = cc * 16;
            let (y00, uv00) = box4x4_uyvy_swar(src, base0 + cx, stride_bytes);
            let (y01, uv01) = box4x4_uyvy_swar(src, base0 + cx + 8, stride_bytes);
            let (y10, uv10) = box4x4_uyvy_swar(src, base1 + cx, stride_bytes);
            let (y11, uv11) = box4x4_uyvy_swar(src, base1 + cx + 8, stride_bytes);
            if cc < 4 {
                let lx = cc * 2;
                y_left[r0 * 8 + lx] = y00;
                y_left[r0 * 8 + lx + 1] = y01;
                y_left[r1 * 8 + lx] = y10;
                y_left[r1 * 8 + lx + 1] = y11;
            } else {
                let rx = (cc - 4) * 2;
                y_right[r0 * 8 + rx] = y00;
                y_right[r0 * 8 + rx + 1] = y01;
                y_right[r1 * 8 + rx] = y10;
                y_right[r1 * 8 + rx + 1] = y11;
            }
            let uv = uv00 + uv01 + uv10 + uv11;
            cb[c_idx + cc] = ((((uv & 0xFFFF) + 16) >> 5) as i32) - 128;
            cr[c_idx + cc] = ((((uv >> 16) + 16) >> 5) as i32) - 128;
        }
    }
}

/// Fast register-only SWAR interior loader for one 8-row half of a 16x16 MCU from `UYVY` at
/// `decimation = 2`.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn load_uyvy_decim2_interior_half(
    src: &[u8],
    stride_bytes: usize,
    bx: usize,
    by: usize,
    y_left: &mut [i32; 64],
    y_right: &mut [i32; 64],
    cb: &mut [i32; 64],
    cr: &mut [i32; 64],
    c_row_base: usize,
) {
    let x_off = bx * 4;
    for cr_off in 0..4 {
        let r0 = cr_off * 2;
        let r1 = r0 + 1;
        let base0 = (by + r0) * 2 * stride_bytes + x_off;
        let base1 = (by + r1) * 2 * stride_bytes + x_off;
        let c_idx = (c_row_base + cr_off) * 8;
        for cc in 0..8 {
            let cx = cc * 8;
            let (y00, uv00) = box2x2_uyvy_swar(src, base0 + cx, stride_bytes);
            let (y01, uv01) = box2x2_uyvy_swar(src, base0 + cx + 4, stride_bytes);
            let (y10, uv10) = box2x2_uyvy_swar(src, base1 + cx, stride_bytes);
            let (y11, uv11) = box2x2_uyvy_swar(src, base1 + cx + 4, stride_bytes);
            if cc < 4 {
                let lx = cc * 2;
                y_left[r0 * 8 + lx] = y00;
                y_left[r0 * 8 + lx + 1] = y01;
                y_left[r1 * 8 + lx] = y10;
                y_left[r1 * 8 + lx + 1] = y11;
            } else {
                let rx = (cc - 4) * 2;
                y_right[r0 * 8 + rx] = y00;
                y_right[r0 * 8 + rx + 1] = y01;
                y_right[r1 * 8 + rx] = y10;
                y_right[r1 * 8 + rx + 1] = y11;
            }
            let uv = uv00 + uv01 + uv10 + uv11;
            cb[c_idx + cc] = ((((uv & 0xFFFF) + 4) >> 3) as i32) - 128;
            cr[c_idx + cc] = ((((uv >> 16) + 4) >> 3) as i32) - 128;
        }
    }
}

/// Loads one 8-row half of a 16x16 MCU from `UYVY` with 2x or 4x box decimation.
#[allow(clippy::too_many_arguments)]
fn load_uyvy_decim_mcu_half(
    src: &[u8],
    stride_bytes: usize,
    last_ox: usize,
    last_oy: usize,
    bx: usize,
    by: usize,
    decimation: usize,
    interior: bool,
    y_left: &mut [i32; 64],
    y_right: &mut [i32; 64],
    cb: &mut [i32; 64],
    cr: &mut [i32; 64],
    c_row_base: usize,
) {
    if interior {
        if decimation == 4 {
            load_uyvy_decim4_interior_half(
                src,
                stride_bytes,
                bx,
                by,
                y_left,
                y_right,
                cb,
                cr,
                c_row_base,
            );
        } else {
            load_uyvy_decim2_interior_half(
                src,
                stride_bytes,
                bx,
                by,
                y_left,
                y_right,
                cb,
                cr,
                c_row_base,
            );
        }
        return;
    }
    let (c_round, c_shift) = if decimation == 2 {
        (4u32, 3u32)
    } else {
        (16u32, 5u32)
    };
    for cr_off in 0..4 {
        let r0 = cr_off * 2;
        let r1 = r0 + 1;
        let oy0 = (by + r0).min(last_oy);
        let oy1 = (by + r1).min(last_oy);
        let c_idx = (c_row_base + cr_off) * 8;
        for cc in 0..8 {
            let ox0 = (bx + cc * 2).min(last_ox);
            let ox1 = (bx + cc * 2 + 1).min(last_ox);
            let (y00, u00, v00) = sample_uyvy_decim(src, stride_bytes, ox0, oy0, decimation);
            let (y01, u01, v01) = sample_uyvy_decim(src, stride_bytes, ox1, oy0, decimation);
            let (y10, u10, v10) = sample_uyvy_decim(src, stride_bytes, ox0, oy1, decimation);
            let (y11, u11, v11) = sample_uyvy_decim(src, stride_bytes, ox1, oy1, decimation);

            if cc < 4 {
                let lx = cc * 2;
                y_left[r0 * 8 + lx] = y00;
                y_left[r0 * 8 + lx + 1] = y01;
                y_left[r1 * 8 + lx] = y10;
                y_left[r1 * 8 + lx + 1] = y11;
            } else {
                let rx = (cc - 4) * 2;
                y_right[r0 * 8 + rx] = y00;
                y_right[r0 * 8 + rx + 1] = y01;
                y_right[r1 * 8 + rx] = y10;
                y_right[r1 * 8 + rx + 1] = y11;
            }
            let u_tot = u00 + u01 + u10 + u11;
            let v_tot = v00 + v01 + v10 + v11;
            cb[c_idx + cc] = (((u_tot + c_round) >> c_shift) as i32) - 128;
            cr[c_idx + cc] = (((v_tot + c_round) >> c_shift) as i32) - 128;
        }
    }
}

/// Encodes a packed `YUV422` `UYVY` (`[U0, Y0, V0, Y1]`) image directly into a baseline YCbCr
/// 4:2:0 JFIF JPEG with optional `1x`, `2x`, or `4x` box decimation in a single pass.
///
/// Output dimensions are `(src_width / decimation, src_height / decimation)` and require no
/// intermediate RGB or planar buffer. Partial edge 16x16 MCUs are padded by edge replication.
/// `quality` is clamped to `1..=100`.
///
/// Returns `Some(written_bytes)` on success, or `None` if `decimation` is not `1`, `2`, or `4`,
/// output dimensions are outside `1..=65535`, `src` is smaller than required for `src_width` x
/// `src_height`, or `out` is too small.
pub fn uyvy_to_jpeg_decimated(
    src: &[u8],
    src_width: usize,
    src_height: usize,
    stride_bytes: usize,
    decimation: usize,
    quality: u8,
    out: &mut [u8],
) -> Option<usize> {
    if !matches!(decimation, 1 | 2 | 4) || src_width == 0 || src_height == 0 {
        return None;
    }
    let out_w = src_width / decimation;
    let out_h = src_height / decimation;
    if out_w == 0 || out_h == 0 || out_w > 65535 || out_h > 65535 {
        return None;
    }
    let min_row_bytes = src_width.div_ceil(2).checked_mul(4)?;
    if stride_bytes < min_row_bytes {
        return None;
    }
    let req_rows = out_h.checked_mul(decimation)?;
    let req_bytes = (req_rows - 1)
        .checked_mul(stride_bytes)
        .and_then(|n| n.checked_add(min_row_bytes))?;
    if src.len() < req_bytes {
        return None;
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    write_headers(&mut w, out_w as u16, out_h as u16, &qt_y, Some(&qt_c));
    if w.is_overflow() {
        return None;
    }

    let mut preds = [0i32; 3];
    let mut y_left = [0i32; 64];
    let mut y_right = [0i32; 64];
    let mut cb = [0i32; 64];
    let mut cr = [0i32; 64];
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    let mut by = 0usize;
    while by < out_h {
        let full_y = by + 16 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            let interior = full_y && bx + 16 <= out_w;
            if decimation == 1 {
                load_uyvy_1x_mcu_half(
                    src,
                    stride_bytes,
                    last_ox,
                    last_oy,
                    bx,
                    by,
                    interior,
                    &mut y_left,
                    &mut y_right,
                    &mut cb,
                    &mut cr,
                    0,
                );
            } else {
                load_uyvy_decim_mcu_half(
                    src,
                    stride_bytes,
                    last_ox,
                    last_oy,
                    bx,
                    by,
                    decimation,
                    interior,
                    &mut y_left,
                    &mut y_right,
                    &mut cb,
                    &mut cr,
                    0,
                );
            }
            encode_block(
                &mut w,
                &mut y_left,
                &qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );
            encode_block(
                &mut w,
                &mut y_right,
                &qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );

            if decimation == 1 {
                load_uyvy_1x_mcu_half(
                    src,
                    stride_bytes,
                    last_ox,
                    last_oy,
                    bx,
                    by + 8,
                    interior,
                    &mut y_left,
                    &mut y_right,
                    &mut cb,
                    &mut cr,
                    4,
                );
            } else {
                load_uyvy_decim_mcu_half(
                    src,
                    stride_bytes,
                    last_ox,
                    last_oy,
                    bx,
                    by + 8,
                    decimation,
                    interior,
                    &mut y_left,
                    &mut y_right,
                    &mut cb,
                    &mut cr,
                    4,
                );
            }
            encode_block(
                &mut w,
                &mut y_left,
                &qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );
            encode_block(
                &mut w,
                &mut y_right,
                &qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );

            encode_block(
                &mut w,
                &mut cb,
                &qt_c,
                &DC_CHROMA_LUT,
                &AC_CHROMA_LUT,
                &mut preds[1],
            );
            encode_block(
                &mut w,
                &mut cr,
                &qt_c,
                &DC_CHROMA_LUT,
                &AC_CHROMA_LUT,
                &mut preds[2],
            );
            if w.is_overflow() {
                return None;
            }
            bx += 16;
        }
        by += 16;
    }

    w.finish()
}

/// Encodes a packed `YUV422` `UYVY` (`[U0, Y0, V0, Y1]`) image directly into a baseline YCbCr
/// 4:2:0 JFIF JPEG (3-component `SOF0`, 16x16 MCUs) with zero intermediate RGB buffer.
///
/// Equivalent to [`uyvy_to_jpeg_decimated`] with `decimation = 1`.
pub fn uyvy_to_jpeg(
    src: &[u8],
    width: usize,
    height: usize,
    stride_bytes: usize,
    quality: u8,
    out: &mut [u8],
) -> Option<usize> {
    uyvy_to_jpeg_decimated(src, width, height, stride_bytes, 1, quality, out)
}
