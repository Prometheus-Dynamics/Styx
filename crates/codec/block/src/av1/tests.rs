//! Unit tests for the AV1 stateless decoder: LEB128/OBU splitting, sequence & frame headers,
//! tile offsets (incl. 512-tile max payload check), `setup_shear` `warpValid`, 8-slot DPB with
//! `show_existing_frame` and non-shown altref, ABI byte-layout checks vs Lemnos `v4l2/av1.rs`,
//! and end-to-end `Av1Decoder` job emission.

use std::mem::offset_of;
use std::sync::{Arc, Mutex};

use lemnos_contract_codec_block::work::Work;
use styx_codec_api::{CodecError, Decoder, FourCc};
use styx_format::{MediaFormat, Resolution};
use styx_frame::{BufferSize, FrameEntry, FramePool, Layouts, PlaneLayout, packed_layouts};

use super::controls::{
    self, CID_FRAME, CID_SEQUENCE, CID_TILE_GROUP_ENTRY, FILM_GRAIN_BYTES, FRAME_BYTES, FilmGrain,
    Frame, MAX_TILE_COUNT, PIX_FMT_AV1_FRAME, SEQUENCE_BYTES, Sequence, TILE_GROUP_ENTRY_BYTES,
    TileGroupEntry, frame_type,
};
use super::decoder::{AV01, Av1Decoder};
use super::dpb::{Dpb, get_relative_dist};
use super::frame::{parse_frame_header, parse_tile_group, setup_shear};
use super::obu::{
    OBU_FRAME, OBU_FRAME_HEADER, OBU_PADDING, OBU_SEQUENCE_HEADER, OBU_TEMPORAL_DELIMITER,
    OBU_TILE_GROUP, read_leb128, split_obus,
};
use super::seq::{SequenceHeader, parse_sequence_header};
use crate::decoder::Session;
use crate::encode::{CodecBlockInfo, classify_block, select_decoder_for};
use crate::work::{self, MAX_PAYLOAD_BYTES, SLOT_PICTURE, SLOT_SOURCE, TAG_SETUP, TAG_STAMP};

#[derive(Default)]
struct BitWriter {
    out: Vec<u8>,
    bits: usize,
}

impl BitWriter {
    fn bit(&mut self, v: bool) {
        if self.bits % 8 == 0 {
            self.out.push(0);
        }
        if v {
            let i = self.bits / 8;
            self.out[i] |= 0x80 >> (self.bits % 8);
        }
        self.bits += 1;
    }

    fn u(&mut self, n: u32, v: u32) {
        for i in (0..n).rev() {
            self.bit(((v >> i) & 1) != 0);
        }
    }

    fn align(&mut self) {
        while self.bits % 8 != 0 {
            self.bit(false);
        }
    }

    fn bytes(self) -> Vec<u8> {
        self.out
    }
}

