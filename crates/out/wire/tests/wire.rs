//! Codec, chunking, and `FrameReceiver` tests.

use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};
use styx_wire::{
    AssembleError, ChunkHeader, FrameChunks, FrameDescriptor, HEADER_LEN, MAX_CHUNKS,
    StaticFrameAssembler, StridedFrameChunks, VERSION, WireError,
};

#[cfg(feature = "frame")]
use styx_frame::{AcquireError, BufferSize, FramePool};
#[cfg(feature = "frame")]
use styx_wire::{COPY_WIRE_IN, FrameReceiver, ReceiveError, copy_counters};

#[test]
fn header_round_trips_all_fields() {
    let fmt = MediaFormat::new(
        FourCc::RGBR,
        Resolution::new(172, 320).unwrap(),
        ColorSpace::Srgb,
        ColorRange::Full,
    );
    let desc = FrameDescriptor::new(fmt, 344, 172 * 320 * 2).unwrap();
    let header = ChunkHeader {
        seq: 0x0123_4567_89ab_cdef,
        chunk_index: 3,
        chunk_count: 14,
        chunk_offset: 24_000,
        frame: desc,
    };
    let payload = [0xaa_u8; 64];
    let mut packet = [0_u8; HEADER_LEN + 64];
    let written = header.encode_packet(&payload, &mut packet).unwrap();
    assert_eq!(written, HEADER_LEN + 64);

    let (decoded, decoded_payload) = ChunkHeader::decode(&packet[..written]).unwrap();
    assert_eq!(decoded, header);
    assert_eq!(decoded_payload, &payload);
}

#[test]
fn decoder_rejects_malformed_packets() {
    assert_eq!(
        ChunkHeader::decode(&[0_u8; HEADER_LEN - 1]),
        Err(WireError::Truncated)
    );

    let desc = FrameDescriptor::packed(FourCc::R8, 16, 8).unwrap();
    let header = ChunkHeader::single(1, desc);
    let mut packet = [0_u8; HEADER_LEN + 128];
    header.encode_packet(&[7_u8; 128], &mut packet).unwrap();

    // Bad version.
    let mut bad = packet;
    bad[0] = VERSION + 1;
    assert_eq!(ChunkHeader::decode(&bad), Err(WireError::Version(2)));

    // Unknown flags.
    let mut bad = packet;
    bad[1] = 0x04;
    assert_eq!(ChunkHeader::decode(&bad), Err(WireError::UnknownFlags(4)));

    // Empty payload.
    assert_eq!(
        ChunkHeader::decode(&packet[..HEADER_LEN]),
        Err(WireError::EmptyPayload)
    );

    // Zero width.
    let mut bad = packet;
    bad[12..16].copy_from_slice(&0_u32.to_le_bytes());
    assert_eq!(ChunkHeader::decode(&bad), Err(WireError::Zero));

    // Zero chunk_count.
    let mut bad = packet;
    bad[6..8].copy_from_slice(&0_u16.to_le_bytes());
    assert_eq!(ChunkHeader::decode(&bad), Err(WireError::InvalidChunk));

    // chunk_index >= chunk_count.
    let mut bad = packet;
    bad[4..6].copy_from_slice(&1_u16.to_le_bytes());
    assert_eq!(ChunkHeader::decode(&bad), Err(WireError::InvalidChunk));

    // chunk_count > MAX_CHUNKS.
    let mut bad = packet;
    bad[6..8].copy_from_slice(&(MAX_CHUNKS + 1).to_le_bytes());
    assert_eq!(ChunkHeader::decode(&bad), Err(WireError::InvalidChunk));

    // Single-chunk packet with shortened payload.
    assert_eq!(
        ChunkHeader::decode(&packet[..HEADER_LEN + 64]),
        Err(WireError::InvalidChunk)
    );

    // Offset + payload past total_len.
    let mut bad = packet;
    bad[6..8].copy_from_slice(&2_u16.to_le_bytes());
    bad[28..32].copy_from_slice(&64_u32.to_le_bytes());
    assert_eq!(ChunkHeader::decode(&bad), Err(WireError::OutOfBounds));
}

