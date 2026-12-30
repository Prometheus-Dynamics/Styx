//! Standalone fleet benchmark binary for Styx (`styx-fleet-bench`).
//!
//! Covers:
//! 1. `styx-soft` CPU/NEON ISP: 640x480 RAW8 -> NV12 (Cubie A7S mode), 1280x800 RAW10 -> NV12/GREY.
//! 2. `styx-gpu` Vulkan GPU-ISP: half NV12, half GREY, full MHC NV12, full GREY (bit-exact verified).
//! 3. `styx-jpeg` NEON preview encode: 640x480 & 1280x800 NV12 -> JPEG (median/p95 ms & KB).
//! 4. `styx-h264` CPU encode (640x480 & 1280x800) vs `codec.block/1` HW probe (`--hw-codec`).

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use styx_block::{
    HevcDecoder, HwBlockKind, LiveSession, Session, V4l2JpegEncoder, a733_ve, discover_socket,
    h264 as block_h264, hevc as block_hevc, rkvenc, select_encoder, v4l2_jpeg,
};
use styx_codec_api::{CodecError, Converter, Decoder};
use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};
use styx_frame::{BufferSize, FrameEntry, FramePool, Layouts, PlaneLayout, packed_layouts};
#[cfg(feature = "gpu")]
use styx_gpu::{DeviceSelect, GpuContext, GpuIsp};
use styx_h264::{ParameterSets, StyxH264, StyxH264Input};
use styx_jpeg::{JpegEncoder, PlanarInput};
use styx_pisp::pisp::format::{compute_stride_align, formats as pisp_formats};
use styx_pisp::pisp::uapi::{BayerOrder, ImageFormatConfig};
use styx_pisp::{Ended as PispEnded, Geometry as PispGeometry, InputForm, IspSettings, LiveIsp, Output as PispOutput};
use styx_scale::{Lemnos as LemnosScaler, LemnosConvert};
use styx_simd::SimdPolicy;
use styx_soft::params::{Demosaic, IspParams, StatsConfig, ToneCurve, WhiteBalance, YuvMatrix};
use styx_soft::{CfaPattern, OutputBuffers, RawFormat, RawPacking, Scale, SoftIsp};

const HEVC_IDR320: &[u8] = include_bytes!("../../../codec/block/src/hevc/fixtures/idr320.h265");

const DEFAULT_LEMNOS_SOCKET: &str = "/run/lemnos/lemnosd.sock";

