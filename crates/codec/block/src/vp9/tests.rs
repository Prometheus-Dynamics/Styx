//! Unit tests for the VP9 stateless decoder: superframe splitting, uncompressed header parsing,
//! boolean decoder (9.2), compressed header probabilities (6.3), 8-slot reference pool + 4 frame
//! contexts, ABI byte-layout checks vs Lemnos `v4l2/vp9.rs`, and end-to-end `Vp9Decoder` job
//! emission for both Hantro G2 and `rkvdec` profiles.

use std::mem::offset_of;
use std::sync::{Arc, Mutex};

use lemnos_contract_codec_block::work::Work;
use styx_codec_api::{CodecError, Decoder, FourCc};
use styx_format::{MediaFormat, Resolution};
use styx_frame::{BufferSize, FrameEntry, FramePool, Layouts, PlaneLayout, packed_layouts};

use super::bool_dec::{BoolDecoder, BoolEncoder};
use super::compressed_hdr::parse_compressed_header;
use super::controls::{
    CID_COMPRESSED_HDR, CID_FRAME, COMPRESSED_HDR_BYTES, CompressedHdr, FRAME_BYTES, Frame,
    PIX_FMT_VP9_FRAME, frame_flags, interp_filter, reference_mode, reset_frame_ctx, sign_bias,
    tx_mode,
};
use super::decoder::{VP90, Vp9Decoder, Vp9DriverProfile};
use super::dpb::{Dpb, default_frame_context};
use super::header::{FRAME_SYNC_CODE, parse_uncompressed_header, split_superframe};
use crate::decoder::Session;
use crate::work::{self, SLOT_PICTURE, SLOT_SOURCE, TAG_SETUP, TAG_STAMP};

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

fn build_compressed_header(is_intra: bool, high_prec_mv: bool, allow_comp: bool) -> Vec<u8> {
    let mut enc = BoolEncoder::new();
    enc.write_bit(false); // marker bit = 0
    enc.write_literal(tx_mode::ALLOW_16X16 as u32, 2); // tx_mode = 2 (no SELECT extra bit)
    // read_coef_probs() for tx_size 0..=2: all unchanged
    for _ in 0..=2 {
        enc.write_bit(false);
    }
    // skip probs (3): all unchanged (prob 252 => false means keep)
    for _ in 0..3 {
        enc.write_bool(false, 252);
    }
    if !is_intra {
        // inter_mode (7*3)
        for _ in 0..21 {
            enc.write_bool(false, 252);
        }
        // interp_filter not written unless SWITCHABLE
        // is_inter (4)
        for _ in 0..4 {
            enc.write_bool(false, 252);
        }
        // frame_reference_mode()
        if allow_comp {
            enc.write_bit(true);
            enc.write_bit(true); // SELECT
            // comp_mode (5)
            for _ in 0..5 {
                enc.write_bool(false, 252);
            }
            // single_ref (5*2)
            for _ in 0..10 {
                enc.write_bool(false, 252);
            }
            // comp_ref (5)
            for _ in 0..5 {
                enc.write_bool(false, 252);
            }
        } else {
            // single_ref (5*2)
            for _ in 0..10 {
                enc.write_bool(false, 252);
            }
        }
        // y_mode (4*9)
        for _ in 0..36 {
            enc.write_bool(false, 252);
        }
        // partition (16*3)
        for _ in 0..48 {
            enc.write_bool(false, 252);
        }
        // mv_probs
        for _ in 0..3 {
            enc.write_bool(false, 252); // joint
        }
        for _ in 0..2 {
            enc.write_bool(false, 252); // sign
            for _ in 0..10 {
                enc.write_bool(false, 252); // classes
            }
            enc.write_bool(false, 252); // class0_bit
            for _ in 0..10 {
                enc.write_bool(false, 252); // bits
            }
        }
        for _ in 0..2 {
            for _ in 0..6 {
                enc.write_bool(false, 252); // class0_fr
            }
            for _ in 0..3 {
                enc.write_bool(false, 252); // fr
            }
        }
        if high_prec_mv {
            for _ in 0..4 {
                enc.write_bool(false, 252);
            }
        }
    }
    enc.finish()
}

