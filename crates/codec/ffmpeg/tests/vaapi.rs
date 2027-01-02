//! Live VA-API encode/decode tests through FFmpeg 8 (`h264_vaapi`, `hevc_vaapi`, `av1`/`vp9`
//! decoder open, and DRM-PRIME map with NV12 transfer fallback). Skips cleanly with `not_run`
//! when FFmpeg or a VA-API render node is absent.
#![cfg(all(feature = "ffmpeg", target_os = "linux"))]

use std::path::Path;
use std::process::Command;

use styx_codec_api::{CodecError, CodecKind, Registry, Request};
use styx_format::{FourCc, MediaFormat, Resolution, plane_geometry};
use styx_frame::{BufferSize, FrameEntry, FrameLease, FramePool, MemoryKind, PlaneLayout, packed_layouts};
use styx_ffmpeg::{
    COPY_FROM_FFMPEG, Decoded, FOURCC_AV01, FOURCC_VP90, VaapiDecodeOutcome, VaapiEncoderConfig,
    discover_render_nodes, open_vaapi_decoder, open_vaapi_encoder, vaapi_available,
};

const WIDTH: u32 = 256;
const HEIGHT: u32 = 192;
const FRAME_COUNT: usize = 6;
const NV12_BYTES: usize = (WIDTH as usize) * (HEIGHT as usize) * 3 / 2;

/// Fills an NV12 frame with a moving diagonal gradient in Y and neutral/shifting UV.
fn make_nv12_frame(pool: &FramePool, id: u64, pts_ns: u64, shift: u32) -> FrameLease {
    let res = Resolution::new(WIDTH, HEIGHT).unwrap();
    let layouts = packed_layouts(FourCc::NV12, WIDTH, HEIGHT, None, None).unwrap();
    let mut lease = pool
        .acquire(FrameEntry::new(
            id,
            pts_ns,
            MediaFormat::with_defaults(FourCc::NV12, res),
            layouts,
        ))
        .unwrap();
    let geometry = plane_geometry(FourCc::NV12, WIDTH, HEIGHT).unwrap();
    let mut planes = lease.write().unwrap();
    // Y plane
    {
        let mut y = planes.plane(0).unwrap();
        for row in 0..geometry[0].rows {
            let line = y.row_bytes_mut(row, geometry[0].row_bytes).unwrap();
            for (col, byte) in line.iter_mut().enumerate() {
                *byte = (((col as u32 + row as u32 * 2 + shift * 11) % 200) + 20) as u8;
            }
        }
    }
    // UV plane
    {
        let mut uv = planes.plane(1).unwrap();
        for row in 0..geometry[1].rows {
            let line = uv.row_bytes_mut(row, geometry[1].row_bytes).unwrap();
            for (col, byte) in line.iter_mut().enumerate() {
                *byte = if col % 2 == 0 {
                    (110 + (shift * 5 % 40)) as u8
                } else {
                    (138 - (shift * 3 % 30)) as u8
                };
            }
        }
    }
    lease
}

fn mean_luma_diff(a: &FrameLease, b: &FrameLease) -> f64 {
    let ra = a.read().unwrap();
    let rb = b.read().unwrap();
    let pa = ra.plane(0).unwrap();
    let pb = rb.plane(0).unwrap();
    let mut sum = 0u64;
    for row in 0..HEIGHT as usize {
        let xa = pa.row_bytes(row, WIDTH as usize).unwrap();
        let xb = pb.row_bytes(row, WIDTH as usize).unwrap();
        sum += xa
            .iter()
            .zip(xb)
            .map(|(p, q)| p.abs_diff(*q) as u64)
            .sum::<u64>();
    }
    sum as f64 / (WIDTH as f64 * HEIGHT as f64)
}

fn require_vaapi(test_name: &str) -> Option<std::path::PathBuf> {
    match vaapi_available() {
        Ok(path) => Some(path),
        Err(why) => {
            styx_frame::not_run::not_run("ffmpeg-vaapi", test_name, &why);
            None
        }
    }
}

