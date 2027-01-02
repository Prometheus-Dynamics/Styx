//! Parser tests: bit reading and NAL splitting on constructed bytes, the
//! parameter sets and an IDR slice header of a stream encoded on a host (one
//! 320x240 IDR frame from a hardware encoder), and that stream's headers
//! truncated and corrupted.

use super::*;
use std::vec::Vec;

/// The fixture: an AUD, VPS, SPS, PPS and one IDR_W_RADL slice, Annex B.
const IDR_STREAM: &[u8] = include_bytes!("fixtures/idr320.h265");

/// Bits from a string of `0` and `1` (spaces ignored), packed MSB first.
fn pack(bits: &str) -> Vec<u8> {
    let bits: Vec<u8> = bits.bytes().filter(|b| *b == b'0' || *b == b'1').collect();
    bits.chunks(8)
        .map(|c| {
            let mut byte = 0u8;
            for (i, b) in c.iter().enumerate() {
                byte |= (b - b'0') << (7 - i);
            }
            byte
        })
        .collect()
}

#[test]
fn the_fixture_splits_into_its_nal_units() {
    let types: Vec<u8> = nal_units(IDR_STREAM).map(|n| n.unit_type).collect();
    assert_eq!(types, [35, 32, 33, 34, 19]);
    let slice = nal_units(IDR_STREAM).last().unwrap();
    assert_eq!(slice.layer_id, 0);
    assert_eq!(slice.temporal_id_plus1, 1);
    // The unit's bytes end where the stream does (no trailing zeros are kept).
    assert_eq!(slice.raw.last(), IDR_STREAM.last());
}

#[test]
fn exp_golomb_codes_decode() {
    let data = pack("1 010 011 00100 00101 0001000");
    let mut r = BitReader::new(&data);
    assert_eq!(r.ue().unwrap(), 0);
    assert_eq!(r.ue().unwrap(), 1);
    assert_eq!(r.ue().unwrap(), 2);
    assert_eq!(r.ue().unwrap(), 3);
    assert_eq!(r.ue().unwrap(), 4);
    assert_eq!(r.ue().unwrap(), 7);

    let data = pack("010 011 00100 00101");
    let mut r = BitReader::new(&data);
    assert_eq!(r.se().unwrap(), 1);
    assert_eq!(r.se().unwrap(), -1);
    assert_eq!(r.se().unwrap(), 2);
    assert_eq!(r.se().unwrap(), -2);
}

#[test]
fn reads_past_the_end_are_truncated() {
    let data = pack("1");
    let mut r = BitReader::new(&data);
    assert_eq!(r.bits(9), Err(Error::Truncated));
    let data = [0u8; 2];
    assert_eq!(BitReader::new(&data).ue(), Err(Error::Truncated));
}

#[test]
fn emulation_prevention_bytes_are_removed_and_indexed() {
    let raw = [0x26, 0x01, 0x00, 0x00, 0x03, 0x01, 0x00, 0x00, 0x03, 0x00];
    let mut out = [0u8; 16];
    let n = unescape(&raw, &mut out).unwrap();
    assert_eq!(&out[..n], [0x26, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00]);
    // RBSP byte 4 (the 0x01 after the escape) is raw byte 5.
    assert_eq!(raw_index(&raw, 4), Some(5));
    assert_eq!(raw_index(&raw, 0), Some(0));
    assert_eq!(raw_index(&raw, 99), None);
    assert_eq!(unescape(&raw, &mut out[..3]), Err(Error::Buffer));
}

#[test]
fn a_four_byte_start_code_does_not_leak_a_zero_into_the_unit() {
    let stream = [
        0, 0, 0, 1, 0x42, 0x01, 0xAA, 0, 0, 0, 1, 0x44, 0x01, 0xBB, 0, 0,
    ];
    let units: Vec<&[u8]> = nal_units(&stream).map(|n| n.raw).collect();
    assert_eq!(units, [&[0x42, 0x01, 0xAA][..], &[0x44, 0x01, 0xBB][..]]);
}

#[test]
fn the_vps_gives_its_identifier_and_sub_layers() {
    let vps = nal_units(IDR_STREAM).find(|n| n.unit_type == 32).unwrap();
    let mut buf = [0u8; 64];
    let n = unescape(vps.raw, &mut buf).unwrap();
    let v = parse_vps(&buf[..n]).unwrap();
    assert_eq!(v.id, 0);
    assert_eq!(v.max_layers_minus1, 0);
    assert_eq!(v.max_sub_layers_minus1, 0);
}

#[test]
fn the_sps_of_the_host_stream_gives_its_size_and_tools() {
    let sps = nal_units(IDR_STREAM).find(|n| n.unit_type == 33).unwrap();
    let mut buf = [0u8; 128];
    let n = unescape(sps.raw, &mut buf).unwrap();
    let s = parse_sps(&buf[..n]).unwrap();
    assert_eq!((s.width, s.height), (320, 240));
    assert_eq!(s.id, 0);
    assert_eq!(s.chroma_format_idc, 1);
    assert_eq!(s.chroma_array_type(), 1);
    assert_eq!((s.bit_depth_luma_minus8, s.bit_depth_chroma_minus8), (0, 0));
    assert_eq!(s.log2_ctb(), 6);
    assert_eq!(s.ctbs(), Some((5, 4)));
    assert!(!s.scaling_list_enabled);
}