fn encode_leb128(mut v: u32, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn wrap_obu(obu_type: u8, ext: Option<(u8, u8)>, payload: &[u8], with_size: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let header = (obu_type << 3) | (u8::from(ext.is_some()) << 2) | (u8::from(with_size) << 1);
    out.push(header);
    if let Some((tid, sid)) = ext {
        out.push((tid << 5) | (sid << 3));
    }
    if with_size {
        encode_leb128(payload.len() as u32, &mut out);
    }
    out.extend_from_slice(payload);
    out
}

/// Builds a synthetic AV1 Sequence Header (profile 0, 8-bit, 320x240, order_hint_bits=8, CDEF).
fn build_seq_hdr(width: u32, height: u32, bit_depth: u8, film_grain: bool) -> Vec<u8> {
    let mut w = BitWriter::default();
    let profile = if bit_depth == 12 { 2 } else { 0 };
    w.u(3, profile); // seq_profile
    w.bit(false); // still_picture
    w.bit(false); // reduced_still_picture_header
    w.bit(false); // timing_info_present_flag
    w.bit(false); // initial_display_delay_present_flag
    w.u(5, 0); // operating_points_cnt_minus_1
    w.u(12, 0); // operating_point_idc[0]
    w.u(5, 0); // seq_level_idx[0] (<=7 => no tier)
    w.u(4, 15); // frame_width_bits_minus_1 (16 bits)
    w.u(4, 15); // frame_height_bits_minus_1 (16 bits)
    w.u(16, width - 1);
    w.u(16, height - 1);
    w.bit(false); // frame_id_numbers_present_flag
    w.bit(false); // use_128x128_superblock (64x64)
    w.bit(false); // enable_filter_intra
    w.bit(true); // enable_intra_edge_filter
    w.bit(false); // enable_interintra_compound
    w.bit(false); // enable_masked_compound
    w.bit(true); // enable_warped_motion
    w.bit(false); // enable_dual_filter
    w.bit(true); // enable_order_hint
    w.bit(true); // enable_jnt_comp
    w.bit(true); // enable_ref_frame_mvs
    w.bit(true); // seq_choose_screen_content_tools
    w.bit(true); // seq_choose_integer_mv (since force_scc == 2)
    w.u(3, 7); // order_hint_bits_minus_1 => 8 bits
    w.bit(false); // enable_superres
    w.bit(true); // enable_cdef
    w.bit(false); // enable_restoration
    // color_config()
    if bit_depth == 8 {
        w.bit(false); // high_bitdepth
    } else if bit_depth == 10 {
        w.bit(true);
    } else {
        w.bit(true);
        w.bit(true); // twelve_bit
    }
    w.bit(false); // mono_chrome
    w.bit(false); // color_description_present_flag
    w.bit(false); // color_range
    if profile == 2 && bit_depth == 12 {
        w.bit(true); // subsampling_x
        w.bit(true); // subsampling_y
    }
    w.u(2, 0); // chroma_sample_position
    w.bit(false); // separate_uv_delta_q
    w.bit(film_grain); // film_grain_params_present
    w.align();
    w.bytes()
}

/// Builds a minimal synthetic AV1 keyframe uncompressed header (+ optional uniform 2x2 tiles).
fn build_key_frame_hdr(two_by_two_tiles: bool, order_hint: u32) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.bit(false); // show_existing_frame
    w.u(2, frame_type::KEY_FRAME);
    w.bit(true); // show_frame
    // key+show => error_resilient_mode=1 implicitly
    w.bit(false); // disable_cdf_update
    w.bit(false); // allow_screen_content_tools
    w.bit(false); // frame_size_override_flag
    w.u(8, order_hint);
    // primary_ref_frame = 7, refresh_frame_flags = 0xff implicitly
    w.bit(false); // render_and_frame_size_different
    w.bit(false); // disable_frame_end_update_cdf

    // tile_info(): 320x240 with 64x64 SB => 5 cols x 4 rows.
    w.bit(true); // uniform_tile_spacing_flag
    if two_by_two_tiles {
        w.bit(true); // tile_cols_log2: 0 -> 1
        w.bit(false); // stop at 1 (2 cols)
        w.bit(true); // tile_rows_log2: 0 -> 1
        w.bit(false); // stop at 1 (2 rows)
        w.u(2, 0); // context_update_tile_id
        w.u(2, 0); // tile_size_bytes_minus_1 => 1 byte
    } else {
        w.bit(false); // 1 col
        w.bit(false); // 1 row
    }

    // quantization_params()
    w.u(8, 100); // base_q_idx
    w.bit(false); // delta_q_y_dc
    w.bit(false); // delta_q_u_dc
    w.bit(false); // delta_q_u_ac
    w.bit(false); // using_qmatrix

    // segmentation_params()
    w.bit(false); // segmentation_enabled
    // delta_q_params()
    w.bit(false); // delta_q_present
    // loop_filter_params()
    w.u(6, 10); // level[0]
    w.u(6, 10); // level[1]
    w.u(6, 5); // level[2]
    w.u(6, 5); // level[3]
    w.u(3, 2); // sharpness
    w.bit(false); // loop_filter_delta_enabled
    // cdef_params()
    w.u(2, 1); // damping_minus_3
    w.u(2, 0); // cdef_bits (1 strength)
    w.u(4, 3); // y_pri
    w.u(2, 1); // y_sec
    w.u(4, 2); // uv_pri
    w.u(2, 0); // uv_sec
    // read_tx_mode()
    w.bit(true); // SELECT
    // reduced_tx_set
    w.bit(false);
    // global_motion_params() skipped on intra
    // film_grain_params() skipped (seq flag false)
    w.align();
    w.bytes()
}

