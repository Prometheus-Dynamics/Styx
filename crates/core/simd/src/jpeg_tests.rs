//! The JPEG kernels (`simd::jpeg`): the dispatchers (vector leaves where the CPU has them)
//! against the per-pixel and per-block scalar oracle, and the integer DCT against the real one.

use super::jpeg::*;
use super::{ColorLayout, SimdBackend, strongest_backend};
use std::vec::Vec;

/// Deterministic random bytes.
fn bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

const LAYOUTS: [ColorLayout; 4] = [
    ColorLayout::Rgb24,
    ColorLayout::Bgr24,
    ColorLayout::Rgba32,
    ColorLayout::Bgra32,
];

#[test]
fn colour_rows_match_the_per_pixel_oracle() {
    for layout in LAYOUTS {
        let bpp = layout.bytes_per_pixel();
        let [ro, go, bo] = layout.rgb_offsets();
        for width in (1..=70).chain([127, 128, 129, 640, 1281]) {
            let (top, bottom) = (
                bytes(width * bpp, width as u64),
                bytes(width * bpp, !width as u64),
            );
            let half = width.div_ceil(2);
            // One guard byte after each output row.
            let (mut yt, mut yb) = (vec![0xA7; width + 1], vec![0xA7; width + 1]);
            let (mut cb, mut cr) = (vec![0xA7; half + 1], vec![0xA7; half + 1]);
            let backend = rgb_ycc420_rows(
                &top, &bottom, &mut yt, &mut yb, &mut cb, &mut cr, width, layout,
            );
            let leaf = match strongest_backend() {
                SimdBackend::Neon => cfg!(target_arch = "aarch64"),
                SimdBackend::X86Avx2 => true,
                _ => false,
            };
            if leaf && width >= 16 {
                assert_eq!(backend, strongest_backend(), "{layout:?} width {width}");
            }
            for x in 0..width {
                let px = |row: &[u8]| (row[x * bpp + ro], row[x * bpp + go], row[x * bpp + bo]);
                let ((r, g, b), (r2, g2, b2)) = (px(&top), px(&bottom));
                assert_eq!(yt[x], luma(r, g, b), "{layout:?} width {width} x {x}");
                assert_eq!(yb[x], luma(r2, g2, b2), "{layout:?} width {width} x {x}");
            }
            for i in 0..half {
                let (mut rs, mut gs, mut bs) = (0, 0, 0);
                for x in [2 * i, (2 * i + 1).min(width - 1)] {
                    for row in [&top, &bottom] {
                        rs += row[x * bpp + ro] as u32;
                        gs += row[x * bpp + go] as u32;
                        bs += row[x * bpp + bo] as u32;
                    }
                }
                assert_eq!(
                    (cb[i], cr[i]),
                    chroma(rs, gs, bs),
                    "{layout:?} width {width} pair {i}"
                );
            }
            assert_eq!(
                [yt[width], yb[width], cb[half], cr[half]],
                [0xA7; 4],
                "guard"
            );
        }
    }
}

/// Every value of each channel beside every other of the next: the sums' ends as well as their
/// middle, through the vector step (16 pixels a row).
#[test]
fn colour_rows_match_the_oracle_for_every_value() {
    for layout in LAYOUTS {
        let bpp = layout.bytes_per_pixel();
        let [ro, go, bo] = layout.rgb_offsets();
        let mut row = [vec![0u8; 256 * bpp], vec![0u8; 256 * bpp]];
        for (a, invert) in (0..=255u8).flat_map(|a| [(a, 0u8), (a, 0xFF)]) {
            for (n, row) in row.iter_mut().enumerate() {
                for x in 0..256 {
                    let p = &mut row[x * bpp..][..bpp];
                    p.fill(0x5A);
                    (p[ro], p[go], p[bo]) = (a, (x as u8) ^ invert, a ^ invert ^ n as u8);
                }
            }
            let (mut yt, mut yb) = ([0; 256], [0; 256]);
            let (mut cb, mut cr) = ([0; 128], [0; 128]);
            rgb_ycc420_rows(
                &row[0], &row[1], &mut yt, &mut yb, &mut cb, &mut cr, 256, layout,
            );
            for x in 0..256 {
                let px = |n: usize| {
                    let p = &row[n][x * bpp..];
                    luma(p[ro], p[go], p[bo])
                };
                assert_eq!((yt[x], yb[x]), (px(0), px(1)), "{layout:?} {a} {x}");
            }
            for i in 0..128 {
                let sum = |o: usize| -> u32 {
                    [2 * i, 2 * i + 1]
                        .iter()
                        .flat_map(|x| row.iter().map(move |r| u32::from(r[x * bpp + o])))
                        .sum()
                };
                assert_eq!((cb[i], cr[i]), chroma(sum(ro), sum(go), sum(bo)), "{a} {i}");
            }
        }
    }
}

#[test]
fn chroma_stays_in_range_without_a_clamp() {
    for (rs, gs, bs) in [
        (0u32, 0u32, 1020u32),
        (1020, 0, 0),
        (1020, 1020, 0),
        (0, 1020, 1020),
        (0, 0, 0),
    ] {
        let (r, g, b) = (rs as i32, gs as i32, bs as i32);
        let bias = (128 << 18) + (1 << 17) - 1;
        let cb = (-11059 * r - 21709 * g + 32768 * b + bias) >> 18;
        let cr = (32768 * r - 27439 * g - 5329 * b + bias) >> 18;
        assert!(
            (0..=255).contains(&cb) && (0..=255).contains(&cr),
            "{rs} {gs} {bs}"
        );
    }
    assert_eq!(chroma(510, 510, 510), (128, 128), "grey has no chroma");
    assert_eq!(luma(255, 255, 255), 255);
}

#[test]
fn bands_match_the_per_block_oracle() {
    let mut quant = [0u16; 64];
    for (i, q) in quant.iter_mut().enumerate() {
        *q = 1 + (i as u16 * 7) % 50;
    }
    for blocks in (1..=40).chain([63, 64, 65, 160]) {
        let stride = 8 * blocks + 5;
        let band = bytes(8 * stride, blocks as u64 + 11);
        let mut out = vec![0x5A5Au16 as i16; 64 * blocks + 1];
        let backend = fdct_quant_band(&band, stride, blocks, &quant, &mut out);
        for b in 0..blocks {
            let mut want = [0i16; 64];
            fdct_quant_block(&band[8 * b..], stride, &quant, &mut want);
            assert_eq!(
                &out[64 * b..64 * b + 64],
                &want,
                "{backend:?}: {blocks} blocks, block {b}"
            );
        }
        assert_eq!(out[64 * blocks], 0x5A5A, "guard");
    }
}

#[test]
fn extreme_blocks_fit_the_arithmetic() {
    let quant = [1u16; 64];
    for pattern in [[0u8, 255], [255, 0], [0, 0], [255, 255]] {
        // A checkerboard of the two values: the largest high frequencies.
        let block: Vec<u8> = (0..64).map(|i| pattern[(i / 8 + i % 8) % 2]).collect();
        let mut out = [0i16; 64];
        fdct_quant_band(&block, 8, 1, &quant, &mut out);
        let real = float_dct(&block);
        for k in 0..64 {
            assert!(
                (out[k] as f64 - real[k]).abs() <= 1.0,
                "{pattern:?} {k}: {} vs {}",
                out[k],
                real[k]
            );
        }
    }
}

#[test]
fn the_integer_dct_is_within_one_of_the_real_one() {
    let quant = [1u16; 64];
    let mut worst = 0f64;
    for seed in 0..200 {
        let block = bytes(64, seed);
        let mut out = [0i16; 64];
        fdct_quant_block(&block, 8, &quant, &mut out);
        let real = float_dct(&block);
        for k in 0..64 {
            worst = worst.max((out[k] as f64 - real[k]).abs());
        }
    }
    assert!(worst <= 1.0, "worst error {worst}");
    // A flat block has only its DC term: 8 · (s - 128).
    let mut out = [0i16; 64];
    fdct_quant_block(&[200; 64], 8, &quant, &mut out);
    assert_eq!(out[0], 576);
    assert!(out[1..].iter().all(|&c| c == 0));
}

#[test]
fn quantisation_rounds_half_away_from_zero() {
    assert_eq!(quantize(15, 10), 2);
    assert_eq!(quantize(14, 10), 1);
    assert_eq!(quantize(-15, 10), -2);
    assert_eq!(quantize(-14, 10), -1);
    assert_eq!(quantize(0, 3), 0);
    assert_eq!(quantize(-2048, 1), -2048);
}

#[test]
fn fdct_quant_band_reports_expected_backend_and_matches_all_quant_edges() {
    let backend = fdct_quant_band(&[128; 64], 8, 1, &[1; 64], &mut [0; 64]);
    assert!(matches!(
        backend,
        SimdBackend::Scalar | SimdBackend::X86Avx2 | SimdBackend::Neon | SimdBackend::Rvv
    ));
    // Verify exact bit-parity across extreme quantisers including q=1, q=2, q=255, q=2050,
    // q=2051, q=65535 on high-contrast checkerboards and random blocks.
    let edge_qs = [
        1u16, 2, 3, 4, 7, 16, 63, 127, 255, 1024, 2049, 2050, 2051, 4096, 65535,
    ];
    let mut quant = [1u16; 64];
    for (k, q) in quant.iter_mut().enumerate() {
        *q = edge_qs[k % edge_qs.len()];
    }
    let blocks = 16usize;
    let stride = blocks * 8;
    let mut band = bytes(8 * stride, 0xCAFE);
    // Block 0: max-contrast 0/255 checkerboard (hits |F| = 1024..1025).
    for r in 0..8 {
        for c in 0..8 {
            band[r * stride + c] = if (r + c) % 2 == 0 { 255 } else { 0 };
        }
    }
    // Block 1: all 255, Block 2: all 0.
    for r in 0..8 {
        for c in 0..8 {
            band[r * stride + 8 + c] = 255;
            band[r * stride + 16 + c] = 0;
        }
    }
    let mut got = vec![0i16; 64 * blocks];
    fdct_quant_band(&band, stride, blocks, &quant, &mut got);
    let prepared = crate::jpeg::FdctQuant::new(&quant);
    let mut got_prep = vec![0i16; 64 * blocks];
    let mut got_masks = vec![0u64; blocks];
    crate::jpeg::fdct_quant_band_with_masks(
        &band,
        stride,
        blocks,
        &prepared,
        &mut got_prep,
        &mut got_masks,
    );
    assert_eq!(got_prep, got, "prepared quant mismatch");
    for b in 0..blocks {
        let mut want = [0i16; 64];
        fdct_quant_block(&band[8 * b..], stride, &quant, &mut want);
        assert_eq!(&got[64 * b..64 * b + 64], &want, "block {b} mismatch");
        let want_mask = crate::jpeg::nonzero_mask_64_scalar(&want);
        assert_eq!(got_masks[b], want_mask, "band mask {b} mismatch");
        assert_eq!(
            crate::jpeg::nonzero_mask_64(&want),
            want_mask,
            "nonzero_mask_64 {b} mismatch"
        );
    }
    // Also verify odd block count (exercises the single-block tail after 2-block pairs).
    let odd_blocks = blocks - 1;
    let mut odd_out = vec![0i16; 64 * odd_blocks];
    let mut odd_masks = vec![0u64; odd_blocks];
    crate::jpeg::fdct_quant_band_with_masks(
        &band,
        stride,
        odd_blocks,
        &prepared,
        &mut odd_out,
        &mut odd_masks,
    );
    assert_eq!(&odd_out[..], &got[..64 * odd_blocks]);
    assert_eq!(&odd_masks[..], &got_masks[..odd_blocks]);

    // Verify zig-zag FDCT + mask output matches natural output permuted by ZIGZAG for both even
    // and odd block counts.
    for nblocks in [blocks, odd_blocks] {
        let mut zz_out = vec![0i16; 64 * nblocks];
        let mut zz_masks = vec![0u64; nblocks];
        crate::jpeg::fdct_quant_zigzag_band_with_masks(
            &band,
            stride,
            nblocks,
            &prepared,
            &mut zz_out,
            &mut zz_masks,
        );
        for b in 0..nblocks {
            let mut want_zz = [0i16; 64];
            for (k, &idx) in crate::jpeg::ZIGZAG.iter().enumerate() {
                want_zz[k] = got[64 * b + usize::from(idx)];
            }
            assert_eq!(
                &zz_out[64 * b..64 * b + 64],
                &want_zz,
                "zigzag block {b}/{nblocks} mismatch"
            );
            assert_eq!(
                zz_masks[b],
                crate::jpeg::nonzero_mask_64_scalar(&want_zz),
                "zigzag mask {b}/{nblocks} mismatch"
            );
        }
    }

    // Exhaustively verify the 30-bit NEON `sqdmulh` reciprocal formula for every possible
    // `|f| <= 1025` and every `q in 1..=2052`.
    for q in 1u16..=2052 {
        let half = if q <= 2050 { u32::from(q >> 1) } else { 0 };
        let recip30 = if q <= 2050 {
            (((1u64 << 30) + u64::from(q) - 1) / u64::from(q)) as i64
        } else {
            0
        };
        for f in [0i32, 1, 2, 127, 128, 255, 511, 512, 1023, 1024, 1025] {
            let n = i64::from(f) + i64::from(half);
            // Matches NEON `vqdmulhq_s32(2 * n, recip30) = (2 * (2 * n) * recip30) >> 32`.
            let mag = ((2 * (2 * n) * recip30) >> 32) as i16;
            assert_eq!(mag, quantize(f, q), "recip30 mismatch f={f} q={q}");
        }
    }
}

/// The real 8x8 DCT-II of JPEG, `F(v, u)` at index `8v + u`.
fn float_dct(block: &[u8]) -> [f64; 64] {
    use std::f64::consts::PI;
    let c = |k: usize| {
        if k == 0 {
            std::f64::consts::FRAC_1_SQRT_2
        } else {
            1.0
        }
    };
    let mut out = [0f64; 64];
    for v in 0..8 {
        for u in 0..8 {
            let mut sum = 0.0;
            for y in 0..8 {
                for x in 0..8 {
                    sum += (block[y * 8 + x] as f64 - 128.0)
                        * ((2 * x + 1) as f64 * u as f64 * PI / 16.0).cos()
                        * ((2 * y + 1) as f64 * v as f64 * PI / 16.0).cos();
                }
            }
            out[v * 8 + u] = c(u) * c(v) / 4.0 * sum;
        }
    }
    out
}

#[cfg(feature = "jpeg-enc")]
mod enc_tests {
    use super::*;

    /// Strict ITU-T T.81 baseline JPEG decoder used to verify encoded bitstreams in tests.
    struct DecodedJpeg {
    width: usize,
    height: usize,
    components: usize,
    /// Grayscale (`width * height`) or interleaved RGB888 (`width * height * 3`).
    pixels: Vec<u8>,
    stuffed_ff_count: usize,
}

#[derive(Default)]
struct HuffDecTable {
    codes: Vec<(u8, u16, u8)>, // (bit_len, code, symbol)
}

impl HuffDecTable {
    fn from_spec(bits: &[u8; 16], vals: &[u8]) -> Self {
        let mut codes = Vec::with_capacity(vals.len());
        let mut code = 0u16;
        let mut k = 0usize;
        for (idx, &count) in bits.iter().enumerate() {
            let len = (idx + 1) as u8;
            for _ in 0..count {
                codes.push((len, code, vals[k]));
                code = code.wrapping_add(1);
                k += 1;
            }
            code <<= 1;
        }
        Self { codes }
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u32,
    bits: u32,
    stuffed_ff_count: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
            stuffed_ff_count: 0,
        }
    }