#[test]
fn vaapi_candidates_match_render_node_presence() {
    let mut registry: Registry = Registry::new();
    styx_ffmpeg::register(&mut registry);
    let has_nodes = !discover_render_nodes().is_empty();
    let candidates = registry.candidates();

    for (kind, inp, out) in [
        (CodecKind::Decoder, FourCc::H264, FourCc::NV12),
        (CodecKind::Decoder, FourCc::HEVC, FourCc::NV12),
        (CodecKind::Decoder, FOURCC_AV01, FourCc::NV12),
        (CodecKind::Decoder, FOURCC_VP90, FourCc::NV12),
        (CodecKind::Encoder, FourCc::NV12, FourCc::H264),
        (CodecKind::Encoder, FourCc::NV12, FourCc::HEVC),
        (CodecKind::Encoder, FourCc::NV12, FOURCC_AV01),
        (CodecKind::Encoder, FourCc::NV12, FourCc::MJPG),
    ] {
        let present = candidates.iter().any(|c| {
            let d = c.descriptor();
            d.kind == kind && d.input == inp && d.output == out
        });
        assert_eq!(
            present, has_nodes,
            "candidate ({kind:?}, {inp} -> {out}) presence mismatch with has_nodes={has_nodes}"
        );
    }

    if let Err(why) = styx_ffmpeg::available() {
        styx_frame::not_run::not_run("ffmpeg-vaapi", "vaapi candidate select", &why);
        return;
    }
    if has_nodes {
        let sel = registry.select(Request::new(CodecKind::Decoder, FourCc::H264, FourCc::NV12));
        assert!(sel.is_ok(), "H.264 VA-API decoder should select: {sel:?}");
    }
}

