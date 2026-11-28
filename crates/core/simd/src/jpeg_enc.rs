//! Compact, zero-allocation `#![no_std]` pure-integer baseline JPEG (JFIF) encoder.
//!
//! Uses a 32-bit integer AAN 8x8 forward DCT (5 multiplies per 1D pass, 4 constants), per-frame
//! precomputed column-major packed 32-bit reciprocal quantisation (zero division in the block
//! loop, fixed `>> 20` shift, exact zero-column and row-tail bypassing), compile-time T.81
//! Annex K Huffman encode tables, and a register-cached 32-bit byte-stuffing bitstream writer
//! with no heap allocation, no floating-point operations, no 64-bit arithmetic helpers, and no
//! formatting machinery.
//!
//! Supports both single-pass whole-frame encoding ([`r8_to_jpeg`], [`rgb565_le_to_jpeg`],
//! [`uyvy_to_jpeg`], [`uyvy_to_jpeg_decimated`]) and parallel multi-core split-band encoding via
//! ITU-T T.81 restart markers ([`jpeg_write_headers_with_dri`], [`r8_jpeg_encode_mcu_rows_band`],
//! [`rgb565_jpeg_encode_mcu_rows_band`], [`uyvy_jpeg_encode_mcu_rows_band`],
//! [`jpeg_stitch_restart_bands`]).

use core::ops::Range;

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

const DC_LUMA_LUT: [u32; 16] = build_huff_lut(&DC_LUMA_BITS, &DC_LUMA_VALS);
const AC_LUMA_LUT: [u32; 256] = build_huff_lut(&AC_LUMA_BITS, &AC_LUMA_VALS);
const DC_CHROMA_LUT: [u32; 16] = build_huff_lut(&DC_CHROMA_BITS, &DC_CHROMA_VALS);
const AC_CHROMA_LUT: [u32; 256] = build_huff_lut(&AC_CHROMA_BITS, &AC_CHROMA_VALS);

/// AAN 1D post-scale factors `S[k]` in Q14 (`round(S[k] * 16384)`):
/// `S[0] = 1.0`, `S[k] = sqrt(2) * cos(k * pi / 16)` for `k = 1..=7`.
const AAN_SCALE_Q14: [u32; 8] = [16384, 22725, 21407, 19266, 16384, 12873, 8867, 4520];

/// Column-major (`c * 8 + r`) to ITU-T T.81 zig-zag (`0..64`) index lookup.
const ZZ_COL_MAJOR: [u8; 64] = {
    let mut inv = [0u8; 64];
    let mut k = 0usize;
    while k < 64 {
        let nat = ZIGZAG[k] as usize;
        let r = nat >> 3;
        let c = nat & 7;
        inv[c * 8 + r] = k as u8;
        k += 1;
    }
    inv
};

/// De Bruijn 32-bit trailing-zero lookup (avoids `__ctzsi2` libcall on RV32 targets).
const DEBRUIJN_CTZ: [u8; 32] = [
    0, 1, 28, 2, 29, 14, 24, 3, 30, 22, 20, 15, 25, 17, 4, 8, 31, 27, 13, 23, 21, 19, 16, 7, 26,
    12, 18, 6, 11, 5, 10, 9,
];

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

/// Quality-scaled quantisation table for AAN 8x8 FDCT stored in column-major order (`c * 8 + r`),
/// plus per-column zero-skip bounds (`64..72`) and row-tail zero bounds (`72..74`).
///
/// Stored as a `[u32; 74]` array (296 bytes, pure 32-bit `sw` with zero `sh`/`memset`):
/// - `data[0..64]`: packed `(half << 19) | mul` at column-major index `c * 8 + r` where:
///   - `mul` (19 bits, `67..=430531`) is `ceil(2^20 / (32 * S[r] * S[c] * Q))`.
///   - `half` (13 bits, `1..=7850`) is `ceil(d / 1024)`, algebraically guaranteeing
///     `2 * half * mul >= 2^20` so every `abs >= half` quantises to `>= 1`.
/// - `data[64..72]`: largest power-of-2 column input magnitude bound `b` (or `0`) with
///   `11 * b + 4 < lowest half` in column `c`, enabling exact all-zero column skipping.
/// - `data[72..74]`: largest power-of-2 2D output magnitude bounds `b2` (`r in 2..4`) and `b4`
///   (`r in 4..8`) strictly below each row band's lowest `half`, enabling exact per-column row
///   tail pruning (`r_end = 2`, `4`, or `8`).
struct QuantTable {
    data: [u32; 74],
}

#[inline(never)]
fn build_quant_table_data(base_natural: &[u8; 64], quality: u8) -> [u32; 74] {
    let q = u32::from(quality.clamp(1, 100));
    let scale = if q < 50 { 5000 / q.max(1) } else { 200 - 2 * q };
    let mut col_low = [u32::MAX; 8];
    let mut r23_low = u32::MAX;
    let mut r47_low = u32::MAX;
    core::array::from_fn(|idx| {
        if idx < 64 {
            let c = idx >> 3;
            let r = idx & 7;
            let base = u32::from(base_natural[(r << 3) | c]);
            let bs = base * scale;
            let qv = if bs >= 25_450 {
                255
            } else {
                (((bs + 50) * 41_944) >> 22).max(1)
            };
            let s2_q14 = (AAN_SCALE_Q14[r] * AAN_SCALE_Q14[c] + 8192) >> 14;
            let d = (s2_q14 * qv).max(1);
            let mul = (1u32 << 29).div_ceil(d);
            let half = (d + 1023) >> 10;
            if half < col_low[c] {
                col_low[c] = half;
            }
            if (2..4).contains(&r) && half < r23_low {
                r23_low = half;
            } else if r >= 4 && half < r47_low {
                r47_low = half;
            }
            (half << 19) | mul
        } else if idx < 72 {
            let low = col_low[idx - 64];
            let mut b = 0u32;
            let mut p = 1u32;
            while p * 11 + 4 < low {
                b = p;
                p <<= 1;
            }
            b
        } else {
            let low = if idx == 72 { r23_low } else { r47_low };
            let mut b = 0u32;
            let mut p = 1u32;
            while p < low {
                b = p;
                p <<= 1;
            }
            b
        }
    })
}