/// Builds a minimal synthetic AV1 inter frame header (optionally non-shown altref).
fn build_inter_frame_hdr(
    show_frame: bool,
    showable_frame: bool,
    refresh_flags: u8,
    order_hint: u32,
    ref_slots: [u8; 7],
) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.bit(false); // show_existing_frame
    w.u(2, frame_type::INTER_FRAME);
    w.bit(show_frame);
    if !show_frame {
        w.bit(showable_frame);
    }
    w.bit(false); // error_resilient_mode
    w.bit(false); // disable_cdf_update
    w.bit(false); // allow_screen_content_tools
    w.bit(false); // frame_size_override_flag
    w.u(8, order_hint);
    w.u(3, 7); // primary_ref_frame = NONE
    w.u(8, u32::from(refresh_flags));
    w.bit(false); // frame_refs_short_signaling
    for slot in ref_slots {
        w.u(3, u32::from(slot));
    }
    w.bit(false); // render_and_frame_size_different
    w.bit(true); // allow_high_precision_mv
    w.bit(true); // is_filter_switchable
    w.bit(false); // is_motion_mode_switchable
    w.bit(false); // use_ref_frame_mvs
    w.bit(false); // disable_frame_end_update_cdf

    // tile_info(): 1x1
    w.bit(true);
    w.bit(false);
    w.bit(false);
    // quant
    w.u(8, 90);
    w.bit(false);
    w.bit(false);
    w.bit(false);
    w.bit(false);
    // seg
    w.bit(false);
    // delta_q
    w.bit(false);
    // loop filter
    w.u(6, 0);
    w.u(6, 0);
    w.u(3, 0);
    w.bit(false);
    // cdef
    w.u(2, 0);
    w.u(2, 0);
    w.u(4, 0);
    w.u(2, 0);
    w.u(4, 0);
    w.u(2, 0);
    // tx_mode
    w.bit(false); // LARGEST
    // reference_select
    w.bit(false);
    // allow_warped_motion
    w.bit(false);
    // reduced_tx_set
    w.bit(false);
    // global_motion_params(): all identity (7 refs)
    for _ in 0..7 {
        w.bit(false);
    }
    w.align();
    w.bytes()
}

fn build_show_existing_hdr(slot_idx: u8) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.bit(true); // show_existing_frame
    w.u(3, u32::from(slot_idx));
    w.align();
    w.bytes()
}

struct RecordedJob {
    coded: u32,
    stamp_ns: u64,
    controls: Vec<(u32, Vec<u8>)>,
}

struct Sim(Arc<Mutex<Vec<RecordedJob>>>);

impl Session for Sim {
    fn run(&mut self, work: &[u8]) -> Result<u32, CodecError> {
        let parsed = Work::parse(work).ok_or_else(|| CodecError::Rejected("bad work".into()))?;
        let mut coded = 0;
        let mut stamp_ns = 0;
        let mut controls = Vec::new();
        for (tag, bytes) in parsed.items() {
            match tag {
                TAG_SETUP => coded = u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
                TAG_STAMP => stamp_ns = u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
                _ if tag >= work::FIRST_CONTROL => controls.push((tag, bytes.to_vec())),
                _ => {}
            }
        }
        let refs: Vec<_> = parsed.refs().collect();
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].slot, SLOT_SOURCE);
        assert_eq!(refs[1].slot, SLOT_PICTURE);
        self.0.lock().unwrap().push(RecordedJob {
            coded,
            stamp_ns,
            controls,
        });
        Ok(0)
    }
}

fn make_bitstream(pool: &FramePool, data: &[u8], stamp: u64) -> styx_codec_api::FrameLease {
    let layouts = Layouts::new(&[PlaneLayout::new(0, data.len(), data.len())]).unwrap();
    let format = MediaFormat::with_defaults(AV01, Resolution::new(320, 240).unwrap());
    let mut lease = pool
        .acquire(FrameEntry::new(stamp, stamp, format, layouts))
        .unwrap();
    lease.write().unwrap().bytes()[..data.len()].copy_from_slice(data);
    lease
}

fn make_picture(pool: &FramePool, stamp: u64) -> styx_codec_api::FrameLease {
    let layouts = packed_layouts(FourCc::NV12, 320, 240, None, None).unwrap();
    let format = MediaFormat::with_defaults(FourCc::NV12, Resolution::new(320, 240).unwrap());
    pool.acquire(FrameEntry::new(stamp, stamp, format, layouts))
        .unwrap()
}