#[test]
fn chunker_splits_rgb565_frame_for_serial_mtu() {
    // 172x320 RGB565 big-endian = 110,080 bytes; over 8192-byte Orion serial packets.
    let desc = FrameDescriptor::packed(FourCc::RGBR, 172, 320).unwrap();
    assert_eq!(desc.stride, 344);
    assert_eq!(desc.total_len, 110_080);

    let frame_bytes: Vec<u8> = (0..desc.total_len as usize)
        .map(|i| ((i * 31) ^ (i >> 8)) as u8)
        .collect();
    let mut chunks = FrameChunks::new(42, desc, &frame_bytes, 8192).unwrap();
    assert_eq!(chunks.max_payload_len(), 8192 - HEADER_LEN);
    assert_eq!(chunks.chunk_count(), 14);
    assert_eq!(chunks.len(), 14);

    let mut tx_buf = [0_u8; 8192];
    let mut reassembled = vec![0_u8; frame_bytes.len()];
    let mut seen = 0u16;

    while let Some(res) = chunks.next_into(&mut tx_buf) {
        let len = res.unwrap();
        assert!(len <= 8192);
        let (hdr, payload) = ChunkHeader::decode(&tx_buf[..len]).unwrap();
        assert_eq!(hdr.seq, 42);
        assert_eq!(hdr.chunk_index, seen);
        assert_eq!(hdr.chunk_count, 14);
        let start = hdr.chunk_offset as usize;
        reassembled[start..start + payload.len()].copy_from_slice(payload);
        seen += 1;
    }

    assert_eq!(seen, 14);
    assert_eq!(reassembled, frame_bytes);
}

#[test]
fn chunker_next_parts_is_zero_copy_and_matches_next_into() {
    let desc = FrameDescriptor::packed(FourCc::RGBP, 172, 320).unwrap();
    let frame_bytes: Vec<u8> = (0..desc.total_len as usize)
        .map(|i| ((i * 53) ^ (i >> 6)) as u8)
        .collect();

    let mut via_parts = FrameChunks::new(99, desc, &frame_bytes, 4096).unwrap();
    let mut via_into = FrameChunks::new(99, desc, &frame_bytes, 4096).unwrap();
    let mut tx_buf = [0_u8; 4096];
    let mut scatter_buf = [0_u8; 4096];
    let mut dst_fb = vec![0_u8; frame_bytes.len()];
    let mut asm = StaticFrameAssembler::new();

    let base_ptr = frame_bytes.as_ptr() as usize;
    let end_ptr = base_ptr + frame_bytes.len();
    let mut chunks_seen = 0u16;
    let mut completed = None;

    while let Some((hdr_bytes, payload)) = via_parts.next_parts() {
        // Zero-copy check: payload slice borrows directly from `frame_bytes`.
        let p = payload.as_ptr() as usize;
        assert!(p >= base_ptr && p + payload.len() <= end_ptr);

        // Matches `next_into` byte-for-byte.
        let n = via_into.next_into(&mut tx_buf).unwrap().unwrap();
        assert_eq!(n, HEADER_LEN + payload.len());
        assert_eq!(&tx_buf[..HEADER_LEN], &hdr_bytes);
        assert_eq!(&tx_buf[HEADER_LEN..n], payload);

        // Scatter-written packet decodes and reassembles cleanly.
        scatter_buf[..HEADER_LEN].copy_from_slice(&hdr_bytes);
        scatter_buf[HEADER_LEN..n].copy_from_slice(payload);
        if let Some(done) = asm.push(&scatter_buf[..n], &mut dst_fb).unwrap() {
            completed = Some(done);
        }
        chunks_seen += 1;
    }

    assert!(via_into.next_into(&mut tx_buf).is_none());
    assert_eq!(chunks_seen, via_parts.chunk_count());
    let done = completed.expect("frame completed");
    assert_eq!(done.seq, 99);
    assert_eq!(dst_fb, frame_bytes);
}