#[test]
fn the_pps_of_the_host_stream_is_read_to_its_end() {
    let pps = nal_units(IDR_STREAM).find(|n| n.unit_type == 34).unwrap();
    let mut buf = [0u8; 128];
    let n = unescape(pps.raw, &mut buf).unwrap();
    let p = parse_pps(&buf[..n]).unwrap();
    assert_eq!((p.id, p.sps_id), (0, 0));
    assert!(!p.tiles_enabled);
    assert!(!p.scaling_list_data_present);
}

#[test]
fn the_idr_slice_header_points_at_its_data() {
    let mut sps_buf = [0u8; 128];
    let mut pps_buf = [0u8; 128];
    let mut slice_buf = [0u8; 4096];
    let mut sps = None;
    let mut pps = None;
    let mut slice = None;
    for nal in nal_units(IDR_STREAM) {
        match nal.unit_type {
            33 => {
                let n = unescape(nal.raw, &mut sps_buf).unwrap();
                sps = Some(parse_sps(&sps_buf[..n]).unwrap());
            }
            34 => {
                let n = unescape(nal.raw, &mut pps_buf).unwrap();
                pps = Some(parse_pps(&pps_buf[..n]).unwrap());
            }
            19 => {
                let n = unescape(nal.raw, &mut slice_buf).unwrap();
                slice = Some((nal, n));
            }
            _ => {}
        }
    }
    let (sps, pps) = (sps.unwrap(), pps.unwrap());
    let (nal, n) = slice.unwrap();
    let h = parse_slice_header(&slice_buf[..n], nal.unit_type, &sps, &pps).unwrap();
    assert!(h.first_slice_segment_in_pic);
    assert_eq!(h.pps_id, 0);
    assert_eq!(h.slice_type, SLICE_I);
    assert!(!h.dependent);
    assert_eq!(h.segment_address, 0);
    assert!(
        h.data_offset > 2 && h.data_offset < n,
        "data after the header, inside the unit"
    );
    // The data is the rest of the unit: its bytes are in the raw NAL unit.
    let raw_at = raw_index(nal.raw, h.data_offset).unwrap();
    assert!(raw_at > 0 && raw_at < nal.raw.len());
}

#[test]
fn a_non_vcl_nal_unit_is_refused() {
    let sps = Sps {
        width: 64,
        height: 64,
        ..Sps::default()
    };
    let pps = Pps::default();
    let data = [0u8; 8];
    // Non-VCL unit types (e.g. AUD = 35) are refused as unsupported.
    assert!(matches!(
        parse_slice_header(&data, 35, &sps, &pps),
        Err(Error::Unsupported(_))
    ));
    // VCL TRAIL_R (1) is now accepted by the dispatcher, though zeroed bytes are invalid.
    assert!(parse_slice_header(&data, 1, &sps, &pps).is_err());
}

#[test]
fn an_explicit_short_term_set_reads_its_pictures() {
    // num_negative_pics 2 (011), num_positive_pics 1 (010); negatives -1
    // (ue 0, used 1) and -3 (ue 1, used 0); positive +2 (ue 1, used 1).
    let data = pack("011 010 1 1 010 0 010 1");
    let mut r = BitReader::new(&data);
    let set = parse_st_rps(&mut r, 0, &StRps::default()).unwrap();
    assert_eq!((set.num_negative, set.num_positive), (2, 1));
    assert_eq!(&set.delta_poc_s0[..2], &[-1, -3]);
    assert_eq!(&set.used_s0[..2], &[true, false]);
    assert_eq!(set.delta_poc_s1[0], 2);
    assert!(set.used_s1[0]);
}

#[test]
fn a_predicted_short_term_set_derives_its_pictures() {
    // The previous set is {-1}. This set predicts with deltaRps = -1 and
    // keeps both entries (used flags 1 1): {-1, -2}, no positive pictures.
    let previous = StRps {
        num_negative: 1,
        delta_poc_s0: [-1; 16],
        used_s0: [true; 16],
        ..StRps::default()
    };
    let data = pack("1 1 1 1 1");
    let mut r = BitReader::new(&data);
    let set = parse_st_rps(&mut r, 1, &previous).unwrap();
    assert_eq!((set.num_negative, set.num_positive), (2, 0));
    assert_eq!(&set.delta_poc_s0[..2], &[-1, -2]);
}

/// Parses every unit of `stream` the way a decoder would, keeping the last SPS
/// and PPS; returns how many parses succeeded. Never panics, whatever the input.
fn parse_all(stream: &[u8]) -> usize {
    let mut buf = [0u8; 4096];
    let (mut sps, mut pps) = (None, None);
    let mut ok = 0;
    for nal in nal_units(stream) {
        let Ok(n) = unescape(nal.raw, &mut buf) else {
            continue;
        };
        let rbsp = &buf[..n];
        let parsed = match nal.unit_type {
            32 => parse_vps(rbsp).is_ok(),
            33 => {
                sps = parse_sps(rbsp).ok();
                sps.is_some()
            }
            34 => {
                pps = parse_pps(rbsp).ok();
                pps.is_some()
            }
            _ => match (&sps, &pps) {
                (Some(s), Some(p)) => {
                    let h = parse_slice_header(rbsp, nal.unit_type, s, p);
                    if let Ok(h) = &h {
                        assert!(h.data_offset <= rbsp.len());
                        assert!(raw_index(nal.raw, h.data_offset).is_some() || h.data_offset == n);
                    }
                    h.is_ok()
                }
                _ => false,
            },
        };
        ok += usize::from(parsed);
    }
    ok
}