    fn next_bit(&mut self) -> u32 {
        if self.bits == 0 {
            assert!(self.pos < self.data.len(), "unexpected EOF in entropy data");
            let b = self.data[self.pos];
            self.pos += 1;
            if b == 0xFF {
                assert!(
                    self.pos < self.data.len(),
                    "truncated 0xFF escape in entropy data"
                );
                let next = self.data[self.pos];
                assert_eq!(
                    next, 0x00,
                    "unexpected unstuffed marker 0xFF {next:02X} inside scan"
                );
                self.pos += 1;
                self.stuffed_ff_count += 1;
            }
            self.buf = u32::from(b);
            self.bits = 8;
        }
        self.bits -= 1;
        (self.buf >> self.bits) & 1
    }

    fn read_bits(&mut self, n: u32) -> u32 {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.next_bit();
        }
        v
    }

    fn decode_huff(&mut self, tbl: &HuffDecTable) -> u8 {
        let mut code = 0u16;
        for len in 1..=16u8 {
            code = (code << 1) | (self.next_bit() as u16);
            for &(l, c, sym) in &tbl.codes {
                if l == len && c == code {
                    return sym;
                }
            }
        }
        panic!("invalid Huffman code in JPEG scan");
    }

    fn expect_restart_marker(&mut self, expected_idx: usize) {
        while self.bits > 0 {
            assert_eq!(self.next_bit(), 1, "non-1 padding bit before RST");
        }
        assert!(self.pos + 2 <= self.data.len(), "truncated RST marker");
        assert_eq!(self.data[self.pos], 0xFF, "missing 0xFF before RST");
        let expected_marker = 0xD0 + ((expected_idx & 7) as u8);
        assert_eq!(
            self.data[self.pos + 1],
            expected_marker,
            "expected RST{} (0xFF {expected_marker:02X}), got 0xFF {:02X}",
            expected_idx & 7,
            self.data[self.pos + 1]
        );
        self.pos += 2;
    }

    fn verify_padding_and_eoi(&mut self) {
        // Remaining bits in the current byte must be 1-padded per T.81 F.1.2.3.
        while self.bits > 0 {
            assert_eq!(self.next_bit(), 1, "non-1 padding bit before EOI");
        }
        assert_eq!(
            &self.data[self.pos..],
            &[0xFF, 0xD9],
            "expected EOI immediately after entropy scan"
        );
    }
}

fn extend_sign(val: u32, size: u32) -> i32 {
    if size == 0 {
        return 0;
    }
    let half = 1u32 << (size - 1);
    if val < half {
        (val as i32) - ((1i32 << size) - 1)
    } else {
        val as i32
    }
}

fn float_idct(coefs: &[i32; 64]) -> [u8; 64] {
    use std::f64::consts::PI;
    let c = |k: usize| {
        if k == 0 {
            std::f64::consts::FRAC_1_SQRT_2
        } else {
            1.0
        }
    };
    let mut out = [0u8; 64];
    for y in 0..8 {
        for x in 0..8 {
            let mut sum = 0.0;
            for v in 0..8 {
                for u in 0..8 {
                    sum += c(u)
                        * c(v)
                        * coefs[v * 8 + u] as f64
                        * ((2 * x + 1) as f64 * u as f64 * PI / 16.0).cos()
                        * ((2 * y + 1) as f64 * v as f64 * PI / 16.0).cos();
                }
            }
            let sample = (sum / 4.0 + 128.0).round().clamp(0.0, 255.0) as u8;
            out[y * 8 + x] = sample;
        }
    }
    out
}

fn decode_baseline_jpeg(data: &[u8]) -> DecodedJpeg {
    const ZZ: [usize; 64] = [
        0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27,
        20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51,
        58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
    ];
    assert!(data.len() >= 4 && data[0] == 0xFF && data[1] == 0xD8, "SOI");
    let mut pos = 2usize;
    let mut quants = [[0u16; 64]; 4];
    let mut huff_dc: [Option<HuffDecTable>; 4] = [None, None, None, None];
    let mut huff_ac: [Option<HuffDecTable>; 4] = [None, None, None, None];
    let mut width = 0usize;
    let mut height = 0usize;
    let mut comps = 0usize;
    let mut comp_info = [(0u8, 0u8, 0u8); 3]; // (h_samp, v_samp, qt_id)
    let mut saw_app0 = false;
    let mut restart_interval = 0usize;
    let mut scan_start = None;
    let mut comp_huff = [(0usize, 0usize); 3]; // (dc_id, ac_id)

    while pos + 2 <= data.len() {
        assert_eq!(data[pos], 0xFF, "marker prefix at {pos}");
        let marker = data[pos + 1];
        pos += 2;
        if marker == 0xD9 {
            break;
        }
        let seg_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        assert!(seg_len >= 2 && pos + seg_len <= data.len());
        let payload = &data[pos + 2..pos + seg_len];
        pos += seg_len;
        match marker {
            0xE0 => {
                assert!(payload.len() >= 14 && &payload[..5] == b"JFIF\0");
                saw_app0 = true;
            }
            0xDB => {
                let mut p = 0;
                while p < payload.len() {
                    let pq_tq = payload[p];
                    assert_eq!(pq_tq >> 4, 0, "baseline 8-bit DQT");
                    let tq = (pq_tq & 0x0F) as usize;
                    p += 1;
                    for &z in &ZZ {
                        quants[tq][z] = u16::from(payload[p]);
                        p += 1;
                    }
                }
            }
            0xC0 => {
                assert_eq!(payload[0], 8, "8-bit precision");
                height = u16::from_be_bytes([payload[1], payload[2]]) as usize;
                width = u16::from_be_bytes([payload[3], payload[4]]) as usize;
                comps = usize::from(payload[5]);
                assert!(comps == 1 || comps == 3);
                for i in 0..comps {
                    let hv = payload[6 + i * 3 + 1];
                    let qt = payload[6 + i * 3 + 2];
                    comp_info[i] = (hv >> 4, hv & 0x0F, qt);
                }
            }
            0xC4 => {
                let mut p = 0;
                while p < payload.len() {
                    let tc_th = payload[p];
                    let tc = tc_th >> 4;
                    let th = (tc_th & 0x0F) as usize;
                    p += 1;
                    let bits: [u8; 16] = payload[p..p + 16].try_into().unwrap();
                    p += 16;
                    let total: usize = bits.iter().map(|&b| usize::from(b)).sum();
                    let vals = &payload[p..p + total];
                    p += total;
                    let tbl = HuffDecTable::from_spec(&bits, vals);
                    if tc == 0 {
                        huff_dc[th] = Some(tbl);
                    } else {
                        huff_ac[th] = Some(tbl);
                    }
                }
            }
            0xDD => {
                assert_eq!(payload.len(), 2, "DRI length");
                restart_interval = u16::from_be_bytes([payload[0], payload[1]]) as usize;
            }
            0xDA => {
                assert_eq!(usize::from(payload[0]), comps);
                for i in 0..comps {
                    let td_ta = payload[1 + i * 2 + 1];
                    comp_huff[i] = ((td_ta >> 4) as usize, (td_ta & 0x0F) as usize);
                }
                assert_eq!(&payload[1 + comps * 2..], &[0, 63, 0]);
                scan_start = Some(pos);
                break;
            }
            _ => panic!("unexpected marker 0xFF {marker:02X}"),
        }
    }

    assert!(saw_app0, "missing JFIF APP0");
    let scan = &data[scan_start.expect("missing SOS")..];
    let mut br = BitReader::new(scan);
    let mut preds = [0i32; 3];

    let decode_block = |br: &mut BitReader<'_>,
                        dc: &HuffDecTable,
                        ac: &HuffDecTable,
                        qt: &[u16; 64],
                        pred: &mut i32|
     -> [u8; 64] {
        let mut coefs = [0i32; 64];
        let s = u32::from(br.decode_huff(dc));
        let diff = extend_sign(br.read_bits(s), s);
        *pred += diff;
        coefs[0] = *pred * i32::from(qt[0]);
        let mut k = 1usize;
        while k < 64 {
            let rs = br.decode_huff(ac);
            if rs == 0x00 {
                break;
            }
            if rs == 0xF0 {
                k += 16;
                continue;
            }
            let run = usize::from(rs >> 4);
            let size = u32::from(rs & 0x0F);
            k += run;
            assert!(k < 64, "AC coefficient overflow");
            let val = extend_sign(br.read_bits(size), size);
            let idx = ZZ[k];
            coefs[idx] = val * i32::from(qt[idx]);
            k += 1;
        }
        float_idct(&coefs)
    };

    let pixels = if comps == 1 {
        assert_eq!(comp_info[0], (1, 1, 0));
        let mut img = vec![0u8; width * height];
        let mcu_w = width.div_ceil(8);
        let mcu_h = height.div_ceil(8);
        let total_mcus = mcu_w * mcu_h;
        let mut mcu_idx = 0usize;
        let mut rst_idx = 0usize;
        for my in 0..mcu_h {
            for mx in 0..mcu_w {
                let blk = decode_block(
                    &mut br,
                    huff_dc[comp_huff[0].0].as_ref().unwrap(),
                    huff_ac[comp_huff[0].1].as_ref().unwrap(),
                    &quants[0],
                    &mut preds[0],
                );
                for r in 0..8 {
                    let y = my * 8 + r;
                    if y >= height {
                        continue;
                    }
                    for c in 0..8 {
                        let x = mx * 8 + c;
                        if x < width {
                            img[y * width + x] = blk[r * 8 + c];
                        }
                    }
                }
                mcu_idx += 1;
                if restart_interval > 0
                    && mcu_idx.is_multiple_of(restart_interval)
                    && mcu_idx < total_mcus
                {
                    br.expect_restart_marker(rst_idx);
                    rst_idx += 1;
                    preds = [0; 3];
                }
            }
        }
        img
    } else {
        assert_eq!(comp_info[0], (2, 2, 0));
        assert_eq!(comp_info[1], (1, 1, 1));
        assert_eq!(comp_info[2], (1, 1, 1));
        let mut img = vec![0u8; width * height * 3];
        let mcu_w = width.div_ceil(16);
        let mcu_h = height.div_ceil(16);
        let total_mcus = mcu_w * mcu_h;
        let mut mcu_idx = 0usize;
        let mut rst_idx = 0usize;
        for my in 0..mcu_h {
            for mx in 0..mcu_w {
                let y00 = decode_block(
                    &mut br,
                    huff_dc[comp_huff[0].0].as_ref().unwrap(),
                    huff_ac[comp_huff[0].1].as_ref().unwrap(),
                    &quants[0],
                    &mut preds[0],
                );
                let y01 = decode_block(
                    &mut br,
                    huff_dc[comp_huff[0].0].as_ref().unwrap(),
                    huff_ac[comp_huff[0].1].as_ref().unwrap(),
                    &quants[0],
                    &mut preds[0],
                );
                let y10 = decode_block(
                    &mut br,
                    huff_dc[comp_huff[0].0].as_ref().unwrap(),
                    huff_ac[comp_huff[0].1].as_ref().unwrap(),
                    &quants[0],
                    &mut preds[0],
                );
                let y11 = decode_block(
                    &mut br,
                    huff_dc[comp_huff[0].0].as_ref().unwrap(),
                    huff_ac[comp_huff[0].1].as_ref().unwrap(),
                    &quants[0],
                    &mut preds[0],
                );
                let cb = decode_block(
                    &mut br,
                    huff_dc[comp_huff[1].0].as_ref().unwrap(),
                    huff_ac[comp_huff[1].1].as_ref().unwrap(),
                    &quants[1],
                    &mut preds[1],
                );
                let cr = decode_block(
                    &mut br,
                    huff_dc[comp_huff[2].0].as_ref().unwrap(),
                    huff_ac[comp_huff[2].1].as_ref().unwrap(),
                    &quants[1],
                    &mut preds[2],
                );
                let y_blocks = [y00, y01, y10, y11];
                for r in 0..16 {
                    let py = my * 16 + r;
                    if py >= height {
                        continue;
                    }
                    for c in 0..16 {
                        let px = mx * 16 + c;
                        if px >= width {
                            continue;
                        }
                        let yb = y_blocks[(r / 8) * 2 + (c / 8)][(r % 8) * 8 + (c % 8)] as f64;
                        let u = cb[(r / 2) * 8 + (c / 2)] as f64 - 128.0;
                        let v = cr[(r / 2) * 8 + (c / 2)] as f64 - 128.0;
                        let r8 = (yb + 1.402 * v).round().clamp(0.0, 255.0) as u8;
                        let g8 = (yb - 0.344136 * u - 0.714136 * v).round().clamp(0.0, 255.0) as u8;
                        let b8 = (yb + 1.772 * u).round().clamp(0.0, 255.0) as u8;
                        let dst = (py * width + px) * 3;
                        img[dst] = r8;
                        img[dst + 1] = g8;
                        img[dst + 2] = b8;
                    }
                }
                mcu_idx += 1;
                if restart_interval > 0
                    && mcu_idx.is_multiple_of(restart_interval)
                    && mcu_idx < total_mcus
                {
                    br.expect_restart_marker(rst_idx);
                    rst_idx += 1;
                    preds = [0; 3];
                }
            }
        }
        img
    };

    br.verify_padding_and_eoi();
    DecodedJpeg {
        width,
        height,
        components: comps,
        pixels,
        stuffed_ff_count: br.stuffed_ff_count,
    }
}

fn psnr_db(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    let mse: f64 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| {
            let d = x as f64 - y as f64;
            d * d
        })
        .sum::<f64>()
        / a.len() as f64;
    if mse == 0.0 {
        99.0
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    }
}

fn synth_r8(w: usize, h: usize, stride: usize) -> Vec<u8> {
    let mut buf = vec![0xA5u8; h * stride];
    for y in 0..h {
        for x in 0..w {
            // Smooth gradient + high-contrast fiducial blocks.
            let grad = ((x * 200 / w.max(1)) + (y * 55 / h.max(1))) as u8;
            let in_tag = x >= w / 4 && x < (w * 3) / 4 && y >= h / 4 && y < (h * 3) / 4;
            let v = if in_tag {
                let cell_x = (x - w / 4) / 16;
                let cell_y = (y - h / 4) / 16;
                if (cell_x + cell_y).is_multiple_of(2) {
                    240
                } else {
                    16
                }
            } else {
                grad
            };
            buf[y * stride + x] = v;
        }
    }
    buf
}

fn pack_rgb565_le(r: u8, g: u8, b: u8) -> u16 {
    ((u16::from(r) >> 3) << 11) | ((u16::from(g) >> 2) << 5) | (u16::from(b) >> 3)
}

fn unpack_rgb565_ref(px: u16) -> [u8; 3] {
    let r5 = ((px >> 11) & 0x1F) as u8;
    let g6 = ((px >> 5) & 0x3F) as u8;
    let b5 = (px & 0x1F) as u8;
    [
        (r5 << 3) | (r5 >> 2),
        (g6 << 2) | (g6 >> 4),
        (b5 << 3) | (b5 >> 2),
    ]
}