impl QuantTable {
    #[inline(always)]
    fn from_natural(base_natural: &[u8; 64], quality: u8) -> Self {
        Self {
            data: build_quant_table_data(base_natural, quality),
        }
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

    fn finish_band(mut self) -> Option<usize> {
        self.flush_bits();
        if self.overflow == 0 {
            Some(self.pos)
        } else {
            None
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

/// Writes JFIF 1.01 headers (SOI, APP0, DQT, SOF0, DHT, optional DRI, SOS) for grayscale
/// (`!color`) or YCbCr 4:2:0 (`color`).
fn write_headers(
    w: &mut BitWriter<'_>,
    width: u16,
    height: u16,
    quality: u8,
    color: bool,
    restart_interval_mcus: u16,
) {
    let q = u32::from(quality.clamp(1, 100));
    let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };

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
    for &zz in &ZIGZAG {
        let base = u32::from(LUMA_QUANT_NATURAL[usize::from(zz) & 0x3F]);
        let qv = ((base * scale + 50) / 100).clamp(1, 255);
        w.push_byte(qv as u8);
    }
    if color {
        w.push_byte(0x01);
        for &zz in &ZIGZAG {
            let base = u32::from(CHROMA_QUANT_NATURAL[usize::from(zz) & 0x3F]);
            let qv = ((base * scale + 50) / 100).clamp(1, 255);
            w.push_byte(qv as u8);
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

    // Optional DRI (Define Restart Interval, ITU-T T.81 B.2.4.4).
    if restart_interval_mcus > 0 {
        w.push_byte(0xFF);
        w.push_byte(0xDD);
        w.push_u16_be(4);
        w.push_u16_be(restart_interval_mcus);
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
/// (row-major) order without overflowing `i32`. Retained for direct unit-test verification.
#[cfg(test)]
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

/// Computes `(category, extra_bits)` for a signed JPEG coefficient (`|v| <= 2047`) without `__clz`
/// and without slice bounds checks.
#[inline(always)]
fn magnitude_bits(v: i32) -> (u32, u32) {
    let sign = v >> 31;
    let abs = ((v ^ sign) - sign) as u32;
    let size = if abs < 256 {
        u32::from(MAG_LUT[(abs & 0xFF) as usize])
    } else {
        8 + u32::from(MAG_LUT[((abs >> 8) & 0xFF) as usize])
    };
    let mask = (1u32 << size) - 1;
    let extra = ((v + sign) as u32) & mask;
    (size, extra)
}

/// Cold out-of-line path for `0xFF` byte stuffing or output slice overflow.
///
/// Takes `pos` by value and returns the updated position (`usize::MAX` on overflow) so `pos` and
/// `overflow` remain in registers in `encode_block` with zero address-taken stack spills.
#[cold]
#[inline(never)]
fn push_byte_stuffing_slow(out: &mut [u8], pos: usize, byte: u8) -> usize {
    if pos >= out.len() {
        return usize::MAX;
    }
    out[pos] = byte;
    let mut p = pos + 1;
    if byte == 0xFF {
        if p >= out.len() {
            return usize::MAX;
        }
        out[p] = 0x00;
        p += 1;
    }
    p
}

/// Drains full bytes from local register accumulator `(acc, bits)` into `out` with `0xFF -> 0xFF 0x00`
/// byte stuffing, keeping `pos` and `bits` in registers (single `sb` on the fast path).
#[inline(always)]
fn drain_bytes(out: &mut [u8], mut pos: usize, acc: u32, mut bits: u32) -> (usize, u32) {
    while bits >= 8 {
        bits -= 8;
        let byte = (acc >> bits) as u8;
        if byte != 0xFF
            && let Some(slot) = out.get_mut(pos)
        {
            *slot = byte;
            pos += 1;
            continue;
        }
        pos = push_byte_stuffing_slow(out, pos, byte);
    }
    (pos, bits)
}

/// Cold out-of-line ZRL emitter (`run >= 16`) so the AC hot loop contains only one `drain_bytes`.
#[cold]
#[inline(never)]
fn emit_zrl_slow(
    out: &mut [u8],
    mut pos: usize,
    mut acc: u32,
    mut bits: u32,
    mut run: u32,
    zrl_entry: u32,
) -> (usize, u32, u32, u32) {
    let zrl_code = zrl_entry & 0xFFFF;
    let zrl_len = zrl_entry >> 16;
    while run >= 16 {
        acc = (acc << zrl_len) | zrl_code;
        bits += zrl_len;
        (pos, bits) = drain_bytes(out, pos, acc, bits);
        run -= 16;
    }
    (pos, acc, bits, run)
}

/// Cold out-of-line split emitter when `bits + ac_len + ac_size > 31` (`ac_len >= 15 && ac_size == 10`),
/// keeping the AC hot loop to a single `drain_bytes` site (`sb` count minimized, lower register pressure).
#[cold]
#[inline(never)]
fn emit_wide_ac_slow(
    out: &mut [u8],
    pos: usize,
    mut acc: u32,
    mut bits: u32,
    ac_entry: u32,
    packed: u32,
) -> (usize, u32, u32) {
    let ac_code = ac_entry & 0xFFFF;
    let ac_len = ac_entry >> 16;
    let ac_size = packed >> 16;
    let ac_extra = packed & 0x3FF;
    acc = (acc << ac_len) | ac_code;
    bits += ac_len;
    let (pos, mut bits) = drain_bytes(out, pos, acc, bits);
    acc = (acc << ac_size) | ac_extra;
    bits += ac_size;
    (pos, acc, bits)
}

/// Runs integer AAN 8x8 FDCT (5 multiplies per 1D pass, 4 constants), fused column-major
/// quantisation with exact zero-column and row-tail bypassing, pre-packed `(ac_size, ac_extra)`,
/// and register-cached non-zero-only Huffman entropy coding (`div = 0`, zero bounds-check panics).
fn encode_block(
    w: &mut BitWriter<'_>,
    block: &mut [i32; 64],
    qt: &QuantTable,
    dc_lut: &[u32; 16],
    ac_lut: &[u32; 256],
    dc_pred: &mut i32,
) {
    // Q12 AAN constants: 0.707106781, 0.382683433, 0.541196100, 1.306562965.
    const C_0_707: i32 = 2896;
    const C_0_382: i32 = 1567;
    const C_0_541: i32 = 2217;
    const C_1_306: i32 = 5352;

    // Pass 1: 8 rows (output scaled by 4 * S[u]) with exact constant-row fast path.
    let mut any_h_ac = 0u32;
    for r in 0..8 {
        let base = r << 3;
        let s0 = block[base];
        let s1 = block[base + 1];
        let s2 = block[base + 2];
        let s3 = block[base + 3];
        let s4 = block[base + 4];
        let s5 = block[base + 5];
        let s6 = block[base + 6];
        let s7 = block[base + 7];

        let t0 = s0 + s7;
        let t7 = s0 - s7;
        let t1 = s1 + s6;
        let t6 = s1 - s6;
        let t2 = s2 + s5;
        let t5 = s2 - s5;
        let t3 = s3 + s4;
        let t4 = s3 - s4;

        let t10 = t0 + t3;
        let t13 = t0 - t3;
        let t11 = t1 + t2;
        let t12 = t1 - t2;

        if (t4 | t5 | t6 | t7 | t12 | t13 | (t10 - t11)) == 0 {
            block[base] = (t10 + t11) << 2;
            block[base + 1] = 0;
            block[base + 2] = 0;
            block[base + 3] = 0;
            block[base + 4] = 0;
            block[base + 5] = 0;
            block[base + 6] = 0;
            block[base + 7] = 0;
            continue;
        }
        any_h_ac = 1;

        block[base] = (t10 + t11) << 2;
        block[base + 4] = (t10 - t11) << 2;
        let z1 = ((t12 + t13) * C_0_707 + 512) >> 10;
        let t13_4 = t13 << 2;
        block[base + 2] = t13_4 + z1;
        block[base + 6] = t13_4 - z1;

        let u10 = t4 + t5;
        let u11 = t5 + t6;
        let u12 = t6 + t7;
        let z5 = ((u10 - u12) * C_0_382 + 512) >> 10;
        let z2 = ((u10 * C_0_541 + 512) >> 10) + z5;
        let z4 = ((u12 * C_1_306 + 512) >> 10) + z5;
        let z3 = (u11 * C_0_707 + 512) >> 10;
        let t7_4 = t7 << 2;
        let z11 = t7_4 + z3;
        let z13 = t7_4 - z3;
        block[base + 5] = z13 + z2;
        block[base + 3] = z13 - z2;
        block[base + 1] = z11 + z4;
        block[base + 7] = z11 - z4;
    }

    // Pass 2: columns fused with column-major quantisation, per-column row-tail pruning,
    // pre-packed `(ac_size << 16) | ac_extra`, and branchless `(nz_lo, nz_hi)` bitmask.
    let c_end = if any_h_ac != 0 { 8 } else { 1 };
    let b2 = qt.data[72] as i32;
    let lim2 = ((b2 as u32) << 1) | 1;
    let b4 = qt.data[73] as i32;
    let lim4 = ((b4 as u32) << 1) | 1;
    let mut dc_raw = 0i32;
    let mut nz_lo = 0u32;
    let mut nz_hi = 0u32;

    for c in 0..c_end {
        let s0 = block[c];
        let s1 = block[c + 8];
        let s2 = block[c + 16];
        let s3 = block[c + 24];
        let s4 = block[c + 32];
        let s5 = block[c + 40];
        let s6 = block[c + 48];
        let s7 = block[c + 56];

        // Exact zero-column bypass for AC columns: if every |s_r| <= col_bias[c], every 1D AAN
        // output is strictly below half[c, r] and quantises to zero.
        if c != 0 {
            let b = qt.data[64 + c] as i32;
            let lim = ((b as u32) << 1) | 1;
            let or_all = (s0 + b)
                | (s1 + b)
                | (s2 + b)
                | (s3 + b)
                | (s4 + b)
                | (s5 + b)
                | (s6 + b)
                | (s7 + b);
            if (or_all as u32) < lim {
                continue;
            }
        }

        let t0 = s0 + s7;
        let t7 = s0 - s7;
        let t1 = s1 + s6;
        let t6 = s1 - s6;
        let t2 = s2 + s5;
        let t5 = s2 - s5;
        let t3 = s3 + s4;
        let t4 = s3 - s4;

        let t10 = t0 + t3;
        let t13 = t0 - t3;
        let t11 = t1 + t2;
        let t12 = t1 - t2;

        let qt_base = c << 3;
        let (col, r_end) = if (t4 | t5 | t6 | t7 | t12 | t13 | (t10 - t11)) == 0 {
            let d0 = t10 + t11;
            if c == 0 {
                dc_raw = d0;
                continue;
            }
            ([d0, 0, 0, 0, 0, 0, 0, 0], 1usize)
        } else {
            let d4 = t10 - t11;
            let z1 = ((t12 + t13) * C_0_707 + 2048) >> 12;
            let d2 = t13 + z1;
            let d6 = t13 - z1;

            let u10 = t4 + t5;
            let u11 = t5 + t6;
            let u12 = t6 + t7;
            let z5 = ((u10 - u12) * C_0_382 + 2048) >> 12;
            let z2 = ((u10 * C_0_541 + 2048) >> 12) + z5;
            let z4 = ((u12 * C_1_306 + 2048) >> 12) + z5;
            let z3 = (u11 * C_0_707 + 2048) >> 12;
            let z11 = t7 + z3;
            let z13 = t7 - z3;
            let d5 = z13 + z2;
            let d3 = z13 - z2;
            let d1 = z11 + z4;
            let d7 = z11 - z4;

            let r_end = if (((d4 + b4) | (d5 + b4) | (d6 + b4) | (d7 + b4)) as u32) < lim4 {
                if (((d2 + b2) | (d3 + b2)) as u32) < lim2 {
                    2usize
                } else {
                    4usize
                }
            } else {
                8usize
            };
            ([t10 + t11, d1, d2, d3, d4, d5, d6, d7], r_end)
        };

        let r_start = if c == 0 {
            dc_raw = col[0];
            1
        } else {
            0
        };

        for r in r_start..r_end {
            let d = col[r & 7];
            let idx = (qt_base + r) & 0x3F;
            let e = qt.data[idx];
            let half = e >> 19;
            let sign = d >> 31;
            let abs = ((d ^ sign) - sign) as u32;
            if abs >= half {
                let mul = e & 0x7_FFFF;
                let mag = ((abs + half) * mul) >> 20;
                let mag = if mag > 1023 { 1023 } else { mag };
                let ac_size = if mag < 256 {
                    u32::from(MAG_LUT[(mag & 0xFF) as usize])
                } else {
                    8 + u32::from(MAG_LUT[((mag >> 8) & 0xFF) as usize])
                };
                let ac_extra = (mag ^ (sign as u32)) & ((1u32 << ac_size) - 1);
                block[(c + (r << 3)) & 0x3F] = ((ac_size << 16) | ac_extra) as i32;
                let zz = u32::from(ZZ_COL_MAJOR[idx]);
                let bit = 1u32 << (zz & 31);
                let hi_mask = 0u32.wrapping_sub(zz >> 5);
                nz_lo |= bit & !hi_mask;
                nz_hi |= bit & hi_mask;
            }
        }
    }

    // Register-cached entropy coding (single write-back to BitWriter on return).
    let out = &mut *w.out;
    let mut pos = if w.overflow != 0 { usize::MAX } else { w.pos };
    let mut acc = w.acc;
    let mut bits = w.bits;

    // DC coefficient (clamped to [-1024, 1023] -> diff in [-2047, 2047] -> dc_size <= 11).
    let e0 = qt.data[0];
    let half0 = e0 >> 19;
    let mul0 = e0 & 0x7_FFFF;
    let sign0 = dc_raw >> 31;
    let abs0 = ((dc_raw ^ sign0) - sign0) as u32;
    let mag0 = ((abs0 + half0) * mul0) >> 20;
    let dc = (((mag0 as i32) ^ sign0) - sign0).clamp(-1024, 1023);
    let diff = dc - *dc_pred;
    *dc_pred = dc;
    let (dc_size, dc_extra) = magnitude_bits(diff);
    let dc_entry = dc_lut[(dc_size & 0xF) as usize];
    let dc_code = dc_entry & 0xFFFF;
    let dc_len = dc_entry >> 16;

    // All-zero AC fast path: combine DC code + DC extra + EOB into one single bit write (<= 24 bits).
    if (nz_lo | nz_hi) == 0 {
        let eob = ac_lut[0x00];
        let eob_code = eob & 0xFFFF;
        let eob_len = eob >> 16;
        let comb_len = dc_len + dc_size + eob_len;
        let comb_val = (((dc_code << dc_size) | dc_extra) << eob_len) | eob_code;
        acc = (acc << comb_len) | comb_val;
        bits += comb_len;
        (pos, bits) = drain_bytes(out, pos, acc, bits);
        if pos == usize::MAX {
            w.overflow = 1;
        } else {
            w.pos = pos;
        }
        w.acc = acc;
        w.bits = bits;
        return;
    }

    // Emit combined DC code + DC extra (<= 20 bits, bits + len <= 27 < 32).
    let dc_comb_len = dc_len + dc_size;
    acc = (acc << dc_comb_len) | ((dc_code << dc_size) | dc_extra);
    bits += dc_comb_len;
    (pos, bits) = drain_bytes(out, pos, acc, bits);

    // Emit only non-zero AC coefficients in ascending zig-zag order via a single non-unrolled loop.
    let mut prev_k = 0usize;
    let mut mask = nz_lo;
    let mut hi = nz_hi;
    let mut base_k = 0usize;
    loop {
        while mask != 0 {
            #[allow(clippy::manual_isolate_lowest_one)]
            let lsb = mask & mask.wrapping_neg();
            let bit =
                usize::from(DEBRUIJN_CTZ[(lsb.wrapping_mul(0x077C_B531) >> 27) as usize & 0x1F]);
            mask &= mask - 1;
            let k = base_k + bit;
            let mut run = (k - prev_k - 1) as u32;
            prev_k = k;
            if run >= 16 {
                (pos, acc, bits, run) = emit_zrl_slow(out, pos, acc, bits, run, ac_lut[0xF0]);
            }
            let packed = block[usize::from(ZIGZAG[k & 0x3F]) & 0x3F] as u32;
            let ac_size = packed >> 16;
            let ac_extra = packed & 0x3FF;
            let ac_entry = ac_lut[(((run << 4) | ac_size) & 0xFF) as usize];
            let ac_code = ac_entry & 0xFFFF;
            let ac_len = ac_entry >> 16;
            let total_len = ac_len + ac_size;
            if bits + total_len <= 31 {
                acc = (acc << total_len) | ((ac_code << ac_size) | ac_extra);
                bits += total_len;
            } else {
                (pos, acc, bits) = emit_wide_ac_slow(out, pos, acc, bits, ac_entry, packed);
            }
            (pos, bits) = drain_bytes(out, pos, acc, bits);
        }
        if hi == 0 {
            break;
        }
        mask = hi;
        hi = 0;
        base_k = 32;
    }
    if prev_k < 63 {
        let eob = ac_lut[0x00];
        let eob_code = eob & 0xFFFF;
        let eob_len = eob >> 16;
        acc = (acc << eob_len) | eob_code;
        bits += eob_len;
        (pos, bits) = drain_bytes(out, pos, acc, bits);
    }

    if pos == usize::MAX {
        w.overflow = 1;
    } else {
        w.pos = pos;
    }
    w.acc = acc;
    w.bits = bits;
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

/// Encodes `R8` MCU rows `mcu_row_range` (`8` pixel rows per MCU row) into `w` with DC predictor
/// initialized to `0`. Returns `false` if `w` overflows.
#[allow(clippy::too_many_arguments)]
fn encode_r8_mcu_rows(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    qt_y: &QuantTable,
    mcu_row_range: Range<usize>,
    w: &mut BitWriter<'_>,
) -> bool {
    let mut dc_pred = 0i32;
    let mut block = [0i32; 64];
    let last_x = width - 1;
    let last_y = height - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y * 8;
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
                w,
                &mut block,
                qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut dc_pred,
            );
            if w.is_overflow() {
                return false;
            }
            bx += 8;
        }
    }
    true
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
    write_headers(&mut w, width as u16, height as u16, quality, false, 0);
    if w.is_overflow() {
        return None;
    }
    let mcu_rows = height.div_ceil(8);
    if !encode_r8_mcu_rows(src, width, height, stride, &qt_y, 0..mcu_rows, &mut w) {
        return None;
    }
    w.finish()
}

/// Encodes grayscale `R8` MCU rows `mcu_row_range` (`8` pixel rows per MCU row) as an independent
/// byte-aligned entropy-coded restart band (DC predictor starts at `0`, trailing partial byte
/// `1`-padded per ITU-T T.81 F.1.2.3, no headers, no `RST`/`EOI`).
///
/// Intended for parallel multi-core encoding combined via [`jpeg_write_headers_with_dri`] and
/// [`jpeg_stitch_restart_bands`].
pub fn r8_jpeg_encode_mcu_rows_band(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    if !check_dims(src.len(), width, height, stride, width) {
        return None;
    }
    let total_mcu_rows = height.div_ceil(8);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }
    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    if !encode_r8_mcu_rows(src, width, height, stride, &qt_y, mcu_row_range, &mut w) {
        return None;
    }
    w.finish_band()
}

/// Validates decimated grayscale `R8` inputs for `shift` in `0..=2` (`1x`, `2x`, `4x`) and returns
/// `(out_w, out_h)` if valid.
fn check_r8_decim_dims(
    src_len: usize,
    src_width: usize,
    src_height: usize,
    stride: usize,
    shift: u8,
) -> Option<(usize, usize)> {
    if shift > 2 || src_width == 0 || src_height == 0 || stride < src_width {
        return None;
    }
    let out_w = src_width >> shift;
    let out_h = src_height >> shift;
    if out_w == 0 || out_h == 0 || out_w > 65535 || out_h > 65535 {
        return None;
    }
    let last_sy = (out_h - 1) << shift;
    let req = last_sy.checked_mul(stride)?.checked_add(src_width)?;
    if src_len < req {
        return None;
    }
    Some((out_w, out_h))
}

/// Encodes decimated grayscale `R8` MCU rows `mcu_row_range` (`8` output pixel rows per MCU row)
/// with `2^SHIFT` subsampling (`SHIFT = 1` -> `2x`, `SHIFT = 2` -> `4x`) into `w` with DC
/// predictor initialized to `0`. Returns `false` if `w` overflows.
#[allow(clippy::too_many_arguments)]
fn encode_r8_decim_mcu_rows<const SHIFT: u32>(
    src: &[u8],
    out_w: usize,
    out_h: usize,
    stride: usize,
    qt_y: &QuantTable,
    mcu_row_range: Range<usize>,
    w: &mut BitWriter<'_>,
) -> bool {
    let mut dc_pred = 0i32;
    let mut block = [0i32; 64];
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y * 8;
        let full_y = by + 8 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            if full_y && bx + 8 <= out_w {
                if SHIFT == 1 {
                    for r in 0..8 {
                        let row_off = ((by + r) << 1) * stride + (bx << 1);
                        let srow = src[row_off..row_off + 16].as_chunks::<2>().0;
                        let dst = &mut block[r * 8..r * 8 + 8];
                        for (d, pair) in dst.iter_mut().zip(srow) {
                            *d = i32::from(pair[0]) - 128;
                        }
                    }
                } else {
                    for r in 0..8 {
                        let row_off = ((by + r) << 2) * stride + (bx << 2);
                        let srow = src[row_off..row_off + 32].as_chunks::<4>().0;
                        let dst = &mut block[r * 8..r * 8 + 8];
                        for (d, quad) in dst.iter_mut().zip(srow) {
                            *d = i32::from(quad[0]) - 128;
                        }
                    }
                }
            } else {
                for r in 0..8 {
                    let sy = (by + r).min(last_oy) << SHIFT;
                    let row_off = sy * stride;
                    let dst_off = r * 8;
                    for c in 0..8 {
                        let sx = (bx + c).min(last_ox) << SHIFT;
                        block[dst_off + c] = i32::from(src[row_off + sx]) - 128;
                    }
                }
            }
            encode_block(
                w,
                &mut block,
                qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut dc_pred,
            );
            if w.is_overflow() {
                return false;
            }
            bx += 8;
        }
    }
    true
}

/// Encodes an 8-bit grayscale (`R8`) image directly into a baseline JFIF grayscale JPEG
/// (1-component `SOF0`, 8x8 MCUs) with integer power-of-two decimation (`shift = 0` -> `1x`,
/// `shift = 1` -> `2x`, `shift = 2` -> `4x`; e.g. `640x480 -> 320x240` with `shift = 1`) in a
/// single pass with zero intermediate buffer.
///
/// Output dimensions are `(src_width >> shift, src_height >> shift)`. Samples source pixel
/// `(ox << shift, oy << shift)` directly so only `1 / 2^shift` source rows are read; the
/// resulting JFIF bitstream is bit-for-bit identical to two-pass subsampling followed by
/// [`r8_to_jpeg`]. Partial edge 8x8 MCUs are padded by edge replication; `quality` is clamped
/// to `1..=100`.
///
/// Returns `Some(written_bytes)` on success, or `None` if `shift > 2`, output dimensions are
/// outside `1..=65535`, `stride < src_width`, `src` is too short, or `out` is too small.
pub fn r8_to_jpeg_decimated(
    src: &[u8],
    src_width: usize,
    src_height: usize,
    stride: usize,
    shift: u8,
    quality: u8,
    out: &mut [u8],
) -> Option<usize> {
    if shift == 0 {
        return r8_to_jpeg(src, src_width, src_height, stride, quality, out);
    }
    let (out_w, out_h) = check_r8_decim_dims(src.len(), src_width, src_height, stride, shift)?;

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    write_headers(&mut w, out_w as u16, out_h as u16, quality, false, 0);
    if w.is_overflow() {
        return None;
    }
    let mcu_rows = out_h.div_ceil(8);
    let ok = if shift == 1 {
        encode_r8_decim_mcu_rows::<1>(src, out_w, out_h, stride, &qt_y, 0..mcu_rows, &mut w)
    } else {
        encode_r8_decim_mcu_rows::<2>(src, out_w, out_h, stride, &qt_y, 0..mcu_rows, &mut w)
    };
    if !ok {
        return None;
    }
    w.finish()
}

/// Encodes decimated grayscale `R8` MCU rows `mcu_row_range` (`8` output pixel rows per MCU row)
/// with `shift` in `0..=2` (`1x`, `2x`, `4x`) as an independent byte-aligned entropy-coded
/// restart band (DC predictor starts at `0`, trailing partial byte `1`-padded per ITU-T T.81
/// F.1.2.3, no headers, no `RST`/`EOI`).
///
/// Intended for parallel multi-core encoding combined via [`jpeg_write_headers_with_dri`]
/// (`color = false`) and [`jpeg_stitch_restart_bands`].
#[allow(clippy::too_many_arguments)]
pub fn r8_jpeg_encode_mcu_rows_band_decimated(
    src: &[u8],
    src_width: usize,
    src_height: usize,
    stride: usize,
    shift: u8,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    if shift == 0 {
        return r8_jpeg_encode_mcu_rows_band(
            src,
            src_width,
            src_height,
            stride,
            quality,
            mcu_row_range,
            out,
        );
    }
    let (out_w, out_h) = check_r8_decim_dims(src.len(), src_width, src_height, stride, shift)?;
    let total_mcu_rows = out_h.div_ceil(8);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }
    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    let ok = if shift == 1 {
        encode_r8_decim_mcu_rows::<1>(src, out_w, out_h, stride, &qt_y, mcu_row_range, &mut w)
    } else {
        encode_r8_decim_mcu_rows::<2>(src, out_w, out_h, stride, &qt_y, mcu_row_range, &mut w)
    };
    if !ok {
        return None;
    }
    w.finish_band()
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

/// Encodes `RGB565` LE 4:2:0 MCU rows `mcu_row_range` (`16` pixel rows per MCU row) into `w` with
/// DC predictors initialized to `0`. Returns `false` if `w` overflows.
#[allow(clippy::too_many_arguments)]
fn encode_rgb565_mcu_rows(
    src: &[u16],
    width: usize,
    height: usize,
    stride_px: usize,
    qt_y: &QuantTable,
    qt_c: &QuantTable,
    mcu_row_range: Range<usize>,
    w: &mut BitWriter<'_>,
) -> bool {
    let mut preds = [0i32; 3];
    let mut y_left = [0i32; 64];
    let mut y_right = [0i32; 64];
    let mut cb = [0i32; 64];
    let mut cr = [0i32; 64];
    let last_x = width - 1;
    let last_y = height - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y * 16;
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
                w,
                &mut y_left,
                qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );
            encode_block(
                w,
                &mut y_right,
                qt_y,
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
                w,
                &mut y_left,
                qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );
            encode_block(
                w,
                &mut y_right,
                qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );

            // Chroma 8x8 blocks: Cb then Cr.
            encode_block(
                w,
                &mut cb,
                qt_c,
                &DC_CHROMA_LUT,
                &AC_CHROMA_LUT,
                &mut preds[1],
            );
            encode_block(
                w,
                &mut cr,
                qt_c,
                &DC_CHROMA_LUT,
                &AC_CHROMA_LUT,
                &mut preds[2],
            );
            if w.is_overflow() {
                return false;
            }
            bx += 16;
        }
    }
    true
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
    write_headers(&mut w, width as u16, height as u16, quality, true, 0);
    if w.is_overflow() {
        return None;
    }
    let mcu_rows = height.div_ceil(16);
    if !encode_rgb565_mcu_rows(
        src,
        width,
        height,
        stride_px,
        &qt_y,
        &qt_c,
        0..mcu_rows,
        &mut w,
    ) {
        return None;
    }
    w.finish()
}