#[test]
fn strided_frame_chunks_crops_roi_zero_copy_from_1280x720_and_reassembles() {
    // 1280x720 RGB565 BE framebuffer with 64-byte padded stride (2560 + 64 = 2624 bytes/row).
    let (src_w, src_h) = (1280u32, 720u32);
    let src_stride = (src_w as usize) * 2 + 64;
    let mut fb = vec![0u8; src_stride * src_h as usize];
    for y in 0..src_h as usize {
        for x in 0..src_w as usize {
            let off = y * src_stride + x * 2;
            fb[off] = (x ^ y) as u8;
            fb[off + 1] = ((x * 3 + y * 5) & 0xFF) as u8;
        }
    }

    // Crop a 172x320 ROI at (400, 200) directly out of the 1280x720 framebuffer over 8192 B MTU.
    let (rx, ry, rw, rh) = (400u32, 200u32, 172u32, 320u32);
    let mut roi_parts = StridedFrameChunks::roi(
        55,
        FourCc::RGBR,
        &fb,
        src_w,
        src_h,
        src_stride,
        rx,
        ry,
        rw,
        rh,
        8192,
    )
    .unwrap();
    let mut roi_into = StridedFrameChunks::roi(
        55,
        FourCc::RGBR,
        &fb,
        src_w,
        src_h,
        src_stride,
        rx,
        ry,
        rw,
        rh,
        8192,
    )
    .unwrap();
    assert_eq!(roi_parts.descriptor().stride, rw * 2);
    assert_eq!(roi_parts.descriptor().total_len, rw * 2 * rh);
    assert_eq!(roi_parts.chunk_count(), 14); // 23 rows/chunk -> ceil(320/23) = 14 chunks

    // Build expected tightly packed ROI ground truth.
    let mut expected = Vec::with_capacity((rw * 2 * rh) as usize);
    for y in ry as usize..(ry + rh) as usize {
        let start = y * src_stride + (rx as usize) * 2;
        expected.extend_from_slice(&fb[start..start + (rw as usize) * 2]);
    }

    let fb_base = fb.as_ptr() as usize;
    let fb_end = fb_base + fb.len();
    let mut tx_parts = [0u8; 8192];
    let mut tx_into = [0u8; 8192];
    let mut out_fb = vec![0u8; expected.len()];
    let mut asm = StaticFrameAssembler::new();
    let mut done = None;

    while let Some((hdr_bytes, rows)) = roi_parts.next_parts() {
        let pkt_len = HEADER_LEN + rows.payload_len();
        tx_parts[..HEADER_LEN].copy_from_slice(&hdr_bytes);
        let mut pos = HEADER_LEN;
        for slice in rows {
            // Every yielded row slice borrows directly from `fb` (zero packed scratch buffer).
            let p = slice.as_ptr() as usize;
            assert!(p >= fb_base && p + slice.len() <= fb_end);
            tx_parts[pos..pos + slice.len()].copy_from_slice(slice);
            pos += slice.len();
        }
        assert_eq!(pos, pkt_len);

        // Matches `next_into` byte-for-byte.
        let n_into = roi_into.next_into(&mut tx_into).unwrap().unwrap();
        assert_eq!(n_into, pkt_len);
        assert_eq!(&tx_parts[..pkt_len], &tx_into[..n_into]);

        if let Some(c) = asm.push(&tx_parts[..pkt_len], &mut out_fb).unwrap() {
            done = Some(c);
        }
    }
    assert!(roi_into.next_into(&mut tx_into).is_none());
    let done = done.expect("ROI completed");
    assert_eq!(done.seq, 55);
    assert_eq!(done.frame.format.code, FourCc::RGBR);
    assert_eq!(done.frame.format.resolution.width.get(), rw);
    assert_eq!(done.frame.format.resolution.height.get(), rh);
    assert_eq!(out_fb, expected);
}

#[test]
fn strided_frame_chunks_splits_wide_rows_and_validates_errors() {
    // Wide row (640 R8 bytes) over tiny 300-byte MTU (max_payload = 260 -> 3 chunks/row).
    let (w, h) = (640u32, 10u32);
    let stride = 704usize;
    let src: Vec<u8> = (0..stride * h as usize).map(|i| (i * 17) as u8).collect();
    let mut chunks = StridedFrameChunks::new(7, FourCc::R8, w, h, &src, stride, 300).unwrap();
    assert_eq!(chunks.chunk_count(), 30);

    let mut tx = [0u8; 300];
    let mut out = vec![0u8; (w * h) as usize];
    let mut asm = StaticFrameAssembler::new();
    let mut done = None;
    while let Some((hdr, rows)) = chunks.next_parts() {
        assert_eq!(rows.len(), 1); // each row fragment is 1 contiguous slice
        let total = HEADER_LEN + rows.payload_len();
        tx[..HEADER_LEN].copy_from_slice(&hdr);
        rows.copy_into(&mut tx[HEADER_LEN..total]).unwrap();
        if let Some(c) = asm.push(&tx[..total], &mut out).unwrap() {
            done = Some(c);
        }
    }
    assert_eq!(done.unwrap().seq, 7);
    for y in 0..h as usize {
        assert_eq!(
            &out[y * w as usize..(y + 1) * w as usize],
            &src[y * stride..y * stride + w as usize]
        );
    }

    // Error checks: invalid ROI, stride < row_bytes, multi-plane NV12 refused.
    assert_eq!(
        StridedFrameChunks::roi(1, FourCc::R8, &src, 640, 10, stride, 600, 0, 50, 5, 1024)
            .unwrap_err(),
        WireError::InvalidRoi
    );
    assert_eq!(
        StridedFrameChunks::new(1, FourCc::R8, 640, 10, &src, 600, 1024).unwrap_err(),
        WireError::InvalidStride {
            stride: 600,
            row_bytes: 640,
        }
    );
    assert_eq!(
        StridedFrameChunks::new(1, FourCc::NV12, 64, 64, &src, 64, 1024).unwrap_err(),
        WireError::UnsupportedFormat(FourCc::NV12)
    );
}