fn run_vaapi_round_trip(codec: FourCc, bitrate: Option<i64>, qp: Option<i32>) {
    let Some(device) = require_vaapi(&format!("{codec} VA-API round trip")) else {
        return;
    };
    eprintln!("Testing {codec} VA-API round-trip on {}", device.display());

    let res = Resolution::new(WIDTH, HEIGHT).unwrap();
    let raw_pool = FramePool::host(FRAME_COUNT + 4, BufferSize::new(NV12_BYTES, 0)).unwrap();
    let pkt_pool = FramePool::host(FRAME_COUNT + 4, BufferSize::new(1 << 20, 0)).unwrap();
    let out_pool = FramePool::host(FRAME_COUNT + 4, BufferSize::new(NV12_BYTES, 0)).unwrap();

    let cfg = VaapiEncoderConfig {
        device_path: Some(device.clone()),
        gop_size: FRAME_COUNT as i32,
        max_b_frames: 0,
        bit_rate: bitrate,
        rc_max_rate: bitrate.map(|b| b * 2),
        rc_buffer_size: bitrate.map(|b| b as i32),
        qp,
        time_base: (1, 1_000_000_000),
        initial_pool_size: 8,
    };
    let mut encoder = open_vaapi_encoder(FourCc::NV12, codec, cfg).expect("open vaapi encoder");
    let mut decoder =
        open_vaapi_decoder(codec, FourCc::NV12, Some(&device)).expect("open vaapi decoder");
    let mut sink = decoder
        .prime_sink::<()>(NV12_BYTES, 8, false)
        .expect("prime sink");

    let mut inputs = Vec::new();
    let mut packets = Vec::new();
    for i in 0..FRAME_COUNT {
        let pts_ns = (i as u64 + 1) * 33_333_333;
        let input = make_nv12_frame(&raw_pool, i as u64 + 1, pts_ns, i as u32);
        let mut pkt = pkt_pool
            .acquire(FrameEntry::new(
                0,
                0,
                MediaFormat::with_defaults(codec, res),
                styx_frame::Layouts::new(&[PlaneLayout::new(0, 0, 1 << 20)]).unwrap(),
            ))
            .unwrap();
        let produced = encoder.encode_nv12(&input, &mut pkt).expect("encode_nv12");
        if produced {
            assert!(pkt.layouts()[0].len > 0);
            packets.push((i, pts_ns, pkt));
        }
        inputs.push(input);
    }
    // Flush any delayed packets from the encoder.
    loop {
        let mut pkt = pkt_pool
            .acquire(FrameEntry::new(
                0,
                0,
                MediaFormat::with_defaults(codec, res),
                styx_frame::Layouts::new(&[PlaneLayout::new(0, 0, 1 << 20)]).unwrap(),
            ))
            .unwrap();
        if !encoder.flush(&mut pkt).expect("encoder flush") {
            break;
        }
        packets.push((inputs.len() - 1, pkt.timestamp_ns(), pkt));
    }
    assert!(
        !packets.is_empty(),
        "{codec} VA-API encoder produced zero packets"
    );
    let total_bytes: usize = packets.iter().map(|(_, _, p)| p.layouts()[0].len).sum();
    eprintln!(
        "{codec} VA-API encoded {} packets ({total_bytes} bytes total)",
        packets.len()
    );

    let mut decoded_count = 0usize;
    let mut prime_count = 0usize;
    let mut fallback_count = 0usize;
    let mut max_mad = 0.0f64;
    let mut check_decoded = |out: &FrameLease| {
        let pts = out.timestamp_ns();
        let matched = inputs
            .iter()
            .position(|inp| inp.timestamp_ns() == pts)
            .unwrap_or_else(|| panic!("{codec} decoded unexpected PTS {pts}"));
        assert_eq!(out.format().code, FourCc::NV12);
        let mad = mean_luma_diff(&inputs[matched], out);
        max_mad = max_mad.max(mad);
        assert!(
            mad < 12.0,
            "{codec} frame {matched} (pts={pts}) luma MAD too high: {mad:.2}"
        );
    };
    let is_amd = device
        .file_name()
        .and_then(|n| std::fs::read_to_string(format!("/sys/class/drm/{}/device/vendor", n.to_string_lossy())).ok())
        .is_some_and(|v| v.trim() == "0x1002");
    for (_idx, _pts_ns, pkt) in &packets {
        let mut out = out_pool
            .acquire(FrameEntry::new(
                0,
                0,
                MediaFormat::with_defaults(FourCc::NV12, res),
                packed_layouts(FourCc::NV12, WIDTH, HEIGHT, None, None).unwrap(),
            ))
            .unwrap();
        match decoder
            .decode_prime_or_nv12(pkt, &mut sink, &mut out)
            .expect("decode_prime_or_nv12")
        {
            VaapiDecodeOutcome::Prime(Decoded::Frame(lease)) => {
                assert_eq!(lease.format().code, FourCc::NV12);
                assert_eq!(lease.format().resolution, res);
                assert_eq!(lease.memory_kind(), MemoryKind::Dmabuf);
                assert!(lease.memory().fd().is_some());
                prime_count += 1;
                decoded_count += 1;
                drop(lease);
            }
            VaapiDecodeOutcome::Prime(Decoded::Held { index }) => {
                panic!("{codec} unexpectedly held buffer {index} when leases were dropped");
            }
            VaapiDecodeOutcome::CopiedNv12 { fallback_reason } => {
                if fallback_count == 0 {
                    eprintln!(
                        "{codec} DRM-PRIME fell back to NV12 transfer: {fallback_reason}"
                    );
                }
                fallback_count += 1;
                decoded_count += 1;
                check_decoded(&out);
            }
            VaapiDecodeOutcome::Again => {}
        }
    }
    // Flush any queued frames from the decoder.
    loop {
        let mut out = out_pool
            .acquire(FrameEntry::new(
                0,
                0,
                MediaFormat::with_defaults(FourCc::NV12, res),
                packed_layouts(FourCc::NV12, WIDTH, HEIGHT, None, None).unwrap(),
            ))
            .unwrap();
        if !decoder.flush_nv12(&mut out).expect("decoder flush") {
            break;
        }
        check_decoded(&out);
        decoded_count += 1;
    }
    eprintln!(
        "{codec} VA-API decoded {decoded_count}/{} frame(s) (prime={prime_count}, nv12_fallback={fallback_count}, buffers={}, max_mad={max_mad:.2})",
        packets.len(),
        sink.buffers()
    );
    if is_amd {
        assert_eq!(
            fallback_count, 0,
            "{codec} AMD VA-API should deliver zero-copy DRM-PRIME frames without NV12 fallback"
        );
        assert!(
            prime_count > 0 && sink.buffers() > 0,
            "{codec} AMD VA-API should return Decoded::Frame leases from PrimeSink"
        );
    }
    assert_eq!(
        decoded_count,
        packets.len(),
        "{codec} VA-API decoder should emit all encoded frames after flush"
    );
}