/// Encodes little-endian `RGB565` 4:2:0 MCU rows `mcu_row_range` (`16` pixel rows per MCU row) as
/// an independent byte-aligned entropy-coded restart band (DC predictors start at `0`, trailing
/// partial byte `1`-padded per ITU-T T.81 F.1.2.3, no headers, no `RST`/`EOI`).
///
/// Intended for parallel multi-core encoding combined via [`jpeg_write_headers_with_dri`] and
/// [`jpeg_stitch_restart_bands`].
pub fn rgb565_jpeg_encode_mcu_rows_band(
    src: &[u16],
    width: usize,
    height: usize,
    stride_px: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    if !check_dims(src.len(), width, height, stride_px, width) {
        return None;
    }
    let total_mcu_rows = height.div_ceil(16);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }
    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    if !encode_rgb565_mcu_rows(
        src,
        width,
        height,
        stride_px,
        &qt_y,
        &qt_c,
        mcu_row_range,
        &mut w,
    ) {
        return None;
    }
    w.finish_band()
}

/// Validates decimated `RGB565` LE inputs for `shift` in `0..=2` (`1x`, `2x`, `4x`) and returns
/// `(out_w, out_h)` if valid.
fn check_rgb565_decim_dims(
    src_len: usize,
    src_width: usize,
    src_height: usize,
    stride_px: usize,
    shift: u8,
) -> Option<(usize, usize)> {
    if shift > 2 || src_width == 0 || src_height == 0 || stride_px < src_width {
        return None;
    }
    let out_w = src_width >> shift;
    let out_h = src_height >> shift;
    if out_w == 0 || out_h == 0 || out_w > 65535 || out_h > 65535 {
        return None;
    }
    let last_sy = (out_h - 1) << shift;
    let req = last_sy.checked_mul(stride_px)?.checked_add(src_width)?;
    if src_len < req {
        return None;
    }
    Some((out_w, out_h))
}