#[test]
fn chunker_rejects_bad_mtu_or_too_many_chunks() {
    let desc = FrameDescriptor::packed(FourCc::R8, 64, 64).unwrap();
    let data = vec![0_u8; desc.total_len as usize];

    assert_eq!(
        FrameChunks::new(1, desc, &data, HEADER_LEN).unwrap_err(),
        WireError::PacketTooSmall
    );
    assert_eq!(
        FrameChunks::new(1, desc, &data[..100], 256).unwrap_err(),
        WireError::LengthMismatch {
            expected: 4096,
            actual: 100
        }
    );
    // 4096 bytes at 1 byte per packet needs 4096 > MAX_CHUNKS (1024).
    assert_eq!(
        FrameChunks::new(1, desc, &data, HEADER_LEN + 1).unwrap_err(),
        WireError::TooManyChunks
    );
}

#[test]
fn static_assembler_reassembles_chunked_rgb565_for_both_screen_sizes() {
    // 1. 320x820 RGB565 LE (3.16" screen) = 524,800 bytes over 1400-byte TCP/Wi-Fi MTU (386 chunks).
    let desc_316 = FrameDescriptor::packed(FourCc::RGBP, 320, 820).unwrap();
    assert_eq!(desc_316.stride, 640);
    assert_eq!(desc_316.total_len, 524_800);

    let src_316: Vec<u8> = (0..desc_316.total_len as usize)
        .map(|i| ((i * 37) ^ (i >> 9)) as u8)
        .collect();
    let mut fb = vec![0_u8; desc_316.total_len as usize];
    let mut asm = StaticFrameAssembler::new();
    let mut chunks = FrameChunks::new(10, desc_316, &src_316, 1400).unwrap();
    assert_eq!(chunks.chunk_count(), 386);

    let mut tx_buf = [0_u8; 1400];
    let mut done = None;
    while let Some(res) = chunks.next_into(&mut tx_buf) {
        let n = res.unwrap();
        let out = asm.push(&tx_buf[..n], &mut fb).unwrap();
        if out.is_some() {
            assert!(done.is_none());
            done = out;
        }
    }
    let done = done.expect("320x820 frame completed");
    assert_eq!(done.seq, 10);
    assert_eq!(done.frame, desc_316);
    assert_eq!(done.len(), src_316.len());
    assert!(!done.is_empty());
    assert_eq!(asm.in_flight_seq(), None);
    assert_eq!(&fb[..done.len()], src_316.as_slice());

    // 2. 172x320 RGB565 BE (1.47" screen) = 110,080 bytes over 8192-byte serial MTU (14 chunks).
    let desc_147 = FrameDescriptor::packed(FourCc::RGBR, 172, 320).unwrap();
    let src_147: Vec<u8> = (0..desc_147.total_len as usize)
        .map(|i| ((i * 19) ^ (i >> 7)) as u8)
        .collect();
    let mut chunks = FrameChunks::new(11, desc_147, &src_147, 8192).unwrap();
    let mut serial_buf = [0_u8; 8192];
    let mut done = None;
    while let Some(res) = chunks.next_into(&mut serial_buf) {
        let n = res.unwrap();
        if let Some(c) = asm.push(&serial_buf[..n], &mut fb).unwrap() {
            done = Some(c);
        }
    }
    let done = done.expect("172x320 frame completed");
    assert_eq!(done.seq, 11);
    assert_eq!(done.len(), src_147.len());
    assert_eq!(&fb[..done.len()], src_147.as_slice());
    assert_eq!(asm.stats().frames_completed, 2);
    assert_eq!(asm.stats().chunks_received, 386 + 14);
}