struct Args {
    gpu: bool,
    cpu_only: bool,
    hw_codec: bool,
    iters: usize,
    warmup: usize,
    threads: usize,
    lemnos_socket: PathBuf,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        gpu: false,
        cpu_only: false,
        hw_codec: false,
        iters: 30,
        warmup: 5,
        threads: 1,
        lemnos_socket: PathBuf::from(DEFAULT_LEMNOS_SOCKET),
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--gpu" => args.gpu = true,
            "--cpu-only" => args.cpu_only = true,
            "--hw-codec" => args.hw_codec = true,
            "--iters" => {
                let v = it.next().ok_or("--iters requires a value")?;
                args.iters = v.parse().map_err(|_| format!("invalid --iters {v:?}"))?;
                if args.iters == 0 {
                    return Err("--iters must be >= 1".into());
                }
            }
            "--warmup" => {
                let v = it.next().ok_or("--warmup requires a value")?;
                args.warmup = v.parse().map_err(|_| format!("invalid --warmup {v:?}"))?;
            }
            "--threads" => {
                let v = it.next().ok_or("--threads requires a value")?;
                args.threads = v.parse().map_err(|_| format!("invalid --threads {v:?}"))?;
            }
            "--lemnos-socket" => {
                let v = it.next().ok_or("--lemnos-socket requires a value")?;
                args.lemnos_socket = PathBuf::from(v);
            }
            "--help" | "-h" => {
                println!(
                    "usage: styx-fleet-bench [--gpu] [--cpu-only] [--hw-codec] [--iters N] \
                     [--warmup N] [--threads N] [--lemnos-socket PATH]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(args)
}

fn synth_raw(format: RawFormat) -> Vec<u8> {
    let w = format.width as usize;
    let h = format.height as usize;
    let stride = format.min_stride();
    let mut out = vec![0u8; stride * h];
    let sample = |x: usize, y: usize| -> u16 {
        let grad = ((x * 239 + y * 157) ^ (x.wrapping_mul(y) >> 3)) & 0x3FF;
        let pat = ((x & 1) * 17 + (y & 1) * 31) as u16;
        (grad as u16 + pat) & 0x3FF
    };
    match format.packing {
        RawPacking::U8 => {
            for y in 0..h {
                for x in 0..w {
                    out[y * stride + x] = (sample(x, y) >> 2) as u8;
                }
            }
        }
        RawPacking::Csi2Raw10 => {
            for y in 0..h {
                let row = &mut out[y * stride..];
                for x4 in (0..w).step_by(4) {
                    let g = (x4 / 4) * 5;
                    let mut lo = 0u8;
                    for k in 0..4 {
                        let s = sample(x4 + k, y);
                        row[g + k] = (s >> 2) as u8;
                        lo |= ((s & 3) as u8) << (2 * k);
                    }
                    row[g + 4] = lo;
                }
            }
        }
        _ => panic!("unsupported bench packing {:?}", format.packing),
    }
    out
}

fn synth_nv12(w: usize, h: usize) -> (Vec<u8>, Vec<u8>) {
    let mut y = vec![0u8; w * h];
    let mut uv = vec![0u8; w * (h / 2)];
    for r in 0..h {
        for c in 0..w {
            let v = ((c * 3 + r * 5) ^ ((c >> 3) * (r >> 3) * 17)) & 0xFF;
            y[r * w + c] = (16 + (v * 219 / 255)) as u8;
        }
    }
    for r in 0..h / 2 {
        for c in 0..w / 2 {
            uv[r * w + 2 * c] = (96 + ((c * 7 + r * 3) & 0x3F)) as u8;
            uv[r * w + 2 * c + 1] = (96 + ((c * 5 + r * 11) & 0x3F)) as u8;
        }
    }
    (y, uv)
}

fn isp_params(demosaic: Demosaic, with_stats: bool, wb: bool) -> IspParams {
    IspParams {
        demosaic,
        white_balance: wb.then_some(WhiteBalance {
            r: 1.45,
            g: 1.0,
            b: 1.65,
        }),
        tone: Some(ToneCurve::Srgb),
        yuv: YuvMatrix::Bt709Limited,
        stats: with_stats.then_some(StatsConfig::default()),
        ..IspParams::default()
    }
}

struct Stats {
    median_ms: f64,
    p95_ms: f64,
    min_ms: f64,
    fps: f64,
}

fn summarize(samples: &mut [Duration]) -> Stats {
    samples.sort_unstable();
    let n = samples.len();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let median_ms = ms(samples[n / 2]);
    let p95_idx = ((n - 1) * 95) / 100;
    let p95_ms = ms(samples[p95_idx]);
    let min_ms = ms(samples[0]);
    let fps = if median_ms > 0.0 {
        1000.0 / median_ms
    } else {
        0.0
    };
    Stats {
        median_ms,
        p95_ms,
        min_ms,
        fps,
    }
}

fn print_row(name: &str, mode: &str, res: &str, iters: usize, st: &Stats, extra: &str, verify: &str) {
    println!(
        "BENCH name={name} mode={mode} res={res} iters={iters} median_ms={:.3} p95_ms={:.3} min_ms={:.3} fps={:.1} extra={extra} verify={verify}",
        st.median_ms, st.p95_ms, st.min_ms, st.fps
    );
}

fn bench_soft_nv12(
    name: &str,
    format: RawFormat,
    scale: Scale,
    params: IspParams,
    raw: &[u8],
    args: &Args,
) -> (Vec<u8>, Vec<u8>) {
    let stride = format.min_stride();
    let (ow, oh) = match scale {
        Scale::Full => (format.width as usize, format.height as usize),
        Scale::Half => (format.width as usize / 2, format.height as usize / 2),
    };
    let mut y = vec![0u8; ow * oh];
    let mut uv = vec![0u8; ow * (oh / 2)];
    let mut ref_y = vec![0u8; ow * oh];
    let mut ref_uv = vec![0u8; ow * (oh / 2)];

    let mut isp = SoftIsp::new(format, params.clone()).expect("soft isp");
    isp.set_threads(args.threads);

    // Verify vector dispatch matches scalar oracle bit-for-bit on first frame.
    styx_simd::set_policy(SimdPolicy::Scalar);
    let mut ref_isp = SoftIsp::new(format, params).expect("ref soft isp");
    let ref_stats = ref_isp
        .process(
            raw,
            stride,
            scale,
            OutputBuffers::Nv12 {
                y: &mut ref_y,
                y_stride: ow,
                uv: &mut ref_uv,
                uv_stride: ow,
            },
        )
        .expect("ref process");
    styx_simd::set_policy(SimdPolicy::Auto);

    let got_stats = isp
        .process(
            raw,
            stride,
            scale,
            OutputBuffers::Nv12 {
                y: &mut y,
                y_stride: ow,
                uv: &mut uv,
                uv_stride: ow,
            },
        )
        .expect("soft process");
    let ok = y == ref_y && uv == ref_uv && got_stats == ref_stats;
    if let Some(s) = got_stats {
        isp.recycle_stats(s);
    }

    for _ in 0..args.warmup {
        if let Some(s) = isp
            .process(
                raw,
                stride,
                scale,
                OutputBuffers::Nv12 {
                    y: &mut y,
                    y_stride: ow,
                    uv: &mut uv,
                    uv_stride: ow,
                },
            )
            .expect("warmup")
        {
            isp.recycle_stats(s);
        }
    }
    let mut times = Vec::with_capacity(args.iters);
    for _ in 0..args.iters {
        let t0 = Instant::now();
        let st = isp
            .process(
                raw,
                stride,
                scale,
                OutputBuffers::Nv12 {
                    y: &mut y,
                    y_stride: ow,
                    uv: &mut uv,
                    uv_stride: ow,
                },
            )
            .expect("process");
        times.push(t0.elapsed());
        if let Some(s) = st {
            isp.recycle_stats(s);
        }
    }
    let st = summarize(&mut times);
    let res = format!("{ow}x{oh}");
    let extra = format!("threads={}", args.threads);
    let mode = if cfg!(target_arch = "aarch64") {
        "cpu_neon"
    } else {
        "cpu_simd"
    };
    print_row(
        name,
        mode,
        &res,
        args.iters,
        &st,
        &extra,
        if ok { "bit_exact" } else { "MISMATCH" },
    );
    (y, uv)
}

fn bench_soft_grey(
    name: &str,
    format: RawFormat,
    scale: Scale,
    params: IspParams,
    raw: &[u8],
    args: &Args,
) -> Vec<u8> {
    let stride = format.min_stride();
    let (ow, oh) = match scale {
        Scale::Full => (format.width as usize, format.height as usize),
        Scale::Half => (format.width as usize / 2, format.height as usize / 2),
    };
    let mut luma = vec![0u8; ow * oh];
    let mut ref_luma = vec![0u8; ow * oh];

    styx_simd::set_policy(SimdPolicy::Scalar);
    let mut ref_isp = SoftIsp::new(format, params.clone()).expect("ref soft isp");
    ref_isp
        .process(
            raw,
            stride,
            scale,
            OutputBuffers::Luma {
                data: &mut ref_luma,
                stride: ow,
            },
        )
        .expect("ref process");
    styx_simd::set_policy(SimdPolicy::Auto);

    let mut isp = SoftIsp::new(format, params).expect("soft isp");
    isp.set_threads(args.threads);
    if let Some(s) = isp
        .process(
            raw,
            stride,
            scale,
            OutputBuffers::Luma {
                data: &mut luma,
                stride: ow,
            },
        )
        .expect("process")
    {
        isp.recycle_stats(s);
    }
    let ok = luma == ref_luma;

    for _ in 0..args.warmup {
        if let Some(s) = isp
            .process(
                raw,
                stride,
                scale,
                OutputBuffers::Luma {
                    data: &mut luma,
                    stride: ow,
                },
            )
            .expect("warmup")
        {
            isp.recycle_stats(s);
        }
    }
    let mut times = Vec::with_capacity(args.iters);
    for _ in 0..args.iters {
        let t0 = Instant::now();
        let st = isp
            .process(
                raw,
                stride,
                scale,
                OutputBuffers::Luma {
                    data: &mut luma,
                    stride: ow,
                },
            )
            .expect("process");
        times.push(t0.elapsed());
        if let Some(s) = st {
            isp.recycle_stats(s);
        }
    }
    let st = summarize(&mut times);
    let res = format!("{ow}x{oh}");
    let extra = format!("threads={}", args.threads);
    let mode = if cfg!(target_arch = "aarch64") {
        "cpu_neon"
    } else {
        "cpu_simd"
    };
    print_row(
        name,
        mode,
        &res,
        args.iters,
        &st,
        &extra,
        if ok { "bit_exact" } else { "MISMATCH" },
    );
    luma
}

#[cfg(feature = "gpu")]
fn bench_gpu_suite(args: &Args) -> bool {
    let devs = styx_gpu::devices();
    if devs.is_empty() {
        println!("GPU skip reason=no_suitable_vulkan_device");
        return true;
    }
    let ctx = match GpuContext::open(DeviceSelect::Auto) {
        Ok(c) => c,
        Err(e) => {
            println!("GPU skip reason=\"{e}\"");
            return true;
        }
    };
    let info = ctx.info();
    println!(
        "GPU device=\"{}\" kind={:?} driver=\"{}\" api={}.{}.{} dmabuf={} separate_mem={}",
        info.name, info.kind, info.driver, info.api.0, info.api.1, info.api.2, info.dmabuf, info.separate_memory
    );

    let mut all_ok = true;
    let cases = [
        (
            "gpu_half_nv12_a7s",
            RawFormat::new(640, 480, CfaPattern::Rggb, RawPacking::U8),
            Scale::Half,
            Demosaic::Bilinear,
            false,
        ),
        (
            "gpu_half_nv12_raze",
            RawFormat::new(1280, 800, CfaPattern::Rggb, RawPacking::Csi2Raw10),
            Scale::Half,
            Demosaic::Bilinear,
            false,
        ),
        (
            "gpu_half_grey_raze",
            RawFormat::new(1280, 800, CfaPattern::Rggb, RawPacking::Csi2Raw10),
            Scale::Half,
            Demosaic::Bilinear,
            true,
        ),
        (
            "gpu_full_mhc_nv12_raze",
            RawFormat::new(1280, 800, CfaPattern::Rggb, RawPacking::Csi2Raw10),
            Scale::Full,
            Demosaic::Mhc,
            false,
        ),
        (
            "gpu_full_grey_raze",
            RawFormat::new(1280, 800, CfaPattern::Rggb, RawPacking::Csi2Raw10),
            Scale::Full,
            Demosaic::Bilinear,
            true,
        ),
    ];

    for (name, format, scale, demosaic, grey) in cases {
        let raw = synth_raw(format);
        let stride = format.min_stride();
        let params = isp_params(demosaic, true, true);
        let (ow, oh) = match scale {
            Scale::Full => (format.width as usize, format.height as usize),
            Scale::Half => (format.width as usize / 2, format.height as usize / 2),
        };
        let mut soft = SoftIsp::new(format, params.clone()).expect("soft");
        let mut gpu = match GpuIsp::with_context(&ctx, format, params) {
            Ok(g) => g,
            Err(e) => {
                println!("BENCH name={name} mode=gpu_vulkan res={ow}x{oh} verify=ERR({e})");
                all_ok = false;
                continue;
            }
        };

        let mut ok = true;
        let mut times = Vec::with_capacity(args.iters);
        if grey {
            let mut ref_y = vec![0u8; ow * oh];
            let mut got_y = vec![0u8; ow * oh];
            let ref_s = soft
                .process(
                    &raw,
                    stride,
                    scale,
                    OutputBuffers::Luma {
                        data: &mut ref_y,
                        stride: ow,
                    },
                )
                .expect("soft grey");
            let got_s = gpu
                .process(
                    &raw,
                    stride,
                    scale,
                    OutputBuffers::Luma {
                        data: &mut got_y,
                        stride: ow,
                    },
                )
                .expect("gpu grey");
            ok &= got_y == ref_y && got_s == ref_s;
            if let Some(s) = got_s {
                gpu.recycle_stats(s);
            }
            for _ in 0..args.warmup {
                if let Some(s) = gpu
                    .process(
                        &raw,
                        stride,
                        scale,
                        OutputBuffers::Luma {
                            data: &mut got_y,
                            stride: ow,
                        },
                    )
                    .expect("gpu warmup")
                {
                    gpu.recycle_stats(s);
                }
            }
            for _ in 0..args.iters {
                let t0 = Instant::now();
                let s = gpu
                    .process(
                        &raw,
                        stride,
                        scale,
                        OutputBuffers::Luma {
                            data: &mut got_y,
                            stride: ow,
                        },
                    )
                    .expect("gpu grey");
                times.push(t0.elapsed());
                if let Some(s) = s {
                    gpu.recycle_stats(s);
                }
            }
        } else {
            let (mut ref_y, mut ref_uv) = (vec![0u8; ow * oh], vec![0u8; ow * (oh / 2)]);
            let (mut got_y, mut got_uv) = (vec![0u8; ow * oh], vec![0u8; ow * (oh / 2)]);
            let ref_s = soft
                .process(
                    &raw,
                    stride,
                    scale,
                    OutputBuffers::Nv12 {
                        y: &mut ref_y,
                        y_stride: ow,
                        uv: &mut ref_uv,
                        uv_stride: ow,
                    },
                )
                .expect("soft nv12");
            let got_s = gpu
                .process(
                    &raw,
                    stride,
                    scale,
                    OutputBuffers::Nv12 {
                        y: &mut got_y,
                        y_stride: ow,
                        uv: &mut got_uv,
                        uv_stride: ow,
                    },
                )
                .expect("gpu nv12");
            ok &= got_y == ref_y && got_uv == ref_uv && got_s == ref_s;
            if let Some(s) = got_s {
                gpu.recycle_stats(s);
            }
            for _ in 0..args.warmup {
                if let Some(s) = gpu
                    .process(
                        &raw,
                        stride,
                        scale,
                        OutputBuffers::Nv12 {
                            y: &mut got_y,
                            y_stride: ow,
                            uv: &mut got_uv,
                            uv_stride: ow,
                        },
                    )
                    .expect("gpu warmup")
                {
                    gpu.recycle_stats(s);
                }
            }
            for _ in 0..args.iters {
                let t0 = Instant::now();
                let s = gpu
                    .process(
                        &raw,
                        stride,
                        scale,
                        OutputBuffers::Nv12 {
                            y: &mut got_y,
                            y_stride: ow,
                            uv: &mut got_uv,
                            uv_stride: ow,
                        },
                    )
                    .expect("gpu nv12");
                times.push(t0.elapsed());
                if let Some(s) = s {
                    gpu.recycle_stats(s);
                }
            }
        }
        all_ok &= ok;
        let st = summarize(&mut times);
        let res = format!("{ow}x{oh}");
        let extra = format!("demosaic={demosaic:?}");
        print_row(
            name,
            "gpu_vulkan",
            &res,
            args.iters,
            &st,
            &extra,
            if ok { "bit_exact" } else { "MISMATCH" },
        );
    }
    all_ok
}

#[cfg(not(feature = "gpu"))]
fn bench_gpu_suite(_args: &Args) -> bool {
    println!("GPU skip reason=gpu_feature_disabled");
    true
}

fn bench_jpeg(name: &str, w: usize, h: usize, y: &[u8], uv: &[u8], args: &Args) {
    let mut enc = JpegEncoder::new(75).with_threads(args.threads);
    let mut out = Vec::with_capacity(w * h);
    let input = PlanarInput::Nv12 {
        y,
        uv,
        width: w,
        height: h,
        y_stride: w,
        uv_stride: w,
    };
    enc.encode(&input, &mut out).expect("jpeg encode");
    let valid = out.len() >= 4 && out[0] == 0xFF && out[1] == 0xD8 && out[out.len() - 2] == 0xFF && out[out.len() - 1] == 0xD9;
    for _ in 0..args.warmup {
        enc.encode(&input, &mut out).expect("jpeg warmup");
    }
    let mut times = Vec::with_capacity(args.iters);
    for _ in 0..args.iters {
        let t0 = Instant::now();
        enc.encode(&input, &mut out).expect("jpeg encode");
        times.push(t0.elapsed());
    }
    let st = summarize(&mut times);
    let res = format!("{w}x{h}");
    let mode = if cfg!(target_arch = "aarch64") {
        "cpu_neon"
    } else {
        "cpu_simd"
    };
    let extra = format!(
        "out_kb={:.1},q=75,threads={},backend={:?}",
        out.len() as f64 / 1024.0,
        args.threads,
        enc.backend()
    );
    print_row(
        name,
        mode,
        &res,
        args.iters,
        &st,
        &extra,
        if valid { "jfif_ok" } else { "BAD_JPEG" },
    );

    if args.threads > 1 {
        let mut rst_enc = JpegEncoder::new(75)
            .with_restart_rows(true)
            .with_threads(args.threads);
        rst_enc.encode(&input, &mut out).expect("jpeg rst encode");
        let rst_valid = out.len() >= 4
            && out[0] == 0xFF
            && out[1] == 0xD8
            && out[out.len() - 2] == 0xFF
            && out[out.len() - 1] == 0xD9;
        for _ in 0..args.warmup {
            rst_enc.encode(&input, &mut out).expect("jpeg rst warmup");
        }
        let mut rst_times = Vec::with_capacity(args.iters);
        for _ in 0..args.iters {
            let t0 = Instant::now();
            rst_enc.encode(&input, &mut out).expect("jpeg rst encode");
            rst_times.push(t0.elapsed());
        }
        let rst_st = summarize(&mut rst_times);
        let rst_extra = format!(
            "out_kb={:.1},q=75,threads={},restart=1,backend={:?}",
            out.len() as f64 / 1024.0,
            args.threads,
            rst_enc.backend()
        );
        print_row(
            &format!("{name}_rst"),
            mode,
            &res,
            args.iters,
            &rst_st,
            &rst_extra,
            if rst_valid { "jfif_ok" } else { "BAD_JPEG" },
        );
    }
}

fn bench_h264_cpu(name: &str, w: usize, h: usize, y: &[u8], uv: &[u8], args: &Args) {
    let mut enc = StyxH264::new(28, 30).with_threads(args.threads);
    let mut out = Vec::with_capacity(w * h);
    // Alternate between two shifted frames so P-frames do real motion search instead of P_Skip.
    let mut y_b = vec![0u8; y.len()];
    let shift = (w * 2 + 4) % y.len();
    y_b[..y.len() - shift].copy_from_slice(&y[shift..]);
    y_b[y.len() - shift..].copy_from_slice(&y[..shift]);
    let inputs = [
        StyxH264Input::Nv12 {
            y,
            uv,
            width: w,
            height: h,
            y_stride: w,
            uv_stride: w,
        },
        StyxH264Input::Nv12 {
            y: &y_b,
            uv,
            width: w,
            height: h,
            y_stride: w,
            uv_stride: w,
        },
    ];
    enc.encode(&inputs[0], &mut out).expect("h264 encode");
    let valid = a733_ve::validate_idr_annexb(&out).is_ok();
    for i in 0..args.warmup {
        enc.encode(&inputs[i & 1], &mut out).expect("h264 warmup");
    }
    let mut times = Vec::with_capacity(args.iters);
    let mut total_bytes = 0usize;
    for i in 0..args.iters {
        let t0 = Instant::now();
        enc.encode(&inputs[i & 1], &mut out).expect("h264 encode");
        times.push(t0.elapsed());
        total_bytes += out.len();
    }
    let st = summarize(&mut times);
    let res = format!("{w}x{h}");
    let avg_kb = (total_bytes as f64 / args.iters as f64) / 1024.0;
    let extra = format!("avg_kb={avg_kb:.1},qp=28,gop=30,threads={}", args.threads);
    print_row(
        name,
        "sw_h264",
        &res,
        args.iters,
        &st,
        &extra,
        if valid { "annexb_ok" } else { "BAD_H264" },
    );
}

fn bench_hw_jpeg(args: &Args, y640: &[u8], uv640: &[u8], y1280: &[u8], uv1280: &[u8]) {
    let nodes = v4l2_jpeg::discover_nodes();
    if nodes.is_empty() {
        println!("HWCODEC_BENCH name=jpeg_hw_v4l2 status=skip reason=\"no V4L2 M2M JPEG encoder node\"");
        return;
    }
    let mut enc = match V4l2JpegEncoder::open_discovered(75) {
        Ok(e) => e,
        Err(err) => {
            println!("HWCODEC_BENCH name=jpeg_hw_v4l2 status=error reason=\"{err}\"");
            return;
        }
    };
    let node_info = format!(
        "dev={},driver={},card={},mplane={}",
        enc.node().path.display(),
        enc.node().driver,
        enc.node().card,
        enc.node().multiplanar
    );
    let mut out = Vec::with_capacity(1280 * 800);
    for (name, w, h, y, uv) in [
        ("jpeg_hw_v4l2_640x480", 640usize, 480usize, y640, uv640),
        ("jpeg_hw_v4l2_1280x800", 1280usize, 800usize, y1280, uv1280),
    ] {
        if let Err(err) = enc.encode_nv12(y, uv, w, h, w, w, &mut out) {
            println!(
                "HWCODEC_BENCH name={name} res={w}x{h} status=error extra={node_info} reason=\"{err}\""
            );
            continue;
        }
        let valid = v4l2_jpeg::validate_jpeg_frame(&out).is_ok();
        let mut ok = valid;
        for _ in 0..args.warmup {
            if let Err(err) = enc.encode_nv12(y, uv, w, h, w, w, &mut out) {
                println!(
                    "HWCODEC_BENCH name={name} res={w}x{h} status=error extra={node_info} reason=\"{err}\""
                );
                ok = false;
                break;
            }
        }
        if !ok && !valid {
            // Still benchmark or report bad marker explicitly.
            print_row(
                name,
                "hw_v4l2_jpeg",
                &format!("{w}x{h}"),
                0,
                &Stats {
                    median_ms: 0.0,
                    p95_ms: 0.0,
                    min_ms: 0.0,
                    fps: 0.0,
                },
                &format!("out_kb={:.1},{node_info}", out.len() as f64 / 1024.0),
                "BAD_JPEG",
            );
            continue;
        }
        if !ok {
            continue;
        }
        let mut times = Vec::with_capacity(args.iters);
        let mut failed = false;
        for _ in 0..args.iters {
            let t0 = Instant::now();
            if let Err(err) = enc.encode_nv12(y, uv, w, h, w, w, &mut out) {
                println!(
                    "HWCODEC_BENCH name={name} res={w}x{h} status=error extra={node_info} reason=\"{err}\""
                );
                failed = true;
                break;
            }
            times.push(t0.elapsed());
        }
        if failed || times.is_empty() {
            continue;
        }
        let valid_final = v4l2_jpeg::validate_jpeg_frame(&out).is_ok();
        let st = summarize(&mut times);
        print_row(
            name,
            "hw_v4l2_jpeg",
            &format!("{w}x{h}"),
            times.len(),
            &st,
            &format!("out_kb={:.1},q=75,{node_info}", out.len() as f64 / 1024.0),
            if valid_final { "jfif_ok" } else { "BAD_JPEG" },
        );
    }
}

fn bench_hw_a733_h264(
    args: &Args,
    blocks: &[styx_block::CodecBlockInfo],
    y640: &[u8],
    uv640: &[u8],
    y1280: &[u8],
    uv1280: &[u8],
) {
    let Some(info) = blocks
        .iter()
        .find(|b| b.kind == HwBlockKind::A733Video && b.job_stream.is_some())
    else {
        println!(
            "HWCODEC_BENCH name=h264_hw_a733_ve2 status=skip reason=\"no a733-video codec.block/1 with job_stream\""
        );
        return;
    };
    let client = match styx_lemnos::Client::connect_within(
        &args.lemnos_socket,
        "styx-fleet-bench-a733",
        Duration::from_millis(500),
    ) {
        Ok(c) => c,
        Err(err) => {
            println!("HWCODEC_BENCH name=h264_hw_a733_ve2 status=error reason=\"connect: {err}\"");
            return;
        }
    };
    let devices = match client.list() {
        Ok(d) => d,
        Err(err) => {
            println!("HWCODEC_BENCH name=h264_hw_a733_ve2 status=error reason=\"list: {err}\"");
            return;
        }
    };
    let Some(entry) = devices
        .iter()
        .find(|d| d.index == info.index && d.name == info.name)
    else {
        println!(
            "HWCODEC_BENCH name=h264_hw_a733_ve2 status=error reason=\"device {} disappeared\"",
            info.name
        );
        return;
    };
    let mut session = match LiveSession::open(&client, entry, Duration::from_millis(1000)) {
        Ok(s) => s,
        Err(err) => {
            println!(
                "HWCODEC_BENCH name=h264_hw_a733_ve2 status=error reason=\"open session: {err}\""
            );
            return;
        }
    };

    let mut sets = ParameterSets::new();
    let mut annexb = Vec::with_capacity(1280 * 800);
    for (name, w, h, y, uv) in [
        ("h264_hw_a733_640x480", 640u32, 480u32, y640, uv640),
        ("h264_hw_a733_1280x800", 1280u32, 800u32, y1280, uv1280),
    ] {
        let mut last = match a733_ve::encode_live_idr_into(
            &mut session,
            y,
            uv,
            w,
            h,
            w as usize,
            w as usize,
            28,
            500,
            &mut sets,
            &mut annexb,
        ) {
            Ok(r) => r,
            Err(err) => {
                println!(
                    "HWCODEC_BENCH name={name} res={w}x{h} status=error reason=\"{err}\""
                );
                continue;
            }
        };
        let mut failed = false;
        for _ in 0..args.warmup {
            match a733_ve::encode_live_idr_into(
                &mut session,
                y,
                uv,
                w,
                h,
                w as usize,
                w as usize,
                28,
                500,
                &mut sets,
                &mut annexb,
            ) {
                Ok(r) => last = r,
                Err(err) => {
                    println!(
                        "HWCODEC_BENCH name={name} res={w}x{h} status=error reason=\"warmup: {err}\""
                    );
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            continue;
        }
        let mut times = Vec::with_capacity(args.iters);
        for _ in 0..args.iters {
            let t0 = Instant::now();
            match a733_ve::encode_live_idr_into(
                &mut session,
                y,
                uv,
                w,
                h,
                w as usize,
                w as usize,
                28,
                500,
                &mut sets,
                &mut annexb,
            ) {
                Ok(r) => {
                    times.push(t0.elapsed());
                    last = r;
                }
                Err(err) => {
                    println!(
                        "HWCODEC_BENCH name={name} res={w}x{h} status=error reason=\"{err}\""
                    );
                    failed = true;
                    break;
                }
            }
        }
        if failed || times.is_empty() {
            continue;
        }
        let verify = match a733_ve::validate_idr_annexb(&annexb) {
            Ok(au) => {
                let _ = (au.nal_headers, au.idr.slice_type);
                "annexb_sps_pps_idr_ok".to_string()
            }
            Err(err) => format!("BAD_H264({err})"),
        };
        let st = summarize(&mut times);
        let extra = format!(
            "dev={},irq=0x{:x},avc=0x{:x},vle_bits={},out_kb={:.1}",
            info.name,
            last.0,
            last.1,
            last.2,
            annexb.len() as f64 / 1024.0
        );
        print_row(
            name,
            "hw_a733_ve2",
            &format!("{w}x{h}"),
            times.len(),
            &st,
            &extra,
            &verify,
        );
    }
}

fn bench_hw_rkvenc_h264(args: &Args, blocks: &[styx_block::CodecBlockInfo]) {
    let Some(info) = blocks
        .iter()
        .find(|b| b.kind == HwBlockKind::Rkvenc && b.job_stream.is_some())
    else {
        println!(
            "HWCODEC_BENCH name=h264_hw_rkvenc status=skip reason=\"no rk-mpp:rkvenc codec.block/1 with job_stream\""
        );
        return;
    };
    let is_580 = info.driver.to_ascii_lowercase().contains("580")
        || info.name.to_ascii_lowercase().contains("580");
    let facts_res = if is_580 {
        rkvenc::vepu580_facts()
    } else {
        rkvenc::vepu540_facts()
    };
    let Ok(facts) = facts_res else {
        println!(
            "HWCODEC_BENCH name=h264_hw_rkvenc status=error extra=dev={},driver={} reason=\"failed to build encoder facts\"",
            info.name, info.driver
        );
        return;
    };
    let scratch_640 = rkvenc::scratch_bytes(&facts, 640, 480).unwrap_or(0);
    let scratch_1280 = rkvenc::scratch_bytes(&facts, 1280, 800).unwrap_or(0);
    if is_580 {
        println!(
            "HWCODEC_BENCH name=h264_hw_rkvenc_vepu580 status=skip extra=dev={},driver={},scratch_640={},scratch_1280={} reason=\"VEPU580 RegisterSet runner pending (facts ready)\"",
            info.name, info.driver, scratch_640, scratch_1280
        );
        return;
    }
    let client = match styx_lemnos::Client::connect_within(
        &args.lemnos_socket,
        "styx-fleet-bench-rkvenc",
        Duration::from_millis(500),
    ) {
        Ok(c) => c,
        Err(err) => {
            println!("HWCODEC_BENCH name=h264_hw_rkvenc status=error reason=\"connect: {err}\"");
            return;
        }
    };
    let Ok(devices) = client.list() else {
        println!("HWCODEC_BENCH name=h264_hw_rkvenc status=error reason=\"list failed\"");
        return;
    };
    let Some(entry) = devices
        .iter()
        .find(|d| d.index == info.index && d.name == info.name)
    else {
        println!(
            "HWCODEC_BENCH name=h264_hw_rkvenc status=error reason=\"device {} disappeared\"",
            info.name
        );
        return;
    };
    match LiveSession::open(&client, entry, Duration::from_millis(1000)) {
        Ok(sess) => {
            let pool = sess.pool();
            println!(
                "HWCODEC_BENCH name=h264_hw_rkvenc_vepu540 status=ready extra=dev={},driver={},pool_bufs={},scratch_640={},scratch_1280={}",
                info.name,
                info.driver,
                pool.buffers(),
                scratch_640,
                scratch_1280
            );
        }
        Err(err) => {
            println!(
                "HWCODEC_BENCH name=h264_hw_rkvenc status=error extra=dev={},driver={} reason=\"open session: {err}\"",
                info.name, info.driver
            );
        }
    }
}

fn bench_hw_pisp(args: &Args) {
    // Check sysfs for a BCM2712 PiSP Back-End V4L2 M2M node (`pispbe`).
    let mut pisp_nodes = Vec::new();
    if let Ok(entries) = std::fs::read_dir(v4l2_jpeg::SYSFS_VIDEO4LINUX) {
        for entry in entries.flatten() {
            let name = std::fs::read_to_string(entry.path().join("name"))
                .unwrap_or_default()
                .trim()
                .to_owned();
            if name.to_ascii_lowercase().contains("pispbe") {
                pisp_nodes.push((entry.file_name().to_string_lossy().into_owned(), name));
            }
        }
    }
    pisp_nodes.sort();

    let client = match styx_lemnos::Client::connect_within(
        &args.lemnos_socket,
        "styx-fleet-bench-pisp",
        Duration::from_millis(500),
    ) {
        Ok(c) => c,
        Err(err) => {
            if pisp_nodes.is_empty() {
                println!(
                    "HWCODEC_BENCH name=isp_hw_pisp status=skip reason=\"no pispbe node and Lemnos connect failed: {err}\""
                );
            } else {
                println!(
                    "HWCODEC_BENCH name=isp_hw_pisp status=skip extra=v4l2_nodes={} reason=\"Lemnos connect failed: {err}\"",
                    pisp_nodes
                        .iter()
                        .map(|(dev, name)| format!("{dev}:{name}"))
                        .collect::<Vec<_>>()
                        .join("|")
                );
            }
            return;
        }
    };

    let devices = match client.list() {
        Ok(d) => d,
        Err(err) => {
            println!("HWCODEC_BENCH name=isp_hw_pisp status=error reason=\"list: {err}\"");
            return;
        }
    };

    let Some(device) = devices
        .iter()
        .find(|d| d.name == "cam0-isp")
        .or_else(|| {
            devices.iter().find(|d| {
                d.tags.iter().any(|t| t == styx_lemnos::ISP_TAG)
                    && (d.driver.to_ascii_lowercase().contains("pisp")
                        || d.name.to_ascii_lowercase().contains("pisp"))
            })
        })
    else {
        println!(
            "HWCODEC_BENCH name=isp_hw_pisp status=skip extra=v4l2_nodes={} reason=\"no cam0-isp / Lemnos PiSP device\"",
            pisp_nodes
                .iter()
                .map(|(dev, name)| format!("{dev}:{name}"))
                .collect::<Vec<_>>()
                .join("|")
        );
        return;
    };

    const W: u32 = 1280;
    const H: u32 = 800;
    const PISP_ITERS: usize = 50;

    let mut input_img = ImageFormatConfig {
        width: W as u16,
        height: H as u16,
        format: pisp_formats::BAYER16,
        stride: 0,
        stride2: 0,
    };
    compute_stride_align(&mut input_img, 16);

    let make_out = |code, w, h, color, align| PispOutput {
        media: MediaFormat::new(
            code,
            Resolution::new(w, h).expect("non-empty"),
            color,
            ColorRange::Full,
        ),
        stride_align: align,
    };
    let geometry = PispGeometry {
        input: input_img,
        bayer: BayerOrder::Rggb,
        outputs: [
            make_out(FourCc::NV12, W, H, ColorSpace::Bt601, 64),
            make_out(FourCc::NV12, W / 2, H / 2, ColorSpace::Bt601, 64),
        ],
        tdn: Some(input_img),
        slice_at: None,
    };

    let is_pisp_busy_msg = |msg: &str| -> bool {
        let lower = msg.to_ascii_lowercase();
        lower.contains("busy")
            || lower.contains("in use")
            || lower.contains("held")
            || lower.contains("status(-16)")
    };
    let is_pisp_busy = |err: &styx_pisp::PispError| -> bool {
        matches!(err, styx_pisp::PispError::Busy(_)) || is_pisp_busy_msg(&err.to_string())
    };

    let mut live: LiveIsp<()> =
        match LiveIsp::open(&client, device, &geometry, Duration::from_secs(2)) {
            Ok(l) => l,
            Err(err) => {
                let msg = err.to_string();
                let status = if is_pisp_busy(&err) {
                    "busy"
                } else {
                    "error"
                };
                println!(
                    "HWCODEC_BENCH name=isp_hw_pisp status={status} extra=dev={},driver={} reason=\"{msg}\"",
                    device.name, device.driver
                );
                return;
            }
        };

    let raw_media = MediaFormat::with_defaults(FourCc::RG16, Resolution::new(W, H).expect("res"));
    // Validate InputForm helper wiring matches the 16-bit Bayer input.
    let _ = InputForm::of(&raw_media);
    let _ = live.set_input_form(&raw_media);
    let raw_layouts = packed_layouts(FourCc::RG16, W, H, Some(16), None).expect("raw layouts");
    let raw_span = raw_layouts.span().expect("raw span");
    let pool: FramePool<()> = FramePool::host(1, BufferSize::new(raw_span, 0)).expect("raw pool");
    let mut raw = pool
        .acquire_at(0, FrameEntry::new(1, 0, raw_media, raw_layouts))
        .expect("raw lease");
    if let Some(mut wr) = raw.write() {
        for (i, pair) in wr.bytes().as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let v = ((i * 37 + 128) & 0xFFFF) as u16;
            *pair = v.to_le_bytes();
        }
    }

    let settings = IspSettings::neutral(0.0);
    let exposure = 0.01_f64;
    let mut times = Vec::with_capacity(PISP_ITERS);
    let mut nonzero_ok = true;
    let mut last_bytes = 0usize;

    for i in 0..PISP_ITERS {
        let id = (i + 1) as u64;
        let t0 = Instant::now();
        if let Err(err) = live.post(id, &settings, exposure, &raw) {
            let status = if is_pisp_busy(&err) {
                "busy"
            } else {
                "error"
            };
            println!(
                "HWCODEC_BENCH name=isp_hw_pisp status={status} extra=dev={},driver={},iter={i} reason=\"post: {err}\"",
                device.name, device.driver
            );
            return;
        }
        match live.wait_any() {
            Ok(Some(PispEnded::Done(job))) => {
                times.push(t0.elapsed());
                if let Some(rd) = job.outputs[0].read() {
                    let bytes = rd.plane(0).map(|p| p.data).unwrap_or(&[]);
                    last_bytes = bytes.len();
                    if bytes.is_empty() || !bytes.iter().any(|&b| b != 0) {
                        nonzero_ok = false;
                    }
                } else {
                    nonzero_ok = false;
                }
            }
            Ok(Some(PispEnded::Refused { reason, .. })) => {
                let status = if is_pisp_busy_msg(&reason) {
                    "busy"
                } else {
                    "error"
                };
                println!(
                    "HWCODEC_BENCH name=isp_hw_pisp status={status} extra=dev={},driver={},iter={i} reason=\"refused: {reason}\"",
                    device.name, device.driver
                );
                return;
            }
            Ok(None) => {
                println!(
                    "HWCODEC_BENCH name=isp_hw_pisp status=error extra=dev={},driver={},iter={i} reason=\"wait_any returned None\"",
                    device.name, device.driver
                );
                return;
            }
            Err(err) => {
                let status = if is_pisp_busy(&err) {
                    "busy"
                } else {
                    "error"
                };
                println!(
                    "HWCODEC_BENCH name=isp_hw_pisp status={status} extra=dev={},driver={},iter={i} reason=\"wait_any: {err}\"",
                    device.name, device.driver
                );
                return;
            }
        }
    }

    let st = summarize(&mut times);
    let extra = format!(
        "dev={},driver={},out0_b={last_bytes}",
        device.name, device.driver
    );
    print_row(
        "isp_hw_pisp_be",
        "hw_pisp_be",
        &format!("{W}x{H}"),
        times.len(),
        &st,
        &extra,
        if nonzero_ok { "nonzero_ok" } else { "ZERO_OUT" },
    );
}

fn bench_hw_stateless_decode(args: &Args, blocks: &[styx_block::CodecBlockInfo]) {
    let client = match styx_lemnos::Client::connect_within(
        &args.lemnos_socket,
        "styx-fleet-bench-dec",
        Duration::from_millis(500),
    ) {
        Ok(c) => c,
        Err(err) => {
            println!("HWCODEC_BENCH name=hevc_hw_dec status=skip reason=\"connect: {err}\"");
            println!("HWCODEC_BENCH name=h264_hw_dec status=skip reason=\"connect: {err}\"");
            return;
        }
    };
    let Ok(devices) = client.list() else {
        println!("HWCODEC_BENCH name=hevc_hw_dec status=error reason=\"list failed\"");
        println!("HWCODEC_BENCH name=h264_hw_dec status=error reason=\"list failed\"");
        return;
    };

    // 1. HEVC stateless decode (`hevc-dec` on `raze-7`/`raze-130`) using `idr320.h265`.
    let hevc_info = blocks.iter().find(|b| {
        b.job_stream.is_some()
            && (b.name.to_ascii_lowercase().contains("hevc")
                || b.driver.to_ascii_lowercase().contains("hevc"))
    });
    if let Some(info) = hevc_info
        && let Some(entry) = devices
            .iter()
            .find(|d| d.index == info.index && d.name == info.name)
    {
        let au_opt = block_hevc::nal_units(HEVC_IDR320)
            .find(|n| n.unit_type == 19)
            .map(|n| {
                let mut au = vec![0u8, 0, 1];
                au.extend_from_slice(n.raw);
                au
            });
        let Some(au) = au_opt else {
            println!(
                "HWCODEC_BENCH name=hevc_hw_dec status=error extra=dev={} reason=\"no IDR NAL in HEVC_IDR320\"",
                info.name
            );
            return;
        };
        let (w, h) = (320u32, 240u32);
        let is_bcm_hevc = info.driver.to_ascii_lowercase().contains("rpi-hevc")
            || info.name.to_ascii_lowercase().contains("hevc-dec");
        let nc12_w = (w as usize).next_multiple_of(128);
        let nc12_h = (h as usize).next_multiple_of(16);
        let nc12_y_len = nc12_w * nc12_h;
        let nc12_c_len = nc12_w * nc12_h / 2;
        let nc12_len = nc12_y_len + nc12_c_len;
        let nc12_y_layouts =
            Layouts::new(&[PlaneLayout::new(0, nc12_w, nc12_y_len)]).expect("nc12 y");
        let nc12_c_layouts =
            Layouts::new(&[PlaneLayout::new(0, nc12_w, nc12_c_len)]).expect("nc12 c");
        let nc12_layouts = Layouts::new(&[PlaneLayout::new(0, nc12_w, nc12_len)]).expect("nc12");
        let nv12_layouts = packed_layouts(FourCc::NV12, w, h, None, None).expect("out");
        let pic_candidates: &[(FourCc, Layouts, Option<Layouts>)] = if is_bcm_hevc {
            &[
                (
                    styx_block::decoder::NC12_MPLANE,
                    nc12_y_layouts,
                    Some(nc12_c_layouts),
                ),
                (styx_block::decoder::NC12, nc12_layouts, None),
                (FourCc::NV12, nv12_layouts, None),
            ]
        } else {
            &[(FourCc::NV12, nv12_layouts, None)]
        };
        let bitstream =
            MediaFormat::with_defaults(FourCc::HEVC, Resolution::new(w, h).expect("res"));
        let in_layouts = Layouts::new(&[PlaneLayout::new(0, au.len(), au.len())]).expect("in");

        for (cand_idx, &(pic_cc, out_layouts, out_uv_layouts)) in pic_candidates.iter().enumerate() {
            let planes = if out_uv_layouts.is_some() { 2 } else { 1 };
            match LiveSession::open(&client, entry, Duration::from_secs(2)) {
                Ok(session) => {
                    let pool = session.pool().clone();
                    let mut once = Some(session);
                    let mut decoder = HevcDecoder::new(move || {
                        once.take()
                            .map(|s| Box::new(s) as Box<dyn Session>)
                            .ok_or_else(|| CodecError::Unavailable("session already taken".into()))
                    });
                    if let Err(err) = decoder.set_parameter_sets(HEVC_IDR320) {
                        println!(
                            "HWCODEC_BENCH name=hevc_hw_dec status=error extra=dev={} reason=\"ps: {err}\"",
                            info.name
                        );
                        break;
                    }
                    let picture =
                        MediaFormat::with_defaults(pic_cc, Resolution::new(w, h).expect("res"));
                    let mut times = Vec::with_capacity(args.iters);
                    let mut ok = true;
                    let mut fallback = false;
                    let mut nonzero = false;
                    let total = args.warmup + args.iters;
                    for i in 0..total {
                        let frame_id = (i + 1) as u64;
                        let stamp = (i as u64 + 1) * 33_333_000;
                        let (Ok(mut inp), Ok(mut out)) = (
                            pool.acquire(FrameEntry::new(frame_id, stamp, bitstream, in_layouts)),
                            pool.acquire(FrameEntry::new(frame_id, stamp, picture, out_layouts)),
                        ) else {
                            println!(
                                "HWCODEC_BENCH name=hevc_hw_dec status=error extra=dev={},pixfmt={pic_cc},planes={planes} reason=\"pool exhausted\"",
                                info.name
                            );
                            ok = false;
                            break;
                        };
                        // 2-plane Nc12 needs 2 capture buffers: 1 inp + 2 out + 1 work + 1 result = 5.
                        let mut out_uv = if let Some(uv_layouts) = out_uv_layouts {
                            match pool.acquire(FrameEntry::new(
                                frame_id, stamp, picture, uv_layouts,
                            )) {
                                Ok(lease) => Some(lease),
                                Err(_) => {
                                    drop(out);
                                    drop(inp);
                                    if i == 0 && cand_idx + 1 < pic_candidates.len() {
                                        ok = false;
                                        fallback = true;
                                        break;
                                    }
                                    println!(
                                        "HWCODEC_BENCH name=hevc_hw_dec status=error extra=dev={},pixfmt={pic_cc},planes={planes} reason=\"pool exhausted for chroma plane\"",
                                        info.name
                                    );
                                    ok = false;
                                    break;
                                }
                            }
                        } else {
                            None
                        };
                        if let Some(mut wr) = inp.write() {
                            wr.bytes()[..au.len()].copy_from_slice(&au);
                        }
                        let t0 = Instant::now();
                        let decode_res = if let Some(uv) = out_uv.as_mut() {
                            decoder.decode_mplane(&inp, &mut out, uv)
                        } else {
                            decoder.decode(&inp, &mut out)
                        };
                        if let Err(err) = decode_res {
                            drop(out_uv);
                            drop(out);
                            drop(inp);
                            if i == 0 && cand_idx + 1 < pic_candidates.len() {
                                ok = false;
                                fallback = true;
                                break;
                            }
                            println!(
                                "HWCODEC_BENCH name=hevc_hw_dec status=error extra=dev={},driver={},pixfmt={pic_cc},planes={planes} reason=\"{err}\"",
                                info.name, info.driver
                            );
                            ok = false;
                            break;
                        }
                        if i >= args.warmup {
                            times.push(t0.elapsed());
                        }
                        if let Some(rd) = out.read()
                            && let Some(y) = rd.plane(0)
                            && y.data.iter().any(|&b| b != 0)
                        {
                            nonzero = true;
                        }
                        drop(out_uv);
                        drop(out);
                        drop(inp);
                    }
                    if fallback {
                        continue;
                    }
                    if ok && !times.is_empty() {
                        let st = summarize(&mut times);
                        print_row(
                            "hevc_hw_dec_320x240",
                            "hw_hevc_stateless",
                            "320x240",
                            times.len(),
                            &st,
                            &format!(
                                "dev={},driver={},pixfmt={pic_cc},planes={planes}",
                                info.name, info.driver
                            ),
                            if nonzero {
                                "nv12_nonzero"
                            } else {
                                "ZERO_OUT"
                            },
                        );
                    }
                    break;
                }
                Err(err) => {
                    println!(
                        "HWCODEC_BENCH name=hevc_hw_dec status=busy extra=dev={},driver={} reason=\"{err}\"",
                        info.name, info.driver
                    );
                    break;
                }
            }
        }
    } else {
        println!(
            "HWCODEC_BENCH name=hevc_hw_dec status=skip reason=\"no hevc codec.block/1 with job_stream\""
        );
    }

    // 2. H.264 stateless decode (`rkvdec`/`vpu121` on `rock-5c`, `vpu` on `zero-3e`) fed with
    //    an Annex-B IDR+P stream encoded on the fly by `StyxH264`.
    let h264_info = select_h264_stateless_block(blocks);
    if let Some(info) = h264_info
        && let Some(entry) = devices
            .iter()
            .find(|d| d.index == info.index && d.name == info.name)
    {
        let (w, h) = (320usize, 240usize);
        let (y_a, uv_a) = synth_nv12(w, h);
        let mut y_b = vec![0u8; y_a.len()];
        let shift = (w * 2 + 4) % y_a.len();
        y_b[..y_a.len() - shift].copy_from_slice(&y_a[shift..]);
        y_b[y_a.len() - shift..].copy_from_slice(&y_a[..shift]);

        const GOP_LEN: usize = 15;
        let mut enc = StyxH264::new(28, GOP_LEN as u32);
        let mut idr_bytes = Vec::new();
        let mut gop: Vec<Vec<u8>> = Vec::with_capacity(GOP_LEN);
        for g in 0..GOP_LEN {
            let y_src = if g % 2 == 0 { &y_a } else { &y_b };
            let mut frame_bytes = Vec::new();
            let _ = enc.encode(
                &StyxH264Input::Nv12 {
                    y: y_src,
                    uv: &uv_a,
                    width: w,
                    height: h,
                    y_stride: w,
                    uv_stride: w,
                },
                &mut frame_bytes,
            );
            if g == 0 {
                idr_bytes = frame_bytes.clone();
            }
            let mut au = Vec::new();
            for nal in block_h264::nal_units(&frame_bytes) {
                if nal.unit_type == 5 || nal.unit_type == 1 {
                    au.extend_from_slice(&[0, 0, 1]);
                    au.extend_from_slice(nal.raw);
                    break;
                }
            }
            if !au.is_empty() {
                gop.push(au);
            }
        }
        if idr_bytes.is_empty() || gop.len() < GOP_LEN {
            println!(
                "HWCODEC_BENCH name=h264_hw_dec status=error extra=dev={} reason=\"StyxH264 produced incomplete GOP ({}/{})\"",
                info.name,
                gop.len(),
                GOP_LEN
            );
            return;
        }
        match LiveSession::open(&client, entry, Duration::from_secs(2)) {
            Ok(session) => {
                let pool = session.pool().clone();
                let mut once = Some(session);
                let mut decoder = block_h264::H264Decoder::new(move || {
                    once.take()
                        .map(|s| Box::new(s) as Box<dyn Session>)
                        .ok_or_else(|| CodecError::Unavailable("session already taken".into()))
                });
                decoder.set_decode_mode(block_h264::DecodeMode::FrameBased);
                if let Err(err) = decoder.set_parameter_sets(&idr_bytes) {
                    println!(
                        "HWCODEC_BENCH name=h264_hw_dec status=error extra=dev={} reason=\"ps: {err}\"",
                        info.name
                    );
                    return;
                }
                let bitstream = MediaFormat::with_defaults(
                    FourCc::H264,
                    Resolution::new(w as u32, h as u32).expect("res"),
                );
                let picture = MediaFormat::with_defaults(
                    FourCc::NV12,
                    Resolution::new(w as u32, h as u32).expect("res"),
                );
                let out_layouts =
                    packed_layouts(FourCc::NV12, w as u32, h as u32, None, None).expect("out");
                let mut times = Vec::with_capacity(args.iters);
                let mut ok = true;
                let mut nonzero = false;
                let mut prev_ref: Option<styx_frame::FrameLease<usize>> = None;
                let total = args.warmup + args.iters;
                for i in 0..total {
                    let au = &gop[i % gop.len()];
                    let in_layouts =
                        Layouts::new(&[PlaneLayout::new(0, au.len(), au.len())]).expect("in");
                    let frame_id = (i + 1) as u64;
                    let stamp = (i as u64 + 1) * 33_333_000;
                    let (Ok(mut inp), Ok(mut out)) = (
                        pool.acquire(FrameEntry::new(frame_id, stamp, bitstream, in_layouts)),
                        pool.acquire(FrameEntry::new(frame_id, stamp, picture, out_layouts)),
                    ) else {
                        println!(
                            "HWCODEC_BENCH name=h264_hw_dec status=error extra=dev={} reason=\"pool exhausted\"",
                            info.name
                        );
                        ok = false;
                        break;
                    };
                    if let Some(mut wr) = inp.write() {
                        wr.bytes()[..au.len()].copy_from_slice(au);
                    }
                    let t0 = Instant::now();
                    if let Err(err) = decoder.decode(&inp, &mut out) {
                        println!(
                            "HWCODEC_BENCH name=h264_hw_dec status=error extra=dev={},driver={} reason=\"{err}\"",
                            info.name, info.driver
                        );
                        ok = false;
                        break;
                    }
                    if i >= args.warmup {
                        times.push(t0.elapsed());
                    }
                    if let Some(rd) = out.read()
                        && let Some(y) = rd.plane(0)
                        && y.data.iter().any(|&b| b != 0)
                    {
                        nonzero = true;
                    }
                    // Keep the decoded picture alive across the next iteration so capture buffers
                    // ping-pong across 2 buffers without clobbering the active reference timestamp.
                    prev_ref = Some(out);
                }
                drop(prev_ref);
                if ok && !times.is_empty() {
                    let st = summarize(&mut times);
                    print_row(
                        "h264_hw_dec_320x240",
                        "hw_h264_stateless",
                        "320x240",
                        times.len(),
                        &st,
                        &format!("dev={},driver={}", info.name, info.driver),
                        if nonzero { "nv12_nonzero" } else { "ZERO_OUT" },
                    );
                }
            }
            Err(err) => {
                println!(
                    "HWCODEC_BENCH name=h264_hw_dec status=busy extra=dev={},driver={} reason=\"{err}\"",
                    info.name, info.driver
                );
            }
        }
    } else {
        println!(
            "HWCODEC_BENCH name=h264_hw_dec status=skip reason=\"no h264/vpu codec.block/1 with job_stream\""
        );
    }
}

fn fill_nv12_lease(lease: &mut styx_frame::FrameLease<()>, y: &[u8], uv: &[u8], w: usize, h: usize) {
    if let Some(mut wr) = lease.write() {
        if let Some(p0) = wr.plane(0) {
            for r in 0..h {
                let d = r * p0.stride;
                p0.data[d..d + w].copy_from_slice(&y[r * w..r * w + w]);
            }
        }
        if let Some(p1) = wr.plane(1) {
            for r in 0..h / 2 {
                let d = r * p1.stride;
                p1.data[d..d + w].copy_from_slice(&uv[r * w..r * w + w]);
            }
        }
    }
}

fn bench_lemnos_scaler_and_convert(args: &Args, y1280: &[u8], uv1280: &[u8]) {
    const FULL_RGBA_BYTES: usize = 1280 * 800 * 4;
    const VGA_RGBA_BYTES: usize = 640 * 480 * 4;

    // 1. image.scaler/1 (NV12): automatically drop to 640x480 -> 320x240 when stream buffers
    //    are smaller than 1280x800x4 (e.g. RV1106 RGA2 with 1,310,720-byte DMA-BUFs).
    match LemnosScaler::open(&args.lemnos_socket, "styx-fleet-bench-scaler", FourCc::NV12) {
        Ok(mut scaler) => {
            let (sw, sh, dw, dh) = if scaler.buffer_len() < FULL_RGBA_BYTES {
                (640u32, 480u32, 320u32, 240u32)
            } else {
                (1280u32, 800u32, 640u32, 480u32)
            };
            let res_label = format!("{sw}x{sh}->{dw}x{dh}");
            let (synth_y, synth_uv);
            let (in_y, in_uv) = if (sw, sh) == (1280, 800) {
                (y1280, uv1280)
            } else {
                let pair = synth_nv12(sw as usize, sh as usize);
                synth_y = pair.0;
                synth_uv = pair.1;
                (synth_y.as_slice(), synth_uv.as_slice())
            };
            let in_layouts = packed_layouts(FourCc::NV12, sw, sh, None, None).expect("in layouts");
            let out_layouts = packed_layouts(FourCc::NV12, dw, dh, None, None).expect("out layouts");
            let in_fmt =
                MediaFormat::with_defaults(FourCc::NV12, Resolution::new(sw, sh).expect("res"));
            let out_fmt =
                MediaFormat::with_defaults(FourCc::NV12, Resolution::new(dw, dh).expect("res"));
            let dev = format!("dev={},driver={}", scaler.device_name(), scaler.device_driver());
            let span = in_layouts.span().expect("in span");
            let host_pool: FramePool<()> =
                FramePool::host(2, BufferSize::new(span, 0)).expect("host pool");
            let mut h_in = host_pool
                .acquire_at(0, FrameEntry::new(1, 0, in_fmt, in_layouts))
                .expect("h_in");
            fill_nv12_lease(&mut h_in, in_y, in_uv, sw as usize, sh as usize);
            let mut h_out = host_pool
                .acquire_at(1, FrameEntry::new(2, 0, out_fmt, out_layouts))
                .expect("h_out");

            // Host-staged path.
            let before = scaler.stats();
            let mut ok = true;
            for _ in 0..args.warmup {
                if let Err(err) = scaler.convert(&h_in, &mut h_out) {
                    println!(
                        "HWCODEC_BENCH name=scale_lemnos_staged status=error extra={dev} reason=\"{err}\""
                    );
                    ok = false;
                    break;
                }
            }
            if ok {
                let mut times = Vec::with_capacity(args.iters);
                for _ in 0..args.iters {
                    let t0 = Instant::now();
                    if let Err(err) = scaler.convert(&h_in, &mut h_out) {
                        println!(
                            "HWCODEC_BENCH name=scale_lemnos_staged status=error extra={dev} reason=\"{err}\""
                        );
                        ok = false;
                        break;
                    }
                    times.push(t0.elapsed());
                }
                if ok && !times.is_empty() {
                    let after = scaler.stats();
                    let st = summarize(&mut times);
                    let extra = format!(
                        "{dev},staged_b={},copied_b={}",
                        after.staged_bytes - before.staged_bytes,
                        after.copied_bytes - before.copied_bytes
                    );
                    print_row(
                        "scale_lemnos_nv12_staged",
                        "hw_scaler_staged",
                        &res_label,
                        times.len(),
                        &st,
                        &extra,
                        "ok",
                    );
                }
            }

            // Zero-copy DMA-BUF path.
            if scaler.buffers_are_dma_bufs() {
                match scaler.zero_copy_pool::<()>() {
                    Ok(zc_pool) => {
                        match (
                            zc_pool.acquire_at(0, FrameEntry::new(10, 0, in_fmt, in_layouts)),
                            zc_pool.acquire_at(1, FrameEntry::new(11, 0, out_fmt, out_layouts)),
                        ) {
                            (Ok(mut z_in), Ok(mut z_out)) => {
                                fill_nv12_lease(&mut z_in, in_y, in_uv, sw as usize, sh as usize);
                                let before = scaler.stats();
                                let mut ok = true;
                                for _ in 0..args.warmup {
                                    if let Err(err) = scaler.convert(&z_in, &mut z_out) {
                                        println!(
                                            "HWCODEC_BENCH name=scale_lemnos_zc status=error extra={dev} reason=\"{err}\""
                                        );
                                        ok = false;
                                        break;
                                    }
                                }
                                if ok {
                                    let mut times = Vec::with_capacity(args.iters);
                                    for _ in 0..args.iters {
                                        let t0 = Instant::now();
                                        if let Err(err) = scaler.convert(&z_in, &mut z_out) {
                                            println!(
                                                "HWCODEC_BENCH name=scale_lemnos_zc status=error extra={dev} reason=\"{err}\""
                                            );
                                            ok = false;
                                            break;
                                        }
                                        times.push(t0.elapsed());
                                    }
                                    if ok && !times.is_empty() {
                                        let after = scaler.stats();
                                        let st = summarize(&mut times);
                                        let extra = format!(
                                            "{dev},staged_b={},copied_b={},zc_in={},zc_out={}",
                                            after.staged_bytes - before.staged_bytes,
                                            after.copied_bytes - before.copied_bytes,
                                            after.zero_copy_in_jobs - before.zero_copy_in_jobs,
                                            after.zero_copy_out_jobs - before.zero_copy_out_jobs
                                        );
                                        print_row(
                                            "scale_lemnos_nv12_zc",
                                            "hw_scaler_dmabuf",
                                            &res_label,
                                            times.len(),
                                            &st,
                                            &extra,
                                            if after.staged_bytes == before.staged_bytes
                                                && after.copied_bytes == before.copied_bytes
                                            {
                                                "zero_copy_ok"
                                            } else {
                                                "STAGED"
                                            },
                                        );
                                    }
                                }
                            }
                            _ => println!(
                                "HWCODEC_BENCH name=scale_lemnos_zc status=skip extra={dev} reason=\"stream buffers too small for {sw}x{sh}\""
                            ),
                        }
                    }
                    Err(err) => println!(
                        "HWCODEC_BENCH name=scale_lemnos_zc status=skip extra={dev} reason=\"zero_copy_pool: {err}\""
                    ),
                }
            } else {
                println!(
                    "HWCODEC_BENCH name=scale_lemnos_zc status=skip extra={dev} reason=\"job stream buffers are not DMA-BUFs\""
                );
            }
        }
        Err(err) => {
            println!("HWCODEC_BENCH name=scale_lemnos_nv12 status=skip reason=\"{err}\"");
        }
    }

    // 2. image.convert/1: probe common format pairs (RGA2/RGA3/GSDMA), scaling resolution down
    //    when stream buffers are smaller than 1280x800x4.
    let pairs = [
        (FourCc::NV12, FourCc::XR24),
        (FourCc::NV12, FourCc::XB24),
        (FourCc::NV12, FourCc::RG24),
        (FourCc::NV12, FourCc::BG24),
        (FourCc::NV12, FourCc::RGBA),
        (FourCc::NV12, FourCc::BGRA),
    ];
    let mut opened_conv = None;
    for (src_cc, dst_cc) in pairs {
        if let Ok(c) =
            LemnosConvert::open(&args.lemnos_socket, "styx-fleet-bench-convert", src_cc, dst_cc)
        {
            opened_conv = Some((c, src_cc, dst_cc));
            break;
        }
    }
    let Some((mut conv, src_cc, dst_cc)) = opened_conv else {
        println!(
            "HWCODEC_BENCH name=convert_lemnos status=skip reason=\"no image.convert/1 device supporting NV12->RGB/BGR\""
        );
        return;
    };
    let buf_len = conv.buffer_len();
    let (cw, ch) = if buf_len >= FULL_RGBA_BYTES {
        (1280u32, 800u32)
    } else if buf_len >= VGA_RGBA_BYTES {
        (640u32, 480u32)
    } else {
        (320u32, 240u32)
    };
    let conv_res_label = format!("{cw}x{ch}");
    let (c_synth_y, c_synth_uv);
    let (c_in_y, c_in_uv) = if (cw, ch) == (1280, 800) {
        (y1280, uv1280)
    } else {
        let pair = synth_nv12(cw as usize, ch as usize);
        c_synth_y = pair.0;
        c_synth_uv = pair.1;
        (c_synth_y.as_slice(), c_synth_uv.as_slice())
    };
    let dev = format!(
        "dev={},driver={},pair={src_cc}->{dst_cc}",
        conv.device_name(),
        conv.device_driver()
    );
    let (Ok(c_in_layouts), Ok(c_out_layouts)) = (
        packed_layouts(src_cc, cw, ch, None, None),
        packed_layouts(dst_cc, cw, ch, None, None),
    ) else {
        println!(
            "HWCODEC_BENCH name=convert_lemnos status=skip extra={dev} reason=\"unsupported layout\""
        );
        return;
    };
    let c_in_fmt = MediaFormat::with_defaults(src_cc, Resolution::new(cw, ch).expect("res"));
    let c_out_fmt = MediaFormat::with_defaults(dst_cc, Resolution::new(cw, ch).expect("res"));
    let span = c_in_layouts
        .span()
        .unwrap_or(0)
        .max(c_out_layouts.span().unwrap_or(0));
    let host_pool: FramePool<()> = FramePool::host(2, BufferSize::new(span, 0)).expect("pool");
    let mut h_in = host_pool
        .acquire_at(0, FrameEntry::new(1, 0, c_in_fmt, c_in_layouts))
        .expect("h_in");
    fill_nv12_lease(&mut h_in, c_in_y, c_in_uv, cw as usize, ch as usize);
    let mut h_out = host_pool
        .acquire_at(1, FrameEntry::new(2, 0, c_out_fmt, c_out_layouts))
        .expect("h_out");

    // Staged.
    let before = conv.stats();
    let mut ok = true;
    for _ in 0..args.warmup {
        if let Err(err) = conv.convert(&h_in, &mut h_out) {
            println!(
                "HWCODEC_BENCH name=convert_lemnos_staged status=error extra={dev} reason=\"{err}\""
            );
            ok = false;
            break;
        }
    }
    if ok {
        let mut times = Vec::with_capacity(args.iters);
        for _ in 0..args.iters {
            let t0 = Instant::now();
            if let Err(err) = conv.convert(&h_in, &mut h_out) {
                println!(
                    "HWCODEC_BENCH name=convert_lemnos_staged status=error extra={dev} reason=\"{err}\""
                );
                ok = false;
                break;
            }
            times.push(t0.elapsed());
        }
        if ok && !times.is_empty() {
            let after = conv.stats();
            let st = summarize(&mut times);
            print_row(
                "convert_lemnos_staged",
                "hw_convert_staged",
                &conv_res_label,
                times.len(),
                &st,
                &format!(
                    "{dev},staged_b={},copied_b={}",
                    after.staged_bytes - before.staged_bytes,
                    after.copied_bytes - before.copied_bytes
                ),
                "ok",
            );
        }
    }

    // Zero-copy DMA-BUF.
    if conv.buffers_are_dma_bufs()
        && let Ok(zc_pool) = conv.zero_copy_pool::<()>()
        && let (Ok(mut z_in), Ok(mut z_out)) = (
            zc_pool.acquire_at(0, FrameEntry::new(20, 0, c_in_fmt, c_in_layouts)),
            zc_pool.acquire_at(1, FrameEntry::new(21, 0, c_out_fmt, c_out_layouts)),
        )
    {
        fill_nv12_lease(&mut z_in, c_in_y, c_in_uv, cw as usize, ch as usize);
        let before = conv.stats();
        let mut ok = true;
        for _ in 0..args.warmup {
            if let Err(err) = conv.convert(&z_in, &mut z_out) {
                println!(
                    "HWCODEC_BENCH name=convert_lemnos_zc status=error extra={dev} reason=\"{err}\""
                );
                ok = false;
                break;
            }
        }
        if ok {
            let mut times = Vec::with_capacity(args.iters);
            for _ in 0..args.iters {
                let t0 = Instant::now();
                if let Err(err) = conv.convert(&z_in, &mut z_out) {
                    println!(
                        "HWCODEC_BENCH name=convert_lemnos_zc status=error extra={dev} reason=\"{err}\""
                    );
                    ok = false;
                    break;
                }
                times.push(t0.elapsed());
            }
            if ok && !times.is_empty() {
                let after = conv.stats();
                let st = summarize(&mut times);
                print_row(
                    "convert_lemnos_zc",
                    "hw_convert_dmabuf",
                    &conv_res_label,
                    times.len(),
                    &st,
                    &format!(
                        "{dev},staged_b={},copied_b={},zc_in={},zc_out={}",
                        after.staged_bytes - before.staged_bytes,
                        after.copied_bytes - before.copied_bytes,
                        after.zero_copy_in_jobs - before.zero_copy_in_jobs,
                        after.zero_copy_out_jobs - before.zero_copy_out_jobs
                    ),
                    if after.staged_bytes == before.staged_bytes
                        && after.copied_bytes == before.copied_bytes
                    {
                        "zero_copy_ok"
                    } else {
                        "STAGED"
                    },
                );
            }
        }
    }
}

fn bench_hw_codec_suite(args: &Args, y640: &[u8], uv640: &[u8], y1280: &[u8], uv1280: &[u8]) {
    let blocks = match discover_socket(&args.lemnos_socket) {
        Ok(blocks) => {
            let choice = select_encoder(&blocks);
            println!(
                "HWCODEC socket={} blocks={} selected={choice}",
                args.lemnos_socket.display(),
                blocks.len()
            );
            for b in &blocks {
                println!(
                    "HWCODEC_DEV index={} name={} driver={} kind={} job_stream={} err={}",
                    b.index,
                    b.name,
                    b.driver,
                    b.kind,
                    b.job_stream.as_deref().unwrap_or("none"),
                    b.probe_error.as_deref().unwrap_or("none")
                );
            }
            blocks
        }
        Err(e) => {
            println!(
                "HWCODEC socket={} blocks=0 selected=sw-h264 err=\"{e}\"",
                args.lemnos_socket.display()
            );
            Vec::new()
        }
    };

    bench_hw_jpeg(args, y640, uv640, y1280, uv1280);
    bench_hw_a733_h264(args, &blocks, y640, uv640, y1280, uv1280);
    bench_hw_rkvenc_h264(args, &blocks);
    bench_hw_stateless_decode(args, &blocks);
    bench_hw_pisp(args);
    bench_lemnos_scaler_and_convert(args, y1280, uv1280);
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("styx-fleet-bench: {e}");
            return ExitCode::from(2);
        }
    };

    println!(
        "META iters={} warmup={} threads={} gpu={} cpu_only={} hw_codec={}",
        args.iters, args.warmup, args.threads, args.gpu, args.cpu_only, args.hw_codec
    );

    // 1. styx-soft CPU/NEON ISP suite
    let fmt_a7s = RawFormat::new(640, 480, CfaPattern::Rggb, RawPacking::U8);
    let raw_a7s = synth_raw(fmt_a7s);
    bench_soft_nv12(
        "soft_a7s_raw8_nv12_full",
        fmt_a7s,
        Scale::Full,
        isp_params(Demosaic::Bilinear, true, true),
        &raw_a7s,
        &args,
    );
    bench_soft_nv12(
        "soft_a7s_raw8_nv12_half",
        fmt_a7s,
        Scale::Half,
        isp_params(Demosaic::Bilinear, true, true),
        &raw_a7s,
        &args,
    );

    let fmt_raze = RawFormat::new(1280, 800, CfaPattern::Rggb, RawPacking::Csi2Raw10);
    let raw_raze = synth_raw(fmt_raze);
    bench_soft_nv12(
        "soft_raze_raw10_nv12_full",
        fmt_raze,
        Scale::Full,
        isp_params(Demosaic::Bilinear, true, true),
        &raw_raze,
        &args,
    );
    bench_soft_nv12(
        "soft_raze_raw10_nv12_half",
        fmt_raze,
        Scale::Half,
        isp_params(Demosaic::Bilinear, true, true),
        &raw_raze,
        &args,
    );
    bench_soft_grey(
        "soft_raze_raw10_grey_full",
        fmt_raze,
        Scale::Full,
        isp_params(Demosaic::Bilinear, true, true),
        &raw_raze,
        &args,
    );

    // 2. styx-gpu Vulkan GPU-ISP suite
    let mut gpu_ok = true;
    if args.gpu && !args.cpu_only {
        gpu_ok = bench_gpu_suite(&args);
    }

    // 3. styx-jpeg NEON preview encode suite
    let (y640, uv640) = synth_nv12(640, 480);
    let (y1280, uv1280) = synth_nv12(1280, 800);
    bench_jpeg("jpeg_nv12_640x480", 640, 480, &y640, &uv640, &args);
    bench_jpeg("jpeg_nv12_1280x800", 1280, 800, &y1280, &uv1280, &args);

    // 4. styx-h264 CPU encode vs codec.block/1 probe
    bench_h264_cpu("h264_sw_640x480", 640, 480, &y640, &uv640, &args);
    bench_h264_cpu("h264_sw_1280x800", 1280, 800, &y1280, &uv1280, &args);
    if args.hw_codec {
        bench_hw_codec_suite(&args, &y640, &uv640, &y1280, &uv1280);
    }

    if gpu_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn is_rkvdec_block(b: &styx_block::CodecBlockInfo) -> bool {
    b.name.to_ascii_lowercase().contains("rkvdec")
        || b.driver.to_ascii_lowercase().contains("rkvdec")
}

fn select_h264_stateless_block(
    blocks: &[styx_block::CodecBlockInfo],
) -> Option<&styx_block::CodecBlockInfo> {
    let matches = |b: &&styx_block::CodecBlockInfo| {
        let name = b.name.to_ascii_lowercase();
        let driver = b.driver.to_ascii_lowercase();
        b.job_stream.is_some()
            && !name.contains("hevc")
            && !driver.contains("hevc")
            && (name.contains("rkvdec")
                || name.contains("vpu")
                || name.contains("h264")
                || driver.contains("hantro")
                || driver.contains("rkvdec")
                || driver.contains("vpu"))
    };
    blocks
        .iter()
        .filter(matches)
        .find(|b| is_rkvdec_block(b))
        .or_else(|| blocks.iter().find(matches))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blk(index: u32, name: &str, driver: &str, stream: Option<&str>) -> styx_block::CodecBlockInfo {
        styx_block::CodecBlockInfo {
            index,
            name: name.into(),
            driver: driver.into(),
            kind: styx_block::classify_block(name, driver),
            job_stream: stream.map(Into::into),
            probe_error: None,
        }
    }

    #[test]
    fn h264_stateless_discovery_prefers_rkvdec_and_matches_name_or_driver() {
        let hevc = blk(0, "hevc-dec", "rpi-hevc-dec", Some("jobs"));
        let vpu121 = blk(1, "vpu121", "hantro-vpu", Some("jobs"));
        let rkvdec_by_name = blk(2, "rkvdec", "v4l2-stateless", Some("jobs"));
        let rkvdec_no_stream = blk(3, "rkvdec", "v4l2-stateless", None);

        assert_eq!(
            select_h264_stateless_block(&[hevc.clone(), vpu121.clone(), rkvdec_by_name.clone()])
                .map(|b| b.name.as_str()),
            Some("rkvdec")
        );
        assert_eq!(
            select_h264_stateless_block(&[hevc.clone(), rkvdec_no_stream, vpu121.clone()])
                .map(|b| b.name.as_str()),
            Some("vpu121")
        );
        assert_eq!(
            select_h264_stateless_block(&[hevc]),
            None
        );
    }
}
