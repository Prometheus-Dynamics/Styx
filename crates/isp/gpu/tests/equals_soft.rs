//! The GPU ISP (`styx-gpu`) equals the software ISP (`styx-soft`) bit for bit on the recorded raw
//! frame: the picture planes and the statistics, and the goldens too. Each test does not run, with
//! the reason recorded, when the host has no Vulkan device (the device is probed at run time).
#![cfg(feature = "vulkan")]

use crate::common;

use common::*;
use styx_aaa::Statistics;
use styx_format::FourCc;
use styx_frame::FrameLease;
use styx_gpu::{DeviceSelect, GpuContext, GpuIspStage};
use styx_soft::SoftIspStage;
use styx_soft::params::{Demosaic, YuvMatrix};

fn device() -> Option<GpuContext> {
    if styx_gpu::devices().is_empty() {
        styx_frame::not_run::not_run(
            "gpu",
            "GPU ISP equals soft ISP",
            "no suitable Vulkan device on this host",
        );
        return None;
    }
    match GpuContext::open(DeviceSelect::Auto) {
        Ok(ctx) => {
            eprintln!("device: {:?}", ctx.info());
            Some(ctx)
        }
        Err(e) => {
            styx_frame::not_run::not_run("gpu", "GPU ISP equals soft ISP", &format!("{e}"));
            None
        }
    }
}

/// The picture kinds the goldens cover.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Rgb,
    Nv12,
    I420,
    Luma,
}

impl Kind {
    fn code(self) -> FourCc {
        match self {
            Kind::Rgb => FourCc::RGB3,
            Kind::Nv12 => FourCc::NV12,
            Kind::I420 => FourCc::I420,
            Kind::Luma => FourCc::GREY,
        }
    }

    /// (row bytes, rows) of each plane at `w` x `h`.
    fn planes(self, w: usize, h: usize) -> Vec<(usize, usize)> {
        match self {
            Kind::Rgb => vec![(w * 3, h)],
            Kind::Luma => vec![(w, h)],
            Kind::Nv12 => vec![(w, h), (w, h / 2)],
            Kind::I420 => vec![(w, h), (w / 2, h / 2), (w / 2, h / 2)],
        }
    }
}

struct Case {
    name: &'static str,
    kind: Kind,
    half: bool,
    demosaic: Demosaic,
    yuv: YuvMatrix,
    shaded: bool,
    tone: bool,
    stats: bool,
}

const CASES: [Case; 5] = [
    Case {
        name: "rgb_full",
        kind: Kind::Rgb,
        half: false,
        demosaic: Demosaic::Bilinear,
        yuv: YuvMatrix::Bt709Limited,
        shaded: true,
        tone: true,
        stats: true,
    },
    Case {
        name: "nv12_full",
        kind: Kind::Nv12,
        half: false,
        demosaic: Demosaic::Mhc,
        yuv: YuvMatrix::Bt709Limited,
        shaded: false,
        tone: true,
        stats: true,
    },
    Case {
        name: "i420_half",
        kind: Kind::I420,
        half: true,
        demosaic: Demosaic::EdgeDirected,
        yuv: YuvMatrix::Bt601Full,
        shaded: true,
        tone: true,
        stats: true,
    },
    Case {
        name: "luma_full",
        kind: Kind::Luma,
        half: false,
        demosaic: Demosaic::Bilinear,
        yuv: YuvMatrix::Bt709Limited,
        shaded: true,
        tone: false,
        stats: true,
    },
    Case {
        name: "rgb_half_nostats",
        kind: Kind::Rgb,
        half: true,
        demosaic: Demosaic::Bilinear,
        yuv: YuvMatrix::Bt709Limited,
        shaded: true,
        tone: true,
        stats: false,
    },
];

/// The bytes of a picture's planes, row by row, in plane order (as the golden stores them).
fn packed(lease: &FrameLease<()>, kind: Kind, w: usize, h: usize) -> Vec<u8> {
    let read = lease.read().unwrap();
    let mut out = Vec::new();
    for (plane, (row_bytes, rows)) in kind.planes(w, h).into_iter().enumerate() {
        let plane = read.plane(plane).unwrap();
        for row in 0..rows {
            out.extend_from_slice(plane.row_bytes(row, row_bytes).unwrap());
        }
    }
    out
}