#[test]
fn leb128_decodes_valid_and_rejects_overflow() {
    assert_eq!(read_leb128(&[0x00]), Ok((0, 1)));
    assert_eq!(read_leb128(&[0x7f]), Ok((127, 1)));
    assert_eq!(read_leb128(&[0x80, 0x01]), Ok((128, 2)));
    assert_eq!(read_leb128(&[0xe5, 0x8e, 0x26]), Ok((624_485, 3)));
    assert!(read_leb128(&[]).is_err());
    assert!(read_leb128(&[0x80]).is_err());
    // 9 bytes (continuation bit still set on 8th byte)
    assert!(read_leb128(&[0x80; 9]).is_err());
    // Exceeds u32::MAX (5th byte > 0x0f)
    assert!(read_leb128(&[0x80, 0x80, 0x80, 0x80, 0x10]).is_err());
}

#[test]
fn obu_splitter_handles_extension_and_size_field() {
    let td = wrap_obu(OBU_TEMPORAL_DELIMITER, None, &[], true);
    let seq = wrap_obu(OBU_SEQUENCE_HEADER, Some((2, 1)), &[1, 2, 3, 4], true);
    let pad = wrap_obu(OBU_PADDING, None, &[0xaa, 0xbb], true);
    let frm = wrap_obu(OBU_FRAME, None, &[9, 8, 7], false);
    let mut stream = Vec::new();
    stream.extend_from_slice(&td);
    stream.extend_from_slice(&seq);
    stream.extend_from_slice(&pad);
    stream.extend_from_slice(&frm);

    let obus = split_obus(&stream).unwrap();
    assert_eq!(obus.len(), 4);
    assert_eq!(obus[0].obu_type, OBU_TEMPORAL_DELIMITER);
    assert_eq!(obus[0].payload.len(), 0);
    assert_eq!(obus[1].obu_type, OBU_SEQUENCE_HEADER);
    assert_eq!(obus[1].extension.unwrap().temporal_id, 2);
    assert_eq!(obus[1].extension.unwrap().spatial_id, 1);
    assert_eq!(obus[1].payload, &[1, 2, 3, 4]);
    assert_eq!(obus[1].payload_offset, td.len() + 3);
    assert_eq!(obus[2].obu_type, OBU_PADDING);
    assert_eq!(obus[3].obu_type, OBU_FRAME);
    assert!(!obus[3].has_size_field);
    assert_eq!(obus[3].payload, &[9, 8, 7]);
}

#[test]
fn sequence_header_parses_profile_0_and_12bit_profile_2() {
    let s0 = parse_sequence_header(&build_seq_hdr(320, 240, 8, true)).unwrap();
    assert_eq!(s0.seq_profile, 0);
    assert_eq!(s0.max_frame_width_minus_1, 319);
    assert_eq!(s0.max_frame_height_minus_1, 239);
    assert_eq!(s0.bit_depth, 8);
    assert_eq!(s0.order_hint_bits, 8);
    assert!(s0.enable_warped_motion);
    assert!(s0.enable_cdef);
    assert!(s0.film_grain_params_present);

    let ctrl = controls::sequence_control(&s0);
    assert_eq!(ctrl.seq_profile, 0);
    assert_eq!(ctrl.order_hint_bits, 8);
    assert_eq!(ctrl.bit_depth, 8);
    assert_ne!(ctrl.flags & controls::sequence_flags::FILM_GRAIN_PARAMS_PRESENT, 0);

    let s2 = parse_sequence_header(&build_seq_hdr(1920, 1080, 12, false)).unwrap();
    assert_eq!(s2.seq_profile, 2);
    assert_eq!(s2.bit_depth, 12);
    assert_eq!(s2.max_frame_width_minus_1, 1919);
}