#[test]
fn static_assembler_handles_single_chunk_ooo_duplicates_drops_stale_reboot_and_ping_pong() {
    let desc = FrameDescriptor::packed(FourCc::R8, 32, 32).unwrap(); // 1024 bytes
    let mut asm = StaticFrameAssembler::new();
    let mut fb_a = [0_u8; 1024];
    let mut fb_b = [0_u8; 1024];

    let make_packets = |seq: u64, fill: u8| -> Vec<Vec<u8>> {
        let data = vec![fill; 1024];
        FrameChunks::new(seq, desc, &data, HEADER_LEN + 256)
            .unwrap()
            .map(|(hdr, payload)| {
                let mut out = vec![0_u8; HEADER_LEN + payload.len()];
                let n = hdr.encode_packet(payload, &mut out).unwrap();
                out.truncate(n);
                out
            })
            .collect()
    };

    // Single-chunk frame into fb_a.
    let mut single_pkt = [0_u8; HEADER_LEN + 1024];
    let single_n = ChunkHeader::single(1, desc)
        .encode_packet(&[0xaa; 1024], &mut single_pkt)
        .unwrap();
    let c1 = asm
        .push(&single_pkt[..single_n], &mut fb_a)
        .unwrap()
        .expect("single-chunk complete");
    assert_eq!(c1.seq, 1);
    assert_eq!(fb_a, [0xaa; 1024]);

    // Out-of-order + duplicate chunks for seq 100 into fb_b (ping-pong swap; fb_a untouched).
    let p100 = make_packets(100, 0x11);
    assert!(asm.push(&p100[2], &mut fb_b).unwrap().is_none());
    assert_eq!(asm.in_flight_seq(), Some(100));
    assert_eq!(asm.in_flight_frame(), Some(desc));
    assert!(asm.push(&p100[2], &mut fb_b).unwrap().is_none()); // duplicate
    assert!(asm.push(&p100[0], &mut fb_b).unwrap().is_none());
    assert!(asm.push(&p100[3], &mut fb_b).unwrap().is_none());
    let c100 = asm
        .push(&p100[1], &mut fb_b)
        .unwrap()
        .expect("completes seq 100");
    assert_eq!(c100.seq, 100);
    assert_eq!(fb_b, [0x11; 1024]);
    assert_eq!(fb_a, [0xaa; 1024]);
    // Duplicate trailing chunk of just-completed seq 100 ignored.
    assert!(asm.push(&p100[0], &mut fb_a).unwrap().is_none());
    assert_eq!(asm.stats().duplicate_chunks, 2);

    // Partial seq 101 interrupted by seq 102, followed by stale chunk of seq 101.
    let p101 = make_packets(101, 0x22);
    let p102 = make_packets(102, 0x33);
    assert!(asm.push(&p101[0], &mut fb_a).unwrap().is_none());
    assert!(asm.push(&p102[0], &mut fb_a).unwrap().is_none());
    assert_eq!(asm.stats().incomplete_dropped, 1);
    assert!(asm.push(&p101[1], &mut fb_a).unwrap().is_none());
    assert_eq!(asm.stats().stale_chunks, 1);
    for pkt in &p102[1..3] {
        assert!(asm.push(pkt, &mut fb_a).unwrap().is_none());
    }
    let c102 = asm.push(&p102[3], &mut fb_a).unwrap().unwrap();
    assert_eq!(c102.seq, 102);
    assert_eq!(fb_a, [0x33; 1024]);

    // Sender reboot: seq jumps from 5000 back to 1 mid-flight.
    let p5000 = make_packets(5000, 0x44);
    let p1 = make_packets(1, 0x55);
    assert!(asm.push(&p5000[0], &mut fb_b).unwrap().is_none());
    for pkt in &p1[..3] {
        assert!(asm.push(pkt, &mut fb_b).unwrap().is_none());
    }
    let c_reboot = asm.push(&p1[3], &mut fb_b).unwrap().unwrap();
    assert_eq!(c_reboot.seq, 1);
    assert_eq!(fb_b, [0x55; 1024]);

    // Explicit reset drops active in-flight state.
    assert!(asm.push(&p5000[0], &mut fb_b).unwrap().is_none());
    assert_eq!(asm.in_flight_seq(), Some(5000));
    asm.reset();
    assert_eq!(asm.in_flight_seq(), None);
}