/// Loads one 8-row half of a 16x16 MCU from little-endian `RGB565` with `2^SHIFT` decimation
/// (`SHIFT = 1` -> `2x`, `SHIFT = 2` -> `4x`).
#[allow(clippy::too_many_arguments)]
fn load_rgb565_decim_mcu_half<const SHIFT: u32>(
    src: &[u16],
    stride_px: usize,
    last_ox: usize,
    last_oy: usize,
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
            let off0 = ((by + r0) << SHIFT) * stride_px + (bx << SHIFT);
            let off1 = ((by + r1) << SHIFT) * stride_px + (bx << SHIFT);
            if SHIFT == 1 {
                let row0 = src[off0..off0 + 32].as_chunks::<4>().0;
                let row1 = src[off1..off1 + 32].as_chunks::<4>().0;
                for cc in 0..8 {
                    let (r00, g00, b00) = unpack_rgb565_le(row0[cc][0]);
                    let (r01, g01, b01) = unpack_rgb565_le(row0[cc][2]);
                    let (r10, g10, b10) = unpack_rgb565_le(row1[cc][0]);
                    let (r11, g11, b11) = unpack_rgb565_le(row1[cc][2]);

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
                let row0 = src[off0..off0 + 64].as_chunks::<8>().0;
                let row1 = src[off1..off1 + 64].as_chunks::<8>().0;
                for cc in 0..8 {
                    let (r00, g00, b00) = unpack_rgb565_le(row0[cc][0]);
                    let (r01, g01, b01) = unpack_rgb565_le(row0[cc][4]);
                    let (r10, g10, b10) = unpack_rgb565_le(row1[cc][0]);
                    let (r11, g11, b11) = unpack_rgb565_le(row1[cc][4]);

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
        } else {
            let off0 = ((by + r0).min(last_oy) << SHIFT) * stride_px;
            let off1 = ((by + r1).min(last_oy) << SHIFT) * stride_px;
            for cc in 0..8 {
                let sx0 = (bx + cc * 2).min(last_ox) << SHIFT;
                let sx1 = (bx + cc * 2 + 1).min(last_ox) << SHIFT;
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

/// Encodes decimated `RGB565` LE 4:2:0 MCU rows `mcu_row_range` (`16` output pixel rows per MCU
/// row) into `w` with DC predictors initialized to `0`. Returns `false` if `w` overflows.
#[allow(clippy::too_many_arguments)]
fn encode_rgb565_decim_mcu_rows<const SHIFT: u32>(
    src: &[u16],
    out_w: usize,
    out_h: usize,
    stride_px: usize,
    qt_y: &QuantTable,
    qt_c: &QuantTable,
    mcu_row_range: Range<usize>,
    w: &mut BitWriter<'_>,
) -> bool {
    let mut preds = [0i32; 3];
    let mut y_left = [0i32; 64];
    let mut y_right = [0i32; 64];
    let mut cb = [0i32; 64];
    let mut cr = [0i32; 64];
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y * 16;
        let full_y = by + 16 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            let interior = full_y && bx + 16 <= out_w;

            // Top half of 16x16 MCU -> Y(0,0), Y(1,0) and rows 0..4 of Cb/Cr.
            load_rgb565_decim_mcu_half::<SHIFT>(
                src,
                stride_px,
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
            encode_block(
                w,
                &mut y_left,
                qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );
            encode_block(
                w,
                &mut y_right,
                qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );

            // Bottom half of 16x16 MCU -> Y(0,1), Y(1,1) and rows 4..8 of Cb/Cr.
            load_rgb565_decim_mcu_half::<SHIFT>(
                src,
                stride_px,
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
            encode_block(
                w,
                &mut y_left,
                qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );
            encode_block(
                w,
                &mut y_right,
                qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );

            // Chroma 8x8 blocks: Cb then Cr.
            encode_block(
                w,
                &mut cb,
                qt_c,
                &DC_CHROMA_LUT,
                &AC_CHROMA_LUT,
                &mut preds[1],
            );
            encode_block(
                w,
                &mut cr,
                qt_c,
                &DC_CHROMA_LUT,
                &AC_CHROMA_LUT,
                &mut preds[2],
            );
            if w.is_overflow() {
                return false;
            }
            bx += 16;
        }
    }
    true
}

/// Encodes a little-endian `RGB565` image directly into a baseline YCbCr 4:2:0 JFIF JPEG with
/// integer power-of-two decimation (`shift = 0` -> `1x`, `shift = 1` -> `2x`, `shift = 2` -> `4x`;
/// e.g. `640x480 -> 320x240` with `shift = 1`) in a single pass with zero intermediate buffer.
///
/// Output dimensions are `(src_width >> shift, src_height >> shift)`. Samples source pixel
/// `(ox << shift, oy << shift)` directly so only `1 / 2^shift` source rows are touched; the
/// resulting JFIF bitstream is bit-for-bit identical to two-pass subsampling followed by
/// [`rgb565_le_to_jpeg`]. Partial edge 16x16 MCUs are padded by edge replication; `quality` is
/// clamped to `1..=100`.
///
/// Returns `Some(written_bytes)` on success, or `None` if `shift > 2`, output dimensions are
/// outside `1..=65535`, `stride_px < src_width`, `src` is too short, or `out` is too small.
pub fn rgb565_le_to_jpeg_decimated(
    src: &[u16],
    src_width: usize,
    src_height: usize,
    stride_px: usize,
    shift: u8,
    quality: u8,
    out: &mut [u8],
) -> Option<usize> {
    if shift == 0 {
        return rgb565_le_to_jpeg(src, src_width, src_height, stride_px, quality, out);
    }
    let (out_w, out_h) =
        check_rgb565_decim_dims(src.len(), src_width, src_height, stride_px, shift)?;

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    write_headers(&mut w, out_w as u16, out_h as u16, quality, true, 0);
    if w.is_overflow() {
        return None;
    }
    let mcu_rows = out_h.div_ceil(16);
    let ok = if shift == 1 {
        encode_rgb565_decim_mcu_rows::<1>(
            src,
            out_w,
            out_h,
            stride_px,
            &qt_y,
            &qt_c,
            0..mcu_rows,
            &mut w,
        )
    } else {
        encode_rgb565_decim_mcu_rows::<2>(
            src,
            out_w,
            out_h,
            stride_px,
            &qt_y,
            &qt_c,
            0..mcu_rows,
            &mut w,
        )
    };
    if !ok {
        return None;
    }
    w.finish()
}

/// Encodes decimated little-endian `RGB565` 4:2:0 MCU rows `mcu_row_range` (`16` output pixel
/// rows per MCU row) with `shift` in `0..=2` (`1x`, `2x`, `4x`) as an independent byte-aligned
/// entropy-coded restart band (DC predictors start at `0`, trailing partial byte `1`-padded per
/// ITU-T T.81 F.1.2.3, no headers, no `RST`/`EOI`).
///
/// Intended for parallel multi-core encoding combined via [`jpeg_write_headers_with_dri`] and
/// [`jpeg_stitch_restart_bands`].
#[allow(clippy::too_many_arguments)]
pub fn rgb565_jpeg_encode_mcu_rows_band_decimated(
    src: &[u16],
    src_width: usize,
    src_height: usize,
    stride_px: usize,
    shift: u8,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    if shift == 0 {
        return rgb565_jpeg_encode_mcu_rows_band(
            src,
            src_width,
            src_height,
            stride_px,
            quality,
            mcu_row_range,
            out,
        );
    }
    let (out_w, out_h) =
        check_rgb565_decim_dims(src.len(), src_width, src_height, stride_px, shift)?;
    let total_mcu_rows = out_h.div_ceil(16);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }
    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    let ok = if shift == 1 {
        encode_rgb565_decim_mcu_rows::<1>(
            src,
            out_w,
            out_h,
            stride_px,
            &qt_y,
            &qt_c,
            mcu_row_range,
            &mut w,
        )
    } else {
        encode_rgb565_decim_mcu_rows::<2>(
            src,
            out_w,
            out_h,
            stride_px,
            &qt_y,
            &qt_c,
            mcu_row_range,
            &mut w,
        )
    };
    if !ok {
        return None;
    }
    w.finish_band()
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

/// Validates `UYVY` decimated inputs and returns `(out_w, out_h)` if valid.
fn check_uyvy_dims(
    src_len: usize,
    src_width: usize,
    src_height: usize,
    stride_bytes: usize,
    decimation: usize,
) -> Option<(usize, usize)> {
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
    if src_len < req_bytes {
        return None;
    }
    Some((out_w, out_h))
}

/// Encodes `UYVY` 4:2:0 MCU rows `mcu_row_range` (`16` output pixel rows per MCU row) into `w`
/// with DC predictors initialized to `0`. Returns `false` if `w` overflows.
#[allow(clippy::too_many_arguments)]
fn encode_uyvy_mcu_rows(
    src: &[u8],
    out_w: usize,
    out_h: usize,
    stride_bytes: usize,
    decimation: usize,
    qt_y: &QuantTable,
    qt_c: &QuantTable,
    mcu_row_range: Range<usize>,
    w: &mut BitWriter<'_>,
) -> bool {
    let mut preds = [0i32; 3];
    let mut y_left = [0i32; 64];
    let mut y_right = [0i32; 64];
    let mut cb = [0i32; 64];
    let mut cr = [0i32; 64];
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y * 16;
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
                w,
                &mut y_left,
                qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );
            encode_block(
                w,
                &mut y_right,
                qt_y,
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
                w,
                &mut y_left,
                qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );
            encode_block(
                w,
                &mut y_right,
                qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut preds[0],
            );

            encode_block(
                w,
                &mut cb,
                qt_c,
                &DC_CHROMA_LUT,
                &AC_CHROMA_LUT,
                &mut preds[1],
            );
            encode_block(
                w,
                &mut cr,
                qt_c,
                &DC_CHROMA_LUT,
                &AC_CHROMA_LUT,
                &mut preds[2],
            );
            if w.is_overflow() {
                return false;
            }
            bx += 16;
        }
    }
    true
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
    let (out_w, out_h) =
        check_uyvy_dims(src.len(), src_width, src_height, stride_bytes, decimation)?;

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    write_headers(&mut w, out_w as u16, out_h as u16, quality, true, 0);
    if w.is_overflow() {
        return None;
    }
    let mcu_rows = out_h.div_ceil(16);
    if !encode_uyvy_mcu_rows(
        src,
        out_w,
        out_h,
        stride_bytes,
        decimation,
        &qt_y,
        &qt_c,
        0..mcu_rows,
        &mut w,
    ) {
        return None;
    }
    w.finish()
}

/// Encodes packed `YUV422` `UYVY` 4:2:0 MCU rows `mcu_row_range` (`16` output pixel rows per MCU
/// row) with `decimation` in `{1, 2, 4}` as an independent byte-aligned entropy-coded restart
/// band (DC predictors start at `0`, trailing partial byte `1`-padded per ITU-T T.81 F.1.2.3,
/// no headers, no `RST`/`EOI`).
///
/// Intended for parallel multi-core encoding combined via [`jpeg_write_headers_with_dri`] and
/// [`jpeg_stitch_restart_bands`].
#[allow(clippy::too_many_arguments)]
pub fn uyvy_jpeg_encode_mcu_rows_band(
    src: &[u8],
    src_width: usize,
    src_height: usize,
    stride_bytes: usize,
    decimation: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    let (out_w, out_h) =
        check_uyvy_dims(src.len(), src_width, src_height, stride_bytes, decimation)?;
    let total_mcu_rows = out_h.div_ceil(16);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }
    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    if !encode_uyvy_mcu_rows(
        src,
        out_w,
        out_h,
        stride_bytes,
        decimation,
        &qt_y,
        &qt_c,
        mcu_row_range,
        &mut w,
    ) {
        return None;
    }
    w.finish_band()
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

/// Computes the exact ITU-T T.81 `DRI` restart interval in MCUs for splitting an image of
/// `width` pixels into bands of `band_mcu_rows` MCU rows (final band may have fewer MCU rows).
///
/// - `color == false`: `8x8` grayscale MCUs (`width.div_ceil(8) * band_mcu_rows`).
/// - `color == true`: `16x16` YCbCr 4:2:0 MCUs (`width.div_ceil(16) * band_mcu_rows`).
///
/// Returns `None` if `width == 0`, `band_mcu_rows == 0`, or the result exceeds `u16::MAX`.
pub const fn jpeg_restart_interval_mcus(
    width: usize,
    color: bool,
    band_mcu_rows: usize,
) -> Option<u16> {
    if width == 0 || width > 65535 || band_mcu_rows == 0 {
        return None;
    }
    let mcu_cols = if color {
        width.div_ceil(16)
    } else {
        width.div_ceil(8)
    };
    match mcu_cols.checked_mul(band_mcu_rows) {
        Some(ri) if ri > 0 && ri <= u16::MAX as usize => Some(ri as u16),
        _ => None,
    }
}

/// Writes JFIF 1.01 baseline JPEG headers (`SOI`, `APP0`, `DQT`, `SOF0`, `DHT`, optional `DRI`,
/// `SOS`) into `out` for parallel restart-band encoding.
///
/// - `color == false`: 1-component grayscale (`8x8` MCUs).
/// - `color == true`: 3-component YCbCr 4:2:0 (`16x16` MCUs).
/// - `restart_interval_mcus == 0`: omits `DRI`; `1..=65535`: emits `DRI` (`0xFF 0xDD`).
///
/// Returns `Some(header_bytes)` on success, or `None` if dimensions are outside `1..=65535` or
/// `out` is too small.
pub fn jpeg_write_headers_with_dri(
    width: usize,
    height: usize,
    quality: u8,
    color: bool,
    restart_interval_mcus: u16,
    out: &mut [u8],
) -> Option<usize> {
    if width == 0 || height == 0 || width > 65535 || height > 65535 {
        return None;
    }
    let mut w = BitWriter::new(out);
    write_headers(
        &mut w,
        width as u16,
        height as u16,
        quality,
        color,
        restart_interval_mcus,
    );
    if w.is_overflow() { None } else { Some(w.pos) }
}

/// Stitches pre-encoded JFIF headers (from [`jpeg_write_headers_with_dri`]) and one or more
/// independent byte-aligned restart bands (from [`r8_jpeg_encode_mcu_rows_band`],
/// [`rgb565_jpeg_encode_mcu_rows_band`], or [`uyvy_jpeg_encode_mcu_rows_band`]) into a complete
/// baseline JPEG in `out`.
///
/// Inserts standard ITU-T T.81 `RST0..RST7` markers (`0xFF 0xD0..=0xD7`, wrapping modulo 8)
/// between consecutive bands and appends `EOI` (`0xFF 0xD9`).
///
/// Returns `Some(total_bytes)` on success, or `None` if `headers` is empty, `bands` is empty, or
/// `out` is too small.
pub fn jpeg_stitch_restart_bands(headers: &[u8], bands: &[&[u8]], out: &mut [u8]) -> Option<usize> {
    if headers.is_empty() || bands.is_empty() {
        return None;
    }
    let mut w = BitWriter::new(out);
    w.push_bytes(headers);
    for (idx, band) in bands.iter().enumerate() {
        if idx > 0 {
            w.push_byte(0xFF);
            w.push_byte(0xD0 + (((idx - 1) & 7) as u8));
        }
        w.push_bytes(band);
        if w.is_overflow() {
            return None;
        }
    }
    w.push_byte(0xFF);
    w.push_byte(0xD9);
    if w.is_overflow() { None } else { Some(w.pos) }
}

/// Validates exact `8:1` center-sampled aligned-`u32` inputs (`2` pixels per `u32` for both
/// `RGB565-LE` and `UYVY`) and returns `(out_w, out_h)` where `out_w = src_width_px >> 3` and
/// `out_h = src_height >> 3`.
fn check_u32_8x_dims(
    src_len_u32: usize,
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
) -> Option<(usize, usize)> {
    if src_width_px < 8 || (src_width_px & 1) != 0 || src_height < 8 {
        return None;
    }
    let out_w = src_width_px >> 3;
    let out_h = src_height >> 3;
    if out_w == 0 || out_h == 0 || out_w > 65535 || out_h > 65535 {
        return None;
    }
    let src_words = src_width_px >> 1;
    if src_stride_u32 < src_words {
        return None;
    }
    let req_src = (src_height - 1)
        .checked_mul(src_stride_u32)?
        .checked_add(src_words)?;
    if src_len_u32 < req_src {
        return None;
    }
    Some((out_w, out_h))
}

/// Initializes a 64-element scratch `i32` block directly on the stack using a runtime-seeded
/// counter so LLVM emits pure `sw` stores without `memset`/`memcpy` calls (`sb = 0`, `sh = 0`).
#[inline(never)]
fn scratch_block_i32(seed: usize) -> [i32; 64] {
    let mut v = seed as i32;
    core::array::from_fn(|_| {
        v = v.wrapping_add(1);
        v
    })
}

/// Loads one 8-row half of a 16x16 4:2:0 MCU from aligned-`u32` little-endian `RGB565` at exact
/// `8:1` center-sampled coordinates `(ox * 8 + 4, oy * 8 + 4)`.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn load_rgb565_le_8x_mcu_half(
    src_u32: &[u32],
    src_stride_u32: usize,
    last_ox: usize,
    last_oy: usize,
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
        let r0 = cr_off << 1;
        let r1 = r0 + 1;
        let c_idx = (c_row_base + cr_off) << 3;
        if interior {
            let off0 = (((by + r0) << 3) + 4) * src_stride_u32 + (bx << 2);
            let off1 = (((by + r1) << 3) + 4) * src_stride_u32 + (bx << 2);
            let row0 = src_u32[off0..off0 + 64].as_chunks::<8>().0;
            let row1 = src_u32[off1..off1 + 64].as_chunks::<8>().0;
            for cc in 0..8 {
                let (r00, g00, b00) = unpack_rgb565_le((row0[cc][2] & 0xFFFF) as u16);
                let (r01, g01, b01) = unpack_rgb565_le((row0[cc][6] & 0xFFFF) as u16);
                let (r10, g10, b10) = unpack_rgb565_le((row1[cc][2] & 0xFFFF) as u16);
                let (r11, g11, b11) = unpack_rgb565_le((row1[cc][6] & 0xFFFF) as u16);

                let y00 = luma_shifted(r00, g00, b00);
                let y01 = luma_shifted(r01, g01, b01);
                let y10 = luma_shifted(r10, g10, b10);
                let y11 = luma_shifted(r11, g11, b11);

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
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
            let oy0 = if by + r0 < last_oy { by + r0 } else { last_oy };
            let oy1 = if by + r1 < last_oy { by + r1 } else { last_oy };
            let off0 = ((oy0 << 3) + 4) * src_stride_u32;
            let off1 = ((oy1 << 3) + 4) * src_stride_u32;
            for cc in 0..8 {
                let raw0 = bx + (cc << 1);
                let raw1 = raw0 + 1;
                let ox0 = if raw0 < last_ox { raw0 } else { last_ox };
                let ox1 = if raw1 < last_ox { raw1 } else { last_ox };
                let wx0 = (ox0 << 2) + 2;
                let wx1 = (ox1 << 2) + 2;

                let (r00, g00, b00) = unpack_rgb565_le((src_u32[off0 + wx0] & 0xFFFF) as u16);
                let (r01, g01, b01) = unpack_rgb565_le((src_u32[off0 + wx1] & 0xFFFF) as u16);
                let (r10, g10, b10) = unpack_rgb565_le((src_u32[off1 + wx0] & 0xFFFF) as u16);
                let (r11, g11, b11) = unpack_rgb565_le((src_u32[off1 + wx1] & 0xFFFF) as u16);

                let y00 = luma_shifted(r00, g00, b00);
                let y01 = luma_shifted(r01, g01, b01);
                let y10 = luma_shifted(r10, g10, b10);
                let y11 = luma_shifted(r11, g11, b11);

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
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

/// Encodes exact `8:1` center-sampled aligned-`u32` little-endian `RGB565` 4:2:0 baseline JPEG
/// MCU rows `mcu_row_range` (`16` output pixel rows per MCU row, output dimensions
/// `(src_width_px >> 3, src_height >> 3)`, e.g. `1280×720 -> 160×90` = `10×6` 4:2:0 MCUs) as an
/// independent byte-aligned entropy-coded restart band (DC predictors start at `0`, trailing
/// partial byte `1`-padded per ITU-T T.81 F.1.2.3, no headers, no `RST`/`EOI`).
///
/// Interior 16×16 MCUs read only 16 of every 128 source rows (`(oy << 3) + 4`) and 16 of every 64
/// `u32` words (`row[cc][2]` and `row[cc][6]` via `as_chunks::<8>()`) with zero Q16 coordinates,
/// zero clamps, and zero per-pixel bounds checks. Edge partial MCUs pad cleanly by edge
/// replication. Directly composable with [`jpeg_restart_interval_mcus`],
/// [`jpeg_write_headers_with_dri`], and [`jpeg_stitch_restart_bands`] for lock-free multi-core
/// encoding (pure `#![no_std]`, zero heap, zero floats, zero division in the MCU loop, zero
/// `core::fmt`).
#[allow(clippy::too_many_arguments)]
pub fn rgb565_le_jpeg_encode_mcu_rows_8x_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    let (out_w, out_h) =
        check_u32_8x_dims(src_u32.len(), src_stride_u32, src_width_px, src_height)?;
    let total_mcu_rows = out_h.div_ceil(16);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    let mut preds = [0i32; 3];
    let mut y_left = scratch_block_i32(src_stride_u32);
    let mut y_right = scratch_block_i32(src_width_px);
    let mut cb = scratch_block_i32(src_height);
    let mut cr = scratch_block_i32(out_w);
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y << 4;
        let full_y = by + 16 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            let interior = full_y && bx + 16 <= out_w;

            load_rgb565_le_8x_mcu_half(
                src_u32,
                src_stride_u32,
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

            load_rgb565_le_8x_mcu_half(
                src_u32,
                src_stride_u32,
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
    }

    w.finish_band()
}

/// Loads one 8-row half of a 16x16 4:2:0 MCU from aligned-`u32` `UYVY` (`[U0, Y0, V0, Y1]`) at
/// exact `8:1` center-sampled coordinates `(ox * 8 + 4, oy * 8 + 4)` with zero RGB->YCbCr
/// conversion and SWAR 2×2 chroma averaging.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn load_uyvy_8x_mcu_half(
    src_u32: &[u32],
    src_stride_u32: usize,
    last_ox: usize,
    last_oy: usize,
    bx: usize,
    by: usize,
    interior: bool,
    y_left: &mut [i32; 64],
    y_right: &mut [i32; 64],
    cb: &mut [i32; 64],
    cr: &mut [i32; 64],
    c_row_base: usize,
) {
    const UV_MASK: u32 = 0x00FF_00FF;
    for cr_off in 0..4 {
        let r0 = cr_off << 1;
        let r1 = r0 + 1;
        let c_idx = (c_row_base + cr_off) << 3;
        if interior {
            let off0 = (((by + r0) << 3) + 4) * src_stride_u32 + (bx << 2);
            let off1 = (((by + r1) << 3) + 4) * src_stride_u32 + (bx << 2);
            let row0 = src_u32[off0..off0 + 64].as_chunks::<8>().0;
            let row1 = src_u32[off1..off1 + 64].as_chunks::<8>().0;
            for cc in 0..8 {
                let w00 = row0[cc][2];
                let w01 = row0[cc][6];
                let w10 = row1[cc][2];
                let w11 = row1[cc][6];

                let y00 = (((w00 >> 8) & 0xFF) as i32) - 128;
                let y01 = (((w01 >> 8) & 0xFF) as i32) - 128;
                let y10 = (((w10 >> 8) & 0xFF) as i32) - 128;
                let y11 = (((w11 >> 8) & 0xFF) as i32) - 128;

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
                }

                let uv = (w00 & UV_MASK)
                    + (w01 & UV_MASK)
                    + (w10 & UV_MASK)
                    + (w11 & UV_MASK)
                    + 0x0002_0002;
                cb[c_idx + cc] = (((uv >> 2) & 0xFF) as i32) - 128;
                cr[c_idx + cc] = (((uv >> 18) & 0xFF) as i32) - 128;
            }
        } else {
            let oy0 = if by + r0 < last_oy { by + r0 } else { last_oy };
            let oy1 = if by + r1 < last_oy { by + r1 } else { last_oy };
            let off0 = ((oy0 << 3) + 4) * src_stride_u32;
            let off1 = ((oy1 << 3) + 4) * src_stride_u32;
            for cc in 0..8 {
                let raw0 = bx + (cc << 1);
                let raw1 = raw0 + 1;
                let ox0 = if raw0 < last_ox { raw0 } else { last_ox };
                let ox1 = if raw1 < last_ox { raw1 } else { last_ox };
                let wx0 = (ox0 << 2) + 2;
                let wx1 = (ox1 << 2) + 2;

                let w00 = src_u32[off0 + wx0];
                let w01 = src_u32[off0 + wx1];
                let w10 = src_u32[off1 + wx0];
                let w11 = src_u32[off1 + wx1];

                let y00 = (((w00 >> 8) & 0xFF) as i32) - 128;
                let y01 = (((w01 >> 8) & 0xFF) as i32) - 128;
                let y10 = (((w10 >> 8) & 0xFF) as i32) - 128;
                let y11 = (((w11 >> 8) & 0xFF) as i32) - 128;

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
                }

                let uv = (w00 & UV_MASK)
                    + (w01 & UV_MASK)
                    + (w10 & UV_MASK)
                    + (w11 & UV_MASK)
                    + 0x0002_0002;
                cb[c_idx + cc] = (((uv >> 2) & 0xFF) as i32) - 128;
                cr[c_idx + cc] = (((uv >> 18) & 0xFF) as i32) - 128;
            }
        }
    }
}

/// Encodes exact `8:1` center-sampled aligned-`u32` `UYVY` (`[U0, Y0, V0, Y1]`) 4:2:0 baseline
/// JPEG MCU rows `mcu_row_range` (`16` output pixel rows per MCU row, output dimensions
/// `(src_width_px >> 3, src_height >> 3)`, e.g. `1280×720 -> 160×90` = `10×6` 4:2:0 MCUs) as an
/// independent byte-aligned entropy-coded restart band (DC predictors start at `0`, trailing
/// partial byte `1`-padded per ITU-T T.81 F.1.2.3, no headers, no `RST`/`EOI`).
///
/// Extracts `Y`, `Cb`, and `Cr` directly from `UYVY` words with zero RGB565->YCbCr conversion and
/// SWAR 2×2 chroma averaging, reading only 16 of every 128 source rows and 16 of every 64 `u32`
/// words per interior MCU (`row[cc][2]` and `row[cc][6]` via `as_chunks::<8>()`, zero per-pixel
/// bounds checks). Directly composable with [`jpeg_restart_interval_mcus`],
/// [`jpeg_write_headers_with_dri`], and [`jpeg_stitch_restart_bands`] for lock-free multi-core
/// encoding (pure `#![no_std]`, zero heap, zero floats, zero division in the MCU loop, zero
/// `core::fmt`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_jpeg_encode_mcu_rows_8x_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    let (out_w, out_h) =
        check_u32_8x_dims(src_u32.len(), src_stride_u32, src_width_px, src_height)?;
    let total_mcu_rows = out_h.div_ceil(16);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    let mut preds = [0i32; 3];
    let mut y_left = scratch_block_i32(src_stride_u32);
    let mut y_right = scratch_block_i32(src_width_px);
    let mut cb = scratch_block_i32(src_height);
    let mut cr = scratch_block_i32(out_w);
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y << 4;
        let full_y = by + 16 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            let interior = full_y && bx + 16 <= out_w;

            load_uyvy_8x_mcu_half(
                src_u32,
                src_stride_u32,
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

            load_uyvy_8x_mcu_half(
                src_u32,
                src_stride_u32,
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
    }

    w.finish_band()
}

/// Validates aligned-`u32` source dimensions for exact `4:1` center-sampled JPEG band encoders
/// (`ox * 4 + 2, oy * 4 + 2`), returning `(out_w, out_h) = (src_width_px >> 2, src_height >> 2)`.
#[inline]
fn check_u32_4x_dims(
    src_len_u32: usize,
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
) -> Option<(usize, usize)> {
    if src_width_px < 4 || (src_width_px & 1) != 0 || src_height < 4 {
        return None;
    }
    let out_w = src_width_px >> 2;
    let out_h = src_height >> 2;
    if out_w == 0 || out_h == 0 || out_w > 65535 || out_h > 65535 {
        return None;
    }
    let src_words = src_width_px >> 1;
    if src_stride_u32 < src_words {
        return None;
    }
    let req_src = (src_height - 1)
        .checked_mul(src_stride_u32)?
        .checked_add(src_words)?;
    if src_len_u32 < req_src {
        return None;
    }
    Some((out_w, out_h))
}

/// Loads one 8-row half of a 16x16 4:2:0 MCU from aligned-`u32` little-endian `RGB565` at exact
/// `4:1` center-sampled coordinates `(ox * 4 + 2, oy * 4 + 2)`.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn load_rgb565_le_4x_mcu_half(
    src_u32: &[u32],
    src_stride_u32: usize,
    last_ox: usize,
    last_oy: usize,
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
        let r0 = cr_off << 1;
        let r1 = r0 + 1;
        let c_idx = (c_row_base + cr_off) << 3;
        if interior {
            let off0 = (((by + r0) << 2) + 2) * src_stride_u32 + (bx << 1);
            let off1 = (((by + r1) << 2) + 2) * src_stride_u32 + (bx << 1);
            let row0 = src_u32[off0..off0 + 32].as_chunks::<4>().0;
            let row1 = src_u32[off1..off1 + 32].as_chunks::<4>().0;
            for cc in 0..8 {
                let (r00, g00, b00) = unpack_rgb565_le((row0[cc][1] & 0xFFFF) as u16);
                let (r01, g01, b01) = unpack_rgb565_le((row0[cc][3] & 0xFFFF) as u16);
                let (r10, g10, b10) = unpack_rgb565_le((row1[cc][1] & 0xFFFF) as u16);
                let (r11, g11, b11) = unpack_rgb565_le((row1[cc][3] & 0xFFFF) as u16);

                let y00 = luma_shifted(r00, g00, b00);
                let y01 = luma_shifted(r01, g01, b01);
                let y10 = luma_shifted(r10, g10, b10);
                let y11 = luma_shifted(r11, g11, b11);

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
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
            let oy0 = if by + r0 < last_oy { by + r0 } else { last_oy };
            let oy1 = if by + r1 < last_oy { by + r1 } else { last_oy };
            let off0 = ((oy0 << 2) + 2) * src_stride_u32;
            let off1 = ((oy1 << 2) + 2) * src_stride_u32;
            for cc in 0..8 {
                let raw0 = bx + (cc << 1);
                let raw1 = raw0 + 1;
                let ox0 = if raw0 < last_ox { raw0 } else { last_ox };
                let ox1 = if raw1 < last_ox { raw1 } else { last_ox };
                let wx0 = (ox0 << 1) + 1;
                let wx1 = (ox1 << 1) + 1;

                let (r00, g00, b00) = unpack_rgb565_le((src_u32[off0 + wx0] & 0xFFFF) as u16);
                let (r01, g01, b01) = unpack_rgb565_le((src_u32[off0 + wx1] & 0xFFFF) as u16);
                let (r10, g10, b10) = unpack_rgb565_le((src_u32[off1 + wx0] & 0xFFFF) as u16);
                let (r11, g11, b11) = unpack_rgb565_le((src_u32[off1 + wx1] & 0xFFFF) as u16);

                let y00 = luma_shifted(r00, g00, b00);
                let y01 = luma_shifted(r01, g01, b01);
                let y10 = luma_shifted(r10, g10, b10);
                let y11 = luma_shifted(r11, g11, b11);

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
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

/// Encodes exact `4:1` center-sampled aligned-`u32` little-endian `RGB565` 4:2:0 baseline JPEG
/// MCU rows `mcu_row_range` (`16` output pixel rows per MCU row, output dimensions
/// `(src_width_px >> 2, src_height >> 2)`, e.g. `640×360 -> 160×90` = `10×6` MCUs or
/// `1280×720 -> 320×180` = `20×12` MCUs) as an independent byte-aligned entropy-coded restart
/// band (DC predictors start at `0`, trailing partial byte `1`-padded per ITU-T T.81 F.1.2.3, no
/// headers, no `RST`/`EOI`).
///
/// Interior 16×16 MCUs read only 16 of every 64 source rows (`(oy << 2) + 2`) and 16 of every 32
/// `u32` words (`row[cc][1]` and `row[cc][3]` via `as_chunks::<4>()`) with zero Q16 coordinates,
/// zero clamps, and zero per-pixel bounds checks. Edge partial MCUs pad cleanly by edge
/// replication. Directly composable with [`jpeg_restart_interval_mcus`],
/// [`jpeg_write_headers_with_dri`], and [`jpeg_stitch_restart_bands`] for lock-free multi-core
/// encoding (pure `#![no_std]`, zero heap, zero floats, zero division, zero `core::fmt`).
#[allow(clippy::too_many_arguments)]
pub fn rgb565_le_jpeg_encode_mcu_rows_4x_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    let (out_w, out_h) =
        check_u32_4x_dims(src_u32.len(), src_stride_u32, src_width_px, src_height)?;
    let total_mcu_rows = out_h.div_ceil(16);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    let mut preds = [0i32; 3];
    let mut y_left = scratch_block_i32(src_stride_u32);
    let mut y_right = scratch_block_i32(src_width_px);
    let mut cb = scratch_block_i32(src_height);
    let mut cr = scratch_block_i32(out_w);
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y << 4;
        let full_y = by + 16 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            let interior = full_y && bx + 16 <= out_w;

            load_rgb565_le_4x_mcu_half(
                src_u32,
                src_stride_u32,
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

            load_rgb565_le_4x_mcu_half(
                src_u32,
                src_stride_u32,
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
    }

    w.finish_band()
}

/// Loads one 8-row half of a 16x16 4:2:0 MCU from aligned-`u32` `UYVY` (`[U0, Y0, V0, Y1]`) at
/// exact `4:1` center-sampled coordinates `(ox * 4 + 2, oy * 4 + 2)` with zero RGB->YCbCr
/// conversion and SWAR 2×2 chroma averaging.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn load_uyvy_4x_mcu_half(
    src_u32: &[u32],
    src_stride_u32: usize,
    last_ox: usize,
    last_oy: usize,
    bx: usize,
    by: usize,
    interior: bool,
    y_left: &mut [i32; 64],
    y_right: &mut [i32; 64],
    cb: &mut [i32; 64],
    cr: &mut [i32; 64],
    c_row_base: usize,
) {
    const UV_MASK: u32 = 0x00FF_00FF;
    for cr_off in 0..4 {
        let r0 = cr_off << 1;
        let r1 = r0 + 1;
        let c_idx = (c_row_base + cr_off) << 3;
        if interior {
            let off0 = (((by + r0) << 2) + 2) * src_stride_u32 + (bx << 1);
            let off1 = (((by + r1) << 2) + 2) * src_stride_u32 + (bx << 1);
            let row0 = src_u32[off0..off0 + 32].as_chunks::<4>().0;
            let row1 = src_u32[off1..off1 + 32].as_chunks::<4>().0;
            for cc in 0..8 {
                let w00 = row0[cc][1];
                let w01 = row0[cc][3];
                let w10 = row1[cc][1];
                let w11 = row1[cc][3];

                let y00 = (((w00 >> 8) & 0xFF) as i32) - 128;
                let y01 = (((w01 >> 8) & 0xFF) as i32) - 128;
                let y10 = (((w10 >> 8) & 0xFF) as i32) - 128;
                let y11 = (((w11 >> 8) & 0xFF) as i32) - 128;

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
                }

                let uv = (w00 & UV_MASK)
                    + (w01 & UV_MASK)
                    + (w10 & UV_MASK)
                    + (w11 & UV_MASK)
                    + 0x0002_0002;
                cb[c_idx + cc] = (((uv >> 2) & 0xFF) as i32) - 128;
                cr[c_idx + cc] = (((uv >> 18) & 0xFF) as i32) - 128;
            }
        } else {
            let oy0 = if by + r0 < last_oy { by + r0 } else { last_oy };
            let oy1 = if by + r1 < last_oy { by + r1 } else { last_oy };
            let off0 = ((oy0 << 2) + 2) * src_stride_u32;
            let off1 = ((oy1 << 2) + 2) * src_stride_u32;
            for cc in 0..8 {
                let raw0 = bx + (cc << 1);
                let raw1 = raw0 + 1;
                let ox0 = if raw0 < last_ox { raw0 } else { last_ox };
                let ox1 = if raw1 < last_ox { raw1 } else { last_ox };
                let wx0 = (ox0 << 1) + 1;
                let wx1 = (ox1 << 1) + 1;

                let w00 = src_u32[off0 + wx0];
                let w01 = src_u32[off0 + wx1];
                let w10 = src_u32[off1 + wx0];
                let w11 = src_u32[off1 + wx1];

                let y00 = (((w00 >> 8) & 0xFF) as i32) - 128;
                let y01 = (((w01 >> 8) & 0xFF) as i32) - 128;
                let y10 = (((w10 >> 8) & 0xFF) as i32) - 128;
                let y11 = (((w11 >> 8) & 0xFF) as i32) - 128;

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
                }

                let uv = (w00 & UV_MASK)
                    + (w01 & UV_MASK)
                    + (w10 & UV_MASK)
                    + (w11 & UV_MASK)
                    + 0x0002_0002;
                cb[c_idx + cc] = (((uv >> 2) & 0xFF) as i32) - 128;
                cr[c_idx + cc] = (((uv >> 18) & 0xFF) as i32) - 128;
            }
        }
    }
}

/// Encodes exact `4:1` center-sampled aligned-`u32` `UYVY` (`[U0, Y0, V0, Y1]`) 4:2:0 baseline
/// JPEG MCU rows `mcu_row_range` (`16` output pixel rows per MCU row, output dimensions
/// `(src_width_px >> 2, src_height >> 2)`, e.g. `640×360 -> 160×90` = `10×6` MCUs or
/// `1280×720 -> 320×180` = `20×12` MCUs) as an independent byte-aligned entropy-coded restart
/// band (DC predictors start at `0`, trailing partial byte `1`-padded per ITU-T T.81 F.1.2.3, no
/// headers, no `RST`/`EOI`).
///
/// Extracts `Y`, `Cb`, and `Cr` directly from `UYVY` words with zero RGB565->YCbCr conversion and
/// SWAR 2×2 chroma averaging, reading only 16 of every 64 source rows and 16 of every 32 `u32`
/// words per interior MCU (`row[cc][1]` and `row[cc][3]` via `as_chunks::<4>()`, zero per-pixel
/// bounds checks). Directly composable with [`jpeg_restart_interval_mcus`],
/// [`jpeg_write_headers_with_dri`], and [`jpeg_stitch_restart_bands`] for lock-free multi-core
/// encoding (pure `#![no_std]`, zero heap, zero floats, zero division, zero `core::fmt`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_jpeg_encode_mcu_rows_4x_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    let (out_w, out_h) =
        check_u32_4x_dims(src_u32.len(), src_stride_u32, src_width_px, src_height)?;
    let total_mcu_rows = out_h.div_ceil(16);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    let mut preds = [0i32; 3];
    let mut y_left = scratch_block_i32(src_stride_u32);
    let mut y_right = scratch_block_i32(src_width_px);
    let mut cb = scratch_block_i32(src_height);
    let mut cr = scratch_block_i32(out_w);
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y << 4;
        let full_y = by + 16 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            let interior = full_y && bx + 16 <= out_w;

            load_uyvy_4x_mcu_half(
                src_u32,
                src_stride_u32,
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

            load_uyvy_4x_mcu_half(
                src_u32,
                src_stride_u32,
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
    }

    w.finish_band()
}

/// Validates aligned-`u32` source dimensions for exact `2:1` center-sampled JPEG band encoders
/// (`ox * 2 + 1, oy * 2 + 1`), returning `(out_w, out_h) = (src_width_px >> 1, src_height >> 1)`.
#[inline]
fn check_u32_2x_dims(
    src_len_u32: usize,
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
) -> Option<(usize, usize)> {
    if src_width_px < 2 || (src_width_px & 1) != 0 || src_height < 2 {
        return None;
    }
    let out_w = src_width_px >> 1;
    let out_h = src_height >> 1;
    if out_w == 0 || out_h == 0 || out_w > 65535 || out_h > 65535 {
        return None;
    }
    let src_words = src_width_px >> 1;
    if src_stride_u32 < src_words {
        return None;
    }
    let req_src = (src_height - 1)
        .checked_mul(src_stride_u32)?
        .checked_add(src_words)?;
    if src_len_u32 < req_src {
        return None;
    }
    Some((out_w, out_h))
}

/// Loads one 8-row half of a 16x16 4:2:0 MCU from aligned-`u32` little-endian `RGB565` at exact
/// `2:1` center-sampled coordinates `(ox * 2 + 1, oy * 2 + 1)`.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn load_rgb565_le_2x_mcu_half(
    src_u32: &[u32],
    src_stride_u32: usize,
    last_ox: usize,
    last_oy: usize,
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
        let r0 = cr_off << 1;
        let r1 = r0 + 1;
        let c_idx = (c_row_base + cr_off) << 3;
        if interior {
            let off0 = (((by + r0) << 1) + 1) * src_stride_u32 + bx;
            let off1 = (((by + r1) << 1) + 1) * src_stride_u32 + bx;
            let row0 = src_u32[off0..off0 + 16].as_chunks::<2>().0;
            let row1 = src_u32[off1..off1 + 16].as_chunks::<2>().0;
            for cc in 0..8 {
                let (r00, g00, b00) = unpack_rgb565_le((row0[cc][0] >> 16) as u16);
                let (r01, g01, b01) = unpack_rgb565_le((row0[cc][1] >> 16) as u16);
                let (r10, g10, b10) = unpack_rgb565_le((row1[cc][0] >> 16) as u16);
                let (r11, g11, b11) = unpack_rgb565_le((row1[cc][1] >> 16) as u16);

                let y00 = luma_shifted(r00, g00, b00);
                let y01 = luma_shifted(r01, g01, b01);
                let y10 = luma_shifted(r10, g10, b10);
                let y11 = luma_shifted(r11, g11, b11);

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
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
            let oy0 = if by + r0 < last_oy { by + r0 } else { last_oy };
            let oy1 = if by + r1 < last_oy { by + r1 } else { last_oy };
            let off0 = ((oy0 << 1) + 1) * src_stride_u32;
            let off1 = ((oy1 << 1) + 1) * src_stride_u32;
            for cc in 0..8 {
                let raw0 = bx + (cc << 1);
                let raw1 = raw0 + 1;
                let wx0 = if raw0 < last_ox { raw0 } else { last_ox };
                let wx1 = if raw1 < last_ox { raw1 } else { last_ox };

                let (r00, g00, b00) = unpack_rgb565_le((src_u32[off0 + wx0] >> 16) as u16);
                let (r01, g01, b01) = unpack_rgb565_le((src_u32[off0 + wx1] >> 16) as u16);
                let (r10, g10, b10) = unpack_rgb565_le((src_u32[off1 + wx0] >> 16) as u16);
                let (r11, g11, b11) = unpack_rgb565_le((src_u32[off1 + wx1] >> 16) as u16);

                let y00 = luma_shifted(r00, g00, b00);
                let y01 = luma_shifted(r01, g01, b01);
                let y10 = luma_shifted(r10, g10, b10);
                let y11 = luma_shifted(r11, g11, b11);

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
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

/// Encodes exact `2:1` center-sampled aligned-`u32` little-endian `RGB565` 4:2:0 baseline JPEG
/// MCU rows `mcu_row_range` (`16` output pixel rows per MCU row, output dimensions
/// `(src_width_px >> 1, src_height >> 1)`, e.g. `320×180 -> 160×90` = `10×6` MCUs,
/// `640×480 -> 320×240` = `20×15` MCUs, or `1280×720 -> 640×360` = `40×23` MCUs) as an
/// independent byte-aligned entropy-coded restart band (DC predictors start at `0`, trailing
/// partial byte `1`-padded per ITU-T T.81 F.1.2.3, no headers, no `RST`/`EOI`).
///
/// Interior 16×16 MCUs read only 16 of every 32 source rows (`(oy << 1) + 1`) and 16 contiguous
/// `u32` words (`row[cc][0]` and `row[cc][1]` via `as_chunks::<2>()`, high half pixel `ox * 2 + 1`)
/// with zero Q16 coordinates, zero clamps, and zero per-pixel bounds checks. Edge partial MCUs pad
/// cleanly by edge replication. Directly composable with [`jpeg_restart_interval_mcus`],
/// [`jpeg_write_headers_with_dri`], and [`jpeg_stitch_restart_bands`] for lock-free multi-core
/// encoding (pure `#![no_std]`, zero heap, zero floats, zero division, zero `core::fmt`).
#[allow(clippy::too_many_arguments)]
pub fn rgb565_le_jpeg_encode_mcu_rows_2x_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    let (out_w, out_h) =
        check_u32_2x_dims(src_u32.len(), src_stride_u32, src_width_px, src_height)?;
    let total_mcu_rows = out_h.div_ceil(16);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    let mut preds = [0i32; 3];
    let mut y_left = scratch_block_i32(src_stride_u32);
    let mut y_right = scratch_block_i32(src_width_px);
    let mut cb = scratch_block_i32(src_height);
    let mut cr = scratch_block_i32(out_w);
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y << 4;
        let full_y = by + 16 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            let interior = full_y && bx + 16 <= out_w;

            load_rgb565_le_2x_mcu_half(
                src_u32,
                src_stride_u32,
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

            load_rgb565_le_2x_mcu_half(
                src_u32,
                src_stride_u32,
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
    }

    w.finish_band()
}

/// Loads one 8-row half of a 16x16 4:2:0 MCU from aligned-`u32` `UYVY` (`[U0, Y0, V0, Y1]`) at
/// exact `2:1` center-sampled coordinates `(ox * 2 + 1, oy * 2 + 1)` with zero RGB->YCbCr
/// conversion and SWAR 2×2 chroma averaging.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn load_uyvy_2x_mcu_half(
    src_u32: &[u32],
    src_stride_u32: usize,
    last_ox: usize,
    last_oy: usize,
    bx: usize,
    by: usize,
    interior: bool,
    y_left: &mut [i32; 64],
    y_right: &mut [i32; 64],
    cb: &mut [i32; 64],
    cr: &mut [i32; 64],
    c_row_base: usize,
) {
    const UV_MASK: u32 = 0x00FF_00FF;
    for cr_off in 0..4 {
        let r0 = cr_off << 1;
        let r1 = r0 + 1;
        let c_idx = (c_row_base + cr_off) << 3;
        if interior {
            let off0 = (((by + r0) << 1) + 1) * src_stride_u32 + bx;
            let off1 = (((by + r1) << 1) + 1) * src_stride_u32 + bx;
            let row0 = src_u32[off0..off0 + 16].as_chunks::<2>().0;
            let row1 = src_u32[off1..off1 + 16].as_chunks::<2>().0;
            for cc in 0..8 {
                let w00 = row0[cc][0];
                let w01 = row0[cc][1];
                let w10 = row1[cc][0];
                let w11 = row1[cc][1];

                let y00 = ((w00 >> 24) as i32) - 128;
                let y01 = ((w01 >> 24) as i32) - 128;
                let y10 = ((w10 >> 24) as i32) - 128;
                let y11 = ((w11 >> 24) as i32) - 128;

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
                }

                let uv = (w00 & UV_MASK)
                    + (w01 & UV_MASK)
                    + (w10 & UV_MASK)
                    + (w11 & UV_MASK)
                    + 0x0002_0002;
                cb[c_idx + cc] = (((uv >> 2) & 0xFF) as i32) - 128;
                cr[c_idx + cc] = (((uv >> 18) & 0xFF) as i32) - 128;
            }
        } else {
            let oy0 = if by + r0 < last_oy { by + r0 } else { last_oy };
            let oy1 = if by + r1 < last_oy { by + r1 } else { last_oy };
            let off0 = ((oy0 << 1) + 1) * src_stride_u32;
            let off1 = ((oy1 << 1) + 1) * src_stride_u32;
            for cc in 0..8 {
                let raw0 = bx + (cc << 1);
                let raw1 = raw0 + 1;
                let wx0 = if raw0 < last_ox { raw0 } else { last_ox };
                let wx1 = if raw1 < last_ox { raw1 } else { last_ox };

                let w00 = src_u32[off0 + wx0];
                let w01 = src_u32[off0 + wx1];
                let w10 = src_u32[off1 + wx0];
                let w11 = src_u32[off1 + wx1];

                let y00 = ((w00 >> 24) as i32) - 128;
                let y01 = ((w01 >> 24) as i32) - 128;
                let y10 = ((w10 >> 24) as i32) - 128;
                let y11 = ((w11 >> 24) as i32) - 128;

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
                }

                let uv = (w00 & UV_MASK)
                    + (w01 & UV_MASK)
                    + (w10 & UV_MASK)
                    + (w11 & UV_MASK)
                    + 0x0002_0002;
                cb[c_idx + cc] = (((uv >> 2) & 0xFF) as i32) - 128;
                cr[c_idx + cc] = (((uv >> 18) & 0xFF) as i32) - 128;
            }
        }
    }
}

/// Encodes exact `2:1` center-sampled aligned-`u32` `UYVY` (`[U0, Y0, V0, Y1]`) 4:2:0 baseline
/// JPEG MCU rows `mcu_row_range` (`16` output pixel rows per MCU row, output dimensions
/// `(src_width_px >> 1, src_height >> 1)`, e.g. `320×180 -> 160×90` = `10×6` MCUs,
/// `640×480 -> 320×240` = `20×15` MCUs, or `1280×720 -> 640×360` = `40×23` MCUs) as an
/// independent byte-aligned entropy-coded restart band (DC predictors start at `0`, trailing
/// partial byte `1`-padded per ITU-T T.81 F.1.2.3, no headers, no `RST`/`EOI`).
///
/// Extracts `Y1`, `Cb`, and `Cr` directly from `UYVY` words with zero RGB565->YCbCr conversion
/// and SWAR 2×2 chroma averaging, reading only 16 of every 32 source rows and 16 contiguous `u32`
/// words per interior MCU (`row[cc][0]` and `row[cc][1]` via `as_chunks::<2>()`, zero per-pixel
/// bounds checks). Directly composable with [`jpeg_restart_interval_mcus`],
/// [`jpeg_write_headers_with_dri`], and [`jpeg_stitch_restart_bands`] for lock-free multi-core
/// encoding (pure `#![no_std]`, zero heap, zero floats, zero division, zero `core::fmt`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_jpeg_encode_mcu_rows_2x_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    let (out_w, out_h) =
        check_u32_2x_dims(src_u32.len(), src_stride_u32, src_width_px, src_height)?;
    let total_mcu_rows = out_h.div_ceil(16);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    let mut preds = [0i32; 3];
    let mut y_left = scratch_block_i32(src_stride_u32);
    let mut y_right = scratch_block_i32(src_width_px);
    let mut cb = scratch_block_i32(src_height);
    let mut cr = scratch_block_i32(out_w);
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y << 4;
        let full_y = by + 16 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            let interior = full_y && bx + 16 <= out_w;

            load_uyvy_2x_mcu_half(
                src_u32,
                src_stride_u32,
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

            load_uyvy_2x_mcu_half(
                src_u32,
                src_stride_u32,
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
    }

    w.finish_band()
}

/// Validates aligned-`u32` packed-`R8` (4 pixels per `u32` word `[p0, p1, p2, p3]`) source
/// dimensions for exact `2:1` center-sampled grayscale JPEG band encoding (`ox * 2 + 1, oy * 2 + 1`),
/// returning `(out_w, out_h) = (src_width_px >> 1, src_height >> 1)`.
#[inline]
fn check_r8_u32_2x_dims(
    src_len_u32: usize,
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
) -> Option<(usize, usize)> {
    if src_width_px < 2 || src_height < 2 {
        return None;
    }
    let out_w = src_width_px >> 1;
    let out_h = src_height >> 1;
    if out_w == 0 || out_h == 0 || out_w > 65535 || out_h > 65535 {
        return None;
    }
    let src_words = src_width_px.div_ceil(4);
    if src_stride_u32 < src_words {
        return None;
    }
    let req_src = (src_height - 1)
        .checked_mul(src_stride_u32)?
        .checked_add(src_words)?;
    if src_len_u32 < req_src {
        return None;
    }
    Some((out_w, out_h))
}

/// Loads one 8×8 grayscale MCU from aligned-`u32` packed-`R8` (`[p0, p1, p2, p3]`) at exact `2:1`
/// center-sampled coordinates `(ox * 2 + 1, oy * 2 + 1)`.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn load_r8_2x_mcu(
    src_u32: &[u32],
    src_stride_u32: usize,
    last_ox: usize,
    last_oy: usize,
    bx: usize,
    by: usize,
    interior: bool,
    y_block: &mut [i32; 64],
) {
    if interior {
        let bx_w = bx >> 1;
        for r in 0..8 {
            let off = (((by + r) << 1) + 1) * src_stride_u32 + bx_w;
            let words = &src_u32[off..off + 4];
            let dst = &mut y_block[(r << 3)..(r << 3) + 8];
            let w0 = words[0];
            let w1 = words[1];
            let w2 = words[2];
            let w3 = words[3];
            dst[0] = (((w0 >> 8) & 0xFF) as i32) - 128;
            dst[1] = ((w0 >> 24) as i32) - 128;
            dst[2] = (((w1 >> 8) & 0xFF) as i32) - 128;
            dst[3] = ((w1 >> 24) as i32) - 128;
            dst[4] = (((w2 >> 8) & 0xFF) as i32) - 128;
            dst[5] = ((w2 >> 24) as i32) - 128;
            dst[6] = (((w3 >> 8) & 0xFF) as i32) - 128;
            dst[7] = ((w3 >> 24) as i32) - 128;
        }
    } else {
        for r in 0..8 {
            let oy = if by + r < last_oy { by + r } else { last_oy };
            let off = ((oy << 1) + 1) * src_stride_u32;
            let base = r << 3;
            for c in 0..8 {
                let ox = if bx + c < last_ox { bx + c } else { last_ox };
                let w = src_u32[off + (ox >> 1)];
                let shift = 8 + ((ox & 1) << 4);
                y_block[base + c] = (((w >> shift) & 0xFF) as i32) - 128;
            }
        }
    }
}

/// Encodes exact `2:1` center-sampled aligned-`u32` packed-`R8` (`[p0, p1, p2, p3]`) 8×8 grayscale
/// baseline JPEG MCU rows `mcu_row_range` (`8` output pixel rows per MCU row, output dimensions
/// `(src_width_px >> 1, src_height >> 1)`, e.g. `640×480 -> 320×240` = `40×30` MCUs or
/// `256×144 -> 128×72` = `16×9` MCUs) as an independent byte-aligned entropy-coded restart band
/// (DC predictor starts at `0`, trailing partial byte `1`-padded per ITU-T T.81 F.1.2.3, no
/// headers, no `RST`/`EOI`).
///
/// Interior 8×8 MCUs read only 4 contiguous `u32` words per sampled row (`p1` and `p3` from each
/// word, zero Q16 coordinates, zero clamps, zero chroma DCT/Huffman work). Directly composable
/// with [`jpeg_restart_interval_mcus`], [`jpeg_write_headers_with_dri`] (`is_color = false`), and
/// [`jpeg_stitch_restart_bands`] for lock-free multi-core encoding (pure `#![no_std]`, zero heap,
/// zero floats, zero division, zero `core::fmt`).
#[allow(clippy::too_many_arguments)]
pub fn r8_jpeg_encode_mcu_rows_2x_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    let (out_w, out_h) =
        check_r8_u32_2x_dims(src_u32.len(), src_stride_u32, src_width_px, src_height)?;
    let total_mcu_rows = out_h.div_ceil(8);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    let mut pred_y = 0i32;
    let mut y_block = scratch_block_i32(src_stride_u32);
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y << 3;
        let full_y = by + 8 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            let interior = full_y && bx + 8 <= out_w;
            load_r8_2x_mcu(
                src_u32,
                src_stride_u32,
                last_ox,
                last_oy,
                bx,
                by,
                interior,
                &mut y_block,
            );
            encode_block(
                &mut w,
                &mut y_block,
                &qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut pred_y,
            );
            if w.is_overflow() {
                return None;
            }
            bx += 8;
        }
    }

    w.finish_band()
}