fn build_key_frame(width: u16, height: u16, show: bool) -> Vec<u8> {
    let ch = build_compressed_header(true, false, false);
    let mut w = BitWriter::default();
    w.u(2, 2); // frame_marker = 2
    w.bit(false); // profile_low
    w.bit(false); // profile_high (profile 0)
    w.bit(false); // show_existing_frame
    w.bit(false); // frame_type = KEY_FRAME
    w.bit(show);
    w.bit(false); // error_resilient_mode
    for &b in &FRAME_SYNC_CODE {
        w.u(8, u32::from(b));
    }
    w.u(3, 1); // color_space = BT.601
    w.bit(false); // color_range limited
    w.u(16, u32::from(width - 1));
    w.u(16, u32::from(height - 1));
    w.bit(false); // render_and_frame_size_different
    w.bit(true); // refresh_frame_context
    w.bit(false); // frame_parallel_decoding_mode
    w.u(2, 1); // frame_context_idx = 1
    // loop_filter
    w.u(6, 12); // level
    w.u(3, 3); // sharpness
    w.bit(false); // delta_enabled
    // quant
    w.u(8, 80); // base_q_idx
    w.bit(false);
    w.bit(false);
    w.bit(false);
    // seg
    w.bit(false);
    // tile_info (width=320 => sb64_cols=5 => max_log2_cols=0 => no bits)
    w.bit(false); // tile_rows_log2 = 0
    w.u(16, ch.len() as u32);
    w.align();
    let mut frame = w.bytes();
    frame.extend_from_slice(&ch);
    frame.extend_from_slice(&[0xaa, 0xbb, 0xcc]); // dummy tile payload
    frame
}

fn build_inter_frame(
    ref_slots: [u8; 3],
    biases: [bool; 3],
    refresh_flags: u8,
    ctx_idx: u8,
) -> Vec<u8> {
    let allow_comp = !(biases[0] == biases[1] && biases[0] == biases[2]);
    let ch = build_compressed_header(false, true, allow_comp);
    let mut w = BitWriter::default();
    w.u(2, 2);
    w.bit(false);
    w.bit(false); // profile 0
    w.bit(false); // show_existing_frame
    w.bit(true); // INTER_FRAME
    w.bit(true); // show_frame
    w.bit(false); // error_resilient_mode
    w.u(2, 0); // reset_frame_context = NONE
    w.u(8, u32::from(refresh_flags));
    for s in ref_slots {
        w.u(3, u32::from(s));
    }
    for b in biases {
        w.bit(b);
    }
    w.bit(true); // found_ref[0] = true (frame_size_with_refs)
    w.bit(false); // render_and_frame_size_different
    w.bit(true); // allow_high_precision_mv
    w.bit(false); // is_filter_switchable
    w.u(2, 1); // EIGHTTAP
    w.bit(true); // refresh_frame_context
    w.bit(false); // parallel_dec_mode
    w.u(2, u32::from(ctx_idx));
    // lf
    w.u(6, 8);
    w.u(3, 1);
    w.bit(false);
    // quant
    w.u(8, 70);
    w.bit(false);
    w.bit(false);
    w.bit(false);
    // seg
    w.bit(false);
    // tile rows
    w.bit(false);
    w.u(16, ch.len() as u32);
    w.align();
    let mut frame = w.bytes();
    frame.extend_from_slice(&ch);
    frame.extend_from_slice(&[0x11, 0x22]);
    frame
}

fn build_show_existing_frame(slot_idx: u8) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.u(2, 2); // frame_marker
    w.bit(false);
    w.bit(false); // profile 0
    w.bit(true); // show_existing_frame
    w.u(3, u32::from(slot_idx));
    w.align();
    w.bytes()
}

fn wrap_superframe(frames: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for f in frames {
        out.extend_from_slice(f);
    }
    let marker = 0xc0u8 | (1u8 << 3) | ((frames.len() as u8 - 1) & 0x07); // 2-byte sizes
    out.push(marker);
    for f in frames {
        out.extend_from_slice(&(f.len() as u16).to_le_bytes());
    }
    out.push(marker);
    out
}

struct RecordedJob {
    coded: u32,
    source_offset: u32,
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
        assert_eq!(refs[0].slot, SLOT_SOURCE);
        assert_eq!(refs[1].slot, SLOT_PICTURE);
        self.0.lock().unwrap().push(RecordedJob {
            coded,
            source_offset: refs[0].offset,
            stamp_ns,
            controls,
        });
        Ok(0)
    }
}