#[test]
fn gpu_equals_soft_and_goldens_bit_for_bit() {
    let Some(ctx) = device() else { return };
    let raw_pool = picture_pool(RAW, W, H, 1);
    let raw = raw_lease(&raw_pool, 1);
    for case in CASES {
        let (w, h) = if case.half { (W / 2, H / 2) } else { (W, H) };
        let settings = settings(case.shaded, case.tone);
        let options = options(case.demosaic, case.yuv, case.stats);
        let mut cpu = SoftIspStage::new(RAW, W, H, &settings, options.clone()).unwrap();
        let mut gpu = GpuIspStage::with_context(Some(&ctx), RAW, W, H, &settings, options).unwrap();

        let out_pool = picture_pool(case.kind.code(), w, h, 2);
        let mut cpu_out = picture(&out_pool, case.kind.code(), w, h, 2);
        let mut gpu_out = picture(&out_pool, case.kind.code(), w, h, 3);
        let (mut cpu_stats, mut gpu_stats) = (Statistics::default(), Statistics::default());
        cpu.process(&raw, &mut cpu_out, case.stats.then_some(&mut cpu_stats))
            .unwrap_or_else(|e| panic!("soft {}: {e}", case.name));
        gpu.process(&raw, &mut gpu_out, case.stats.then_some(&mut gpu_stats))
            .unwrap_or_else(|e| panic!("gpu {}: {e}", case.name));

        let (cpu_bytes, gpu_bytes) = (
            packed(&cpu_out, case.kind, w as usize, h as usize),
            packed(&gpu_out, case.kind, w as usize, h as usize),
        );
        assert!(
            cpu_bytes == gpu_bytes,
            "{}: GPU picture differs from soft ({} of {} bytes)",
            case.name,
            cpu_bytes
                .iter()
                .zip(&gpu_bytes)
                .filter(|(a, b)| a != b)
                .count(),
            cpu_bytes.len()
        );
        let want = data(&format!("{}.out", case.name));
        assert!(
            gpu_bytes == want,
            "{}: GPU picture differs from the golden",
            case.name
        );
        eprintln!("{}: equal to soft and the golden", case.name);

        if case.stats {
            assert_eq!(
                format!("{:?}", gpu_stats.colour),
                format!("{:?}", cpu_stats.colour),
                "{}: colour statistics",
                case.name
            );
            assert_eq!(
                gpu_stats.histogram.bins(),
                cpu_stats.histogram.bins(),
                "{}: histogram",
                case.name
            );
        }
    }
}

/// The opt-in approximation runs on the GPU too: `ApproxTone`'s quadratics, bit for bit with
/// `styx-soft`'s and its golden (the luma case, where the default sRGB curve's quadratics differ
/// from the table).
#[test]
fn gpu_approx_tone_equals_soft_bit_for_bit() {
    let Some(ctx) = device() else { return };
    let raw_pool = picture_pool(RAW, W, H, 1);
    let raw = raw_lease(&raw_pool, 1);
    let settings = settings(true, false);
    let mut options = options(Demosaic::Bilinear, YuvMatrix::Bt709Limited, false);
    options.arithmetic = styx_soft::params::Arithmetic::ApproxTone;
    let mut cpu = SoftIspStage::new(RAW, W, H, &settings, options.clone()).unwrap();
    let mut gpu = GpuIspStage::with_context(Some(&ctx), RAW, W, H, &settings, options).unwrap();
    let out_pool = picture_pool(FourCc::GREY, W, H, 2);
    let mut cpu_out = picture(&out_pool, FourCc::GREY, W, H, 2);
    let mut gpu_out = picture(&out_pool, FourCc::GREY, W, H, 3);
    cpu.process(&raw, &mut cpu_out, None).unwrap();
    gpu.process(&raw, &mut gpu_out, None).unwrap();
    let cpu_bytes = packed(&cpu_out, Kind::Luma, W as usize, H as usize);
    let gpu_bytes = packed(&gpu_out, Kind::Luma, W as usize, H as usize);
    assert!(cpu_bytes == gpu_bytes, "ApproxTone: GPU differs from soft");
    assert!(
        gpu_bytes == data("luma_full.approx.out"),
        "ApproxTone: golden"
    );
    eprintln!("luma_full ApproxTone: equal to soft and the golden");
}