/// Validates aligned-`u32` packed-`R8` (4 pixels per `u32` word `[p0, p1, p2, p3]`) source
/// dimensions for exact `4:1` center-sampled grayscale JPEG band encoding (`ox * 4 + 2, oy * 4 + 2`),
/// returning `(out_w, out_h) = (src_width_px >> 2, src_height >> 2)`.
#[inline]
fn check_r8_u32_4x_dims(
    src_len_u32: usize,
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
) -> Option<(usize, usize)> {
    if src_width_px < 4 || src_height < 4 {
        return None;
    }
    let out_w = src_width_px >> 2;
    let out_h = src_height >> 2;
    if out_w == 0 || out_h == 0 || out_w > 65535 || out_h > 65535 {
        return None;
    }
    let src_words = src_width_px.div_ceil(4);
    if src_stride_u32 < src_words {
        return None;
    }
    let req_src = (src_height - 1)
        .checked_mul(src_stride_u32)?
        .checked_add(src_words)?;
    if src_len_u32 < req_src {
        return None;
    }
    Some((out_w, out_h))
}

/// Loads one 8×8 grayscale MCU from aligned-`u32` packed-`R8` (`[p0, p1, p2, p3]`) at exact `4:1`
/// center-sampled coordinates `(ox * 4 + 2, oy * 4 + 2)`.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn load_r8_4x_mcu(
    src_u32: &[u32],
    src_stride_u32: usize,
    last_ox: usize,
    last_oy: usize,
    bx: usize,
    by: usize,
    interior: bool,
    y_block: &mut [i32; 64],
) {
    if interior {
        for r in 0..8 {
            let off = (((by + r) << 2) + 2) * src_stride_u32 + bx;
            let words = &src_u32[off..off + 8];
            let dst = &mut y_block[(r << 3)..(r << 3) + 8];
            dst[0] = (((words[0] >> 16) & 0xFF) as i32) - 128;
            dst[1] = (((words[1] >> 16) & 0xFF) as i32) - 128;
            dst[2] = (((words[2] >> 16) & 0xFF) as i32) - 128;
            dst[3] = (((words[3] >> 16) & 0xFF) as i32) - 128;
            dst[4] = (((words[4] >> 16) & 0xFF) as i32) - 128;
            dst[5] = (((words[5] >> 16) & 0xFF) as i32) - 128;
            dst[6] = (((words[6] >> 16) & 0xFF) as i32) - 128;
            dst[7] = (((words[7] >> 16) & 0xFF) as i32) - 128;
        }
    } else {
        for r in 0..8 {
            let oy = if by + r < last_oy { by + r } else { last_oy };
            let off = ((oy << 2) + 2) * src_stride_u32;
            let base = r << 3;
            for c in 0..8 {
                let ox = if bx + c < last_ox { bx + c } else { last_ox };
                y_block[base + c] = (((src_u32[off + ox] >> 16) & 0xFF) as i32) - 128;
            }
        }
    }
}