#[test]
fn frame_header_tile_offsets_and_setup_shear_warp_valid() {
    let seq = parse_sequence_header(&build_seq_hdr(320, 240, 8, false)).unwrap();
    let dpb = Dpb::new();
    let fh_bytes = build_key_frame_hdr(true, 12);
    let fh = parse_frame_header(&fh_bytes, &seq, &dpb, 0).unwrap();

    assert_eq!(fh.frame_type, frame_type::KEY_FRAME);
    assert_eq!(fh.order_hint, 12);
    assert_eq!(fh.ctrl.tile_info.tile_cols, 2);
    assert_eq!(fh.ctrl.tile_info.tile_rows, 2);
    assert_eq!(fh.ctrl.tile_info.tile_size_bytes, 1);
    assert_eq!(fh.ctrl.quantization.base_q_idx, 100);
    assert_eq!(fh.ctrl.loop_filter.level, [10, 10, 5, 5]);
    assert_eq!(fh.ctrl.cdef.y_pri_strength[0], 3);

    // 4 tiles: 1-bit tile_start_and_end_present=0 (byte-aligned), then 3 sizes (minus 1) + payloads.
    let tg_payload = [
        0x00, // tile_start_and_end_present = 0
        2, 0x11, 0x12, 0x13, // tile 0: size 3
        1, 0x21, 0x22, // tile 1: size 2
        0, 0x31, // tile 2: size 1
        0x41, 0x42, 0x43, 0x44, // tile 3: remainder size 4
    ];
    let tg = parse_tile_group(&tg_payload, &fh.ctrl.tile_info, 100).unwrap();
    assert_eq!(tg.entries.len(), 4);
    assert_eq!(tg.entries[0], TileGroupEntry { tile_offset: 102, tile_size: 3, tile_row: 0, tile_col: 0 });
    assert_eq!(tg.entries[1], TileGroupEntry { tile_offset: 106, tile_size: 2, tile_row: 0, tile_col: 1 });
    assert_eq!(tg.entries[2], TileGroupEntry { tile_offset: 109, tile_size: 1, tile_row: 1, tile_col: 0 });
    assert_eq!(tg.entries[3], TileGroupEntry { tile_offset: 110, tile_size: 4, tile_row: 1, tile_col: 1 });

    // Max 512 tile entries fit inside Lemnos MAX_PAYLOAD_BYTES (16384) and Styx WORK_BYTES (32768).
    let max_entries = vec![TileGroupEntry::default(); MAX_TILE_COUNT];
    let max_tile_bytes = controls::tile_group_entries_bytes(&max_entries);
    assert_eq!(max_tile_bytes.len(), 512 * 16);
    assert!(
        SEQUENCE_BYTES + FRAME_BYTES + max_tile_bytes.len() + FILM_GRAIN_BYTES <= MAX_PAYLOAD_BYTES
    );
    assert!(MAX_PAYLOAD_BYTES < work::WORK_BYTES);

    // setup_shear() checks (AV1 7.11.3.6).
    assert!(setup_shear(&[0, 0, 1 << 16, 0, 0, 1 << 16])); // identity
    assert!(setup_shear(&[100, -50, 65345, -5000, 5000, 65345])); // valid ~4.4 deg rotation
    assert!(!setup_shear(&[100, -50, 64769, -10000, 10000, 64769])); // 4*|a|+7*|b| >= 65536
    assert!(!setup_shear(&[0, 0, 0, 0, 0, 1 << 16])); // degenerate zero
    assert!(!setup_shear(&[0, 0, 1 << 15, 0, 0, 1 << 16])); // 0.5x scale (out of shear bound)
    assert!(!setup_shear(&[0, 0, 1 << 16, 20000, 0, 1 << 16])); // excessive shear
}

#[test]
fn dpb_show_existing_frame_and_non_shown_altref() {
    let seq: SequenceHeader = parse_sequence_header(&build_seq_hdr(320, 240, 8, false)).unwrap();
    let mut dpb = Dpb::new();
    let key = parse_frame_header(&build_key_frame_hdr(false, 0), &seq, &dpb, 0).unwrap();
    dpb.refresh(key.refresh_frame_flags, key.to_dpb_slot(&seq, 1_000));
    assert_eq!(dpb.reference_frame_ts(), [1_000; 8]);

    let alt = parse_frame_header(
        &build_inter_frame_hdr(false, true, 1 << 7, 4, [0; 7]),
        &seq,
        &dpb,
        0,
    )
    .unwrap();
    dpb.refresh(alt.refresh_frame_flags, alt.to_dpb_slot(&seq, 2_000));
    assert_eq!(dpb.reference_frame_ts()[7], 2_000);
    assert_eq!(dpb.reference_frame_ts()[0], 1_000);

    let hints = dpb.order_hints(&[0, 0, 0, 7, 7, 7, 7]);
    assert_eq!(hints[0], 0); // INTRA_FRAME
    assert_eq!(hints[1], 0); // LAST -> slot 0
    assert_eq!(hints[4], 4); // GOLDEN -> slot 7

    let shown = dpb.show_existing(7).unwrap();
    assert_eq!(shown.stamp_ns, 2_000);
    assert_eq!(dpb.last_shown_stamp_ns, Some(2_000));
    assert!(!dpb.slot(7).unwrap().showable_frame);
    assert_eq!(get_relative_dist(4, 0, 8), 4);
    assert_eq!(get_relative_dist(0, 4, 8), -4);

    let refs = dpb.set_frame_refs(2, 8, 0, 7);
    assert_eq!(refs[0], 0); // LAST
    assert_eq!(refs[3], 7); // GOLDEN
}