/// The fixture's units as (start, end) byte ranges of the stream.
fn unit_ranges() -> Vec<(usize, usize)> {
    let base = IDR_STREAM.as_ptr() as usize;
    nal_units(IDR_STREAM)
        .map(|n| {
            let start = n.raw.as_ptr() as usize - base;
            (start, start + n.raw.len())
        })
        .collect()
}

#[test]
fn every_truncated_header_is_an_error_not_a_panic() {
    assert_eq!(parse_all(IDR_STREAM), 4, "VPS, SPS, PPS and the slice");
    let mut buf = [0u8; 4096];
    // Each parameter set and the slice header, cut at every byte.
    for nal in nal_units(IDR_STREAM) {
        let n = unescape(nal.raw, &mut buf).unwrap();
        let whole = &buf[..n];
        for cut in 0..n {
            let part = &whole[..cut];
            let result = match nal.unit_type {
                32 => parse_vps(part).map(|_| ()),
                33 => parse_sps(part).map(|_| ()),
                34 => parse_pps(part).map(|_| ()),
                _ => continue,
            };
            if cut < 4 {
                assert_eq!(
                    result,
                    Err(Error::Truncated),
                    "unit {} cut at {cut}",
                    nal.unit_type
                );
            }
        }
    }
    // The whole stream cut at every byte up to the slice data.
    let (slice_start, _) = *unit_ranges().last().unwrap();
    for cut in 0..slice_start + 64 {
        parse_all(&IDR_STREAM[..cut]);
    }
}

#[test]
fn every_corrupted_header_bit_is_an_error_or_a_value_not_a_panic() {
    // Flip each bit of the VPS, SPS and PPS, and of the slice header's first
    // bytes, one at a time, and parse the whole stream.
    let mut stream = IDR_STREAM.to_vec();
    let ranges = unit_ranges();
    let (slice_start, _) = *ranges.last().unwrap();
    for &(start, end) in &ranges {
        let end = if start == slice_start {
            start + 32
        } else {
            end
        };
        for byte in start..end {
            for bit in 0..8 {
                stream[byte] ^= 1 << bit;
                parse_all(&stream);
                stream[byte] ^= 1 << bit;
            }
        }
    }
    // Every value of each header byte.
    for &(start, end) in &ranges[..ranges.len() - 1] {
        for byte in start..end {
            let was = stream[byte];
            for value in 0..=255u8 {
                stream[byte] = value;
                parse_all(&stream);
            }
            stream[byte] = was;
        }
    }
}

#[test]
fn random_garbage_is_parsed_without_panicking() {
    // A fixed xorshift sequence: the same bytes on every run.
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let sps_pps: Vec<u8> = {
        let ranges = unit_ranges();
        IDR_STREAM[..ranges[ranges.len() - 1].0].to_vec()
    };
    for round in 0..2000 {
        let len = (next() % 200) as usize;
        let mut garbage: Vec<u8> = (0..len).map(|_| next() as u8).collect();
        // Half of the rounds put each unit type's header in front, so the
        // parsers past the NAL header see the garbage.
        if round % 2 == 0 && len >= 2 {
            garbage[0] = ((next() % 64) as u8) << 1;
            garbage[1] = 1;
        }
        let mut stream = sps_pps.clone();
        stream.extend_from_slice(&[0, 0, 1]);
        stream.extend_from_slice(&garbage);
        parse_all(&stream);
        let mut lone = std::vec![0, 0, 1];
        lone.extend_from_slice(&garbage);
        parse_all(&lone);
    }
}

#[test]
fn a_predicted_set_from_the_largest_set_is_read_without_overrunning() {
    // The previous set holds 16 negative and 16 positive pictures: the
    // prediction reads 33 flags pairs. All flags 1: every picture is kept,
    // which is more than 16 on one side, and is refused.
    let mut previous = StRps {
        num_negative: 16,
        num_positive: 16,
        ..StRps::default()
    };
    for i in 0..16 {
        previous.delta_poc_s0[i] = -(i as i32 + 1);
        previous.delta_poc_s1[i] = i as i32 + 1;
    }
    let data = [0xffu8; 16];
    let mut r = BitReader::new(&data);
    assert!(parse_st_rps(&mut r, 1, &previous).is_err());
    // Only the current picture kept (deltaRps -1): one negative picture.
    let mut bits = std::string::String::from("1 1 1");
    for _ in 0..32 {
        bits.push_str(" 0 0");
    }
    bits.push_str(" 1");
    let data = pack(&bits);
    let mut r = BitReader::new(&data);
    let set = parse_st_rps(&mut r, 1, &previous).unwrap();
    assert_eq!((set.num_negative, set.num_positive), (1, 0));
    assert_eq!(set.delta_poc_s0[0], -1);
}

