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

use styx_block::{discover_socket, select_encoder};
use styx_gpu::{DeviceSelect, GpuContext, GpuIsp};
use styx_h264::{StyxH264, StyxH264Input};
use styx_jpeg::{JpegEncoder, PlanarInput};
use styx_simd::SimdPolicy;
use styx_soft::params::{Demosaic, IspParams, StatsConfig, ToneCurve, WhiteBalance, YuvMatrix};
use styx_soft::{CfaPattern, OutputBuffers, RawFormat, RawPacking, Scale, SoftIsp};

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

fn bench_jpeg(name: &str, w: usize, h: usize, y: &[u8], uv: &[u8], args: &Args) {
    let mut enc = JpegEncoder::new(75);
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
    let extra = format!("out_kb={:.1},q=75,backend={:?}", out.len() as f64 / 1024.0, enc.backend());
    print_row(
        name,
        mode,
        &res,
        args.iters,
        &st,
        &extra,
        if valid { "jfif_ok" } else { "BAD_JPEG" },
    );
}

fn bench_h264_cpu(name: &str, w: usize, h: usize, y: &[u8], uv: &[u8], args: &Args) {
    let mut enc = StyxH264::new(28, 30);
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
    let valid = out.len() >= 4 && out[0] == 0 && out[1] == 0 && (out[2] == 1 || (out[2] == 0 && out[3] == 1));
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
    let extra = format!("avg_kb={avg_kb:.1},qp=28,gop=30");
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

fn probe_hw_codec(args: &Args) {
    match discover_socket(&args.lemnos_socket) {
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
        }
        Err(e) => {
            println!(
                "HWCODEC socket={} blocks=0 selected=sw-h264 err=\"{e}\"",
                args.lemnos_socket.display()
            );
        }
    }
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
        probe_hw_codec(&args);
    }

    if gpu_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