/// Encodes exact `4:1` center-sampled aligned-`u32` packed-`R8` (`[p0, p1, p2, p3]`) 8×8 grayscale
/// baseline JPEG MCU rows `mcu_row_range` (`8` output pixel rows per MCU row, output dimensions
/// `(src_width_px >> 2, src_height >> 2)`, e.g. `1280×720 -> 320×180` = `40×23` MCUs or
/// `640×480 -> 160×120` = `20×15` MCUs) as an independent byte-aligned entropy-coded restart band
/// (DC predictor starts at `0`, trailing partial byte `1`-padded per ITU-T T.81 F.1.2.3, no
/// headers, no `RST`/`EOI`).
///
/// Interior 8×8 MCUs read only 8 contiguous `u32` words per sampled row (byte lane `2` from each
/// word, zero Q16 coordinates, zero clamps, zero chroma DCT/Huffman work). Directly composable
/// with [`jpeg_restart_interval_mcus`], [`jpeg_write_headers_with_dri`] (`is_color = false`), and
/// [`jpeg_stitch_restart_bands`] for lock-free multi-core encoding (pure `#![no_std]`, zero heap,
/// zero floats, zero division, zero `core::fmt`).
#[allow(clippy::too_many_arguments)]
pub fn r8_jpeg_encode_mcu_rows_4x_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    let (out_w, out_h) =
        check_r8_u32_4x_dims(src_u32.len(), src_stride_u32, src_width_px, src_height)?;
    let total_mcu_rows = out_h.div_ceil(8);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    let mut pred_y = 0i32;
    let mut y_block = scratch_block_i32(src_stride_u32);
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y << 3;
        let full_y = by + 8 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            let interior = full_y && bx + 8 <= out_w;
            load_r8_4x_mcu(
                src_u32,
                src_stride_u32,
                last_ox,
                last_oy,
                bx,
                by,
                interior,
                &mut y_block,
            );
            encode_block(
                &mut w,
                &mut y_block,
                &qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut pred_y,
            );
            if w.is_overflow() {
                return None;
            }
            bx += 8;
        }
    }

    w.finish_band()
}