#[test]
fn static_assembler_rejects_oversized_mismatch_and_gapped_chunks() {
    let desc_small = FrameDescriptor::packed(FourCc::R8, 16, 16).unwrap(); // 256 B
    let desc_other = FrameDescriptor::packed(FourCc::GREY, 16, 16).unwrap(); // 256 B
    let desc_big = FrameDescriptor::packed(FourCc::RGBP, 64, 64).unwrap(); // 8192 B

    let mut asm = StaticFrameAssembler::new();
    let mut dst = [0_u8; 256];
    let mut pkt = [0_u8; HEADER_LEN + 256];

    // Oversized single-chunk or multi-chunk frame rejected before writing.
    let h_big = ChunkHeader {
        seq: 1,
        chunk_index: 0,
        chunk_count: 32,
        chunk_offset: 0,
        frame: desc_big,
    };
    let n_big = h_big.encode_packet(&[0xff; 256], &mut pkt).unwrap();
    assert_eq!(
        asm.push(&pkt[..n_big], &mut dst).unwrap_err(),
        AssembleError::BufferTooSmall {
            needed: 8192,
            available: 256,
        }
    );
    assert_eq!(dst, [0_u8; 256]);
    assert_eq!(asm.in_flight_seq(), None);

    // Start valid multi-chunk seq 2.
    let h0 = ChunkHeader {
        seq: 2,
        chunk_index: 0,
        chunk_count: 2,
        chunk_offset: 0,
        frame: desc_small,
    };
    let n0 = h0.encode_packet(&[1; 128], &mut pkt).unwrap();
    assert!(asm.push(&pkt[..n0], &mut dst).unwrap().is_none());

    // Bogus oversized seq 3 must not clobber in-flight seq 2.
    let h_big2 = ChunkHeader {
        seq: 3,
        chunk_index: 0,
        chunk_count: 32,
        chunk_offset: 0,
        frame: desc_big,
    };
    let n_big2 = h_big2.encode_packet(&[0xff; 256], &mut pkt).unwrap();
    assert_eq!(
        asm.push(&pkt[..n_big2], &mut dst).unwrap_err(),
        AssembleError::BufferTooSmall {
            needed: 8192,
            available: 256,
        }
    );
    assert_eq!(asm.in_flight_seq(), Some(2));

    // Header mismatch on same seq 2.
    let h_mismatch = ChunkHeader {
        seq: 2,
        chunk_index: 1,
        chunk_count: 2,
        chunk_offset: 128,
        frame: desc_other,
    };
    let n_mm = h_mismatch.encode_packet(&[2; 128], &mut pkt).unwrap();
    assert_eq!(
        asm.push(&pkt[..n_mm], &mut dst).unwrap_err(),
        AssembleError::HeaderMismatch
    );

    // Gapped chunk 1 (64 B instead of 128 B -> 192 != 256).
    let h_gap = ChunkHeader {
        seq: 2,
        chunk_index: 1,
        chunk_count: 2,
        chunk_offset: 192,
        frame: desc_small,
    };
    let n_gap = h_gap.encode_packet(&[2; 64], &mut pkt).unwrap();
    assert_eq!(
        asm.push(&pkt[..n_gap], &mut dst).unwrap_err(),
        AssembleError::IncompletePayload {
            received: 192,
            expected: 256,
        }
    );
    assert_eq!(asm.in_flight_seq(), None);
}

#[cfg(feature = "frame")]
#[test]
fn receiver_reassembles_chunked_rgb565_into_ordinary_frame_lease() {
    let desc = FrameDescriptor::packed(FourCc::RGBR, 172, 320).unwrap();
    let pool: FramePool = FramePool::host(2, BufferSize::new(desc.total_len as usize, 64)).unwrap();
    let mut receiver = FrameReceiver::new(pool);

    let frame_bytes: Vec<u8> = (0..desc.total_len as usize)
        .map(|i| (i.wrapping_mul(17) ^ (i >> 7)) as u8)
        .collect();
    let mut chunks = FrameChunks::new(7, desc, &frame_bytes, 8192).unwrap();
    let mut tx_buf = [0_u8; 8192];
    let copies_before = COPY_WIRE_IN.bytes();
    assert_eq!(copy_counters().len(), 1);

    let mut completed = None;
    while let Some(res) = chunks.next_into(&mut tx_buf) {
        let len = res.unwrap();
        let out = receiver.push(&tx_buf[..len], 9_876_543).unwrap();
        if out.is_some() {
            assert!(completed.is_none());
            completed = out;
        }
    }

    let lease = completed.expect("frame completed on last chunk");
    assert_eq!(lease.id(), 7);
    assert_eq!(lease.timestamp_ns(), 9_876_543);
    assert_eq!(lease.format().code, FourCc::RGBR);
    assert_eq!(lease.format().resolution.width.get(), 172);
    assert_eq!(lease.format().resolution.height.get(), 320);
    assert_eq!(lease.layouts().len(), 1);
    assert_eq!(lease.layouts()[0].stride, 344);
    assert_eq!(lease.layouts()[0].len, 110_080);

    // Ordinary FrameLease sharing works read-only with zero extra copy.
    let shared = lease.share();
    assert_eq!(shared.holders(), 2);
    let read = shared.read().unwrap();
    assert_eq!(read.plane(0).unwrap().data, frame_bytes.as_slice());

    assert!(COPY_WIRE_IN.bytes() - copies_before >= frame_bytes.len());
    assert_eq!(receiver.stats().frames_completed, 1);
    assert_eq!(receiver.stats().chunks_received, 14);
}