fn make_bitstream(pool: &FramePool, data: &[u8], stamp: u64) -> styx_codec_api::FrameLease {
    let layouts = Layouts::new(&[PlaneLayout::new(0, data.len(), data.len())]).unwrap();
    let format = MediaFormat::with_defaults(VP90, Resolution::new(320, 240).unwrap());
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
fn superframe_splitter_handles_normal_and_superframe() {
    let normal = [0x82u8, 0x01, 0x02, 0x03];
    assert_eq!(split_superframe(&normal).unwrap(), vec![&normal[..]]);

    let f1 = [1u8, 2, 3, 4];
    let f2 = [5u8, 6, 7];
    let sf = wrap_superframe(&[&f1, &f2]);
    let split = split_superframe(&sf).unwrap();
    assert_eq!(split, vec![&f1[..], &f2[..]]);

    // Mismatched leading marker => treated as normal frame.
    let bad = [1u8, 2, 3, 4, 0xc0];
    assert_eq!(split_superframe(&bad).unwrap(), vec![&bad[..]]);
}

#[test]
fn uncompressed_header_key_and_inter() {
    let mut dpb = Dpb::new();
    let kf = build_key_frame(320, 240, true);
    let h1 = parse_uncompressed_header(&kf, &dpb).unwrap();
    assert!(h1.key_frame);
    assert!(h1.show_frame);
    assert_eq!(h1.ctrl.frame_width_minus_1, 319);
    assert_eq!(h1.ctrl.frame_height_minus_1, 239);
    assert_eq!(h1.ctrl.lf.level, 12);
    assert_eq!(h1.ctrl.quant.base_q_idx, 80);
    assert_eq!(h1.frame_context_idx, 1);
    dpb.refresh(h1.refresh_frame_flags, h1.to_ref_slot(5_000));

    let pf = build_inter_frame([0, 1, 2], [false, true, false], 0x02, 1);
    let h2 = parse_uncompressed_header(&pf, &dpb).unwrap();
    assert!(!h2.key_frame);
    assert_eq!(h2.ctrl.last_frame_ts, 5_000);
    assert_eq!(h2.ctrl.golden_frame_ts, 5_000);
    assert_eq!(h2.ctrl.alt_frame_ts, 5_000);
    assert_eq!(h2.ctrl.ref_frame_sign_bias, sign_bias::GOLDEN);
    assert_eq!(h2.ctrl.interpolation_filter, interp_filter::EIGHTTAP);
    assert_ne!(h2.ctrl.flags & frame_flags::ALLOW_HIGH_PREC_MV, 0);
    assert!(h2.compound_reference_allowed());

    let se = build_show_existing_frame(3);
    let h3 = parse_uncompressed_header(&se, &dpb).unwrap();
    assert!(h3.show_existing_frame);
    assert_eq!(h3.frame_to_show_map_idx, 3);
}

#[test]
fn bool_decoder_round_trips_literals_and_biased_probs() {
    let mut enc = BoolEncoder::new();
    enc.write_bit(false); // marker bit
    enc.write_literal(0b10110, 5);
    let pattern = [
        (true, 10),
        (false, 252),
        (true, 240),
        (false, 128),
        (true, 200),
        (false, 15),
    ];
    for &(bit, prob) in &pattern {
        enc.write_bool(bit, prob);
    }
    let buf = enc.finish();

    let mut dec = BoolDecoder::new(&buf).unwrap();
    assert_eq!(dec.read_literal(5).unwrap(), 0b10110);
    for &(bit, prob) in &pattern {
        assert_eq!(dec.read_bool(prob).unwrap(), bit);
    }
}

#[test]
fn compressed_header_parses_key_and_inter_probs() {
    let mut dpb = Dpb::new();
    let kf = build_key_frame(320, 240, true);
    let h1 = parse_uncompressed_header(&kf, &dpb).unwrap();
    let ch1 = &kf[h1.uncompressed_header_size as usize..][..h1.compressed_header_size as usize];
    let (ctx1, rm1) = parse_compressed_header(ch1, &h1, dpb.context(h1.frame_context_idx)).unwrap();
    assert_eq!(ctx1.tx_mode, tx_mode::ALLOW_16X16);
    assert_eq!(rm1, reference_mode::SINGLE_REFERENCE);
    dpb.refresh(h1.refresh_frame_flags, h1.to_ref_slot(1_000));

    let pf = build_inter_frame([0, 1, 2], [false, true, false], 1, 1);
    let h2 = parse_uncompressed_header(&pf, &dpb).unwrap();
    let ch2 = &pf[h2.uncompressed_header_size as usize..][..h2.compressed_header_size as usize];
    let (ctx2, rm2) = parse_compressed_header(ch2, &h2, dpb.context(h2.frame_context_idx)).unwrap();
    assert_eq!(ctx2.tx_mode, tx_mode::ALLOW_16X16);
    assert_eq!(rm2, reference_mode::SELECT);
}

#[test]
fn dpb_8_slots_and_4_frame_contexts() {
    let mut dpb = Dpb::new();
    let mut custom = default_frame_context();
    custom.skip = [1, 2, 3];
    dpb.store_context(1, custom);
    dpb.store_context(2, custom);
    assert_eq!(dpb.context(1).skip, [1, 2, 3]);
    dpb.apply_context_reset(reset_frame_ctx::SPEC, 1);
    assert_eq!(dpb.context(1).skip, default_frame_context().skip);
    assert_eq!(dpb.context(2).skip, [1, 2, 3]);
    dpb.apply_context_reset(reset_frame_ctx::ALL, 0);
    assert_eq!(dpb.context(2).skip, default_frame_context().skip);
}

#[test]
fn controls_serialization_matches_abi_offsets() {
    let mut frame = Frame::default();
    frame.lf.level = 33;
    frame.quant.base_q_idx = 55;
    frame.seg.tree_probs = [1, 2, 3, 4, 5, 6, 7];
    frame.flags = 0x0000_023f;
    frame.compressed_header_size = 1234;
    frame.last_frame_ts = 0x1122_3344_5566_7788;
    frame.alt_frame_ts = 0x0102_0304_0506_0708;
    frame.tile_rows_log2 = 2;
    frame.reference_mode = reference_mode::SELECT;

    let fb = frame.to_bytes();
    assert_eq!(fb.len(), FRAME_BYTES);
    assert_eq!(fb[offset_of!(Frame, lf) + 6], 33);
    assert_eq!(fb[offset_of!(Frame, quant)], 55);
    assert_eq!(
        u32::from_le_bytes(fb[offset_of!(Frame, flags)..][..4].try_into().unwrap()),
        0x0000_023f
    );
    assert_eq!(
        u16::from_le_bytes(fb[offset_of!(Frame, compressed_header_size)..][..2].try_into().unwrap()),
        1234
    );
    assert_eq!(
        u64::from_le_bytes(fb[offset_of!(Frame, last_frame_ts)..][..8].try_into().unwrap()),
        0x1122_3344_5566_7788
    );
    assert_eq!(
        u64::from_le_bytes(fb[offset_of!(Frame, alt_frame_ts)..][..8].try_into().unwrap()),
        0x0102_0304_0506_0708
    );
    assert_eq!(fb[offset_of!(Frame, tile_rows_log2)], 2);
    assert_eq!(fb[offset_of!(Frame, reference_mode)], reference_mode::SELECT);

    let mut ch = CompressedHdr::default();
    ch.tx_mode = tx_mode::SELECT;
    ch.coef[3][1][1][5][5][2] = 222;
    ch.skip = [192, 128, 64];
    ch.y_mode[3][8] = 99;
    ch.mv.hp = [111, 222];
    let cb = ch.to_bytes();
    assert_eq!(cb.len(), COMPRESSED_HDR_BYTES);
    assert_eq!(cb[0], tx_mode::SELECT);
    assert_eq!(cb[offset_of!(CompressedHdr, skip)..][..3], [192, 128, 64]);
    assert_eq!(cb[offset_of!(CompressedHdr, y_mode) + 3 * 9 + 8], 99);
    assert_eq!(cb[COMPRESSED_HDR_BYTES - 2..], [111, 222]);
}

#[test]
fn vp9_decoder_emits_hantro_and_rkvdec_profiles_with_superframe() {
    let jobs = Arc::new(Mutex::new(Vec::new()));
    let jobs_ref = jobs.clone();
    let mut dec = Vp9Decoder::new(move || Ok(Box::new(Sim(jobs_ref.clone())) as Box<dyn Session>));
    dec.set_driver_profile(Vp9DriverProfile::hantro());

    let pool = FramePool::host(4, BufferSize::new(320 * 240 * 3 / 2, 0)).unwrap();
    let mut out = make_picture(&pool, 1_000);

    // Superframe: non-shown altref keyframe + shown inter frame referencing it.
    let kf = build_key_frame(320, 240, false);
    let pf = build_inter_frame([0, 0, 0], [false, true, false], 0x02, 1);
    let sf = wrap_superframe(&[&kf, &pf]);

    let input = make_bitstream(&pool, &sf, 1_000);
    dec.decode(&input, &mut out).unwrap();

    assert_eq!(dec.last_shown_stamp_ns(), Some(2_000));
    {
        let recorded = jobs.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].coded, PIX_FMT_VP9_FRAME);
        assert_eq!(recorded[0].stamp_ns, 1_000);
        assert_eq!(recorded[0].source_offset, 0);
        assert_eq!(
            recorded[0].controls.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            vec![CID_FRAME, CID_COMPRESSED_HDR]
        );
        assert_eq!(recorded[0].controls[0].1.len(), FRAME_BYTES);
        assert_eq!(recorded[0].controls[1].1.len(), COMPRESSED_HDR_BYTES);

        assert_eq!(recorded[1].stamp_ns, 2_000);
        assert_eq!(recorded[1].source_offset, kf.len() as u32);
        let fb = &recorded[1].controls[0].1;
        let last_ts = u64::from_le_bytes(fb[offset_of!(Frame, last_frame_ts)..][..8].try_into().unwrap());
        assert_eq!(last_ts, 1_000);
        assert_eq!(fb[offset_of!(Frame, reference_mode)], reference_mode::SELECT);
    }

    // show_existing_frame(0) -> zero extra job!
    let se = build_show_existing_frame(0);
    let se_in = make_bitstream(&pool, &se, 2_000);
    dec.decode(&se_in, &mut out).unwrap();
    assert_eq!(dec.last_shown_stamp_ns(), Some(1_000));
    assert_eq!(jobs.lock().unwrap().len(), 2);

    // rkvdec profile omits CID_COMPRESSED_HDR.
    dec.set_driver_profile(Vp9DriverProfile::rkvdec());
    let kf2 = build_key_frame(320, 240, true);
    let k_in = make_bitstream(&pool, &kf2, 3_000);
    dec.decode(&k_in, &mut out).unwrap();
    let recorded = jobs.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    assert_eq!(
        recorded[2].controls.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
        vec![CID_FRAME]
    );
}