#[test]
fn out_of_range_values_in_a_built_sps_are_refused_by_the_slice_parser() {
    let sps = Sps {
        width: u32::MAX,
        height: u32::MAX,
        log2_min_cb_minus3: 200,
        log2_diff_max_min_cb: 200,
        ..Sps::default()
    };
    let pps = Pps::default();
    // Not the first slice: the address needs the picture's size in CTBs.
    let data = pack("0 010011 000000 001  0 0 1 1111111111111111 11111111");
    assert!(parse_slice_header(&data, IDR_W_RADL, &sps, &pps).is_err());
}

/// Writes syntax elements MSB first, for hand-built units.
#[derive(Default)]
struct Writer {
    bits: Vec<bool>,
}

impl Writer {
    fn u(&mut self, n: u32, value: u64) -> &mut Self {
        for i in (0..n).rev() {
            self.bits.push(value >> i & 1 == 1);
        }
        self
    }

    fn ue(&mut self, value: u32) -> &mut Self {
        let v = u64::from(value) + 1;
        let len = v.bit_width();
        self.u(len - 1, 0).u(len, v)
    }

    fn se(&mut self, value: i32) -> &mut Self {
        let k = if value > 0 {
            2 * value as i64 - 1
        } else {
            -2 * value as i64
        };
        self.ue(k as u32)
    }

    fn bytes(&self) -> Vec<u8> {
        self.bits
            .chunks(8)
            .map(|c| {
                c.iter()
                    .enumerate()
                    .fold(0u8, |b, (i, &on)| b | u8::from(on) << (7 - i))
            })
            .collect()
    }
}

/// An SPS (type 33) up to its picture size, with one sub-layer.
fn sps_head(w: &mut Writer, width: u32, height: u32) {
    w.u(16, 0x4201)
        .u(4, 0)
        .u(3, 0)
        .u(1, 1)
        .u(32, 0)
        .u(32, 0)
        .u(32, 0);
    w.ue(0).ue(1).ue(width).ue(height);
}

#[test]
fn a_conformance_window_that_overflows_or_covers_the_picture_is_refused() {
    let mut w = Writer::default();
    sps_head(&mut w, 320, 240);
    w.u(1, 1).ue(0x8000_0000).ue(0).ue(0).ue(0).u(64, 0);
    assert_eq!(
        parse_sps(&w.bytes()),
        Err(Error::Invalid("conformance window"))
    );

    let mut w = Writer::default();
    sps_head(&mut w, 320, 240);
    w.u(1, 1).ue(80).ue(80).ue(0).ue(0).u(64, 0);
    assert_eq!(
        parse_sps(&w.bytes()),
        Err(Error::Invalid("conformance window"))
    );
}

#[test]
fn pps_values_outside_their_ranges_are_refused() {
    let pps = |init_qp: i32, cb: i32| {
        let mut w = Writer::default();
        w.u(16, 0x4401)
            .ue(0)
            .ue(0)
            .u(1, 0)
            .u(1, 0)
            .u(3, 0)
            .u(1, 0)
            .u(1, 0);
        w.ue(0)
            .ue(0)
            .se(init_qp)
            .u(1, 0)
            .u(1, 0)
            .u(1, 0)
            .se(cb)
            .se(0);
        // Ten flags off, log2_parallel_merge_level_minus2 0, no extension.
        w.u(10, 0).ue(0).u(1, 0);
        parse_pps(&w.bytes())
    };
    assert!(pps(0, 0).is_ok());
    assert_eq!(pps(1000, 0), Err(Error::Invalid("init_qp_minus26")));
    assert_eq!(pps(0, -13), Err(Error::Invalid("pps_cb_qp_offset")));
}