/// Regression test: compare `styx-gpu` vs `styx-soft` across resolutions (including 640x480 and
/// 1280x800) with NV12, MHC demosaic, BT.709 limited, lens shading, PWL tone, and statistics.
#[test]
fn gpu_equals_soft_nv12_mhc_resolutions() {
    let Some(ctx) = device() else { return };
    for &(w, h) in &[
        (320u32, 240u32),
        (640u32, 480u32),
        (644u32, 482u32),
        (1280u32, 800u32),
    ] {
        let layouts = styx_frame::packed_layouts(RAW, w, h, None, None).unwrap();
        let stride = layouts[0].stride;
        let raw_pool = picture_pool(RAW, w, h, 1);
        let format = styx_format::MediaFormat::with_defaults(
            RAW,
            styx_format::Resolution::new(w, h).unwrap(),
        );
        let mut raw = raw_pool
            .acquire(styx_frame::FrameEntry::new(1, 1000, format, layouts))
            .unwrap();
        {
            let mut planes = raw.write().unwrap();
            let mut plane = planes.plane(0).unwrap();
            let mut seed: u32 = 0x1234_5678 ^ (w << 16) ^ h;
            for row in 0..h as usize {
                let dst = plane.row_bytes_mut(row, stride).unwrap();
                for (i, b) in dst.iter_mut().enumerate() {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    *b = ((seed >> 16) as u8).wrapping_add((row ^ i) as u8);
                }
            }
        }
        for shaded in [false, true] {
            for tone in [false, true] {
                let settings = settings(shaded, tone);
                let opts = options(Demosaic::Mhc, YuvMatrix::Bt709Limited, true);
                let mut cpu = SoftIspStage::new(RAW, w, h, &settings, opts.clone()).unwrap();
                let mut gpu =
                    GpuIspStage::with_context(Some(&ctx), RAW, w, h, &settings, opts).unwrap();
                let out_pool = picture_pool(FourCc::NV12, w, h, 2);
                let mut cpu_out = picture(&out_pool, FourCc::NV12, w, h, 2);
                let mut gpu_out = picture(&out_pool, FourCc::NV12, w, h, 3);
                let (mut cpu_stats, mut gpu_stats) = (Statistics::default(), Statistics::default());
                cpu.process(&raw, &mut cpu_out, Some(&mut cpu_stats))
                    .unwrap();
                gpu.process(&raw, &mut gpu_out, Some(&mut gpu_stats))
                    .unwrap();
                let cpu_bytes = packed(&cpu_out, Kind::Nv12, w as usize, h as usize);
                let gpu_bytes = packed(&gpu_out, Kind::Nv12, w as usize, h as usize);
                assert_eq!(
                    cpu_bytes, gpu_bytes,
                    "{w}x{h} shaded={shaded} tone={tone}: picture differs from soft"
                );
                assert_eq!(
                    gpu_stats.histogram.bins(),
                    cpu_stats.histogram.bins(),
                    "{w}x{h} shaded={shaded} tone={tone}: histogram"
                );
            }
        }
    }
}