#[test]
fn default_frame_context_matches_vp9_spec_10_6_tables() {
    let ctx = default_frame_context();

    // Exact shape: [4][2][2][6][6][3] = 1728 entries.
    assert_eq!(ctx.coef.len(), 4);
    assert_eq!(std::mem::size_of_val(&ctx.coef), 4 * 2 * 2 * 6 * 6 * 3);

    // Non-coef table fix verified against v4l2-vp9.c (`v4l2_vp9_default_probs.single_ref`).
    assert_eq!(
        ctx.single_ref,
        [[33, 16], [77, 74], [142, 142], [172, 170], [238, 247]]
    );

    // Spot-check entries across all 4 tx sizes, intra+inter, Y+UV, bands 0..5, contexts 0..5.
    assert_eq!(ctx.coef[0][0][0][0][0], [195, 29, 183]); // 4x4 Y intra band 0 ctx 0
    assert_eq!(ctx.coef[0][0][0][5][5], [3, 12, 31]); // 4x4 Y intra band 5 ctx 5
    assert_eq!(ctx.coef[0][1][1][3][4], [1, 44, 85]); // 4x4 UV inter band 3 ctx 4
    assert_eq!(ctx.coef[1][0][0][0][2], [6, 31, 56]); // 8x8 Y intra band 0 ctx 2
    assert_eq!(ctx.coef[1][1][1][5][5], [1, 23, 41]); // 8x8 UV inter band 5 ctx 5
    assert_eq!(ctx.coef[2][0][1][2][3], [1, 60, 101]); // 16x16 Y inter band 2 ctx 3
    assert_eq!(ctx.coef[2][1][0][4][2], [1, 88, 142]); // 16x16 UV intra band 4 ctx 2
    assert_eq!(ctx.coef[3][0][0][0][0], [17, 38, 140]); // 32x32 Y intra band 0 ctx 0
    assert_eq!(ctx.coef[3][0][1][1][5], [10, 49, 61]); // 32x32 Y inter band 1 ctx 5
    assert_eq!(ctx.coef[3][1][0][3][1], [24, 130, 194]); // 32x32 UV intra band 3 ctx 1
    assert_eq!(ctx.coef[3][1][1][5][5], [1, 16, 6]); // 32x32 UV inter band 5 ctx 5

    // Verify no leftover uniform [128, 128, 128] rows, and band 0 contexts 3..5 are zero-padded.
    let mut active_rows = 0usize;
    let mut pad_rows = 0usize;
    for tx in 0..4 {
        for plane in 0..2 {
            for is_inter in 0..2 {
                for band in 0..6 {
                    for c in 0..6 {
                        let row = ctx.coef[tx][plane][is_inter][band][c];
                        assert_ne!(
                            row,
                            [128, 128, 128],
                            "uniform 128 placeholder at [{tx}][{plane}][{is_inter}][{band}][{c}]"
                        );
                        if band == 0 && c >= 3 {
                            assert_eq!(row, [0, 0, 0]);
                            pad_rows += 1;
                        } else {
                            assert_ne!(row, [0, 0, 0]);
                            active_rows += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(pad_rows, 4 * 2 * 2 * 3);
    assert_eq!(active_rows, 4 * 2 * 2 * (3 + 5 * 6));
}