#[test]
fn parse_sps_retains_short_and_long_term_rps_entries() {
    let mut w = Writer::default();
    sps_head(&mut w, 64, 64);
    w.u(1, 0) // conformance_window_flag
        .ue(0) // bit_depth_luma_minus8
        .ue(0) // bit_depth_chroma_minus8
        .ue(4) // log2_max_pic_order_cnt_lsb_minus4 -> 8 bits
        .u(1, 1) // sps_sub_layer_ordering_info_present_flag
        .ue(3) // sps_max_dec_pic_buffering_minus1
        .ue(1) // sps_max_num_reorder_pics
        .ue(0) // sps_max_latency_increase_plus1
        .ue(0) // log2_min_luma_coding_block_size_minus3
        .ue(3) // log2_diff_max_min_luma_coding_block_size
        .ue(0) // log2_min_luma_transform_block_size_minus2
        .ue(3) // log2_diff_max_min_luma_transform_block_size
        .ue(0) // max_transform_hierarchy_depth_inter
        .ue(0) // max_transform_hierarchy_depth_intra
        .u(1, 0) // scaling_list_enabled_flag
        .u(1, 0) // amp_enabled_flag
        .u(1, 0) // sao_enabled_flag
        .u(1, 0); // pcm_enabled_flag

    // num_short_term_ref_pic_sets = 2
    w.ue(2);
    // st_rps[0]: explicit {-1 (used), -3 (unused)}, positive {+2 (used)}
    w.ue(2)
        .ue(1)
        .ue(0)
        .u(1, 1)
        .ue(1)
        .u(1, 0)
        .ue(1)
        .u(1, 1);
    // st_rps[1]: predicted from set 0 with delta_rps = -1 (sign=1, abs_minus1=0)
    // keep entry 0 (-2), drop entry 1, keep entry 2 (+1), keep current (-1)
    w.u(1, 1) // inter_ref_pic_set_prediction_flag
        .u(1, 1) // delta_rps_sign = negative
        .ue(0) // abs_delta_rps_minus1 = 0 -> delta_rps = -1
        .u(1, 1) // neg[0]: used
        .u(1, 0)
        .u(1, 0) // neg[1]: unused, use_delta = 0
        .u(1, 1) // pos[0]: used
        .u(1, 1); // curr: used

    // long_term_ref_pics_present_flag = 1, count = 2
    w.u(1, 1)
        .ue(2)
        .u(8, 0x12)
        .u(1, 1)
        .u(8, 0x34)
        .u(1, 0)
        .u(1, 1) // temporal_mvp_enabled
        .u(1, 0) // strong_intra_smoothing
        .u(1, 0); // vui_present

    let sps = parse_sps(&w.bytes()).expect("parse SPS with RPS");
    assert_eq!(sps.num_short_term_ref_pic_sets, 2);
    assert_eq!(sps.st_rps.len(), 2);
    assert_eq!(sps.st_rps[0].num_negative, 2);
    assert_eq!(sps.st_rps[0].num_positive, 1);
    assert_eq!(&sps.st_rps[0].delta_poc_s0[..2], &[-1, -3]);
    assert_eq!(&sps.st_rps[0].used_s0[..2], &[true, false]);
    assert_eq!(sps.st_rps[0].delta_poc_s1[0], 2);
    assert!(sps.st_rps[0].used_s1[0]);

    assert_eq!(sps.st_rps[1].num_negative, 2);
    assert_eq!(sps.st_rps[1].num_positive, 1);
    assert_eq!(&sps.st_rps[1].delta_poc_s0[..2], &[-1, -2]);
    assert_eq!(sps.st_rps[1].delta_poc_s1[0], 1);

    assert!(sps.long_term_ref_pics_present);
    assert_eq!(sps.num_long_term_ref_pics_sps, 2);
    assert_eq!(&sps.lt_ref_pic_poc_lsb_sps[..2], &[0x12, 0x34]);
    assert_eq!(&sps.used_by_curr_pic_lt_sps[..2], &[true, false]);
}

#[test]
fn scaling_list_data_parses_defaults_copy_and_explicit_diag_to_raster() {
    let mut w = Writer::default();
    // size_id = 0 (4x4):
    // matrix 0: explicit, constant value 20 (next_coef starts at 8 -> first delta +12, rest 0)
    w.u(1, 1).se(12);
    for _ in 1..16 {
        w.se(0);
    }
    // matrix 1: copy from matrix 0 (pred_mode=0, delta=1)
    w.u(1, 0).ue(1);
    // matrices 2..6: default (pred_mode=0, delta=0)
    for _ in 2..6 {
        w.u(1, 0).ue(0);
    }
    // size_id = 1 (8x8):
    // matrix 0: explicit with diag[0]=16, diag[1]=32, rest 32
    w.u(1, 1).se(8).se(16);
    for _ in 2..64 {
        w.se(0);
    }
    // matrices 1..6: default
    for _ in 1..6 {
        w.u(1, 0).ue(0);
    }
    // size_id = 2 (16x16):
    // matrix 0: explicit DC=24 (dc_minus8=16), first delta=0 (so diag[0]=24), diag[1]=40 (delta=+16), rest 40
    w.u(1, 1).se(16).se(0).se(16);
    for _ in 2..64 {
        w.se(0);
    }
    // matrices 1..6: default
    for _ in 1..6 {
        w.u(1, 0).ue(0);
    }
    // size_id = 3 (32x32): matrix 0 (intra) & matrix 3 (inter) default
    w.u(1, 0).ue(0);
    w.u(1, 0).ue(0);

    let data = w.bytes();
    let mut r = BitReader::new(&data);
    let parsed = parse_scaling_list_data(&mut r).unwrap();

    assert_eq!(parsed.scaling_list_4x4[0], [20; 16]);
    assert_eq!(parsed.scaling_list_4x4[1], [20; 16]);
    assert_eq!(parsed.scaling_list_4x4[2], [16; 16]);

    // In 8x8 diag scan: index 0 -> raster 0 (0,0), index 1 -> raster 8 (0,1).
    assert_eq!(parsed.scaling_list_8x8[0][0], 16);
    assert_eq!(parsed.scaling_list_8x8[0][8], 32);
    // Matrix 1 uses Table 7-6 intra default mapped to raster.
    assert_eq!(parsed.scaling_list_8x8[1][0], 16);
    assert_eq!(parsed.scaling_list_8x8[1][63], 115);

    // 16x16 DC coefficient & diag->raster mapping.
    assert_eq!(parsed.dc_coef_16x16[0], 24);
    assert_eq!(parsed.scaling_list_16x16[0][0], 24);
    assert_eq!(parsed.scaling_list_16x16[0][8], 40);
    assert_eq!(parsed.dc_coef_16x16[1], 16);
    assert_eq!(parsed.scaling_list_16x16[1][63], 115);

    // 32x32 defaults (intra/inter).
    assert_eq!(parsed.dc_coef_32x32, [16, 16]);
    assert_eq!(parsed.scaling_list_32x32[0][63], 115);
    assert_eq!(parsed.scaling_list_32x32[1][63], 91);

    // PPS scaling list overrides SPS scaling list in controls::scaling_matrix_control.
    let mut sps = Sps {
        scaling_list_enabled: true,
        scaling_list_data_present: true,
        scaling_list: Some(Box::new(ScalingListData::default_h265())),
        ..Sps::default()
    };
    let pps_none = Pps::default();
    let sc_sps = controls::scaling_matrix_control(&sps, &pps_none).unwrap();
    assert_eq!(sc_sps.scaling_list_4x4[0], [16; 16]);

    let pps_override = Pps {
        scaling_list_data_present: true,
        scaling_list: Some(Box::new(parsed)),
        ..Pps::default()
    };
    let sc_pps = controls::scaling_matrix_control(&sps, &pps_override).unwrap();
    assert_eq!(sc_pps.scaling_list_4x4[0], [20; 16]);

    sps.scaling_list_enabled = false;
    assert!(controls::scaling_matrix_control(&sps, &pps_override).is_none());
}