/// Validates aligned-`u32` packed-`R8` (4 pixels per `u32` word `[p0, p1, p2, p3]`) source
/// dimensions for exact `8:1` center-sampled grayscale JPEG band encoding (`ox * 8 + 4, oy * 8 + 4`),
/// returning `(out_w, out_h) = (src_width_px >> 3, src_height >> 3)`.
#[inline]
fn check_r8_u32_8x_dims(
    src_len_u32: usize,
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
) -> Option<(usize, usize)> {
    if src_width_px < 8 || src_height < 8 {
        return None;
    }
    let out_w = src_width_px >> 3;
    let out_h = src_height >> 3;
    if out_w == 0 || out_h == 0 || out_w > 65535 || out_h > 65535 {
        return None;
    }
    let src_words = src_width_px.div_ceil(4);
    if src_stride_u32 < src_words {
        return None;
    }
    let req_src = (src_height - 1)
        .checked_mul(src_stride_u32)?
        .checked_add(src_words)?;
    if src_len_u32 < req_src {
        return None;
    }
    Some((out_w, out_h))
}

/// Loads one 8×8 grayscale MCU from aligned-`u32` packed-`R8` (`[p0, p1, p2, p3]`) at exact `8:1`
/// center-sampled coordinates `(ox * 8 + 4, oy * 8 + 4)`.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn load_r8_8x_mcu(
    src_u32: &[u32],
    src_stride_u32: usize,
    last_ox: usize,
    last_oy: usize,
    bx: usize,
    by: usize,
    interior: bool,
    y_block: &mut [i32; 64],
) {
    if interior {
        let bx_w = bx << 1;
        for r in 0..8 {
            let off = (((by + r) << 3) + 4) * src_stride_u32 + bx_w;
            let words = &src_u32[off..off + 16];
            let dst = &mut y_block[(r << 3)..(r << 3) + 8];
            dst[0] = ((words[1] & 0xFF) as i32) - 128;
            dst[1] = ((words[3] & 0xFF) as i32) - 128;
            dst[2] = ((words[5] & 0xFF) as i32) - 128;
            dst[3] = ((words[7] & 0xFF) as i32) - 128;
            dst[4] = ((words[9] & 0xFF) as i32) - 128;
            dst[5] = ((words[11] & 0xFF) as i32) - 128;
            dst[6] = ((words[13] & 0xFF) as i32) - 128;
            dst[7] = ((words[15] & 0xFF) as i32) - 128;
        }
    } else {
        for r in 0..8 {
            let oy = if by + r < last_oy { by + r } else { last_oy };
            let off = ((oy << 3) + 4) * src_stride_u32;
            let base = r << 3;
            for c in 0..8 {
                let ox = if bx + c < last_ox { bx + c } else { last_ox };
                y_block[base + c] = ((src_u32[off + (ox << 1) + 1] & 0xFF) as i32) - 128;
            }
        }
    }
}