#[test]
fn controls_serialization_matches_abi_offsets() {
    let seq = Sequence {
        flags: 0x1122_3344,
        seq_profile: 2,
        order_hint_bits: 8,
        bit_depth: 10,
        reserved: 0,
        max_frame_width_minus_1: 1919,
        max_frame_height_minus_1: 1079,
    };
    let sb = seq.to_bytes();
    assert_eq!(sb.len(), SEQUENCE_BYTES);
    assert_eq!(u32::from_le_bytes(sb[0..4].try_into().unwrap()), 0x1122_3344);
    assert_eq!(
        u16::from_le_bytes(sb[offset_of!(Sequence, max_frame_width_minus_1)..][..2].try_into().unwrap()),
        1919
    );
    assert_eq!(
        u16::from_le_bytes(sb[offset_of!(Sequence, max_frame_height_minus_1)..][..2].try_into().unwrap()),
        1079
    );

    let mut frame = Frame::default();
    frame.tile_info.tile_size_bytes = 3;
    frame.quantization.base_q_idx = 123;
    frame.superres_denom = 12;
    frame.segmentation.feature_data[2][3] = -42;
    frame.loop_filter.ref_deltas[4] = -1;
    frame.cdef.uv_sec_strength[7] = 2;
    frame.global_motion.invalid = 0x5a;
    frame.flags = 0xdead_beef;
    frame.current_frame_id = 77;
    frame.order_hints[3] = 99;
    frame.reference_frame_ts[6] = 0x0102_0304_0506_0708;
    frame.ref_frame_idx[5] = -1;
    frame.refresh_frame_flags = 0xa5;

    let fb = frame.to_bytes();
    assert_eq!(fb.len(), FRAME_BYTES);
    assert_eq!(fb[1036], 3);
    assert_eq!(fb[offset_of!(Frame, quantization) + 1], 123);
    assert_eq!(fb[offset_of!(Frame, superres_denom)], 12);
    assert_eq!(
        u32::from_le_bytes(fb[offset_of!(Frame, flags)..][..4].try_into().unwrap()),
        0xdead_beef
    );
    assert_eq!(
        u32::from_le_bytes(fb[offset_of!(Frame, current_frame_id)..][..4].try_into().unwrap()),
        77
    );
    assert_eq!(
        u64::from_le_bytes(fb[offset_of!(Frame, reference_frame_ts) + 6 * 8..][..8].try_into().unwrap()),
        0x0102_0304_0506_0708
    );
    assert_eq!(fb[offset_of!(Frame, ref_frame_idx) + 5] as i8, -1);
    assert_eq!(fb[offset_of!(Frame, refresh_frame_flags)], 0xa5);

    let mut fg = FilmGrain::default();
    fg.grain_seed = 0x4321;
    fg.ar_coeffs_cr_plus_128[0] = 177;
    fg.cr_offset = 259;
    let fgb = fg.to_bytes();
    assert_eq!(fgb.len(), FILM_GRAIN_BYTES);
    assert_eq!(
        u16::from_le_bytes(fgb[offset_of!(FilmGrain, grain_seed)..][..2].try_into().unwrap()),
        0x4321
    );
    assert_eq!(fgb[offset_of!(FilmGrain, ar_coeffs_cr_plus_128)], 177);
    assert_eq!(
        u16::from_le_bytes(fgb[offset_of!(FilmGrain, cr_offset)..][..2].try_into().unwrap()),
        259
    );
}