#[cfg(feature = "frame")]
#[test]
fn receiver_handles_single_chunk_compressed_and_multiplane_aligned_nv12() {
    // 1. Compressed single-chunk JPEG packet.
    let jpeg_bytes = [0xff, 0xd8, 0x01, 0x02, 0x03, 0xff, 0xd9];
    let jpeg_desc =
        FrameDescriptor::compressed(FourCc::MJPG, 640, 480, jpeg_bytes.len() as u32).unwrap();
    let pool: FramePool = FramePool::host(2, BufferSize::new(65_536, 0)).unwrap();
    let mut receiver = FrameReceiver::new(pool);

    let mut pkt = [0_u8; HEADER_LEN + 16];
    let len = ChunkHeader::single(10, jpeg_desc)
        .encode_packet(&jpeg_bytes, &mut pkt)
        .unwrap();
    let lease = receiver.push(&pkt[..len], 1_000).unwrap().unwrap();
    assert_eq!(lease.id(), 10);
    assert_eq!(lease.format().code, FourCc::MJPG);
    assert_eq!(lease.layouts()[0].stride, 0);
    assert_eq!(lease.layouts()[0].len, jpeg_bytes.len());
    assert_eq!(lease.read().unwrap().plane(0).unwrap().data, &jpeg_bytes);
    drop(lease);

    // 2. Stride-aligned NV12 (100x60 aligned to 64 -> stride 128, Y=7680, UV=3840, total=11520).
    let nv12_desc =
        FrameDescriptor::with_stride_alignment(FourCc::NV12, 100, 60, Some(64)).unwrap();
    assert_eq!(nv12_desc.stride, 128);
    assert_eq!(nv12_desc.total_len, 128 * 60 + 128 * 30);

    let nv12_bytes: Vec<u8> = (0..nv12_desc.total_len as usize)
        .map(|i| (i % 251) as u8)
        .collect();
    let mut chunks = FrameChunks::new(11, nv12_desc, &nv12_bytes, 2048).unwrap();
    let mut tx = [0_u8; 2048];
    let mut lease = None;
    while let Some(res) = chunks.next_into(&mut tx) {
        let n = res.unwrap();
        if let Some(f) = receiver.push(&tx[..n], 2_000).unwrap() {
            lease = Some(f);
        }
    }
    let lease = lease.unwrap();
    assert_eq!(lease.layouts().len(), 2);
    assert_eq!(lease.layouts()[0].stride, 128);
    assert_eq!(lease.layouts()[0].len, 128 * 60);
    assert_eq!(lease.layouts()[1].offset, 128 * 60);
    assert_eq!(lease.layouts()[1].stride, 128);
    assert_eq!(lease.layouts()[1].len, 128 * 30);
    let read = lease.read().unwrap();
    assert_eq!(read.plane(0).unwrap().data, &nv12_bytes[..128 * 60]);
    assert_eq!(read.plane(1).unwrap().data, &nv12_bytes[128 * 60..]);
}

#[cfg(feature = "frame")]
#[test]
fn receiver_handles_out_of_order_duplicates_drops_stale_and_reboot() {
    let desc = FrameDescriptor::packed(FourCc::R8, 32, 32).unwrap(); // 1024 bytes
    let pool: FramePool = FramePool::host(2, BufferSize::new(1024, 0)).unwrap();
    let mut receiver = FrameReceiver::new(pool);

    let make_packets = |seq: u64, fill: u8| -> Vec<Vec<u8>> {
        let data = vec![fill; 1024];
        FrameChunks::new(seq, desc, &data, HEADER_LEN + 256)
            .unwrap()
            .map(|(hdr, payload)| {
                let mut out = vec![0_u8; HEADER_LEN + payload.len()];
                let n = hdr.encode_packet(payload, &mut out).unwrap();
                out.truncate(n);
                out
            })
            .collect()
    };

    // Out-of-order arrival + duplicate chunk for seq 100.
    let p100 = make_packets(100, 0x11);
    assert_eq!(p100.len(), 4);
    assert!(receiver.push(&p100[2], 10).unwrap().is_none());
    assert!(receiver.push(&p100[2], 11).unwrap().is_none()); // duplicate
    assert!(receiver.push(&p100[0], 12).unwrap().is_none());
    assert!(receiver.push(&p100[3], 13).unwrap().is_none());
    let f100 = receiver
        .push(&p100[1], 14)
        .unwrap()
        .expect("completes seq 100");
    assert_eq!(f100.id(), 100);
    assert_eq!(f100.read().unwrap().plane(0).unwrap().data, &[0x11; 1024]);
    // Duplicate trailing chunk of just-completed seq 100 is ignored.
    assert!(receiver.push(&p100[0], 15).unwrap().is_none());
    assert_eq!(receiver.stats().duplicate_chunks, 2);
    drop(f100);

    // Partial seq 101 interrupted by seq 102, followed by stale chunk of seq 101.
    let p101 = make_packets(101, 0x22);
    let p102 = make_packets(102, 0x33);
    assert!(receiver.push(&p101[0], 20).unwrap().is_none());
    assert!(receiver.push(&p102[0], 21).unwrap().is_none());
    assert_eq!(receiver.stats().incomplete_dropped, 1);
    // Late chunk from seq 101 is treated as stale and ignored.
    assert!(receiver.push(&p101[1], 22).unwrap().is_none());
    assert_eq!(receiver.stats().stale_chunks, 1);
    for pkt in &p102[1..3] {
        assert!(receiver.push(pkt, 23).unwrap().is_none());
    }
    let f102 = receiver
        .push(&p102[3], 24)
        .unwrap()
        .expect("completes seq 102");
    assert_eq!(f102.id(), 102);
    drop(f102);

    // Simulate MCU reboot: seq jumps from 5000 back to 1 mid-flight.
    let p5000 = make_packets(5000, 0x44);
    let p1 = make_packets(1, 0x55);
    assert!(receiver.push(&p5000[0], 30).unwrap().is_none());
    for pkt in &p1[..3] {
        assert!(receiver.push(pkt, 31).unwrap().is_none());
    }
    let f1 = receiver
        .push(&p1[3], 32)
        .unwrap()
        .expect("reboot seq 1 accepted");
    assert_eq!(f1.id(), 1);
    assert_eq!(f1.read().unwrap().plane(0).unwrap().data, &[0x55; 1024]);
}