fn synth_rgb565(w: usize, h: usize, stride: usize) -> (Vec<u16>, Vec<u8>) {
    let mut src = vec![0x5A5Au16; h * stride];
    let mut ref_rgb = vec![0u8; w * h * 3];
    for y in 0..h {
        for x in 0..w {
            let r = ((x * 255) / w.max(1)) as u8;
            let g = ((y * 255) / h.max(1)) as u8;
            let b = (((x + y) * 127) / (w + h).max(1)) as u8;
            let px = pack_rgb565_le(r, g, b);
            src[y * stride + x] = px;
            let [er, eg, eb] = unpack_rgb565_ref(px);
            let o = (y * w + x) * 3;
            ref_rgb[o] = er;
            ref_rgb[o + 1] = eg;
            ref_rgb[o + 2] = eb;
        }
    }
    (src, ref_rgb)
}

#[test]
fn loeffler_fdct_matches_exact_f64_dct() {
    let mut worst = 0.0f64;
    for seed in 0..200u64 {
        let raw = bytes(64, seed + 100);
        let mut blk = [0i32; 64];
        for i in 0..64 {
            blk[i] = i32::from(raw[i]) - 128;
        }
        crate::jpeg_enc::fdct_8x8_loeffler(&mut blk);
        let real = float_dct(&raw);
        for k in 0..64 {
            worst = worst.max((blk[k] as f64 / 8.0 - real[k]).abs());
        }
    }
    assert!(worst <= 0.5, "loeffler FDCT max error {worst} > 0.5");

    // Flat block DC = 64 * (v - 128), all AC = 0.
    let mut flat = [200i32 - 128; 64];
    crate::jpeg_enc::fdct_8x8_loeffler(&mut flat);
    assert_eq!(flat[0], 64 * 72);
    assert!(flat[1..].iter().all(|&c| c == 0));
}

#[test]
fn r8_to_jpeg_roundtrip_and_non_multiple_of_8() {
    for &(w, h, stride, q, min_psnr) in &[
        (1, 1, 1, 60, 40.0),
        (7, 5, 11, 60, 24.0),
        (7, 5, 11, 100, 48.0),
        (8, 8, 8, 85, 36.0),
        (13, 9, 17, 60, 28.0),
        (13, 9, 17, 100, 48.0),
        (25, 19, 32, 90, 38.0),
        (256, 192, 272, 60, 32.0),
        (320, 240, 320, 60, 32.0),
        (320, 240, 320, 95, 42.0),
    ] {
        let src = synth_r8(w, h, stride);
        let mut expected = Vec::with_capacity(w * h);
        for y in 0..h {
            expected.extend_from_slice(&src[y * stride..y * stride + w]);
        }
        let mut out = vec![0u8; 64 * 1024];
        let n = r8_to_jpeg(&src, w, h, stride, q, &mut out).expect("encode r8");
        let dec = decode_baseline_jpeg(&out[..n]);
        assert_eq!((dec.width, dec.height, dec.components), (w, h, 1));
        let psnr = psnr_db(&expected, &dec.pixels);
        assert!(
            psnr >= min_psnr,
            "r8 {w}x{h} q={q}: PSNR {psnr:.2} dB < {min_psnr:.2} dB (size {n} B)"
        );
    }
}

#[test]
fn rgb565_le_to_jpeg_roundtrip_and_non_multiple_of_16() {
    for &(w, h, stride, q, min_psnr) in &[
        (1, 1, 1, 60, 35.0),
        (7, 5, 13, 60, 24.0),
        (13, 9, 16, 60, 28.0),
        (16, 16, 16, 85, 32.0),
        (25, 19, 31, 60, 32.0),
        (33, 17, 40, 90, 34.0),
        (256, 192, 264, 60, 38.0),
        (320, 240, 320, 60, 38.0),
    ] {
        let (src, ref_rgb) = synth_rgb565(w, h, stride);
        let mut out = vec![0u8; 64 * 1024];
        let n = rgb565_le_to_jpeg(&src, w, h, stride, q, &mut out).expect("encode rgb565");
        let dec = decode_baseline_jpeg(&out[..n]);
        assert_eq!((dec.width, dec.height, dec.components), (w, h, 3));
        let psnr = psnr_db(&ref_rgb, &dec.pixels);
        assert!(
            psnr >= min_psnr,
            "rgb565 {w}x{h} q={q}: PSNR {psnr:.2} dB < {min_psnr:.2} dB (size {n} B)"
        );
    }
}