#[test]
fn av1_decoder_emits_key_inter_and_zero_decode_show_existing() {
    let jobs = Arc::new(Mutex::new(Vec::new()));
    let jobs_ref = jobs.clone();
    let mut dec = Av1Decoder::new(move || Ok(Box::new(Sim(jobs_ref.clone())) as Box<dyn Session>));

    let pool = FramePool::host(4, BufferSize::new(320 * 240 * 3 / 2, 0)).unwrap();
    let mut out = make_picture(&pool, 1_000);

    // Frame 1: TD + SeqHdr + OBU_FRAME (keyframe, 2x2 tiles)
    let mut au1 = Vec::new();
    au1.extend_from_slice(&wrap_obu(OBU_TEMPORAL_DELIMITER, None, &[], true));
    au1.extend_from_slice(&wrap_obu(
        OBU_SEQUENCE_HEADER,
        None,
        &build_seq_hdr(320, 240, 8, false),
        true,
    ));
    let mut kf_payload = build_key_frame_hdr(true, 0);
    kf_payload.extend_from_slice(&[0x00, 0, 0xaa, 0, 0xbb, 0, 0xcc, 0xdd]);
    au1.extend_from_slice(&wrap_obu(OBU_FRAME, None, &kf_payload, true));

    let in1 = make_bitstream(&pool, &au1, 1_000);
    dec.decode(&in1, &mut out).unwrap();

    assert_eq!(dec.last_shown_stamp_ns(), Some(1_000));
    {
        let recorded = jobs.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].coded, PIX_FMT_AV1_FRAME);
        assert_eq!(recorded[0].stamp_ns, 1_000);
        let tags: Vec<u32> = recorded[0].controls.iter().map(|(t, _)| *t).collect();
        assert_eq!(tags, vec![CID_SEQUENCE, CID_FRAME, CID_TILE_GROUP_ENTRY]);
        assert_eq!(recorded[0].controls[0].1.len(), SEQUENCE_BYTES);
        assert_eq!(recorded[0].controls[1].1.len(), FRAME_BYTES);
        assert_eq!(recorded[0].controls[2].1.len(), 4 * TILE_GROUP_ENTRY_BYTES);
    }

    // Frame 2: non-shown altref (OBU_FRAME_HEADER + OBU_TILE_GROUP), refreshes slot 7.
    let mut au2 = Vec::new();
    au2.extend_from_slice(&wrap_obu(
        OBU_FRAME_HEADER,
        None,
        &build_inter_frame_hdr(false, true, 1 << 7, 4, [0; 7]),
        true,
    ));
    au2.extend_from_slice(&wrap_obu(OBU_TILE_GROUP, None, &[0xde, 0xad, 0xbe, 0xef], true));
    let in2 = make_bitstream(&pool, &au2, 2_000);
    dec.decode(&in2, &mut out).unwrap();

    assert_eq!(dec.last_shown_stamp_ns(), Some(1_000)); // still showing keyframe
    {
        let recorded = jobs.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[1].stamp_ns, 2_000);
        let fb = &recorded[1].controls[1].1;
        let ts0 = u64::from_le_bytes(fb[offset_of!(Frame, reference_frame_ts)..][..8].try_into().unwrap());
        assert_eq!(ts0, 1_000);
    }

    // Frame 3: show_existing_frame(7) -> zero-decode re-display!
    let au3 = wrap_obu(OBU_FRAME_HEADER, None, &build_show_existing_hdr(7), true);
    let in3 = make_bitstream(&pool, &au3, 3_000);
    dec.decode(&in3, &mut out).unwrap();

    assert_eq!(dec.last_shown_stamp_ns(), Some(2_000));
    assert_eq!(jobs.lock().unwrap().len(), 2); // no new job dispatched!

    // Routing check for AV01/AV1F/VP90.
    let av1d = CodecBlockInfo {
        index: 0,
        name: "av1d".into(),
        driver: "rkav1d".into(),
        kind: classify_block("av1d", "rkav1d"),
        job_stream: Some("jobs".into()),
        probe_error: None,
    };
    assert_eq!(
        select_decoder_for(&[av1d.clone()], FourCc::new(*b"AV1F")),
        Some(av1d)
    );
}