/// Encodes exact `8:1` center-sampled aligned-`u32` packed-`R8` (`[p0, p1, p2, p3]`) 8×8 grayscale
/// baseline JPEG MCU rows `mcu_row_range` (`8` output pixel rows per MCU row, output dimensions
/// `(src_width_px >> 3, src_height >> 3)`, e.g. `1280×720 -> 160×90` = `20×12` MCUs or
/// `640×480 -> 80×60` = `10×8` MCUs) as an independent byte-aligned entropy-coded restart band
/// (DC predictor starts at `0`, trailing partial byte `1`-padded per ITU-T T.81 F.1.2.3, no
/// headers, no `RST`/`EOI`).
///
/// Interior 8×8 MCUs read only 8 of every 16 `u32` words per sampled row (low byte lane `0` from
/// odd word offsets `1, 3, ..., 15`, zero Q16 coordinates, zero clamps, zero chroma DCT/Huffman
/// work). Directly composable with [`jpeg_restart_interval_mcus`], [`jpeg_write_headers_with_dri`]
/// (`is_color = false`), and [`jpeg_stitch_restart_bands`] for lock-free multi-core encoding (pure
/// `#![no_std]`, zero heap, zero floats, zero division, zero `core::fmt`).
#[allow(clippy::too_many_arguments)]
pub fn r8_jpeg_encode_mcu_rows_8x_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    let (out_w, out_h) =
        check_r8_u32_8x_dims(src_u32.len(), src_stride_u32, src_width_px, src_height)?;
    let total_mcu_rows = out_h.div_ceil(8);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    let mut pred_y = 0i32;
    let mut y_block = scratch_block_i32(src_stride_u32);
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y << 3;
        let full_y = by + 8 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            let interior = full_y && bx + 8 <= out_w;
            load_r8_8x_mcu(
                src_u32,
                src_stride_u32,
                last_ox,
                last_oy,
                bx,
                by,
                interior,
                &mut y_block,
            );
            encode_block(
                &mut w,
                &mut y_block,
                &qt_y,
                &DC_LUMA_LUT,
                &AC_LUMA_LUT,
                &mut pred_y,
            );
            if w.is_overflow() {
                return None;
            }
            bx += 8;
        }
    }

    w.finish_band()
}

/// Loads one 8-row half of a 16x16 4:2:0 MCU from aligned-`u32` `YUYV` (`[Y0, U0, Y1, V0]`) at
/// exact `4:1` center-sampled coordinates `(ox * 4 + 2, oy * 4 + 2)` with zero RGB->YCbCr
/// conversion and SWAR 2×2 chroma averaging.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn load_yuyv_4x_mcu_half(
    src_u32: &[u32],
    src_stride_u32: usize,
    last_ox: usize,
    last_oy: usize,
    bx: usize,
    by: usize,
    interior: bool,
    y_left: &mut [i32; 64],
    y_right: &mut [i32; 64],
    cb: &mut [i32; 64],
    cr: &mut [i32; 64],
    c_row_base: usize,
) {
    const UV_MASK: u32 = 0x00FF_00FF;
    for cr_off in 0..4 {
        let r0 = cr_off << 1;
        let r1 = r0 + 1;
        let c_idx = (c_row_base + cr_off) << 3;
        if interior {
            let off0 = (((by + r0) << 2) + 2) * src_stride_u32 + (bx << 1);
            let off1 = (((by + r1) << 2) + 2) * src_stride_u32 + (bx << 1);
            let row0 = src_u32[off0..off0 + 32].as_chunks::<4>().0;
            let row1 = src_u32[off1..off1 + 32].as_chunks::<4>().0;
            for cc in 0..8 {
                let w00 = row0[cc][1];
                let w01 = row0[cc][3];
                let w10 = row1[cc][1];
                let w11 = row1[cc][3];

                let y00 = ((w00 & 0xFF) as i32) - 128;
                let y01 = ((w01 & 0xFF) as i32) - 128;
                let y10 = ((w10 & 0xFF) as i32) - 128;
                let y11 = ((w11 & 0xFF) as i32) - 128;

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
                }

                let uv = ((w00 >> 8) & UV_MASK)
                    + ((w01 >> 8) & UV_MASK)
                    + ((w10 >> 8) & UV_MASK)
                    + ((w11 >> 8) & UV_MASK)
                    + 0x0002_0002;
                cb[c_idx + cc] = (((uv >> 2) & 0xFF) as i32) - 128;
                cr[c_idx + cc] = (((uv >> 18) & 0xFF) as i32) - 128;
            }
        } else {
            let oy0 = if by + r0 < last_oy { by + r0 } else { last_oy };
            let oy1 = if by + r1 < last_oy { by + r1 } else { last_oy };
            let off0 = ((oy0 << 2) + 2) * src_stride_u32;
            let off1 = ((oy1 << 2) + 2) * src_stride_u32;
            for cc in 0..8 {
                let raw0 = bx + (cc << 1);
                let raw1 = raw0 + 1;
                let ox0 = if raw0 < last_ox { raw0 } else { last_ox };
                let ox1 = if raw1 < last_ox { raw1 } else { last_ox };
                let wx0 = (ox0 << 1) + 1;
                let wx1 = (ox1 << 1) + 1;

                let w00 = src_u32[off0 + wx0];
                let w01 = src_u32[off0 + wx1];
                let w10 = src_u32[off1 + wx0];
                let w11 = src_u32[off1 + wx1];

                let y00 = ((w00 & 0xFF) as i32) - 128;
                let y01 = ((w01 & 0xFF) as i32) - 128;
                let y10 = ((w10 & 0xFF) as i32) - 128;
                let y11 = ((w11 & 0xFF) as i32) - 128;

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
                }

                let uv = ((w00 >> 8) & UV_MASK)
                    + ((w01 >> 8) & UV_MASK)
                    + ((w10 >> 8) & UV_MASK)
                    + ((w11 >> 8) & UV_MASK)
                    + 0x0002_0002;
                cb[c_idx + cc] = (((uv >> 2) & 0xFF) as i32) - 128;
                cr[c_idx + cc] = (((uv >> 18) & 0xFF) as i32) - 128;
            }
        }
    }
}

/// Encodes exact `4:1` center-sampled aligned-`u32` `YUYV` (`[Y0, U0, Y1, V0]`) 4:2:0 baseline
/// JPEG MCU rows `mcu_row_range` (`16` output pixel rows per MCU row, output dimensions
/// `(src_width_px >> 2, src_height >> 2)`, e.g. `640×360 -> 160×90` = `10×6` MCUs or
/// `1280×720 -> 320×180` = `20×12` MCUs) as an independent byte-aligned entropy-coded restart
/// band (DC predictors start at `0`, trailing partial byte `1`-padded per ITU-T T.81 F.1.2.3, no
/// headers, no `RST`/`EOI`).
///
/// Extracts `Y0`, `Cb`, and `Cr` directly from `YUYV` words with zero RGB->YCbCr conversion and
/// SWAR 2×2 chroma averaging (`row[cc][1]` and `row[cc][3]` via `as_chunks::<4>()`, zero per-pixel
/// bounds checks). Directly composable with [`jpeg_restart_interval_mcus`],
/// [`jpeg_write_headers_with_dri`], and [`jpeg_stitch_restart_bands`] for lock-free multi-core
/// encoding (pure `#![no_std]`, zero heap, zero floats, zero division, zero `core::fmt`).
#[allow(clippy::too_many_arguments)]
pub fn yuyv_jpeg_encode_mcu_rows_4x_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    let (out_w, out_h) =
        check_u32_4x_dims(src_u32.len(), src_stride_u32, src_width_px, src_height)?;
    let total_mcu_rows = out_h.div_ceil(16);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    let mut preds = [0i32; 3];
    let mut y_left = scratch_block_i32(src_stride_u32);
    let mut y_right = scratch_block_i32(src_width_px);
    let mut cb = scratch_block_i32(src_height);
    let mut cr = scratch_block_i32(out_w);
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y << 4;
        let full_y = by + 16 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            let interior = full_y && bx + 16 <= out_w;

            load_yuyv_4x_mcu_half(
                src_u32,
                src_stride_u32,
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

            load_yuyv_4x_mcu_half(
                src_u32,
                src_stride_u32,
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
    }

    w.finish_band()
}

/// Loads one 8-row half of a 16x16 4:2:0 MCU from aligned-`u32` `YUYV` (`[Y0, U0, Y1, V0]`) at
/// exact `8:1` center-sampled coordinates `(ox * 8 + 4, oy * 8 + 4)` with zero RGB->YCbCr
/// conversion and SWAR 2×2 chroma averaging.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn load_yuyv_8x_mcu_half(
    src_u32: &[u32],
    src_stride_u32: usize,
    last_ox: usize,
    last_oy: usize,
    bx: usize,
    by: usize,
    interior: bool,
    y_left: &mut [i32; 64],
    y_right: &mut [i32; 64],
    cb: &mut [i32; 64],
    cr: &mut [i32; 64],
    c_row_base: usize,
) {
    const UV_MASK: u32 = 0x00FF_00FF;
    for cr_off in 0..4 {
        let r0 = cr_off << 1;
        let r1 = r0 + 1;
        let c_idx = (c_row_base + cr_off) << 3;
        if interior {
            let off0 = (((by + r0) << 3) + 4) * src_stride_u32 + (bx << 2);
            let off1 = (((by + r1) << 3) + 4) * src_stride_u32 + (bx << 2);
            let row0 = src_u32[off0..off0 + 64].as_chunks::<8>().0;
            let row1 = src_u32[off1..off1 + 64].as_chunks::<8>().0;
            for cc in 0..8 {
                let w00 = row0[cc][2];
                let w01 = row0[cc][6];
                let w10 = row1[cc][2];
                let w11 = row1[cc][6];

                let y00 = ((w00 & 0xFF) as i32) - 128;
                let y01 = ((w01 & 0xFF) as i32) - 128;
                let y10 = ((w10 & 0xFF) as i32) - 128;
                let y11 = ((w11 & 0xFF) as i32) - 128;

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
                }

                let uv = ((w00 >> 8) & UV_MASK)
                    + ((w01 >> 8) & UV_MASK)
                    + ((w10 >> 8) & UV_MASK)
                    + ((w11 >> 8) & UV_MASK)
                    + 0x0002_0002;
                cb[c_idx + cc] = (((uv >> 2) & 0xFF) as i32) - 128;
                cr[c_idx + cc] = (((uv >> 18) & 0xFF) as i32) - 128;
            }
        } else {
            let oy0 = if by + r0 < last_oy { by + r0 } else { last_oy };
            let oy1 = if by + r1 < last_oy { by + r1 } else { last_oy };
            let off0 = ((oy0 << 3) + 4) * src_stride_u32;
            let off1 = ((oy1 << 3) + 4) * src_stride_u32;
            for cc in 0..8 {
                let raw0 = bx + (cc << 1);
                let raw1 = raw0 + 1;
                let ox0 = if raw0 < last_ox { raw0 } else { last_ox };
                let ox1 = if raw1 < last_ox { raw1 } else { last_ox };
                let wx0 = (ox0 << 2) + 2;
                let wx1 = (ox1 << 2) + 2;

                let w00 = src_u32[off0 + wx0];
                let w01 = src_u32[off0 + wx1];
                let w10 = src_u32[off1 + wx0];
                let w11 = src_u32[off1 + wx1];

                let y00 = ((w00 & 0xFF) as i32) - 128;
                let y01 = ((w01 & 0xFF) as i32) - 128;
                let y10 = ((w10 & 0xFF) as i32) - 128;
                let y11 = ((w11 & 0xFF) as i32) - 128;

                if cc < 4 {
                    let lx = cc << 1;
                    y_left[(r0 << 3) + lx] = y00;
                    y_left[(r0 << 3) + lx + 1] = y01;
                    y_left[(r1 << 3) + lx] = y10;
                    y_left[(r1 << 3) + lx + 1] = y11;
                } else {
                    let rx = (cc - 4) << 1;
                    y_right[(r0 << 3) + rx] = y00;
                    y_right[(r0 << 3) + rx + 1] = y01;
                    y_right[(r1 << 3) + rx] = y10;
                    y_right[(r1 << 3) + rx + 1] = y11;
                }

                let uv = ((w00 >> 8) & UV_MASK)
                    + ((w01 >> 8) & UV_MASK)
                    + ((w10 >> 8) & UV_MASK)
                    + ((w11 >> 8) & UV_MASK)
                    + 0x0002_0002;
                cb[c_idx + cc] = (((uv >> 2) & 0xFF) as i32) - 128;
                cr[c_idx + cc] = (((uv >> 18) & 0xFF) as i32) - 128;
            }
        }
    }
}

/// Encodes exact `8:1` center-sampled aligned-`u32` `YUYV` (`[Y0, U0, Y1, V0]`) 4:2:0 baseline
/// JPEG MCU rows `mcu_row_range` (`16` output pixel rows per MCU row, output dimensions
/// `(src_width_px >> 3, src_height >> 3)`, e.g. `1280×720 -> 160×90` = `10×6` MCUs or
/// `640×480 -> 80×60` = `5×4` MCUs) as an independent byte-aligned entropy-coded restart band
/// (DC predictors start at `0`, trailing partial byte `1`-padded per ITU-T T.81 F.1.2.3, no
/// headers, no `RST`/`EOI`).
///
/// Extracts `Y0`, `Cb`, and `Cr` directly from `YUYV` words with zero RGB->YCbCr conversion and
/// SWAR 2×2 chroma averaging (`row[cc][2]` and `row[cc][6]` via `as_chunks::<8>()`, zero per-pixel
/// bounds checks). Directly composable with [`jpeg_restart_interval_mcus`],
/// [`jpeg_write_headers_with_dri`], and [`jpeg_stitch_restart_bands`] for lock-free multi-core
/// encoding (pure `#![no_std]`, zero heap, zero floats, zero division, zero `core::fmt`).
#[allow(clippy::too_many_arguments)]
pub fn yuyv_jpeg_encode_mcu_rows_8x_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    quality: u8,
    mcu_row_range: Range<usize>,
    out: &mut [u8],
) -> Option<usize> {
    let (out_w, out_h) =
        check_u32_8x_dims(src_u32.len(), src_stride_u32, src_width_px, src_height)?;
    let total_mcu_rows = out_h.div_ceil(16);
    if mcu_row_range.start > mcu_row_range.end || mcu_row_range.end > total_mcu_rows {
        return None;
    }
    if mcu_row_range.is_empty() {
        return Some(0);
    }

    let qt_y = QuantTable::from_natural(&LUMA_QUANT_NATURAL, quality);
    let qt_c = QuantTable::from_natural(&CHROMA_QUANT_NATURAL, quality);
    let mut w = BitWriter::new(out);
    let mut preds = [0i32; 3];
    let mut y_left = scratch_block_i32(src_stride_u32);
    let mut y_right = scratch_block_i32(src_width_px);
    let mut cb = scratch_block_i32(src_height);
    let mut cr = scratch_block_i32(out_w);
    let last_ox = out_w - 1;
    let last_oy = out_h - 1;

    for mcu_y in mcu_row_range {
        let by = mcu_y << 4;
        let full_y = by + 16 <= out_h;
        let mut bx = 0usize;
        while bx < out_w {
            let interior = full_y && bx + 16 <= out_w;

            load_yuyv_8x_mcu_half(
                src_u32,
                src_stride_u32,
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

            load_yuyv_8x_mcu_half(
                src_u32,
                src_stride_u32,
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
    }

    w.finish_band()
}