#[test]
fn h264_vaapi_encode_decode_round_trip() {
    run_vaapi_round_trip(FourCc::H264, Some(2_000_000), None);
}

#[test]
fn hevc_vaapi_encode_decode_round_trip() {
    run_vaapi_round_trip(FourCc::HEVC, None, Some(24));
}

#[test]
fn av1_and_vp9_vaapi_decoders_open_on_hardware() {
    let Some(device) = require_vaapi("AV1/VP9 VA-API decoder open") else {
        return;
    };
    for codec in [FOURCC_AV01, FOURCC_VP90] {
        let dec = open_vaapi_decoder(codec, FourCc::NV12, Some(&device))
            .unwrap_or_else(|e| panic!("{codec} VA-API decoder failed on {}: {e}", device.display()));
        assert_eq!(dec.device_path(), Path::new(&device));
        eprintln!("Opened {codec} VA-API decoder on {}", device.display());
    }
}

#[test]
fn unsupported_vaapi_encoder_reports_unavailable_cleanly() {
    let Some(device) = require_vaapi("AV1/MJPEG VA-API encoder capability check") else {
        return;
    };
    let res = Resolution::new(WIDTH, HEIGHT).unwrap();
    let raw_pool = FramePool::host(2, BufferSize::new(NV12_BYTES, 0)).unwrap();
    let pkt_pool = FramePool::host(2, BufferSize::new(1 << 20, 0)).unwrap();
    let input = make_nv12_frame(&raw_pool, 1, 1, 0);
    for codec in [FOURCC_AV01, FourCc::MJPG] {
        let mut enc = open_vaapi_encoder(
            FourCc::NV12,
            codec,
            VaapiEncoderConfig {
                device_path: Some(device.clone()),
                ..Default::default()
            },
        )
        .expect("lazy encoder construction");
        let mut pkt = pkt_pool
            .acquire(FrameEntry::new(
                0,
                0,
                MediaFormat::with_defaults(codec, res),
                styx_frame::Layouts::new(&[PlaneLayout::new(0, 0, 1 << 20)]).unwrap(),
            ))
            .unwrap();
        match enc.encode_nv12(&input, &mut pkt) {
            Ok(_) => eprintln!("{codec} VA-API encode supported on {}", device.display()),
            Err(CodecError::Unavailable(why)) => {
                eprintln!(
                    "{codec} VA-API encode unavailable on {} as expected: {why}",
                    device.display()
                );
            }
            Err(other) => panic!("unexpected error for {codec} VA-API encode: {other}"),
        }
    }
}