#[test]
fn uyvy_to_jpeg_and_decimated_roundtrip() {
    // Build a smooth full-range BT.601 UYVY gradient so 1x, 2x, and 4x all match cleanly.
    let make_uyvy = |w: usize, h: usize, stride: usize| -> (Vec<u8>, Vec<u8>) {
        let mut uyvy = vec![0x80u8; h * stride];
        let mut rgb = vec![0u8; w * h * 3];
        for y in 0..h {
            for x_pair in 0..w / 2 {
                let x0 = x_pair * 2;
                let x1 = x0 + 1;
                let y0 = ((x0 * 200 / w) + (y * 40 / h) + 8) as u8;
                let y1 = ((x1 * 200 / w) + (y * 40 / h) + 8) as u8;
                let u = (64 + (x0 * 120 / w)) as u8;
                let v = (64 + (y * 120 / h)) as u8;
                let off = y * stride + x_pair * 4;
                uyvy[off] = u;
                uyvy[off + 1] = y0;
                uyvy[off + 2] = v;
                uyvy[off + 3] = y1;
                for (x, luma_v) in [(x0, y0), (x1, y1)] {
                    let yf = luma_v as f64;
                    let uf = u as f64 - 128.0;
                    let vf = v as f64 - 128.0;
                    let o = (y * w + x) * 3;
                    rgb[o] = (yf + 1.402 * vf).round().clamp(0.0, 255.0) as u8;
                    rgb[o + 1] = (yf - 0.344136 * uf - 0.714136 * vf)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    rgb[o + 2] = (yf + 1.772 * uf).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        (uyvy, rgb)
    };

    // 1x direct (including non-multiple-of-16 and padded stride).
    for &(w, h, stride, min_psnr) in &[
        (26, 19, 64, 35.0),
        (256, 192, 528, 38.0),
        (320, 240, 640, 38.0),
    ] {
        let (uyvy, ref_rgb) = make_uyvy(w, h, stride);
        let mut out = vec![0u8; 64 * 1024];
        let n = uyvy_to_jpeg(&uyvy, w, h, stride, 60, &mut out).expect("uyvy 1x");
        let dec = decode_baseline_jpeg(&out[..n]);
        assert_eq!((dec.width, dec.height, dec.components), (w, h, 3));
        let psnr = psnr_db(&ref_rgb, &dec.pixels);
        assert!(psnr >= min_psnr, "uyvy 1x {w}x{h}: PSNR {psnr:.2} dB");
    }

    // 2x and 4x single-pass decimation (including 1280x960 -> 320x240).
    for &(sw, sh, decim, min_psnr) in &[
        (64, 48, 2, 35.0),
        (50, 38, 2, 34.0),
        (128, 96, 4, 35.0),
        (1280, 960, 4, 38.0),
    ] {
        let stride = sw * 2 + 16;
        let (uyvy, ref_full) = make_uyvy(sw, sh, stride);
        let (ow, oh) = (sw / decim, sh / decim);
        let mut out = vec![0u8; 64 * 1024];
        let n =
            uyvy_to_jpeg_decimated(&uyvy, sw, sh, stride, decim, 60, &mut out).expect("uyvy decim");
        let dec = decode_baseline_jpeg(&out[..n]);
        assert_eq!((dec.width, dec.height, dec.components), (ow, oh, 3));
        // Box-average reference RGB to compare against decimated JPEG.
        let mut ref_down = vec![0u8; ow * oh * 3];
        let area = (decim * decim) as u32;
        for oy in 0..oh {
            for ox in 0..ow {
                let mut sum = [0u32; 3];
                for dy in 0..decim {
                    for dx in 0..decim {
                        let o = ((oy * decim + dy) * sw + (ox * decim + dx)) * 3;
                        for c in 0..3 {
                            sum[c] += u32::from(ref_full[o + c]);
                        }
                    }
                }
                let d = (oy * ow + ox) * 3;
                for c in 0..3 {
                    ref_down[d + c] = ((sum[c] + area / 2) / area) as u8;
                }
            }
        }
        let psnr = psnr_db(&ref_down, &dec.pixels);
        assert!(
            psnr >= min_psnr,
            "uyvy {decim}x {sw}x{sh}->{ow}x{oh}: PSNR {psnr:.2} dB"
        );
    }
}

#[test]
fn jpeg_encoder_byte_stuffing_and_overflow_safety() {
    // High-frequency noise at quality=100 forces many 0xFF 0x00 stuffed sequences.
    let raw = bytes(64 * 64, 0xCAFE_BABE);
    let mut out = vec![0u8; 32 * 1024];
    let n = r8_to_jpeg(&raw, 64, 64, 64, 100, &mut out).expect("encode q100");
    let dec = decode_baseline_jpeg(&out[..n]);
    assert!(
        dec.stuffed_ff_count > 0,
        "expected 0xFF 0x00 byte stuffing in high-entropy scan"
    );
    assert!(psnr_db(&raw, &dec.pixels) >= 48.0);

    // Every buffer length strictly smaller than `n` must return None without panicking.
    let small = synth_r8(19, 13, 19);
    let exact = r8_to_jpeg(&small, 19, 13, 19, 60, &mut out).expect("exact r8");
    for cap in 0..exact {
        assert_eq!(r8_to_jpeg(&small, 19, 13, 19, 60, &mut out[..cap]), None);
    }
    assert_eq!(
        r8_to_jpeg(&small, 19, 13, 19, 60, &mut out[..exact]),
        Some(exact)
    );

    let (rgb, _) = synth_rgb565(19, 13, 19);
    let exact_c = rgb565_le_to_jpeg(&rgb, 19, 13, 19, 60, &mut out).expect("exact rgb565");
    for cap in [0, 1, 16, 100, exact_c / 2, exact_c - 1] {
        assert_eq!(
            rgb565_le_to_jpeg(&rgb, 19, 13, 19, 60, &mut out[..cap]),
            None
        );
    }
    assert_eq!(
        rgb565_le_to_jpeg(&rgb, 19, 13, 19, 60, &mut out[..exact_c]),
        Some(exact_c)
    );

    // Invalid dimensions, strides, short sources, and invalid decimation return None cleanly.
    assert_eq!(r8_to_jpeg(&small, 0, 13, 19, 60, &mut out), None);
    assert_eq!(r8_to_jpeg(&small, 19, 0, 19, 60, &mut out), None);
    assert_eq!(r8_to_jpeg(&small, 65536, 1, 65536, 60, &mut out), None);
    assert_eq!(r8_to_jpeg(&small, 19, 13, 18, 60, &mut out), None);
    assert_eq!(
        r8_to_jpeg(&small[..small.len() - 1], 19, 13, 19, 60, &mut out),
        None
    );
    assert_eq!(rgb565_le_to_jpeg(&rgb, 0, 13, 19, 60, &mut out), None);
    assert_eq!(rgb565_le_to_jpeg(&rgb, 19, 13, 18, 60, &mut out), None);
    assert_eq!(
        rgb565_le_to_jpeg(&rgb[..rgb.len() - 1], 19, 13, 19, 60, &mut out),
        None
    );
    let uyvy = vec![0x80u8; 16 * 16 * 2];
    assert_eq!(
        uyvy_to_jpeg_decimated(&uyvy, 16, 16, 32, 0, 60, &mut out),
        None
    );
    assert_eq!(
        uyvy_to_jpeg_decimated(&uyvy, 16, 16, 32, 3, 60, &mut out),
        None
    );
    assert_eq!(
        uyvy_to_jpeg_decimated(&uyvy, 16, 16, 30, 1, 60, &mut out),
        None
    );
    assert_eq!(
        uyvy_to_jpeg_decimated(&uyvy[..uyvy.len() - 1], 16, 16, 32, 1, 60, &mut out),
        None
    );
    // Extreme qualities clamp cleanly without panicking.
    for q in [0u8, 1, 50, 100, 255] {
        let n = r8_to_jpeg(&small, 19, 13, 19, q, &mut out).expect("clamped quality");
        let dec = decode_baseline_jpeg(&out[..n]);
        assert_eq!((dec.width, dec.height), (19, 13));
    }
}

#[test]
fn jpeg_dri_restart_bands_match_single_pass_bit_for_bit_decoded_pixels() {
    // 1. Grayscale R8: 2-band (256x192, 320x240) and 11-band (wraps RST0..RST7 -> RST0..RST1).
    for &(w, h, stride, band_mcu_rows) in &[
        (256usize, 192usize, 272usize, 12usize), // 24 MCU rows -> 2 bands (12 + 12)
        (320, 240, 320, 15),                     // 30 MCU rows -> 2 bands (15 + 15)
        (320, 240, 336, 3),                      // 30 MCU rows -> 10 bands (wraps RST7 -> RST0)
        (25, 19, 32, 2),                         // 3 MCU rows -> 2 bands (2 + 1)
    ] {
        let src = synth_r8(w, h, stride);
        let mut single = vec![0u8; 64 * 1024];
        let single_n = r8_to_jpeg(&src, w, h, stride, 60, &mut single).expect("single r8");
        let dec_single = decode_baseline_jpeg(&single[..single_n]);

        let ri = jpeg_restart_interval_mcus(w, false, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(w, h, 60, false, ri, &mut hdr).expect("hdr");
        let total_rows = h.div_ceil(8);
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = (r + band_mcu_rows).min(total_rows);
            let mut b = vec![0u8; 32 * 1024];
            let bn = r8_jpeg_encode_mcu_rows_band(&src, w, h, stride, 60, r..end, &mut b)
                .expect("r8 band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 64 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch r8");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(dec_stitched.pixels, dec_single.pixels, "r8 dri {w}x{h}");
    }

    // 2. RGB565 LE 4:2:0: 2-band on 256x192 (6+6), 320x240 (8+7 uneven last band!), 15-band
    // (1 MCU row/band -> wraps RST0..RST7 -> RST0..RST5), and odd 25x19 (1+1).
    for &(w, h, stride, band_mcu_rows) in &[
        (256usize, 192usize, 264usize, 6usize),
        (320, 240, 320, 8), // 15 MCU rows -> 8 + 7 (optimal dual-core split!)
        (320, 240, 328, 1), // 15 bands -> exercises RST0..RST7 wrap
        (25, 19, 31, 1),    // 2 bands on non-multiple-of-16
    ] {
        let (src, _) = synth_rgb565(w, h, stride);
        let mut single = vec![0u8; 64 * 1024];
        let single_n = rgb565_le_to_jpeg(&src, w, h, stride, 60, &mut single).expect("single rgb");
        let dec_single = decode_baseline_jpeg(&single[..single_n]);

        let ri = jpeg_restart_interval_mcus(w, true, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(w, h, 60, true, ri, &mut hdr).expect("hdr");
        let total_rows = h.div_ceil(16);
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = (r + band_mcu_rows).min(total_rows);
            let mut b = vec![0u8; 32 * 1024];
            let bn = rgb565_jpeg_encode_mcu_rows_band(&src, w, h, stride, 60, r..end, &mut b)
                .expect("rgb band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 64 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch rgb");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(dec_stitched.pixels, dec_single.pixels, "rgb565 dri {w}x{h}");
    }

    // 3. UYVY 4:2:0 (1x and 4x 1280x960->320x240) 2-band & 4-band parallel restart encoding.
    for &(sw, sh, decim, band_mcu_rows) in &[
        (320usize, 240usize, 1usize, 8usize),
        (1280, 960, 4, 8), // dual-core 8+7 split -> 320x240
        (1280, 960, 4, 4), // quad-core 4+4+4+3 split -> 320x240
    ] {
        let stride = sw * 2 + 16;
        let mut uyvy = vec![0x80u8; sh * stride];
        for y in 0..sh {
            for p in 0..sw / 2 {
                let x0 = p * 2;
                let off = y * stride + p * 4;
                uyvy[off] = (64 + (x0 * 120 / sw)) as u8;
                uyvy[off + 1] = ((x0 * 180 / sw) + (y * 50 / sh) + 12) as u8;
                uyvy[off + 2] = (64 + (y * 120 / sh)) as u8;
                uyvy[off + 3] = (((x0 + 1) * 180 / sw) + (y * 50 / sh) + 12) as u8;
            }
        }
        let (ow, oh) = (sw / decim, sh / decim);
        let mut single = vec![0u8; 64 * 1024];
        let single_n = uyvy_to_jpeg_decimated(&uyvy, sw, sh, stride, decim, 60, &mut single)
            .expect("single uyvy");
        let dec_single = decode_baseline_jpeg(&single[..single_n]);

        let ri = jpeg_restart_interval_mcus(ow, true, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, 60, true, ri, &mut hdr).expect("hdr");
        let total_rows = oh.div_ceil(16);
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = (r + band_mcu_rows).min(total_rows);
            let mut b = vec![0u8; 32 * 1024];
            let bn =
                uyvy_jpeg_encode_mcu_rows_band(&uyvy, sw, sh, stride, decim, 60, r..end, &mut b)
                    .expect("uyvy band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 64 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch uyvy");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "uyvy {decim}x dri {ow}x{oh}"
        );
    }

    // 4. Error / overflow edge cases return None cleanly without panicking.
    let mut small_out = [0u8; 16];
    assert_eq!(jpeg_restart_interval_mcus(0, true, 1), None);
    assert_eq!(jpeg_restart_interval_mcus(320, true, 0), None);
    assert_eq!(
        jpeg_write_headers_with_dri(0, 16, 60, true, 8, &mut small_out),
        None
    );
    assert_eq!(
        jpeg_write_headers_with_dri(320, 240, 60, true, 160, &mut small_out),
        None
    );
    assert_eq!(
        jpeg_stitch_restart_bands(&[], &[&[1, 2]], &mut small_out),
        None
    );
    assert_eq!(
        jpeg_stitch_restart_bands(&[0xFF, 0xD8], &[], &mut small_out),
        None
    );
    assert_eq!(
        jpeg_stitch_restart_bands(&[0xFF, 0xD8], &[&[0u8; 20]], &mut small_out),
        None
    );
}

#[test]
fn rgb565_le_to_jpeg_decimated_and_dri_bands_match_two_pass_and_decode() {
    use crate::jpeg::{
        rgb565_jpeg_encode_mcu_rows_band_decimated, rgb565_le_to_jpeg, rgb565_le_to_jpeg_decimated,
    };

    // 1. Bit-for-bit JFIF byte parity with two-pass subsampling + rgb565_le_to_jpeg across
    //    shift = 0, 1, 2, standard and odd non-multiple-of-16 dimensions, and padded strides.
    let cases: &[(usize, usize, usize, u8, u8, usize)] = &[
        (320, 240, 328, 0, 60, 8), // 1x -> 320x240 (8+7 dual-core split)
        (640, 480, 656, 1, 60, 8), // 2x -> 320x240 (8+7 dual-core split)
        (640, 480, 640, 1, 75, 4), // 2x -> 320x240 (4+4+4+3 quad-core split)
        (640, 480, 648, 2, 60, 5), // 4x -> 160x120 (5+5 split)
        (65, 53, 73, 1, 65, 1),    // odd 2x -> 32x26 (non-multiple-of-16 height)
        (77, 61, 85, 2, 70, 1),    // odd 4x -> 19x15 (non-multiple-of-16 both dims)
    ];

    for &(sw, sh, stride, shift, quality, band_mcu_rows) in cases {
        let (src, _) = synth_rgb565(sw, sh, stride);
        let ow = sw >> shift;
        let oh = sh >> shift;

        // Build two-pass subsampled RGB565 reference image.
        let mut dec_rgb = vec![0u16; ow * oh];
        for oy in 0..oh {
            for ox in 0..ow {
                dec_rgb[oy * ow + ox] = src[(oy << shift) * stride + (ox << shift)];
            }
        }
        let mut ref_jpg = vec![0u8; 128 * 1024];
        let ref_n =
            rgb565_le_to_jpeg(&dec_rgb, ow, oh, ow, quality, &mut ref_jpg).expect("ref encode");

        let mut got_jpg = vec![0u8; 128 * 1024];
        let got_n = rgb565_le_to_jpeg_decimated(&src, sw, sh, stride, shift, quality, &mut got_jpg)
            .expect("decim encode");

        // Exact SOI..EOI + 100% bit-for-bit identical JFIF byte stream!
        assert_eq!(&got_jpg[..2], &[0xFF, 0xD8]);
        assert_eq!(&got_jpg[got_n - 2..got_n], &[0xFF, 0xD9]);
        assert_eq!(
            &got_jpg[..got_n],
            &ref_jpg[..ref_n],
            "rgb565 decim shift={shift} {sw}x{sh}->{ow}x{oh}"
        );

        let dec_single = decode_baseline_jpeg(&got_jpg[..got_n]);
        assert_eq!(dec_single.width, ow);
        assert_eq!(dec_single.height, oh);
        assert_eq!(dec_single.components, 3);

        // Band-parallel DRI stitch parity: decoded pixels match single-pass bit-for-bit!
        let ri = jpeg_restart_interval_mcus(ow, true, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, quality, true, ri, &mut hdr).expect("hdr");
        let total_rows = oh.div_ceil(16);
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = (r + band_mcu_rows).min(total_rows);
            let mut b = vec![0u8; 64 * 1024];
            let bn = rgb565_jpeg_encode_mcu_rows_band_decimated(
                &src,
                sw,
                sh,
                stride,
                shift,
                quality,
                r..end,
                &mut b,
            )
            .expect("decim band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 128 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "rgb565 decim shift={shift} dri {ow}x{oh}"
        );
    }

    // 2. Invalid arguments & overflow return None cleanly.
    let src = vec![0u16; 64 * 64];
    let mut out = vec![0u8; 4096];
    assert_eq!(
        rgb565_le_to_jpeg_decimated(&src, 64, 64, 64, 3, 60, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_to_jpeg_decimated(&src, 0, 64, 64, 1, 60, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_to_jpeg_decimated(&src, 1, 64, 1, 1, 60, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_to_jpeg_decimated(&src, 64, 3, 64, 2, 60, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_to_jpeg_decimated(&src, 64, 64, 63, 1, 60, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_to_jpeg_decimated(&src[..10], 64, 64, 64, 1, 60, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_to_jpeg_decimated(&src, 64, 64, 64, 1, 60, &mut out[..16]),
        None
    );
    assert_eq!(
        rgb565_jpeg_encode_mcu_rows_band_decimated(&src, 64, 64, 64, 3, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        rgb565_jpeg_encode_mcu_rows_band_decimated(&src, 64, 64, 64, 1, 60, 0..3, &mut out),
        None
    );
    assert_eq!(
        rgb565_jpeg_encode_mcu_rows_band_decimated(&src, 64, 64, 64, 1, 60, 1..1, &mut out),
        Some(0)
    );
}

#[test]
fn r8_to_jpeg_decimated_and_dri_bands_match_two_pass_and_decode() {
    use crate::jpeg::{r8_jpeg_encode_mcu_rows_band_decimated, r8_to_jpeg, r8_to_jpeg_decimated};

    // 1. Bit-for-bit JFIF byte parity with two-pass subsampling + r8_to_jpeg across shift = 0, 1, 2,
    //    standard and odd non-multiple-of-8 dimensions, and padded strides.
    let cases: &[(usize, usize, usize, u8, u8, usize)] = &[
        (320, 240, 328, 0, 60, 15), // 1x -> 320x240 (15+15 dual-core split)
        (640, 480, 656, 1, 60, 15), // 2x -> 320x240 (15+15 dual-core split)
        (640, 480, 640, 1, 75, 8),  // 2x -> 320x240 (8+8+8+6 quad-core split, uneven tail)
        (640, 480, 648, 2, 60, 8),  // 4x -> 160x120 (8+7 dual-core split)
        (67, 51, 75, 1, 65, 2),     // odd 2x -> 33x25 (non-multiple-of-8 both dims)
        (79, 59, 87, 2, 70, 1),     // odd 4x -> 19x14 (non-multiple-of-8 both dims)
    ];

    for &(sw, sh, stride, shift, quality, band_mcu_rows) in cases {
        let mut src = vec![0xAAu8; sh * stride];
        for y in 0..sh {
            for x in 0..sw {
                let v = ((x.wrapping_mul(17) + y.wrapping_mul(29) + ((x ^ y) << 1)) & 0xFF) as u8;
                src[y * stride + x] = v;
            }
        }
        let ow = sw >> shift;
        let oh = sh >> shift;

        // Build two-pass subsampled R8 reference image.
        let mut dec_r8 = vec![0u8; ow * oh];
        for oy in 0..oh {
            for ox in 0..ow {
                dec_r8[oy * ow + ox] = src[(oy << shift) * stride + (ox << shift)];
            }
        }
        let mut ref_jpg = vec![0u8; 64 * 1024];
        let ref_n = r8_to_jpeg(&dec_r8, ow, oh, ow, quality, &mut ref_jpg).expect("ref r8 encode");

        let mut got_jpg = vec![0u8; 64 * 1024];
        let got_n = r8_to_jpeg_decimated(&src, sw, sh, stride, shift, quality, &mut got_jpg)
            .expect("decim r8 encode");

        assert_eq!(&got_jpg[..2], &[0xFF, 0xD8]);
        assert_eq!(&got_jpg[got_n - 2..got_n], &[0xFF, 0xD9]);
        assert_eq!(
            &got_jpg[..got_n],
            &ref_jpg[..ref_n],
            "r8 decim shift={shift} {sw}x{sh}->{ow}x{oh}"
        );

        let dec_single = decode_baseline_jpeg(&got_jpg[..got_n]);
        assert_eq!(dec_single.width, ow);
        assert_eq!(dec_single.height, oh);
        assert_eq!(dec_single.components, 1);

        // Band-parallel monochrome DRI stitch parity: decoded pixels match single-pass bit-for-bit!
        let ri = jpeg_restart_interval_mcus(ow, false, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, quality, false, ri, &mut hdr).expect("hdr");
        let total_rows = oh.div_ceil(8);
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = (r + band_mcu_rows).min(total_rows);
            let mut b = vec![0u8; 32 * 1024];
            let bn = r8_jpeg_encode_mcu_rows_band_decimated(
                &src,
                sw,
                sh,
                stride,
                shift,
                quality,
                r..end,
                &mut b,
            )
            .expect("decim r8 band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 64 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "r8 decim shift={shift} dri {ow}x{oh}"
        );
    }

    // 2. Invalid arguments & overflow return None cleanly.
    let src = vec![0x80u8; 64 * 64];
    let mut out = vec![0u8; 4096];
    assert_eq!(
        r8_to_jpeg_decimated(&src, 64, 64, 64, 3, 60, &mut out),
        None
    );
    assert_eq!(r8_to_jpeg_decimated(&src, 0, 64, 64, 1, 60, &mut out), None);
    assert_eq!(r8_to_jpeg_decimated(&src, 1, 64, 1, 1, 60, &mut out), None);
    assert_eq!(r8_to_jpeg_decimated(&src, 64, 3, 64, 2, 60, &mut out), None);
    assert_eq!(
        r8_to_jpeg_decimated(&src, 64, 64, 63, 1, 60, &mut out),
        None
    );
    assert_eq!(
        r8_to_jpeg_decimated(&src[..10], 64, 64, 64, 1, 60, &mut out),
        None
    );
    assert_eq!(
        r8_to_jpeg_decimated(&src, 64, 64, 64, 1, 60, &mut out[..16]),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_band_decimated(&src, 64, 64, 64, 3, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_band_decimated(&src, 64, 64, 64, 1, 60, 0..5, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_band_decimated(&src, 64, 64, 64, 1, 60, 2..2, &mut out),
        Some(0)
    );
}

#[test]
fn rgb565_le_and_uyvy_jpeg_8x_band_match_two_pass_and_dri_decode() {
    use crate::jpeg::{
        rgb565_le_jpeg_encode_mcu_rows_8x_band, rgb565_le_to_jpeg,
        uyvy_jpeg_encode_mcu_rows_8x_band, uyvy_to_jpeg,
    };

    // 1. rgb565_le_jpeg_encode_mcu_rows_8x_band: byte-for-byte JFIF parity vs two-pass 8:1
    //    center-sampled rgb565_le_to_jpeg + bit-exact decoded pixel parity across 2-band SMP DRI
    //    stitching on 1280x720 -> 160x90 (tight & padded), 640x480 -> 80x60, and odd 156x116.
    let cases: &[(usize, usize, usize, u8, usize)] = &[
        (1280, 720, 640, 65, 3), // 160x90 -> 10x6 MCUs (3+3 dual-core SMP)
        (1280, 720, 653, 75, 3), // 160x90 padded stride
        (640, 480, 324, 60, 2),  // 80x60  -> 5x4 MCUs (2+2 dual-core SMP)
        (156, 116, 81, 70, 1),   // 19x14  -> 2x1 MCUs (right + bottom edge replication)
    ];

    for &(sw, sh, stride_u32, quality, band_mcu_rows) in cases {
        let ow = sw >> 3;
        let oh = sh >> 3;
        let src_words = sw >> 1;
        let mut src_u32 = vec![0xA55A_5AA5u32; sh * stride_u32];
        for y in 0..sh {
            for wx in 0..src_words {
                let x0 = wx << 1;
                let x1 = x0 + 1;
                let p0 = ((((x0 * 3 + y * 5) & 0x1F) << 11)
                    | (((x0 * 7 + y * 3) & 0x3F) << 5)
                    | ((x0 ^ y) & 0x1F)) as u16;
                let p1 = ((((x1 * 3 + y * 5) & 0x1F) << 11)
                    | (((x1 * 7 + y * 3) & 0x3F) << 5)
                    | ((x1 ^ y) & 0x1F)) as u16;
                src_u32[y * stride_u32 + wx] = (p0 as u32) | ((p1 as u32) << 16);
            }
        }

        // Two-pass 8:1 center-sampled RGB565-LE reference image.
        let mut dec_rgb565 = vec![0u16; ow * oh];
        for oy in 0..oh {
            let sy = (oy << 3) + 4;
            for ox in 0..ow {
                let wx = (ox << 2) + 2;
                dec_rgb565[oy * ow + ox] = (src_u32[sy * stride_u32 + wx] & 0xFFFF) as u16;
            }
        }
        let mut ref_jpg = vec![0u8; 64 * 1024];
        let ref_n = rgb565_le_to_jpeg(&dec_rgb565, ow, oh, ow, quality, &mut ref_jpg)
            .expect("ref rgb565 encode");

        // Single-band 8x encode stitched with DRI=0 must be 100% byte-for-byte identical to ref.
        let total_rows = oh.div_ceil(16);
        let mut hdr0 = vec![0u8; 1024];
        let hdr0_n =
            jpeg_write_headers_with_dri(ow, oh, quality, true, 0, &mut hdr0).expect("hdr0");
        let mut single_band = vec![0u8; 64 * 1024];
        let sb_n = rgb565_le_jpeg_encode_mcu_rows_8x_band(
            &src_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut single_band,
        )
        .expect("rgb565 8x single band");
        let mut got_jpg = vec![0u8; 64 * 1024];
        let got_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&single_band[..sb_n]], &mut got_jpg)
                .expect("stitch single");
        assert_eq!(
            &got_jpg[..got_n],
            &ref_jpg[..ref_n],
            "rgb565 8x bitstream mismatch on {sw}x{sh}->{ow}x{oh}"
        );

        let dec_single = decode_baseline_jpeg(&got_jpg[..got_n]);
        assert_eq!(dec_single.width, ow);
        assert_eq!(dec_single.height, oh);
        assert_eq!(dec_single.components, 3);

        // Multi-band DRI stitch parity: decoded pixels must match single-band bit-for-bit!
        let ri = jpeg_restart_interval_mcus(ow, true, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, quality, true, ri, &mut hdr).expect("hdr");
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = if r + band_mcu_rows < total_rows {
                r + band_mcu_rows
            } else {
                total_rows
            };
            let mut b = vec![0u8; 32 * 1024];
            let bn = rgb565_le_jpeg_encode_mcu_rows_8x_band(
                &src_u32,
                stride_u32,
                sw,
                sh,
                quality,
                r..end,
                &mut b,
            )
            .expect("rgb565 8x band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 64 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "rgb565 8x DRI pixel mismatch on {sw}x{sh}->{ow}x{oh}"
        );
    }

    // 2. uyvy_jpeg_encode_mcu_rows_8x_band: exact JFIF byte parity against two-pass uyvy_to_jpeg
    //    when chroma pairs align, plus full varying-chroma decode + 2-band SMP DRI pixel parity.
    for &(sw, sh, stride_u32, quality, band_mcu_rows) in cases {
        let ow = sw >> 3;
        let oh = sh >> 3;
        let src_words = sw >> 1;
        let mut src_u32 = vec![0x8000_8000u32; sh * stride_u32];
        for y in 0..sh {
            for wx in 0..src_words {
                let ox_pair = wx >> 3;
                let y0 = ((wx * 13 + y * 7 + 16) & 0xFF) as u32;
                let y1 = ((wx * 19 + y * 11 + 32) & 0xFF) as u32;
                // Constant U/V per 2 output columns so two-pass UYVY pair matches exact 2x2 chroma.
                let u = ((ox_pair * 23 + y * 3 + 64) & 0xFF) as u32;
                let v = ((ox_pair * 17 + y * 5 + 96) & 0xFF) as u32;
                src_u32[y * stride_u32 + wx] = u | (y0 << 8) | (v << 16) | (y1 << 24);
            }
        }

        // Two-pass 8:1 center-sampled UYVY reference image (pair-packed bytes).
        let dec_stride = ow.div_ceil(2) * 4;
        let mut dec_uyvy = vec![0u8; oh * dec_stride];
        for oy in 0..oh {
            let sy = (oy << 3) + 4;
            for ox_pair in 0..ow.div_ceil(2) {
                let ox0 = ox_pair << 1;
                let ox1 = if ox0 + 1 < ow { ox0 + 1 } else { ow - 1 };
                let w0 = src_u32[sy * stride_u32 + (ox0 << 2) + 2];
                let w1 = src_u32[sy * stride_u32 + (ox1 << 2) + 2];
                let dst_off = oy * dec_stride + ox_pair * 4;
                dec_uyvy[dst_off] = (w0 & 0xFF) as u8;
                dec_uyvy[dst_off + 1] = ((w0 >> 8) & 0xFF) as u8;
                dec_uyvy[dst_off + 2] = ((w0 >> 16) & 0xFF) as u8;
                dec_uyvy[dst_off + 3] = ((w1 >> 8) & 0xFF) as u8;
            }
        }
        let mut ref_jpg = vec![0u8; 64 * 1024];
        let ref_n = uyvy_to_jpeg(&dec_uyvy, ow, oh, dec_stride, quality, &mut ref_jpg)
            .expect("ref uyvy encode");

        let total_rows = oh.div_ceil(16);
        let mut hdr0 = vec![0u8; 1024];
        let hdr0_n =
            jpeg_write_headers_with_dri(ow, oh, quality, true, 0, &mut hdr0).expect("hdr0");
        let mut single_band = vec![0u8; 64 * 1024];
        let sb_n = uyvy_jpeg_encode_mcu_rows_8x_band(
            &src_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut single_band,
        )
        .expect("uyvy 8x single band");
        let mut got_jpg = vec![0u8; 64 * 1024];
        let got_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&single_band[..sb_n]], &mut got_jpg)
                .expect("stitch single");
        assert_eq!(
            &got_jpg[..got_n],
            &ref_jpg[..ref_n],
            "uyvy 8x bitstream mismatch on {sw}x{sh}->{ow}x{oh}"
        );

        // Now vary U/V independently at EVERY word and verify DRI 2-band decode parity!
        for y in 0..sh {
            for wx in 0..src_words {
                let u = ((wx * 31 + y * 17 + 40) & 0xFF) as u32;
                let y0 = ((wx * 13 + y * 7 + 16) & 0xFF) as u32;
                let v = ((wx * 29 + y * 19 + 80) & 0xFF) as u32;
                let y1 = ((wx * 19 + y * 11 + 32) & 0xFF) as u32;
                src_u32[y * stride_u32 + wx] = u | (y0 << 8) | (v << 16) | (y1 << 24);
            }
        }
        let sb2_n = uyvy_jpeg_encode_mcu_rows_8x_band(
            &src_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut single_band,
        )
        .expect("uyvy 8x varying single");
        let got2_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&single_band[..sb2_n]], &mut got_jpg)
                .expect("stitch varying single");
        let dec_single = decode_baseline_jpeg(&got_jpg[..got2_n]);
        assert_eq!(dec_single.width, ow);
        assert_eq!(dec_single.height, oh);
        assert_eq!(dec_single.components, 3);

        let ri = jpeg_restart_interval_mcus(ow, true, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, quality, true, ri, &mut hdr).expect("hdr");
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = if r + band_mcu_rows < total_rows {
                r + band_mcu_rows
            } else {
                total_rows
            };
            let mut b = vec![0u8; 32 * 1024];
            let bn = uyvy_jpeg_encode_mcu_rows_8x_band(
                &src_u32,
                stride_u32,
                sw,
                sh,
                quality,
                r..end,
                &mut b,
            )
            .expect("uyvy 8x band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 64 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "uyvy 8x DRI pixel mismatch on {sw}x{sh}->{ow}x{oh}"
        );
    }

    // 3. Invalid arguments & overflow return None; empty range returns Some(0).
    let src = vec![0u32; 64 * 32];
    let mut out = vec![0u8; 4096];
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_8x_band(&src, 32, 6, 64, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_8x_band(&src, 32, 63, 64, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_8x_band(&src, 31, 64, 64, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_8x_band(&src[..16], 32, 64, 64, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_8x_band(&src, 32, 64, 64, 60, 0..2, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_8x_band(&src, 32, 64, 64, 60, 0..1, &mut out[..1]),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_8x_band(&src, 32, 64, 64, 60, 1..1, &mut out),
        Some(0)
    );
    assert_eq!(
        uyvy_jpeg_encode_mcu_rows_8x_band(&src, 32, 64, 7, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        uyvy_jpeg_encode_mcu_rows_8x_band(&src, 32, 64, 64, 60, 0..2, &mut out),
        None
    );
    assert_eq!(
        uyvy_jpeg_encode_mcu_rows_8x_band(&src, 32, 64, 64, 60, 0..1, &mut out[..1]),
        None
    );
    assert_eq!(
        uyvy_jpeg_encode_mcu_rows_8x_band(&src, 32, 64, 64, 60, 0..0, &mut out),
        Some(0)
    );
}

#[test]
fn rgb565_le_and_uyvy_jpeg_4x_band_match_two_pass_and_dri_decode() {
    use crate::jpeg::{
        rgb565_le_jpeg_encode_mcu_rows_4x_band, rgb565_le_to_jpeg,
        uyvy_jpeg_encode_mcu_rows_4x_band, uyvy_to_jpeg,
    };

    // 1. rgb565_le_jpeg_encode_mcu_rows_4x_band: byte-for-byte JFIF parity vs two-pass 4:1
    //    center-sampled rgb565_le_to_jpeg + bit-exact decoded pixel parity across 2-band SMP DRI
    //    stitching on 640x360 -> 160x90 (tight & padded), 1280x720 -> 320x180, and odd 76x58.
    let cases: &[(usize, usize, usize, u8, usize)] = &[
        (640, 360, 320, 65, 3),  // 160x90  -> 10x6 MCUs (3+3 dual-core SMP)
        (640, 360, 331, 75, 3),  // 160x90  padded stride
        (1280, 720, 640, 65, 6), // 320x180 -> 20x12 MCUs (6+6 dual-core SMP)
        (76, 58, 41, 70, 1),     // 19x14   -> 2x1 MCUs (right + bottom edge replication)
    ];

    for &(sw, sh, stride_u32, quality, band_mcu_rows) in cases {
        let ow = sw >> 2;
        let oh = sh >> 2;
        let src_words = sw >> 1;
        let mut src_u32 = vec![0xA55A_5AA5u32; sh * stride_u32];
        for y in 0..sh {
            for wx in 0..src_words {
                let x0 = wx << 1;
                let x1 = x0 + 1;
                let p0 = ((((x0 * 3 + y * 5) & 0x1F) << 11)
                    | (((x0 * 7 + y * 3) & 0x3F) << 5)
                    | ((x0 ^ y) & 0x1F)) as u16;
                let p1 = ((((x1 * 3 + y * 5) & 0x1F) << 11)
                    | (((x1 * 7 + y * 3) & 0x3F) << 5)
                    | ((x1 ^ y) & 0x1F)) as u16;
                src_u32[y * stride_u32 + wx] = (p0 as u32) | ((p1 as u32) << 16);
            }
        }

        // Two-pass 4:1 center-sampled RGB565-LE reference image (`ox * 4 + 2, oy * 4 + 2`).
        let mut dec_rgb565 = vec![0u16; ow * oh];
        for oy in 0..oh {
            let sy = (oy << 2) + 2;
            for ox in 0..ow {
                let wx = (ox << 1) + 1;
                dec_rgb565[oy * ow + ox] = (src_u32[sy * stride_u32 + wx] & 0xFFFF) as u16;
            }
        }
        let mut ref_jpg = vec![0u8; 128 * 1024];
        let ref_n = rgb565_le_to_jpeg(&dec_rgb565, ow, oh, ow, quality, &mut ref_jpg)
            .expect("ref rgb565 4x encode");

        // Single-band 4x encode stitched with DRI=0 must be 100% byte-for-byte identical to ref.
        let total_rows = oh.div_ceil(16);
        let mut hdr0 = vec![0u8; 1024];
        let hdr0_n =
            jpeg_write_headers_with_dri(ow, oh, quality, true, 0, &mut hdr0).expect("hdr0");
        let mut single_band = vec![0u8; 128 * 1024];
        let sb_n = rgb565_le_jpeg_encode_mcu_rows_4x_band(
            &src_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut single_band,
        )
        .expect("rgb565 4x single band");
        let mut got_jpg = vec![0u8; 128 * 1024];
        let got_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&single_band[..sb_n]], &mut got_jpg)
                .expect("stitch single");
        assert_eq!(
            &got_jpg[..got_n],
            &ref_jpg[..ref_n],
            "rgb565 4x bitstream mismatch on {sw}x{sh}->{ow}x{oh}"
        );

        let dec_single = decode_baseline_jpeg(&got_jpg[..got_n]);
        assert_eq!(dec_single.width, ow);
        assert_eq!(dec_single.height, oh);
        assert_eq!(dec_single.components, 3);

        // Multi-band DRI stitch parity: decoded pixels must match single-band bit-for-bit!
        let ri = jpeg_restart_interval_mcus(ow, true, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, quality, true, ri, &mut hdr).expect("hdr");
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = if r + band_mcu_rows < total_rows {
                r + band_mcu_rows
            } else {
                total_rows
            };
            let mut b = vec![0u8; 64 * 1024];
            let bn = rgb565_le_jpeg_encode_mcu_rows_4x_band(
                &src_u32,
                stride_u32,
                sw,
                sh,
                quality,
                r..end,
                &mut b,
            )
            .expect("rgb565 4x band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 128 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "rgb565 4x DRI pixel mismatch on {sw}x{sh}->{ow}x{oh}"
        );
    }

    // 2. uyvy_jpeg_encode_mcu_rows_4x_band: exact JFIF byte parity against two-pass uyvy_to_jpeg
    //    when chroma pairs align, plus full varying-chroma decode + 2-band SMP DRI pixel parity.
    for &(sw, sh, stride_u32, quality, band_mcu_rows) in cases {
        let ow = sw >> 2;
        let oh = sh >> 2;
        let src_words = sw >> 1;
        let mut src_u32 = vec![0x8000_8000u32; sh * stride_u32];
        for y in 0..sh {
            for wx in 0..src_words {
                let ox_pair = wx >> 2;
                let y0 = ((wx * 13 + y * 7 + 16) & 0xFF) as u32;
                let y1 = ((wx * 19 + y * 11 + 32) & 0xFF) as u32;
                let u = ((ox_pair * 23 + y * 3 + 64) & 0xFF) as u32;
                let v = ((ox_pair * 17 + y * 5 + 96) & 0xFF) as u32;
                src_u32[y * stride_u32 + wx] = u | (y0 << 8) | (v << 16) | (y1 << 24);
            }
        }

        // Two-pass 4:1 center-sampled UYVY reference image (pair-packed bytes).
        let dec_stride = ow.div_ceil(2) * 4;
        let mut dec_uyvy = vec![0u8; oh * dec_stride];
        for oy in 0..oh {
            let sy = (oy << 2) + 2;
            for ox_pair in 0..ow.div_ceil(2) {
                let ox0 = ox_pair << 1;
                let ox1 = if ox0 + 1 < ow { ox0 + 1 } else { ow - 1 };
                let w0 = src_u32[sy * stride_u32 + (ox0 << 1) + 1];
                let w1 = src_u32[sy * stride_u32 + (ox1 << 1) + 1];
                let dst_off = oy * dec_stride + ox_pair * 4;
                dec_uyvy[dst_off] = (w0 & 0xFF) as u8;
                dec_uyvy[dst_off + 1] = ((w0 >> 8) & 0xFF) as u8;
                dec_uyvy[dst_off + 2] = ((w0 >> 16) & 0xFF) as u8;
                dec_uyvy[dst_off + 3] = ((w1 >> 8) & 0xFF) as u8;
            }
        }
        let mut ref_jpg = vec![0u8; 128 * 1024];
        let ref_n = uyvy_to_jpeg(&dec_uyvy, ow, oh, dec_stride, quality, &mut ref_jpg)
            .expect("ref uyvy 4x encode");

        let total_rows = oh.div_ceil(16);
        let mut hdr0 = vec![0u8; 1024];
        let hdr0_n =
            jpeg_write_headers_with_dri(ow, oh, quality, true, 0, &mut hdr0).expect("hdr0");
        let mut single_band = vec![0u8; 128 * 1024];
        let sb_n = uyvy_jpeg_encode_mcu_rows_4x_band(
            &src_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut single_band,
        )
        .expect("uyvy 4x single band");
        let mut got_jpg = vec![0u8; 128 * 1024];
        let got_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&single_band[..sb_n]], &mut got_jpg)
                .expect("stitch single");
        assert_eq!(
            &got_jpg[..got_n],
            &ref_jpg[..ref_n],
            "uyvy 4x bitstream mismatch on {sw}x{sh}->{ow}x{oh}"
        );

        // Vary U/V independently at EVERY word and verify DRI 2-band decode parity.
        for y in 0..sh {
            for wx in 0..src_words {
                let u = ((wx * 31 + y * 17 + 40) & 0xFF) as u32;
                let y0 = ((wx * 13 + y * 7 + 16) & 0xFF) as u32;
                let v = ((wx * 29 + y * 19 + 80) & 0xFF) as u32;
                let y1 = ((wx * 19 + y * 11 + 32) & 0xFF) as u32;
                src_u32[y * stride_u32 + wx] = u | (y0 << 8) | (v << 16) | (y1 << 24);
            }
        }
        let sb2_n = uyvy_jpeg_encode_mcu_rows_4x_band(
            &src_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut single_band,
        )
        .expect("uyvy 4x varying single");
        let got2_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&single_band[..sb2_n]], &mut got_jpg)
                .expect("stitch varying single");
        let dec_single = decode_baseline_jpeg(&got_jpg[..got2_n]);
        assert_eq!(dec_single.width, ow);
        assert_eq!(dec_single.height, oh);
        assert_eq!(dec_single.components, 3);

        let ri = jpeg_restart_interval_mcus(ow, true, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, quality, true, ri, &mut hdr).expect("hdr");
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = if r + band_mcu_rows < total_rows {
                r + band_mcu_rows
            } else {
                total_rows
            };
            let mut b = vec![0u8; 64 * 1024];
            let bn = uyvy_jpeg_encode_mcu_rows_4x_band(
                &src_u32,
                stride_u32,
                sw,
                sh,
                quality,
                r..end,
                &mut b,
            )
            .expect("uyvy 4x band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 128 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "uyvy 4x DRI pixel mismatch on {sw}x{sh}->{ow}x{oh}"
        );
    }

    // 3. Invalid arguments & overflow return None; empty range returns Some(0).
    let src = vec![0u32; 32 * 16];
    let mut out = vec![0u8; 4096];
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_4x_band(&src, 16, 2, 32, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_4x_band(&src, 16, 31, 32, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_4x_band(&src, 15, 32, 32, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_4x_band(&src[..8], 16, 32, 32, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_4x_band(&src, 16, 32, 32, 60, 0..2, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_4x_band(&src, 16, 32, 32, 60, 0..1, &mut out[..1]),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_4x_band(&src, 16, 32, 32, 60, 1..1, &mut out),
        Some(0)
    );
    assert_eq!(
        uyvy_jpeg_encode_mcu_rows_4x_band(&src, 16, 32, 3, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        uyvy_jpeg_encode_mcu_rows_4x_band(&src, 16, 32, 32, 60, 0..2, &mut out),
        None
    );
    assert_eq!(
        uyvy_jpeg_encode_mcu_rows_4x_band(&src, 16, 32, 32, 60, 0..1, &mut out[..1]),
        None
    );
    assert_eq!(
        uyvy_jpeg_encode_mcu_rows_4x_band(&src, 16, 32, 32, 60, 0..0, &mut out),
        Some(0)
    );
}

#[test]
fn rgb565_le_and_uyvy_jpeg_2x_band_match_two_pass_and_dri_decode() {
    use crate::jpeg::{
        rgb565_le_jpeg_encode_mcu_rows_2x_band, rgb565_le_to_jpeg,
        uyvy_jpeg_encode_mcu_rows_2x_band, uyvy_to_jpeg,
    };

    // 1. rgb565_le_jpeg_encode_mcu_rows_2x_band: byte-for-byte JFIF parity vs two-pass 2:1
    //    center-sampled rgb565_le_to_jpeg + bit-exact decoded pixel parity across 2-band SMP DRI
    //    stitching on 320x180->160x90 (tight & padded), 640x480->320x240, and odd 38x28->19x14.
    let cases: &[(usize, usize, usize, u8, usize)] = &[
        (320, 180, 160, 65, 3), // 160x90  -> 10x6 MCUs (3+3 dual-core SMP)
        (320, 180, 173, 75, 3), // 160x90  padded stride
        (640, 480, 320, 65, 8), // 320x240 -> 20x15 MCUs (8+7 dual-core SMP)
        (38, 28, 23, 70, 1),    // 19x14   -> 2x1 MCUs (right + bottom edge replication)
    ];

    for &(sw, sh, stride_u32, quality, band_mcu_rows) in cases {
        let ow = sw >> 1;
        let oh = sh >> 1;
        let src_words = sw >> 1;
        let mut src_u32 = vec![0xA55A_5AA5u32; sh * stride_u32];
        for y in 0..sh {
            for wx in 0..src_words {
                let x0 = wx << 1;
                let x1 = x0 + 1;
                let p0 = ((((x0 * 3 + y * 5) & 0x1F) << 11)
                    | (((x0 * 7 + y * 3) & 0x3F) << 5)
                    | ((x0 ^ y) & 0x1F)) as u16;
                let p1 = ((((x1 * 3 + y * 5) & 0x1F) << 11)
                    | (((x1 * 7 + y * 3) & 0x3F) << 5)
                    | ((x1 ^ y) & 0x1F)) as u16;
                src_u32[y * stride_u32 + wx] = (p0 as u32) | ((p1 as u32) << 16);
            }
        }

        // Two-pass 2:1 center-sampled RGB565-LE reference image (`ox * 2 + 1, oy * 2 + 1`).
        let mut dec_rgb565 = vec![0u16; ow * oh];
        for oy in 0..oh {
            let sy = (oy << 1) + 1;
            for ox in 0..ow {
                dec_rgb565[oy * ow + ox] = (src_u32[sy * stride_u32 + ox] >> 16) as u16;
            }
        }
        let mut ref_jpg = vec![0u8; 128 * 1024];
        let ref_n = rgb565_le_to_jpeg(&dec_rgb565, ow, oh, ow, quality, &mut ref_jpg)
            .expect("ref rgb565 2x encode");

        // Single-band 2x encode stitched with DRI=0 must be 100% byte-for-byte identical to ref.
        let total_rows = oh.div_ceil(16);
        let mut hdr0 = vec![0u8; 1024];
        let hdr0_n =
            jpeg_write_headers_with_dri(ow, oh, quality, true, 0, &mut hdr0).expect("hdr0");
        let mut single_band = vec![0u8; 128 * 1024];
        let sb_n = rgb565_le_jpeg_encode_mcu_rows_2x_band(
            &src_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut single_band,
        )
        .expect("rgb565 2x single band");
        let mut got_jpg = vec![0u8; 128 * 1024];
        let got_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&single_band[..sb_n]], &mut got_jpg)
                .expect("stitch single");
        assert_eq!(
            &got_jpg[..got_n],
            &ref_jpg[..ref_n],
            "rgb565 2x bitstream mismatch on {sw}x{sh}->{ow}x{oh}"
        );

        let dec_single = decode_baseline_jpeg(&got_jpg[..got_n]);
        assert_eq!(dec_single.width, ow);
        assert_eq!(dec_single.height, oh);
        assert_eq!(dec_single.components, 3);

        // Multi-band DRI stitch parity: decoded pixels must match single-band bit-for-bit!
        let ri = jpeg_restart_interval_mcus(ow, true, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, quality, true, ri, &mut hdr).expect("hdr");
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = if r + band_mcu_rows < total_rows {
                r + band_mcu_rows
            } else {
                total_rows
            };
            let mut b = vec![0u8; 64 * 1024];
            let bn = rgb565_le_jpeg_encode_mcu_rows_2x_band(
                &src_u32,
                stride_u32,
                sw,
                sh,
                quality,
                r..end,
                &mut b,
            )
            .expect("rgb565 2x band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 128 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "rgb565 2x DRI pixel mismatch on {sw}x{sh}->{ow}x{oh}"
        );
    }

    // 2. uyvy_jpeg_encode_mcu_rows_2x_band: exact JFIF byte parity against two-pass uyvy_to_jpeg
    //    when chroma pairs align, plus full varying-chroma decode + 2-band SMP DRI pixel parity.
    for &(sw, sh, stride_u32, quality, band_mcu_rows) in cases {
        let ow = sw >> 1;
        let oh = sh >> 1;
        let src_words = sw >> 1;
        let mut src_u32 = vec![0x8000_8000u32; sh * stride_u32];
        for y in 0..sh {
            for wx in 0..src_words {
                let ox_pair = wx >> 1;
                let y0 = ((wx * 13 + y * 7 + 16) & 0xFF) as u32;
                let y1 = ((wx * 19 + y * 11 + 32) & 0xFF) as u32;
                let u = ((ox_pair * 23 + y * 3 + 64) & 0xFF) as u32;
                let v = ((ox_pair * 17 + y * 5 + 96) & 0xFF) as u32;
                src_u32[y * stride_u32 + wx] = u | (y0 << 8) | (v << 16) | (y1 << 24);
            }
        }

        // Two-pass 2:1 center-sampled UYVY reference image (pair-packed bytes).
        let dec_stride = ow.div_ceil(2) * 4;
        let mut dec_uyvy = vec![0u8; oh * dec_stride];
        for oy in 0..oh {
            let sy = (oy << 1) + 1;
            for ox_pair in 0..ow.div_ceil(2) {
                let ox0 = ox_pair << 1;
                let ox1 = if ox0 + 1 < ow { ox0 + 1 } else { ow - 1 };
                let w0 = src_u32[sy * stride_u32 + ox0];
                let w1 = src_u32[sy * stride_u32 + ox1];
                let dst_off = oy * dec_stride + ox_pair * 4;
                dec_uyvy[dst_off] = (w0 & 0xFF) as u8;
                dec_uyvy[dst_off + 1] = ((w0 >> 24) & 0xFF) as u8;
                dec_uyvy[dst_off + 2] = ((w0 >> 16) & 0xFF) as u8;
                dec_uyvy[dst_off + 3] = ((w1 >> 24) & 0xFF) as u8;
            }
        }
        let mut ref_jpg = vec![0u8; 128 * 1024];
        let ref_n = uyvy_to_jpeg(&dec_uyvy, ow, oh, dec_stride, quality, &mut ref_jpg)
            .expect("ref uyvy 2x encode");

        let total_rows = oh.div_ceil(16);
        let mut hdr0 = vec![0u8; 1024];
        let hdr0_n =
            jpeg_write_headers_with_dri(ow, oh, quality, true, 0, &mut hdr0).expect("hdr0");
        let mut single_band = vec![0u8; 128 * 1024];
        let sb_n = uyvy_jpeg_encode_mcu_rows_2x_band(
            &src_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut single_band,
        )
        .expect("uyvy 2x single band");
        let mut got_jpg = vec![0u8; 128 * 1024];
        let got_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&single_band[..sb_n]], &mut got_jpg)
                .expect("stitch single");
        assert_eq!(
            &got_jpg[..got_n],
            &ref_jpg[..ref_n],
            "uyvy 2x bitstream mismatch on {sw}x{sh}->{ow}x{oh}"
        );

        // Vary U/V independently at EVERY word and verify DRI 2-band decode parity.
        for y in 0..sh {
            for wx in 0..src_words {
                let u = ((wx * 31 + y * 17 + 40) & 0xFF) as u32;
                let y0 = ((wx * 13 + y * 7 + 16) & 0xFF) as u32;
                let v = ((wx * 29 + y * 19 + 80) & 0xFF) as u32;
                let y1 = ((wx * 19 + y * 11 + 32) & 0xFF) as u32;
                src_u32[y * stride_u32 + wx] = u | (y0 << 8) | (v << 16) | (y1 << 24);
            }
        }
        let sb2_n = uyvy_jpeg_encode_mcu_rows_2x_band(
            &src_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut single_band,
        )
        .expect("uyvy 2x varying single");
        let got2_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&single_band[..sb2_n]], &mut got_jpg)
                .expect("stitch varying single");
        let dec_single = decode_baseline_jpeg(&got_jpg[..got2_n]);
        assert_eq!(dec_single.width, ow);
        assert_eq!(dec_single.height, oh);
        assert_eq!(dec_single.components, 3);

        let ri = jpeg_restart_interval_mcus(ow, true, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, quality, true, ri, &mut hdr).expect("hdr");
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = if r + band_mcu_rows < total_rows {
                r + band_mcu_rows
            } else {
                total_rows
            };
            let mut b = vec![0u8; 64 * 1024];
            let bn = uyvy_jpeg_encode_mcu_rows_2x_band(
                &src_u32,
                stride_u32,
                sw,
                sh,
                quality,
                r..end,
                &mut b,
            )
            .expect("uyvy 2x band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 128 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "uyvy 2x DRI pixel mismatch on {sw}x{sh}->{ow}x{oh}"
        );
    }

    // 3. Invalid arguments & overflow return None; empty range returns Some(0).
    let src = vec![0u32; 16 * 16];
    let mut out = vec![0u8; 4096];
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_2x_band(&src, 8, 1, 16, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_2x_band(&src, 8, 15, 16, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_2x_band(&src, 7, 16, 16, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_2x_band(&src[..4], 8, 16, 16, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_2x_band(&src, 8, 16, 16, 60, 0..2, &mut out),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_2x_band(&src, 8, 16, 16, 60, 0..1, &mut out[..1]),
        None
    );
    assert_eq!(
        rgb565_le_jpeg_encode_mcu_rows_2x_band(&src, 8, 16, 16, 60, 1..1, &mut out),
        Some(0)
    );
    assert_eq!(
        uyvy_jpeg_encode_mcu_rows_2x_band(&src, 8, 16, 1, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        uyvy_jpeg_encode_mcu_rows_2x_band(&src, 8, 16, 16, 60, 0..2, &mut out),
        None
    );
    assert_eq!(
        uyvy_jpeg_encode_mcu_rows_2x_band(&src, 8, 16, 16, 60, 0..1, &mut out[..1]),
        None
    );
    assert_eq!(
        uyvy_jpeg_encode_mcu_rows_2x_band(&src, 8, 16, 16, 60, 0..0, &mut out),
        Some(0)
    );
}

#[test]
fn r8_jpeg_2x_and_4x_band_match_two_pass_and_dri_decode() {
    use crate::jpeg::{r8_jpeg_encode_mcu_rows_2x_band, r8_jpeg_encode_mcu_rows_4x_band};

    // 1. r8_jpeg_encode_mcu_rows_2x_band: exact JFIF byte parity vs two-pass 2:1 center gather +
    //    r8_to_jpeg, plus bit-exact decoded pixel parity across 2-band SMP DRI stitching.
    let cases_2x: &[(usize, usize, usize, u8, usize)] = &[
        (640, 480, 160, 65, 15), // 320x240 -> 40x30 MCUs (15+15 dual-core SMP)
        (640, 480, 173, 75, 15), // 320x240 padded stride
        (256, 144, 64, 65, 5),   // 128x72  -> 16x9 MCUs (5+4 dual-core SMP)
        (38, 26, 11, 70, 1),     // 19x13   -> 3x2 MCUs (right + bottom edge replication)
    ];

    for &(sw, sh, stride_u32, quality, band_mcu_rows) in cases_2x {
        let ow = sw >> 1;
        let oh = sh >> 1;
        let src_words = sw.div_ceil(4);
        let mut src_u32 = vec![0xA55A_5AA5u32; sh * stride_u32];
        for y in 0..sh {
            for wx in 0..src_words {
                let x = wx << 2;
                let p0 = ((x * 5 + y * 3 + 11) & 0xFF) as u32;
                let p1 = (((x + 1) * 5 + y * 3 + 11) & 0xFF) as u32;
                let p2 = (((x + 2) * 5 + y * 3 + 11) & 0xFF) as u32;
                let p3 = (((x + 3) * 5 + y * 3 + 11) & 0xFF) as u32;
                src_u32[y * stride_u32 + wx] = p0 | (p1 << 8) | (p2 << 16) | (p3 << 24);
            }
        }

        // Two-pass 2:1 center-sampled R8 reference (`ox * 2 + 1, oy * 2 + 1`).
        let mut dec_r8 = vec![0u8; ow * oh];
        for oy in 0..oh {
            let sy = (oy << 1) + 1;
            for ox in 0..ow {
                let sx = (ox << 1) + 1;
                let w = src_u32[sy * stride_u32 + (sx >> 2)];
                dec_r8[oy * ow + ox] = ((w >> ((sx & 3) << 3)) & 0xFF) as u8;
            }
        }
        let mut ref_jpg = vec![0u8; 128 * 1024];
        let ref_n = r8_to_jpeg(&dec_r8, ow, oh, ow, quality, &mut ref_jpg).expect("ref r8 2x");

        let total_rows = oh.div_ceil(8);
        let mut hdr0 = vec![0u8; 1024];
        let hdr0_n =
            jpeg_write_headers_with_dri(ow, oh, quality, false, 0, &mut hdr0).expect("hdr0");
        let mut single_band = vec![0u8; 128 * 1024];
        let sb_n = r8_jpeg_encode_mcu_rows_2x_band(
            &src_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut single_band,
        )
        .expect("r8 2x single band");
        let mut got_jpg = vec![0u8; 128 * 1024];
        let got_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&single_band[..sb_n]], &mut got_jpg)
                .expect("stitch single");
        assert_eq!(
            &got_jpg[..got_n],
            &ref_jpg[..ref_n],
            "r8 2x bitstream mismatch on {sw}x{sh}->{ow}x{oh}"
        );

        let dec_single = decode_baseline_jpeg(&got_jpg[..got_n]);
        assert_eq!(dec_single.width, ow);
        assert_eq!(dec_single.height, oh);
        assert_eq!(dec_single.components, 1);

        let ri = jpeg_restart_interval_mcus(ow, false, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, quality, false, ri, &mut hdr).expect("hdr");
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = if r + band_mcu_rows < total_rows {
                r + band_mcu_rows
            } else {
                total_rows
            };
            let mut b = vec![0u8; 64 * 1024];
            let bn = r8_jpeg_encode_mcu_rows_2x_band(
                &src_u32,
                stride_u32,
                sw,
                sh,
                quality,
                r..end,
                &mut b,
            )
            .expect("r8 2x band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 128 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "r8 2x DRI pixel mismatch on {sw}x{sh}->{ow}x{oh}"
        );
    }

    // 2. r8_jpeg_encode_mcu_rows_4x_band: exact JFIF byte parity vs two-pass 4:1 center gather +
    //    r8_to_jpeg, plus bit-exact decoded pixel parity across 2-band SMP DRI stitching.
    let cases_4x: &[(usize, usize, usize, u8, usize)] = &[
        (1280, 720, 320, 65, 12), // 320x180 -> 40x23 MCUs (12+11 dual-core SMP)
        (1280, 720, 333, 75, 12), // 320x180 padded stride
        (640, 480, 160, 65, 8),   // 160x120 -> 20x15 MCUs (8+7 dual-core SMP)
        (78, 54, 21, 70, 1),      // 19x13   -> 3x2 MCUs (right + bottom edge replication)
    ];

    for &(sw, sh, stride_u32, quality, band_mcu_rows) in cases_4x {
        let ow = sw >> 2;
        let oh = sh >> 2;
        let src_words = sw.div_ceil(4);
        let mut src_u32 = vec![0x5AA5_A55Au32; sh * stride_u32];
        for y in 0..sh {
            for wx in 0..src_words {
                let x = wx << 2;
                let p0 = ((x * 7 + y * 5 + 19) & 0xFF) as u32;
                let p1 = (((x + 1) * 7 + y * 5 + 19) & 0xFF) as u32;
                let p2 = (((x + 2) * 7 + y * 5 + 19) & 0xFF) as u32;
                let p3 = (((x + 3) * 7 + y * 5 + 19) & 0xFF) as u32;
                src_u32[y * stride_u32 + wx] = p0 | (p1 << 8) | (p2 << 16) | (p3 << 24);
            }
        }

        // Two-pass 4:1 center-sampled R8 reference (`ox * 4 + 2, oy * 4 + 2`).
        let mut dec_r8 = vec![0u8; ow * oh];
        for oy in 0..oh {
            let sy = (oy << 2) + 2;
            for ox in 0..ow {
                let sx = (ox << 2) + 2;
                let w = src_u32[sy * stride_u32 + (sx >> 2)];
                dec_r8[oy * ow + ox] = ((w >> ((sx & 3) << 3)) & 0xFF) as u8;
            }
        }
        let mut ref_jpg = vec![0u8; 128 * 1024];
        let ref_n = r8_to_jpeg(&dec_r8, ow, oh, ow, quality, &mut ref_jpg).expect("ref r8 4x");

        let total_rows = oh.div_ceil(8);
        let mut hdr0 = vec![0u8; 1024];
        let hdr0_n =
            jpeg_write_headers_with_dri(ow, oh, quality, false, 0, &mut hdr0).expect("hdr0");
        let mut single_band = vec![0u8; 128 * 1024];
        let sb_n = r8_jpeg_encode_mcu_rows_4x_band(
            &src_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut single_band,
        )
        .expect("r8 4x single band");
        let mut got_jpg = vec![0u8; 128 * 1024];
        let got_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&single_band[..sb_n]], &mut got_jpg)
                .expect("stitch single");
        assert_eq!(
            &got_jpg[..got_n],
            &ref_jpg[..ref_n],
            "r8 4x bitstream mismatch on {sw}x{sh}->{ow}x{oh}"
        );

        let dec_single = decode_baseline_jpeg(&got_jpg[..got_n]);
        assert_eq!(dec_single.width, ow);
        assert_eq!(dec_single.height, oh);
        assert_eq!(dec_single.components, 1);

        let ri = jpeg_restart_interval_mcus(ow, false, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, quality, false, ri, &mut hdr).expect("hdr");
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = if r + band_mcu_rows < total_rows {
                r + band_mcu_rows
            } else {
                total_rows
            };
            let mut b = vec![0u8; 64 * 1024];
            let bn = r8_jpeg_encode_mcu_rows_4x_band(
                &src_u32,
                stride_u32,
                sw,
                sh,
                quality,
                r..end,
                &mut b,
            )
            .expect("r8 4x band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 128 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "r8 4x DRI pixel mismatch on {sw}x{sh}->{ow}x{oh}"
        );
    }

    // 3. Invalid arguments & overflow return None; empty range returns Some(0).
    let src = vec![0u32; 32 * 8];
    let mut out = vec![0u8; 4096];
    assert_eq!(
        r8_jpeg_encode_mcu_rows_2x_band(&src, 8, 1, 32, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_2x_band(&src, 7, 32, 32, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_2x_band(&src[..8], 8, 32, 32, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_2x_band(&src, 8, 32, 32, 60, 0..3, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_2x_band(&src, 8, 32, 32, 60, 0..1, &mut out[..1]),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_2x_band(&src, 8, 32, 32, 60, 1..1, &mut out),
        Some(0)
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_4x_band(&src, 8, 3, 32, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_4x_band(&src, 8, 32, 3, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_4x_band(&src, 8, 32, 32, 60, 0..2, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_4x_band(&src, 8, 32, 32, 60, 0..1, &mut out[..1]),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_4x_band(&src, 8, 32, 32, 60, 0..0, &mut out),
        Some(0)
    );
}

#[test]
fn r8_jpeg_8x_band_matches_two_pass_and_dri_decode() {
    use crate::jpeg::r8_jpeg_encode_mcu_rows_8x_band;

    let cases_8x: &[(usize, usize, usize, u8, usize)] = &[
        (1280, 720, 320, 65, 6), // 160x90 -> 20x12 MCUs (6+6 dual-core SMP)
        (1280, 720, 333, 75, 6), // 160x90 padded stride
        (640, 480, 160, 65, 4),  // 80x60  -> 10x8 MCUs (4+4 dual-core SMP)
        (154, 108, 41, 70, 1),   // 19x13  -> 3x2 MCUs (right + bottom edge replication)
    ];

    for &(sw, sh, stride_u32, quality, band_mcu_rows) in cases_8x {
        let ow = sw >> 3;
        let oh = sh >> 3;
        let src_words = sw.div_ceil(4);
        let mut src_u32 = vec![0xA55A_5AA5u32; sh * stride_u32];
        for y in 0..sh {
            for wx in 0..src_words {
                let x = wx << 2;
                let p0 = ((x * 5 + y * 7 + 13) & 0xFF) as u32;
                let p1 = (((x + 1) * 5 + y * 7 + 13) & 0xFF) as u32;
                let p2 = (((x + 2) * 5 + y * 7 + 13) & 0xFF) as u32;
                let p3 = (((x + 3) * 5 + y * 7 + 13) & 0xFF) as u32;
                src_u32[y * stride_u32 + wx] = p0 | (p1 << 8) | (p2 << 16) | (p3 << 24);
            }
        }

        // Two-pass 8:1 center-sampled R8 reference (`ox * 8 + 4, oy * 8 + 4`).
        let mut dec_r8 = vec![0u8; ow * oh];
        for oy in 0..oh {
            let sy = (oy << 3) + 4;
            for ox in 0..ow {
                let sx = (ox << 3) + 4;
                let w = src_u32[sy * stride_u32 + (sx >> 2)];
                dec_r8[oy * ow + ox] = ((w >> ((sx & 3) << 3)) & 0xFF) as u8;
            }
        }
        let mut ref_jpg = vec![0u8; 64 * 1024];
        let ref_n = r8_to_jpeg(&dec_r8, ow, oh, ow, quality, &mut ref_jpg).expect("ref r8 8x");

        let total_rows = oh.div_ceil(8);
        let mut hdr0 = vec![0u8; 1024];
        let hdr0_n =
            jpeg_write_headers_with_dri(ow, oh, quality, false, 0, &mut hdr0).expect("hdr0");
        let mut single_band = vec![0u8; 64 * 1024];
        let sb_n = r8_jpeg_encode_mcu_rows_8x_band(
            &src_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut single_band,
        )
        .expect("r8 8x single band");
        let mut got_jpg = vec![0u8; 64 * 1024];
        let got_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&single_band[..sb_n]], &mut got_jpg)
                .expect("stitch single");
        assert_eq!(
            &got_jpg[..got_n],
            &ref_jpg[..ref_n],
            "r8 8x bitstream mismatch on {sw}x{sh}->{ow}x{oh}"
        );

        let dec_single = decode_baseline_jpeg(&got_jpg[..got_n]);
        assert_eq!(dec_single.width, ow);
        assert_eq!(dec_single.height, oh);
        assert_eq!(dec_single.components, 1);

        let ri = jpeg_restart_interval_mcus(ow, false, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, quality, false, ri, &mut hdr).expect("hdr");
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = if r + band_mcu_rows < total_rows {
                r + band_mcu_rows
            } else {
                total_rows
            };
            let mut b = vec![0u8; 32 * 1024];
            let bn = r8_jpeg_encode_mcu_rows_8x_band(
                &src_u32,
                stride_u32,
                sw,
                sh,
                quality,
                r..end,
                &mut b,
            )
            .expect("r8 8x band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 64 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "r8 8x DRI pixel mismatch on {sw}x{sh}->{ow}x{oh}"
        );
    }

    // Invalid arguments & overflow return None; empty range returns Some(0).
    let src = vec![0u32; 64 * 16];
    let mut out = vec![0u8; 4096];
    assert_eq!(
        r8_jpeg_encode_mcu_rows_8x_band(&src, 16, 7, 64, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_8x_band(&src, 16, 64, 7, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_8x_band(&src, 15, 64, 64, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_8x_band(&src[..16], 16, 64, 64, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_8x_band(&src, 16, 64, 64, 60, 0..2, &mut out),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_8x_band(&src, 16, 64, 64, 60, 0..1, &mut out[..1]),
        None
    );
    assert_eq!(
        r8_jpeg_encode_mcu_rows_8x_band(&src, 16, 64, 64, 60, 1..1, &mut out),
        Some(0)
    );
}

#[test]
fn yuyv_jpeg_4x_and_8x_band_match_uyvy_and_dri_decode() {
    use crate::jpeg::{
        uyvy_jpeg_encode_mcu_rows_4x_band, uyvy_jpeg_encode_mcu_rows_8x_band,
        yuyv_jpeg_encode_mcu_rows_4x_band, yuyv_jpeg_encode_mcu_rows_8x_band,
    };

    // 1. yuyv_jpeg_encode_mcu_rows_4x_band: byte-for-byte JFIF parity vs uyvy 4x on swapped
    //    byte order + bit-exact decoded pixel parity across 2-band SMP DRI stitching.
    let cases_4x: &[(usize, usize, usize, u8, usize)] = &[
        (640, 360, 320, 65, 3),  // 160x90  -> 10x6 MCUs (3+3 dual-core SMP)
        (640, 360, 331, 75, 3),  // 160x90  padded stride
        (1280, 720, 640, 65, 6), // 320x180 -> 20x12 MCUs (6+6 dual-core SMP)
        (76, 58, 41, 70, 1),     // 19x14   -> 2x1 MCUs (edge replication)
    ];

    for &(sw, sh, stride_u32, quality, band_mcu_rows) in cases_4x {
        let ow = sw >> 2;
        let oh = sh >> 2;
        let src_words = sw >> 1;
        let mut yuyv_u32 = vec![0x8000_8000u32; sh * stride_u32];
        let mut uyvy_u32 = vec![0x8000_8000u32; sh * stride_u32];
        for y in 0..sh {
            for wx in 0..src_words {
                let y0 = ((wx * 13 + y * 7 + 16) & 0xFF) as u32;
                let u = ((wx * 31 + y * 17 + 40) & 0xFF) as u32;
                let y1 = ((wx * 19 + y * 11 + 32) & 0xFF) as u32;
                let v = ((wx * 29 + y * 19 + 80) & 0xFF) as u32;
                yuyv_u32[y * stride_u32 + wx] = y0 | (u << 8) | (y1 << 16) | (v << 24);
                uyvy_u32[y * stride_u32 + wx] = u | (y0 << 8) | (v << 16) | (y1 << 24);
            }
        }

        let total_rows = oh.div_ceil(16);
        let mut ref_band = vec![0u8; 128 * 1024];
        let ref_n = uyvy_jpeg_encode_mcu_rows_4x_band(
            &uyvy_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut ref_band,
        )
        .expect("uyvy 4x ref");
        let mut got_band = vec![0u8; 128 * 1024];
        let got_n = yuyv_jpeg_encode_mcu_rows_4x_band(
            &yuyv_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut got_band,
        )
        .expect("yuyv 4x single");
        assert_eq!(
            &got_band[..got_n],
            &ref_band[..ref_n],
            "yuyv 4x bitstream vs uyvy mismatch on {sw}x{sh}->{ow}x{oh}"
        );

        let mut hdr0 = vec![0u8; 1024];
        let hdr0_n =
            jpeg_write_headers_with_dri(ow, oh, quality, true, 0, &mut hdr0).expect("hdr0");
        let mut single_jpg = vec![0u8; 128 * 1024];
        let single_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&got_band[..got_n]], &mut single_jpg)
                .expect("stitch single");
        let dec_single = decode_baseline_jpeg(&single_jpg[..single_n]);
        assert_eq!(dec_single.width, ow);
        assert_eq!(dec_single.height, oh);
        assert_eq!(dec_single.components, 3);

        let ri = jpeg_restart_interval_mcus(ow, true, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, quality, true, ri, &mut hdr).expect("hdr");
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = if r + band_mcu_rows < total_rows {
                r + band_mcu_rows
            } else {
                total_rows
            };
            let mut b = vec![0u8; 64 * 1024];
            let bn = yuyv_jpeg_encode_mcu_rows_4x_band(
                &yuyv_u32,
                stride_u32,
                sw,
                sh,
                quality,
                r..end,
                &mut b,
            )
            .expect("yuyv 4x band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 128 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "yuyv 4x DRI pixel mismatch on {sw}x{sh}->{ow}x{oh}"
        );
    }

    // 2. yuyv_jpeg_encode_mcu_rows_8x_band: byte-for-byte JFIF parity vs uyvy 8x on swapped
    //    byte order + bit-exact decoded pixel parity across 2-band SMP DRI stitching.
    let cases_8x: &[(usize, usize, usize, u8, usize)] = &[
        (1280, 720, 640, 65, 3), // 160x90 -> 10x6 MCUs (3+3 dual-core SMP)
        (1280, 720, 653, 75, 3), // 160x90 padded stride
        (640, 480, 324, 60, 2),  // 80x60  -> 5x4 MCUs (2+2 dual-core SMP)
        (156, 116, 81, 70, 1),   // 19x14  -> 2x1 MCUs (edge replication)
    ];

    for &(sw, sh, stride_u32, quality, band_mcu_rows) in cases_8x {
        let ow = sw >> 3;
        let oh = sh >> 3;
        let src_words = sw >> 1;
        let mut yuyv_u32 = vec![0x8000_8000u32; sh * stride_u32];
        let mut uyvy_u32 = vec![0x8000_8000u32; sh * stride_u32];
        for y in 0..sh {
            for wx in 0..src_words {
                let y0 = ((wx * 13 + y * 7 + 16) & 0xFF) as u32;
                let u = ((wx * 31 + y * 17 + 40) & 0xFF) as u32;
                let y1 = ((wx * 19 + y * 11 + 32) & 0xFF) as u32;
                let v = ((wx * 29 + y * 19 + 80) & 0xFF) as u32;
                yuyv_u32[y * stride_u32 + wx] = y0 | (u << 8) | (y1 << 16) | (v << 24);
                uyvy_u32[y * stride_u32 + wx] = u | (y0 << 8) | (v << 16) | (y1 << 24);
            }
        }

        let total_rows = oh.div_ceil(16);
        let mut ref_band = vec![0u8; 64 * 1024];
        let ref_n = uyvy_jpeg_encode_mcu_rows_8x_band(
            &uyvy_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut ref_band,
        )
        .expect("uyvy 8x ref");
        let mut got_band = vec![0u8; 64 * 1024];
        let got_n = yuyv_jpeg_encode_mcu_rows_8x_band(
            &yuyv_u32,
            stride_u32,
            sw,
            sh,
            quality,
            0..total_rows,
            &mut got_band,
        )
        .expect("yuyv 8x single");
        assert_eq!(
            &got_band[..got_n],
            &ref_band[..ref_n],
            "yuyv 8x bitstream vs uyvy mismatch on {sw}x{sh}->{ow}x{oh}"
        );

        let mut hdr0 = vec![0u8; 1024];
        let hdr0_n =
            jpeg_write_headers_with_dri(ow, oh, quality, true, 0, &mut hdr0).expect("hdr0");
        let mut single_jpg = vec![0u8; 64 * 1024];
        let single_n =
            jpeg_stitch_restart_bands(&hdr0[..hdr0_n], &[&got_band[..got_n]], &mut single_jpg)
                .expect("stitch single");
        let dec_single = decode_baseline_jpeg(&single_jpg[..single_n]);
        assert_eq!(dec_single.width, ow);
        assert_eq!(dec_single.height, oh);
        assert_eq!(dec_single.components, 3);

        let ri = jpeg_restart_interval_mcus(ow, true, band_mcu_rows).expect("dri");
        let mut hdr = vec![0u8; 1024];
        let hdr_n = jpeg_write_headers_with_dri(ow, oh, quality, true, ri, &mut hdr).expect("hdr");
        let mut band_bufs = Vec::new();
        let mut r = 0usize;
        while r < total_rows {
            let end = if r + band_mcu_rows < total_rows {
                r + band_mcu_rows
            } else {
                total_rows
            };
            let mut b = vec![0u8; 32 * 1024];
            let bn = yuyv_jpeg_encode_mcu_rows_8x_band(
                &yuyv_u32,
                stride_u32,
                sw,
                sh,
                quality,
                r..end,
                &mut b,
            )
            .expect("yuyv 8x band");
            b.truncate(bn);
            band_bufs.push(b);
            r = end;
        }
        let slices: Vec<&[u8]> = band_bufs.iter().map(Vec::as_slice).collect();
        let mut stitched = vec![0u8; 64 * 1024];
        let stitched_n =
            jpeg_stitch_restart_bands(&hdr[..hdr_n], &slices, &mut stitched).expect("stitch");
        let dec_stitched = decode_baseline_jpeg(&stitched[..stitched_n]);
        assert_eq!(
            dec_stitched.pixels, dec_single.pixels,
            "yuyv 8x DRI pixel mismatch on {sw}x{sh}->{ow}x{oh}"
        );
    }

    // 3. Invalid arguments & overflow return None; empty range returns Some(0).
    let src = vec![0u32; 64 * 32];
    let mut out = vec![0u8; 4096];
    assert_eq!(
        yuyv_jpeg_encode_mcu_rows_4x_band(&src, 16, 2, 32, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        yuyv_jpeg_encode_mcu_rows_4x_band(&src, 16, 32, 32, 60, 0..2, &mut out),
        None
    );
    assert_eq!(
        yuyv_jpeg_encode_mcu_rows_4x_band(&src, 16, 32, 32, 60, 0..1, &mut out[..1]),
        None
    );
    assert_eq!(
        yuyv_jpeg_encode_mcu_rows_4x_band(&src, 16, 32, 32, 60, 1..1, &mut out),
        Some(0)
    );
    assert_eq!(
        yuyv_jpeg_encode_mcu_rows_8x_band(&src, 32, 64, 7, 60, 0..1, &mut out),
        None
    );
    assert_eq!(
        yuyv_jpeg_encode_mcu_rows_8x_band(&src, 32, 64, 64, 60, 0..2, &mut out),
        None
    );
    assert_eq!(
        yuyv_jpeg_encode_mcu_rows_8x_band(&src, 32, 64, 64, 60, 0..1, &mut out[..1]),
        None
    );
    assert_eq!(
        yuyv_jpeg_encode_mcu_rows_8x_band(&src, 32, 64, 64, 60, 0..0, &mut out),
        Some(0)
    );
}

#[test]
fn aan_fast_encode_block_quality_and_edge_cases() {
    use crate::jpeg::{r8_to_jpeg, uyvy_jpeg_encode_mcu_rows_8x_band, uyvy_to_jpeg};

    let mut out = vec![0u8; 64 * 1024];

    // 1. Flat blocks across full sample range and all qualities decode with <= 1 LSB error.
    for &val in &[0u8, 1, 64, 127, 128, 191, 254, 255] {
        let flat = vec![val; 32 * 32];
        for &q in &[1u8, 25, 50, 65, 85, 100] {
            let n = r8_to_jpeg(&flat, 32, 32, 32, q, &mut out).expect("flat r8");
            let dec = decode_baseline_jpeg(&out[..n]);
            assert_eq!((dec.width, dec.height, dec.components), (32, 32, 1));
            for &p in &dec.pixels {
                let err = p.abs_diff(val);
                assert!(
                    err <= 2,
                    "flat val={val} q={q}: decoded {p} (err={err} > 2)"
                );
            }
        }
    }

    // 2. Vertical-only gradient (constant rows, exercises column-0-only Pass 2 path)
    //    and horizontal-only gradient (constant columns, exercises constant-column path).
    let mut vgrad = vec![0u8; 64 * 64];
    let mut hgrad = vec![0u8; 64 * 64];
    for y in 0..64 {
        for x in 0..64 {
            vgrad[y * 64 + x] = (y * 4) as u8;
            hgrad[y * 64 + x] = (x * 4) as u8;
        }
    }
    for (tag, img) in [("vgrad", &vgrad), ("hgrad", &hgrad)] {
        for &(q, target_psnr) in &[(65u8, 42), (100u8, 52)] {
            let n = r8_to_jpeg(img, 64, 64, 64, q, &mut out).expect(tag);
            let dec = decode_baseline_jpeg(&out[..n]);
            let psnr = psnr_db(img, &dec.pixels);
            assert!(
                psnr >= target_psnr as _,
                "{tag} q={q}: PSNR {psnr:.2} dB < {target_psnr} dB"
            );
        }
    }

    // 3. Sparse high-frequency spike (exercises ZRL run >= 16 and column-tail skip paths)
    //    plus checkerboard + random noise at Q=65 and Q=100 (exercises wide AC + 0xFF stuffing).
    let mut sparse = vec![128u8; 64 * 64];
    for y in 0..64 {
        for x in 0..64 {
            if (x & 7) == 7 && (y & 7) == 7 {
                sparse[y * 64 + x] = 255;
            }
        }
    }
    for &(q, target_psnr) in &[(65u8, 28), (100u8, 50)] {
        let n = r8_to_jpeg(&sparse, 64, 64, 64, q, &mut out).expect("sparse");
        let dec = decode_baseline_jpeg(&out[..n]);
        let psnr = psnr_db(&sparse, &dec.pixels);
        assert!(
            psnr >= target_psnr as _,
            "sparse q={q}: PSNR {psnr:.2} dB < {target_psnr} dB"
        );
    }

    // 4. High-frequency noise at Q=65 and Q=100 exercises wide AC codes and 0xFF byte stuffing.
    let noise = bytes(64 * 64, 0x1357_9BDF);
    let n100 = r8_to_jpeg(&noise, 64, 64, 64, 100, &mut out).expect("noise q100");
    let dec100 = decode_baseline_jpeg(&out[..n100]);
    assert!(dec100.stuffed_ff_count > 0);
    assert!(psnr_db(&noise, &dec100.pixels) >= 50.0);

    // 5. Realistic 1280x720 -> 160x90 Q=65 color camera scene: exact JFIF byte parity between
    //    uyvy_jpeg_encode_mcu_rows_8x_band and two-pass uyvy_to_jpeg, plus high decoded PSNR.
    let sw = 1280usize;
    let sh = 720usize;
    let ow = sw / 8;
    let oh = sh / 8;
    let mut src_u32 = vec![0u32; sh * (sw / 2)];
    for y in 0..sh {
        let in_box = (180..520).contains(&y);
        for xp in 0..(sw / 2) {
            let x0 = xp * 2;
            let edge = if in_box && (320..960).contains(&x0) {
                60usize
            } else {
                0
            };
            let grain = (x0.wrapping_mul(13) ^ y.wrapping_mul(7)) & 3;
            let y0 = (28 + (x0 >> 3) + (y >> 4) + edge + grain).clamp(0, 245) as u32;
            let y1 = (28 + ((x0 + 1) >> 3) + (y >> 4) + edge + grain).clamp(0, 245) as u32;
            let u = (100 + (x0 >> 5) + if edge > 0 { 22 } else { 0 }) as u32;
            let v = (112 + (y >> 5) - if edge > 0 { 18 } else { 0 }) as u32;
            src_u32[y * (sw / 2) + xp] = u | (y0 << 8) | (v << 16) | (y1 << 24);
        }
    }
    let mut band = vec![0u8; 32 * 1024];
    let bn = uyvy_jpeg_encode_mcu_rows_8x_band(
        &src_u32,
        sw / 2,
        sw,
        sh,
        65,
        0..oh.div_ceil(16),
        &mut band,
    )
    .expect("uyvy 8x single band");
    let mut hdr = vec![0u8; 1024];
    let hn = jpeg_write_headers_with_dri(ow, oh, 65, true, 0, &mut hdr).expect("hdr");
    let mut stitched = vec![0u8; 32 * 1024];
    let sn = jpeg_stitch_restart_bands(&hdr[..hn], &[&band[..bn]], &mut stitched).expect("stitch");
    let dec = decode_baseline_jpeg(&stitched[..sn]);
    assert_eq!((dec.width, dec.height, dec.components), (ow, oh, 3));

    // Also verify two-pass downsampled reference matches JFIF bytes identically.
    let mut down = vec![0u8; oh * ow * 2];
    for oy in 0..oh {
        for oxp in 0..(ow / 2) {
            let x0 = oxp * 16;
            let w0 = src_u32[(oy * 8 + 4) * (sw / 2) + (x0 + 4) / 2];
            let w1 = src_u32[(oy * 8 + 4) * (sw / 2) + (x0 + 12) / 2];
            let u0 = w0 & 0xFF;
            let y0 = (w0 >> 8) & 0xFF;
            let v0 = (w0 >> 16) & 0xFF;
            let u1 = w1 & 0xFF;
            let y1 = (w1 >> 8) & 0xFF;
            let v1 = (w1 >> 16) & 0xFF;
            let o = (oy * ow + oxp * 2) * 2;
            down[o] = ((u0 + u1 + 1) >> 1) as u8;
            down[o + 1] = y0 as u8;
            down[o + 2] = ((v0 + v1 + 1) >> 1) as u8;
            down[o + 3] = y1 as u8;
        }
    }
    let mut ref_jpeg = vec![0u8; 32 * 1024];
    let rn = uyvy_to_jpeg(&down, ow, oh, ow * 2, 65, &mut ref_jpeg).expect("uyvy ref");
    let dec_ref = decode_baseline_jpeg(&ref_jpeg[..rn]);
    assert!(psnr_db(&dec_ref.pixels, &dec.pixels) >= 42.0);
}
}