#[test]
fn p_and_b_slice_headers_parse_rps_lists_weights_and_entry_points() {
    let mut sps = Sps {
        width: 128,
        height: 128,
        chroma_format_idc: 1,
        log2_max_poc_lsb_minus4: 4, // 8-bit POC LSB
        log2_min_cb_minus3: 0,
        log2_diff_max_min_cb: 3, // CTB 64 -> 2x2 = 4 CTBs (2 address bits)
        sao_enabled: true,
        temporal_mvp_enabled: true,
        long_term_ref_pics_present: true,
        num_short_term_ref_pic_sets: 1,
        num_long_term_ref_pics_sps: 1,
        ..Sps::default()
    };
    let mut rps0 = StRps {
        num_negative: 1,
        num_positive: 1,
        ..StRps::default()
    };
    rps0.delta_poc_s0[0] = -2;
    rps0.used_s0[0] = true;
    rps0.delta_poc_s1[0] = 2;
    rps0.used_s1[0] = true;
    sps.st_rps.push(rps0);
    sps.lt_ref_pic_poc_lsb_sps[0] = 0x10;
    sps.used_by_curr_pic_lt_sps[0] = true;

    let pps = Pps {
        dependent_slice_segments_enabled: true,
        cabac_init_present: true,
        lists_modification_present: true,
        weighted_pred: true,
        weighted_bipred: true,
        tiles_enabled: true,
        deblocking_filter_override_enabled: true,
        loop_filter_across_slices: true,
        ..Pps::default()
    };

    // Build a B slice (TRAIL_R = 1) using inline predicted ST RPS (delta_idx_minus1 = 0),
    // 1 LT ref from SPS, ref_idx override, list mod, mvd_l1_zero, cabac_init, collocated,
    // pred_weight_table, merge cand, and 2 tile entry points.
    let mut w = Writer::default();
    w.u(16, (u64::from(TRAIL_R) << 9) | 1); // NAL header: TRAIL_R, tid=0
    w.u(1, 1); // first_slice_segment_in_pic_flag
    w.ue(0); // pps_id
    w.ue(SLICE_B); // slice_type = B
    w.u(8, 0x24); // slice_pic_order_cnt_lsb = 0x24
    // Inline ST RPS (short_term_ref_pic_set_sps_flag = 0)
    w.u(1, 0);
    let st_start = w.bits.len();
    // inter_ref_pic_set_prediction_flag = 1, delta_idx_minus1 = 0
    w.u(1, 1).ue(0);
    // delta_rps_sign = 0 (+), abs_delta_rps_minus1 = 0 (+1)
    w.u(1, 0).ue(0);
    // 3 flag pairs (neg[0], pos[0], curr): all used = 1
    w.u(1, 1).u(1, 1).u(1, 1);
    let st_bits = (w.bits.len() - st_start) as u16;
    // Long-term RPS
    let lt_start = w.bits.len();
    w.ue(1); // num_long_term_sps = 1
    w.ue(0); // num_long_term_pics = 0
    w.u(1, 1).ue(2); // delta_poc_msb_present_flag = 1, cycle = 2
    let lt_bits = (w.bits.len() - lt_start) as u16;
    w.u(1, 1); // slice_temporal_mvp_enabled_flag
    w.u(1, 1).u(1, 0); // sao_luma = 1, sao_chroma = 0
    // num_ref_idx_active_override = 1: l0=2 (minus1=1), l1=2 (minus1=1)
    w.u(1, 1).ue(1).ue(1);
    // num_pic_total_curr = 2 (neg: empty, pos: +1 and +3) + 1 (lt) = 3 -> entry_bits = 2
    w.u(1, 1).u(2, 2).u(2, 0); // mod l0: [2, 0]
    w.u(1, 0); // mod l1: 0
    w.u(1, 1); // mvd_l1_zero_flag
    w.u(1, 1); // cabac_init_flag
    w.u(1, 0); // collocated_from_l0_flag = 0 (from L1)
    w.ue(1); // collocated_ref_idx = 1
    // pred_weight_table: luma_denom=3, delta_chroma_denom=0
    w.ue(3).se(0);
    // L0 flags: luma [1, 0], chroma [0, 0]
    w.u(1, 1).u(1, 0).u(1, 0).u(1, 0);
    // L0 entry 0: delta_luma_weight = 2, luma_offset = -3
    w.se(2).se(-3);
    // L1 flags: luma [0, 1], chroma [0, 0]
    w.u(1, 0).u(1, 1).u(1, 0).u(1, 0);
    // L1 entry 1: delta_luma_weight = -1, luma_offset = 4
    w.se(-1).se(4);
    w.ue(2); // five_minus_max_num_merge_cand = 2
    w.se(-4); // slice_qp_delta
    w.u(1, 0); // deblocking_filter_override_flag
    w.u(1, 1); // loop_filter_across_slices
    // Entry point offsets: count = 2, offset_len_minus1 = 7 (8-bit)
    w.ue(2).ue(7).u(8, 0x11).u(8, 0x22);
    // byte_alignment()
    w.u(1, 1);
    while w.bits.len() % 8 != 0 {
        w.u(1, 0);
    }
    w.u(8, 0xab); // slice payload byte

    let rbsp = w.bytes();
    assert_eq!(peek_pps_id(&rbsp, TRAIL_R).unwrap(), 0);
    let h = parse_slice_header(&rbsp, TRAIL_R, &sps, &pps).unwrap();
    assert_eq!(h.slice_type, SLICE_B);
    assert_eq!(h.poc_lsb, 0x24);
    assert_eq!(h.short_term_ref_pic_set_size, st_bits);
    assert_eq!(h.num_delta_pocs_of_ref_rps_idx, 2);
    assert_eq!(h.long_term_ref_pic_set_size, lt_bits);
    assert_eq!(h.num_long_term_sps, 1);
    assert_eq!(h.poc_lsb_lt[0], 0x10);
    assert_eq!(h.delta_poc_msb_cycle_lt[0], 2);
    assert!(h.temporal_mvp_enabled);
    assert!(h.sao_luma && !h.sao_chroma);
    assert_eq!((h.num_ref_idx_l0_active, h.num_ref_idx_l1_active), (2, 2));
    assert!(h.ref_pic_list_modification_flag_l0);
    assert_eq!(&h.list_entry_l0[..2], &[2, 0]);
    assert!(h.mvd_l1_zero);
    assert!(h.cabac_init);
    assert!(!h.collocated_from_l0);
    assert_eq!(h.collocated_ref_idx, 1);
    let wt = h.pred_weight_table.unwrap();
    assert_eq!(wt.luma_log2_weight_denom, 3);
    assert_eq!(wt.delta_luma_weight_l0[0], 2);
    assert_eq!(wt.luma_offset_l0[0], -3);
    assert_eq!(wt.delta_luma_weight_l1[1], -1);
    assert_eq!(wt.luma_offset_l1[1], 4);
    assert_eq!(h.five_minus_max_num_merge_cand, 2);
    assert_eq!(h.qp_delta, -4);
    assert_eq!(h.num_entry_point_offsets, 2);
    assert_eq!(h.entry_point_offset_minus1, vec![0x11, 0x22]);
    assert_eq!(controls::entry_point_offsets_bytes(&h), [0x12, 0, 0, 0, 0x23, 0, 0, 0]);
    assert_eq!(rbsp[h.data_offset], 0xab);

    // Dependent slice inherits independent fields and parses its own entry points.
    let mut dw = Writer::default();
    dw.u(16, (u64::from(TRAIL_R) << 9) | 1);
    dw.u(1, 0); // first_slice_segment_in_pic = 0
    dw.ue(0); // pps_id
    dw.u(1, 1); // dependent = 1
    dw.u(2, 1); // segment_address = 1
    dw.ue(1).ue(7).u(8, 0x33);
    dw.u(1, 1);
    while dw.bits.len() % 8 != 0 {
        dw.u(1, 0);
    }
    let dep = parse_slice_header_with_prev(&dw.bytes(), TRAIL_R, &sps, &pps, Some(&h)).unwrap();
    assert!(dep.dependent);
    assert_eq!(dep.segment_address, 1);
    assert_eq!(dep.slice_type, SLICE_B);
    assert_eq!(dep.poc_lsb, 0x24);
    assert_eq!(dep.qp_delta, -4);
    assert_eq!(dep.entry_point_offset_minus1, vec![0x33]);
    assert!(parse_slice_header(&dw.bytes(), TRAIL_R, &sps, &pps).is_err());
}