/// Live VA-API zero-copy decode proof: encodes a short H.264/HEVC elementary stream via
/// `h264_vaapi`/`hevc_vaapi`, decodes via `PrimeSink` (`cpu_access = false`) verifying zero
/// `COPY_FROM_FFMPEG` readback copies, and checks pixel parity of the exact same bitstream
/// between VA-API decode (`decode_nv12`) and `ffmpeg` software decode.
#[test]
fn vaapi_prime_zero_copy_and_sw_decode_parity() {
    let Some(device) = require_vaapi("VA-API zero-copy PrimeSink + SW parity") else {
        return;
    };
    let is_amd = device
        .file_name()
        .and_then(|n| {
            std::fs::read_to_string(format!(
                "/sys/class/drm/{}/device/vendor",
                n.to_string_lossy()
            ))
            .ok()
        })
        .is_some_and(|v| v.trim() == "0x1002");
    if !is_amd {
        styx_frame::not_run::not_run(
            "ffmpeg-vaapi",
            "vaapi_prime_zero_copy_and_sw_decode_parity",
            "host render node is not AMD",
        );
        return;
    }
    let has_ffmpeg_cli = Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());

    let res = Resolution::new(WIDTH, HEIGHT).unwrap();
    let scratch = std::env::temp_dir().join(format!(
        "styx-vaapi-prime-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&scratch).expect("create scratch dir");
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(scratch.clone());

    for (codec, ext, bitrate, qp) in [
        (FourCc::H264, "h264", Some(2_000_000), None),
        (FourCc::HEVC, "hevc", None, Some(24)),
    ] {
        let raw_pool = FramePool::host(FRAME_COUNT + 2, BufferSize::new(NV12_BYTES, 0)).unwrap();
        let pkt_pool = FramePool::host(FRAME_COUNT + 2, BufferSize::new(1 << 20, 0)).unwrap();
        let out_pool = FramePool::host(FRAME_COUNT + 2, BufferSize::new(NV12_BYTES, 0)).unwrap();

        let cfg = VaapiEncoderConfig {
            device_path: Some(device.clone()),
            gop_size: FRAME_COUNT as i32,
            max_b_frames: 0,
            bit_rate: bitrate,
            rc_max_rate: bitrate.map(|b| b * 2),
            rc_buffer_size: bitrate.map(|b| b as i32),
            qp,
            time_base: (1, 1_000_000_000),
            initial_pool_size: 8,
        };
        let mut encoder = open_vaapi_encoder(FourCc::NV12, codec, cfg).expect("open vaapi encoder");
        let mut packets = Vec::new();
        let mut bitstream = Vec::new();
        for i in 0..FRAME_COUNT {
            let input = make_nv12_frame(&raw_pool, i as u64 + 1, (i as u64 + 1) * 33_333_333, i as u32);
            let mut pkt = pkt_pool
                .acquire(FrameEntry::new(
                    0,
                    0,
                    MediaFormat::with_defaults(codec, res),
                    styx_frame::Layouts::new(&[PlaneLayout::new(0, 0, 1 << 20)]).unwrap(),
                ))
                .unwrap();
            if encoder.encode_nv12(&input, &mut pkt).expect("encode_nv12") {
                let len = pkt.layouts()[0].len;
                let data = pkt.read().unwrap().plane(0).unwrap().data[..len].to_vec();
                bitstream.extend_from_slice(&data);
                packets.push(pkt);
            }
        }
        loop {
            let mut pkt = pkt_pool
                .acquire(FrameEntry::new(
                    0,
                    0,
                    MediaFormat::with_defaults(codec, res),
                    styx_frame::Layouts::new(&[PlaneLayout::new(0, 0, 1 << 20)]).unwrap(),
                ))
                .unwrap();
            if !encoder.flush(&mut pkt).expect("encoder flush") {
                break;
            }
            let len = pkt.layouts()[0].len;
            let data = pkt.read().unwrap().plane(0).unwrap().data[..len].to_vec();
            bitstream.extend_from_slice(&data);
            packets.push(pkt);
        }
        assert!(!packets.is_empty(), "{codec} encoder produced no packets");

        // 1. Live zero-copy PrimeSink decode (must emit Decoded::Frame with zero COPY_FROM_FFMPEG).
        let mut prime_dec =
            open_vaapi_decoder(codec, FourCc::NV12, Some(&device)).expect("open prime decoder");
        let mut sink = prime_dec
            .prime_sink::<()>(NV12_BYTES, 8, false)
            .expect("prime sink");
        let copies_before = COPY_FROM_FFMPEG.copies();
        let bytes_before = COPY_FROM_FFMPEG.bytes();
        let mut prime_frames = 0usize;
        for pkt in &packets {
            match prime_dec.decode_prime(pkt, &mut sink) {
                Ok(Decoded::Frame(lease)) => {
                    assert_eq!(lease.format().code, FourCc::NV12);
                    assert_eq!(lease.format().resolution, res);
                    assert_eq!(lease.memory_kind(), MemoryKind::Dmabuf);
                    assert!(lease.memory().fd().is_some());
                    prime_frames += 1;
                    drop(lease);
                }
                Ok(Decoded::Held { index }) => {
                    panic!("{codec} buffer {index} held unexpectedly");
                }
                Err(CodecError::Rejected(why)) if why.contains("EAGAIN") => {}
                Err(other) => panic!("{codec} decode_prime failed: {other}"),
            }
        }
        let copy_delta = COPY_FROM_FFMPEG.copies().saturating_sub(copies_before);
        let bytes_delta = COPY_FROM_FFMPEG.bytes().saturating_sub(bytes_before);
        eprintln!(
            "{codec} zero-copy decode_prime: {prime_frames}/{} frame(s), buffers={}, COPY_FROM_FFMPEG delta={copy_delta} copies / {bytes_delta} bytes",
            packets.len(),
            sink.buffers()
        );
        assert!(prime_frames > 0, "{codec} produced zero DRM-PRIME frames");
        assert!(sink.buffers() > 0, "{codec} registered zero dma-bufs");
        assert_eq!(
            copy_delta, 0,
            "{codec} decode_prime must not record any COPY_FROM_FFMPEG copy"
        );
        assert_eq!(
            bytes_delta, 0,
            "{codec} decode_prime must not record any COPY_FROM_FFMPEG bytes"
        );

        // 2. Frame parity of the exact same bitstream against `ffmpeg` software decode.
        if has_ffmpeg_cli {
            let es_path = scratch.join(format!("clip.{ext}"));
            let sw_path = scratch.join(format!("sw_{ext}.nv12"));
            std::fs::write(&es_path, &bitstream).expect("write elementary stream");
            let status = Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-i",
                    es_path.to_str().unwrap(),
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "nv12",
                    sw_path.to_str().unwrap(),
                ])
                .status()
                .expect("run ffmpeg software decode");
            assert!(status.success(), "ffmpeg sw decode failed for {codec}");
            let sw_bytes = std::fs::read(&sw_path).expect("read sw nv12");
            let sw_frame_count = sw_bytes.len() / NV12_BYTES;
            assert!(sw_frame_count > 0, "ffmpeg sw decode produced 0 frames for {codec}");

            let mut vaapi_dec =
                open_vaapi_decoder(codec, FourCc::NV12, Some(&device)).expect("open nv12 decoder");
            let mut hw_frames: Vec<Vec<u8>> = Vec::new();
            let extract = |lease: &FrameLease| -> Vec<u8> {
                let r = lease.read().unwrap();
                let mut out = Vec::with_capacity(NV12_BYTES);
                let g = plane_geometry(FourCc::NV12, WIDTH, HEIGHT).unwrap();
                for (i, shape) in g.iter().enumerate() {
                    let p = r.plane(i).unwrap();
                    for row in 0..shape.rows {
                        out.extend_from_slice(p.row_bytes(row, shape.row_bytes).unwrap());
                    }
                }
                out
            };
            for pkt in &packets {
                let mut out = out_pool
                    .acquire(FrameEntry::new(
                        0,
                        0,
                        MediaFormat::with_defaults(FourCc::NV12, res),
                        packed_layouts(FourCc::NV12, WIDTH, HEIGHT, None, None).unwrap(),
                    ))
                    .unwrap();
                if vaapi_dec.decode_nv12(pkt, &mut out).expect("decode_nv12") {
                    hw_frames.push(extract(&out));
                }
            }
            loop {
                let mut out = out_pool
                    .acquire(FrameEntry::new(
                        0,
                        0,
                        MediaFormat::with_defaults(FourCc::NV12, res),
                        packed_layouts(FourCc::NV12, WIDTH, HEIGHT, None, None).unwrap(),
                    ))
                    .unwrap();
                if !vaapi_dec.flush_nv12(&mut out).expect("flush_nv12") {
                    break;
                }
                hw_frames.push(extract(&out));
            }
            let compared = hw_frames.len().min(sw_frame_count);
            assert!(compared > 0, "{codec} no frames to compare");
            let mut max_mad = 0.0f64;
            for idx in 0..compared {
                let sw_slice = &sw_bytes[idx * NV12_BYTES..(idx + 1) * NV12_BYTES];
                let sum: u64 = hw_frames[idx]
                    .iter()
                    .zip(sw_slice)
                    .map(|(a, b)| a.abs_diff(*b) as u64)
                    .sum();
                let mad = sum as f64 / NV12_BYTES as f64;
                max_mad = max_mad.max(mad);
            }
            eprintln!(
                "{codec} VA-API vs ffmpeg SW decode parity: {compared} frame(s), max_nv12_mad={max_mad:.4}"
            );
            assert!(
                max_mad < 1.0,
                "{codec} VA-API vs SW decode MAD too high: {max_mad:.4}"
            );
        }
    }
}