/// Covers the remaining specialized shader paths: `denoise.comp` / `sharpen.comp` tiled 16x8
/// passes, `EdgeDirected` full-size demosaic, `GREY` + `ApproxTone` at 1280x800, and both
/// local (256-bin) and global (>1024-bin) histogram stats modes.
#[test]
fn gpu_equals_soft_post_and_extra_paths() {
    use styx_gpu::GpuIsp;
    use styx_soft::params::{ChromaDenoise, Denoise, LumaDenoise, Sharpen, ToneCurve};
    use styx_soft::{IspParams, OutputBuffers, Scale, SoftIsp, StatsConfig};

    let Some(ctx) = device() else { return };
    for &(w, h, demosaic, bins, post) in &[
        (160u32, 120u32, Demosaic::Mhc, 256u32, true),
        (640u32, 480u32, Demosaic::EdgeDirected, 64u32, false),
        (320u32, 240u32, Demosaic::Bilinear, 1500u32, false),
    ] {
        let fmt = styx_soft::RawFormat::new(w, h, styx_soft::CfaPattern::Bggr, styx_soft::RawPacking::Csi2Raw10);
        let stride = fmt.min_stride();
        let mut raw = vec![0u8; stride * h as usize];
        let mut seed: u32 = 0xCAFE_BABEu32 ^ (w << 16) ^ h;
        for b in &mut raw {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *b = (seed >> 16) as u8;
        }
        let params = IspParams {
            demosaic,
            yuv: YuvMatrix::Bt709Limited,
            tone: Some(ToneCurve::Srgb),
            lens_shading: Some(styx_soft::LensShading::radial(9, 7, 0.5)),
            stats: Some(StatsConfig {
                zones_x: 8,
                zones_y: 6,
                histogram_bins: bins,
                saturation: 0.95,
                row_step: 1,
                ..StatsConfig::default()
            }),
            denoise: post.then_some(Denoise {
                luma: Some(LumaDenoise {
                    constant: 400.0,
                    slope: 0.5,
                    strength: 0.75,
                }),
                chroma: Some(ChromaDenoise {
                    threshold: 800.0,
                    strength: 0.8,
                }),
            }),
            sharpen: post.then_some(Sharpen {
                amount: 0.6,
                threshold: 2.0,
                limit: 16.0,
            }),
            ..IspParams::default()
        };
        let mut cpu = SoftIsp::new(fmt, params.clone()).unwrap();
        let mut gpu = GpuIsp::with_context(&ctx, fmt, params).unwrap();
        let (y_len, uv_len) = ((w * h) as usize, (w * h / 2) as usize);
        let (mut cy, mut cuv) = (vec![0u8; y_len], vec![0u8; uv_len]);
        let (mut gy, mut guv) = (vec![0u8; y_len], vec![0u8; uv_len]);
        let cs = cpu
            .process(
                &raw,
                stride,
                Scale::Full,
                OutputBuffers::Nv12 {
                    y: &mut cy,
                    y_stride: w as usize,
                    uv: &mut cuv,
                    uv_stride: w as usize,
                },
            )
            .unwrap()
            .unwrap();
        let gs = gpu
            .process(
                &raw,
                stride,
                Scale::Full,
                OutputBuffers::Nv12 {
                    y: &mut gy,
                    y_stride: w as usize,
                    uv: &mut guv,
                    uv_stride: w as usize,
                },
            )
            .unwrap()
            .unwrap();
        if cy != gy {
            let diffs: Vec<_> = cy.iter().zip(&gy).enumerate().filter(|(_, (a, b))| a != b).collect();
            let i = diffs[0].0;
            panic!(
                "{w}x{h} {demosaic:?} post={post} bins={bins}: {} Y diffs, first ({}, {}) cpu={} gpu={}",
                diffs.len(),
                i % w as usize,
                i / w as usize,
                diffs[0].1.0,
                diffs[0].1.1
            );
        }
        if cuv != guv {
            let diffs: Vec<_> = cuv.iter().zip(&guv).enumerate().filter(|(_, (a, b))| a != b).collect();
            let i = diffs[0].0;
            panic!(
                "{w}x{h} {demosaic:?} post={post} bins={bins}: {} UV diffs, first ({}, {}) cpu={} gpu={}",
                diffs.len(),
                i % w as usize,
                i / w as usize,
                diffs[0].1.0,
                diffs[0].1.1
            );
        }
        assert_eq!(
            cs.histogram, gs.histogram,
            "{w}x{h} {demosaic:?} post={post} bins={bins}: histogram"
        );
        assert_eq!(
            cs.zones, gs.zones,
            "{w}x{h} {demosaic:?} post={post} bins={bins}: zones"
        );
    }
}