#[cfg(feature = "frame")]
#[test]
fn receiver_reports_pool_exhaustion_and_recovers() {
    let desc = FrameDescriptor::packed(FourCc::R8, 16, 16).unwrap();
    let pool: FramePool = FramePool::host(1, BufferSize::new(256, 0)).unwrap();
    let mut receiver = FrameReceiver::new(pool);

    let mut pkt = [0_u8; HEADER_LEN + 256];
    let n = ChunkHeader::single(1, desc)
        .encode_packet(&[0xaa; 256], &mut pkt)
        .unwrap();
    let held = receiver.push(&pkt[..n], 100).unwrap().unwrap();

    let n2 = ChunkHeader::single(2, desc)
        .encode_packet(&[0xbb; 256], &mut pkt)
        .unwrap();
    assert_eq!(
        receiver.push(&pkt[..n2], 200).unwrap_err(),
        ReceiveError::Acquire(AcquireError::Exhausted)
    );
    assert_eq!(receiver.stats().pool_exhausted, 1);

    drop(held);
    let recovered = receiver.push(&pkt[..n2], 300).unwrap().unwrap();
    assert_eq!(recovered.id(), 2);
}

#[cfg(feature = "frame")]
#[test]
fn receiver_rejects_header_mismatch_and_gapped_chunks() {
    let desc_a = FrameDescriptor::packed(FourCc::R8, 16, 16).unwrap();
    let desc_b = FrameDescriptor::packed(FourCc::GREY, 16, 16).unwrap();
    let pool: FramePool = FramePool::host(2, BufferSize::new(256, 0)).unwrap();
    let mut receiver = FrameReceiver::new(pool);

    let mut pkt = [0_u8; HEADER_LEN + 128];
    let h0 = ChunkHeader {
        seq: 1,
        chunk_index: 0,
        chunk_count: 2,
        chunk_offset: 0,
        frame: desc_a,
    };
    let n0 = h0.encode_packet(&[1; 128], &mut pkt).unwrap();
    assert!(receiver.push(&pkt[..n0], 1).unwrap().is_none());

    // Mismatched descriptor on same seq.
    let h1_bad = ChunkHeader {
        seq: 1,
        chunk_index: 1,
        chunk_count: 2,
        chunk_offset: 128,
        frame: desc_b,
    };
    let n1 = h1_bad.encode_packet(&[2; 128], &mut pkt).unwrap();
    assert_eq!(
        receiver.push(&pkt[..n1], 2).unwrap_err(),
        ReceiveError::HeaderMismatch
    );

    // Gapped chunk (only 64 bytes in chunk 1 -> 192 != 256).
    let h1_gap = ChunkHeader {
        seq: 1,
        chunk_index: 1,
        chunk_count: 2,
        chunk_offset: 192,
        frame: desc_a,
    };
    let n_gap = h1_gap.encode_packet(&[2; 64], &mut pkt).unwrap();
    assert_eq!(
        receiver.push(&pkt[..n_gap], 3).unwrap_err(),
        ReceiveError::IncompletePayload {
            received: 192,
            expected: 256,
        }
    );
}