#[test]
fn driver_profile_control_matrices_match_spec() {
    let rkv = DriverProfile::rkvdec();
    assert_eq!(rkv.decode_mode, DecodeMode::FrameBased);
    assert_eq!(rkv.start_code, StartCode::AnnexB);
    assert!(!rkv.send_slice_params);
    assert!(!rkv.send_entry_point_offsets);
    assert!(!rkv.hold_capture_buf);
    assert_eq!(DriverProfile::hantro(), rkv);

    let rpi = DriverProfile::rpi_hevc_dec();
    assert_eq!(rpi.decode_mode, DecodeMode::SliceBased);
    assert_eq!(rpi.start_code, StartCode::None);
    assert!(rpi.send_slice_params);
    assert!(rpi.send_entry_point_offsets);
    assert!(rpi.hold_capture_buf);

    let ced = DriverProfile::sunxi_cedrus();
    assert_eq!(ced.decode_mode, DecodeMode::SliceBased);
    assert_eq!(ced.start_code, StartCode::None);
    assert!(ced.send_slice_params);
    assert!(!ced.send_entry_point_offsets);
    assert!(ced.hold_capture_buf);
}

#[test]
fn hevc_decoder_multi_sps_pps_and_driver_profiles_work() {
    use crate::decoder::Session;
    use crate::work::{TAG_FLAGS, BUF_FLAG_M2M_HOLD_CAPTURE_BUF};
    use lemnos_contract_codec_block::work::Work;
    use lemnos_linux_sys::v4l2::hevc as sys;
    use std::sync::{Arc, Mutex};
    use styx_codec_api::{Decoder, FourCc};
    use styx_format::{MediaFormat, Resolution};
    use styx_frame::{BufferSize, FrameEntry, FramePool, Layouts, PlaneLayout, packed_layouts};

    struct Cap(Arc<Mutex<Vec<Vec<(u32, Vec<u8>)>>>>);
    impl Session for Cap {
        fn run(&mut self, work: &[u8]) -> std::result::Result<u32, styx_codec_api::CodecError> {
            let w = Work::parse(work).unwrap();
            let items = w.items().map(|(t, b)| (t, b.to_vec())).collect();
            self.0.lock().unwrap().push(items);
            Ok(0)
        }
    }

    let jobs = Arc::new(Mutex::new(Vec::new()));
    let jobs_c = jobs.clone();
    let mut dec = crate::decoder::HevcDecoder::new(move || Ok(Box::new(Cap(jobs_c.clone()))));
    dec.set_parameter_sets(IDR_STREAM).unwrap();
    assert!(dec.sps(0).is_some());
    assert!(dec.pps(0).is_some());

    // Build an IDR slice AU from fixture.
    let idr_nal = nal_units(IDR_STREAM).find(|n| n.unit_type == 19).unwrap();
    let mut au = vec![0, 0, 1];
    au.extend_from_slice(idr_nal.raw);
    let pool = FramePool::<()>::host(4, BufferSize::new(128 * 1024, 0)).unwrap();
    let in_fmt = MediaFormat::with_defaults(FourCc::HEVC, Resolution::new(320, 240).unwrap());
    let in_layout = Layouts::new(&[PlaneLayout::new(0, au.len(), au.len())]).unwrap();
    let mut input = pool.acquire_at(0, FrameEntry::new(1, 0, in_fmt, in_layout)).unwrap();
    input.write().unwrap().bytes()[..au.len()].copy_from_slice(&au);
    let out_fmt = MediaFormat::with_defaults(FourCc::NV12, Resolution::new(320, 240).unwrap());
    let out_layout = packed_layouts(FourCc::NV12, 320, 240, None, None).unwrap();
    let mut output = pool.acquire_at(1, FrameEntry::new(1, 0, out_fmt, out_layout)).unwrap();

    // rkvdec profile omits CID_SLICE_PARAMS and CID_ENTRY_POINT_OFFSETS.
    dec.set_driver_profile(DriverProfile::rkvdec());
    dec.decode(&input, &mut output).unwrap();
    {
        let g = jobs.lock().unwrap();
        let tags: Vec<u32> = g[0].iter().map(|(t, _)| *t).collect();
        assert!(tags.contains(&sys::CID_SPS));
        assert!(tags.contains(&sys::CID_PPS));
        assert!(tags.contains(&sys::CID_DECODE_PARAMS));
        assert!(!tags.contains(&sys::CID_SLICE_PARAMS));
        assert!(!tags.contains(&controls::CID_ENTRY_POINT_OFFSETS));
        assert!(!tags.contains(&TAG_FLAGS));
    }

    // rpi-hevc-dec emits SLICE_PARAMS + HOLD_CAPTURE_BUF on non-last slices, clears on last.
    dec.set_driver_profile(DriverProfile::rpi_hevc_dec());
    dec.decode_slice(&input, &mut output, true).unwrap();
    dec.decode_slice(&input, &mut output, false).unwrap();
    {
        let g = jobs.lock().unwrap();
        let j1_tags: Vec<u32> = g[1].iter().map(|(t, _)| *t).collect();
        assert!(j1_tags.contains(&sys::CID_SLICE_PARAMS));
        let f1 = g[1].iter().find(|(t, _)| *t == TAG_FLAGS).map(|(_, b)| b.as_slice());
        assert_eq!(f1, Some(BUF_FLAG_M2M_HOLD_CAPTURE_BUF.to_le_bytes().as_slice()));
        assert!(g[2].iter().all(|(t, _)| *t != TAG_FLAGS));
    }
}
