//! Statistics layouts, job encodings, the sRGB default curve, the split of a frame and the
//! refusals of settings the library cannot carry yet.

use styx_aaa::SharpenParams;
use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};
use styx_pisp::pisp::format::formats;
use styx_pisp::pisp::uapi::{BayerOrder, ImageFormatConfig, RawStatistics, Wire};
use styx_pisp::{BackEndBuilder, Geometry, IspSettings, Output, PispError, job, stats};

fn fmt(width: u16, height: u16, format: u32) -> ImageFormatConfig {
    let mut f = ImageFormatConfig {
        width,
        height,
        format,
        stride: 0,
        stride2: 0,
    };
    styx_pisp::pisp::format::compute_stride_align(&mut f, 64);
    f
}

fn output(code: FourCc, width: u32, height: u32, color: ColorSpace) -> Output {
    Output {
        media: MediaFormat::new(
            code,
            Resolution::new(width, height).expect("non-empty"),
            color,
            ColorRange::Full,
        ),
        stride_align: 64,
    }
}

fn geometry() -> Geometry {
    Geometry {
        input: fmt(1280, 800, formats::BAYER16),
        bayer: BayerOrder::Rggb,
        outputs: [
            output(FourCc::NV12, 1280, 800, ColorSpace::Bt601),
            output(FourCc::RGB3, 640, 400, ColorSpace::Srgb),
        ],
        tdn: None,
        slice_at: None,
    }
}

#[test]
fn a_statistics_buffer_parses_into_the_controllers_form() {
    let mut raw = styx_pisp::pisp::stats::Statistics::default();
    let mut out = styx_aaa::Statistics::default();
    let bytes = vec![0u8; RawStatistics::SIZE];
    stats::parse_into(&mut raw, &bytes, &mut out).expect("a full buffer parses");
    assert_eq!((out.colour.width, out.colour.height), (32, 32));
    assert_eq!(out.colour.zones.len(), 32 * 32);
    assert!(out.before_wb && out.before_lsc);
    let short = vec![0u8; RawStatistics::SIZE - 1];
    assert!(matches!(
        stats::parse_into(&mut raw, &short, &mut out),
        Err(PispError::Stats(_))
    ));
}

#[test]
fn a_job_names_its_buffers_and_encodes() {
    let j = job::back_end_job(7, 3, None, [Some(0), Some(1), None, None]);
    let mut buf = [0u8; job::JOB_CAPACITY];
    let n = job::encode_job(&j, &mut buf).expect("the job encodes");
    assert!(n > 0 && n <= job::JOB_CAPACITY);
    assert_eq!(j.layout, lemnos_contract_isp_pisp::LAYOUT_BACK_END);
    assert_eq!(j.outputs, [0, 1, u32::MAX, u32::MAX]);
    let again = job::encode_job(&j, &mut buf).unwrap();
    assert_eq!(again, n, "the same job encodes the same way");
}

#[test]
fn the_default_tone_curve_is_srgb_on_65_points() {
    let p = styx_pisp::back_end::gamma_points(None);
    assert_eq!(p.len(), 65);
    assert_eq!(p[0], (0, 0));
    assert_eq!(p[64], (65535, 65535));
}

#[test]
fn a_frame_splits_into_two_jobs_for_its_first_rows() {
    let whole = BackEndBuilder::new(&geometry()).expect("the geometry prepares");
    assert!(
        whole.split(600).is_none(),
        "one job per frame without a slice point"
    );
    let mut g = geometry();
    g.slice_at = Some(600);
    let mut b = BackEndBuilder::new(&g).expect("the sliced geometry prepares");
    b.update(&IspSettings::neutral(0.0625), 0.01)
        .expect("a frame");
    let split = b.split(600).expect("a split at the slice point");
    assert!(
        split.rows_after_first.iter().all(|&r| r <= 800),
        "{:?}",
        split.rows_after_first
    );
    let bad = Geometry {
        slice_at: Some(800),
        ..g
    };
    assert!(matches!(
        BackEndBuilder::new(&bad),
        Err(PispError::Config(_))
    ));
}

#[test]
fn a_setting_the_back_end_cannot_apply_is_left_out_and_named_never_refused() {
    let mut b = BackEndBuilder::new(&geometry()).unwrap();
    // A full tuning carries a defective pixel level. The back end's block has no published
    // meaning of its coefficients: the frame is made with everything else, the block stays off,
    // and the setting is named with why (the board's 3A proof fell to the soft ISP on this).
    let mut s = IspSettings::neutral(0.0625);
    s.denoise.dpc = 1;
    b.update(&s, 0.01)
        .expect("a frame with a DPC level is made");
    let left = b.left_out();
    assert!(left.contains(styx_pisp::LeftOut::DPC), "{left}");
    assert!(left.to_string().starts_with("denoise.dpc ("), "{left}");
    assert_eq!(
        b.config().config.global.bayer_enables & styx_pisp::pisp::uapi::bayer_enable::DPC,
        0,
        "the DPC block stays off"
    );
    b.update(&IspSettings::neutral(0.0625), 0.01).unwrap();
    assert!(
        b.left_out().is_empty(),
        "nothing left out without a DPC level"
    );
    // Sharpening is the library's default now, scaled by the settings' factors.
    let mut s = IspSettings::neutral(0.0625);
    s.sharpen = Some(SharpenParams {
        threshold: 0.5,
        strength: 1.0,
        limit: 1.0,
    });
    b.update(&s, 0.01).expect("sharpening prepares");
    b.update(&IspSettings::neutral(0.0625), 0.01)
        .expect("neutral settings prepare");
}

/// S2: real `pisp-fe` driver over `lemnos-camera-sim` produces real `RawStatistics` that
/// `styx_pisp::stats::parse_into` decodes into `styx_aaa::Statistics`, tracking sensor exposure
/// times gain with BLC subtracted.
#[test]
fn real_pisp_front_end_statistics_parse_into_aaa_and_follow_exposure_times_gain() {
    use std::sync::Arc;
    use std::time::Duration;

    use lemnos_camera_sim::synth::{BLACK, SynthScene, SynthSensor};
    use lemnos_camera_sim::{Memory, Pace, Sim};
    use lemnos_contract_camera_isp::{
        BayerOrder as IspBayerOrder, CameraIsp, IspInput, IspJob, IspOutput, MAX_OUTPUTS, NO_BUFFER,
    };
    use lemnos_contract_camera_sensor::{CameraSensor, Controls};
    use lemnos_linux_stream::LinuxStreams;
    use styx_lemnos::Client;
    use styx_pisp::pisp::fe::FrontEnd;
    use styx_pisp::pisp::uapi::{
        AGC_STATS_NUM_ZONES, BlaConfig, Branch, FeAgcStatsConfig, FeAwbStatsConfig,
        FeCdafStatsConfig, FeConfig, fe_enable,
    };

    const WAIT: Duration = Duration::from_secs(10);
    const OUTPUT_FE_0: u8 = 2;

    let sim = Sim::builder()
        .pace(Pace::Demand)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default().scene(SynthScene::Flat(1.0)))
        .pisp()
        .start()
        .expect("start sim with PiSP FE");

    let client = Client::connect(sim.socket(), "styx-pisp-fe-stats").expect("connect");
    let devices = client.list().expect("list");
    let fe_idx = devices
        .iter()
        .find(|d| d.name == "cam0-fe")
        .expect("cam0-fe")
        .index;

    let mut sensor = client
        .open::<dyn CameraSensor>("cam0-sensor")
        .expect("open cam0-sensor");
    let mut fe = client
        .open::<dyn CameraIsp>("cam0-fe")
        .expect("open cam0-fe");

    sensor.select_mode(0).expect("select_mode(0)");
    let mode = sensor.mode(0).expect("mode(0)");
    let width = mode.link.width as u16;
    let height = mode.link.height as u16;

    fe.set_input(IspInput {
        width: mode.link.width,
        height: mode.link.height,
        bayer: IspBayerOrder::Rggb,
        bit_depth: 10,
    })
    .expect("fe set_input");
    fe.set_output(
        OUTPUT_FE_0,
        IspOutput {
            width: mode.link.width,
            height: mode.link.height,
            fourcc: FourCc::RG16.to_u32(),
            pad_bytes: 0,
        },
    )
    .expect("fe set_output");
    let cfg_layout = fe.config_layout(0).expect("fe config_layout(0)");

    let platform = Arc::new(LinuxStreams);
    let mut cfg_stream = client
        .open_stream_writable(fe_idx, "config", platform.clone())
        .expect("open config");
    let mut stats_stream = client
        .open_stream(fe_idx, "statistics", platform.clone())
        .expect("open statistics");
    let mut out0_stream = client
        .open_stream(fe_idx, "output0", platform)
        .expect("open output0");

    // Set known low baseline exposure (2 ms) and unity gain before streaming (both 2 ms and 4 ms
    // sit well inside the mode's shortest frame and keep every channel below full scale).
    let exp_low =
        ((2_000u64 * 1_000_000) << mode.exposure_fraction_bits) / u64::from(mode.line_time_ps);
    let exp_high = exp_low * 2;
    sensor
        .set_controls(Controls {
            exposure: Some(exp_low as u32),
            analogue_gain: Some(mode.analogue_gain.unity),
            frame_length: None,
            digital_gain: None,
        })
        .expect("set low controls");

    fe.start().expect("fe start");
    sensor.start().expect("sensor start");

    let mut fe_builder = FrontEnd::new(width, height, BayerOrder::Rggb);
    fe_builder.set_output_format(
        Branch::Zero,
        ImageFormatConfig {
            format: formats::BAYER16,
            ..Default::default()
        },
    );
    let blc = BLACK << 6;
    fe_builder.set_blc(BlaConfig {
        black_level_r: blc,
        black_level_gr: blc,
        black_level_gb: blc,
        black_level_b: blc,
        ..Default::default()
    });
    fe_builder.set_awb_stats(FeAwbStatsConfig {
        r_hi: u16::MAX,
        g_hi: u16::MAX,
        b_hi: u16::MAX,
        ..Default::default()
    });
    fe_builder.set_agc_stats(FeAgcStatsConfig {
        weights: [0x11; AGC_STATS_NUM_ZONES / 2],
        ..Default::default()
    });
    fe_builder.set_cdaf_stats(FeCdafStatsConfig::default());
    fe_builder.enable(
        fe_enable::output(0)
            | fe_enable::AWB_STATS
            | fe_enable::AGC_STATS
            | fe_enable::CDAF_STATS
            | fe_enable::BLC,
        true,
    );
    let prepared = fe_builder.prepare().expect("prepare FE config");
    let mut cfg_bytes = vec![0u8; FeConfig::SIZE];
    prepared.write_to(&mut cfg_bytes).expect("encode FE config");

    let mut raw_stats = styx_pisp::pisp::stats::Statistics::default();
    let mut aaa_stats = styx_aaa::Statistics::default();

    let mut run_job = |identity: u64| -> (f64, f64, f64, u64) {
        let slot = (identity % 4) as u32;
        cfg_stream.write(slot, 0, &cfg_bytes).expect("write cfg");
        let mut outputs = [NO_BUFFER; MAX_OUTPUTS];
        outputs[usize::from(OUTPUT_FE_0)] = slot;
        let isp_job = IspJob {
            identity,
            layout: cfg_layout.layout,
            config_buffer: slot,
            input_buffer: NO_BUFFER,
            outputs,
            input_lent: false,
            lent_buffer: 0,
            lent_source: 0,
        };
        let mut encoded = [0u8; job::JOB_CAPACITY];
        let n = job::encode_job(&isp_job, &mut encoded).expect("encode IspJob");
        assert!(
            cfg_stream.post_job(&encoded[..n]).expect("post_job"),
            "job ring has room"
        );
        let out = out0_stream
            .next_frame(WAIT)
            .expect("out0 next")
            .expect("out0 frame");
        assert_eq!(out.identity(), identity);
        out0_stream.release(out).expect("release out0");

        let st = stats_stream
            .next_frame(WAIT)
            .expect("stats next")
            .expect("stats frame");
        assert_eq!(st.identity(), identity);
        stats::parse_into(&mut raw_stats, stats_stream.bytes(&st), &mut aaa_stats)
            .expect("parse real PiSP FE RawStatistics");
        stats_stream.release(st).expect("release stats");

        assert_eq!((aaa_stats.colour.width, aaa_stats.colour.height), (32, 32));
        assert!(aaa_stats.before_wb && aaa_stats.before_lsc);
        let (mut r, mut g, mut b, mut counted) = (0.0, 0.0, 0.0, 0u64);
        for z in &aaa_stats.colour.zones {
            r += z.r;
            g += z.g;
            b += z.b;
            counted += u64::from(z.counted);
        }
        let hist_total: u64 = aaa_stats.histogram.bins().iter().sum();
        assert!(counted > 0 && hist_total > 0, "real FE stats populated");
        (r, g, b, hist_total)
    };

    let (r1, g1, b1, _) = run_job(1);
    assert!(
        g1 > r1 && r1 > b1 && b1 > 0.0,
        "synth RGGB sensitivity G(1.0) > R(0.9) > B(0.8): r={r1} g={g1} b={b1}"
    );

    // Double exposure and double gain (4x total signal above BLC); set_controls applies immediately
    // on the next frame in Demand mode.
    sensor
        .set_controls(Controls {
            exposure: Some(exp_high as u32),
            analogue_gain: Some(mode.analogue_gain.unity * 2),
            frame_length: None,
            digital_gain: None,
        })
        .expect("set 4x controls");
    let (r2, g2, b2, _) = run_job(2);
    let ratio_r = r2 / r1;
    let ratio_g = g2 / g1;
    let ratio_b = b2 / b1;
    for (ch, ratio) in [("R", ratio_r), ("G", ratio_g), ("B", ratio_b)] {
        assert!(
            (ratio - 4.0).abs() < 0.15,
            "channel {ch} expected ~4.0x stats scaling after 2x exposure * 2x gain, got {ratio:.3}"
        );
    }

    let _ = fe.stop();
    let _ = sensor.stop();
    drop((
        cfg_stream,
        stats_stream,
        out0_stream,
        fe,
        sensor,
        client,
        sim,
    ));
}

/// Real PiSP front-end -> back-end zero-copy lend (`Q10` / `L-34`, plus multi-source shared BE)
/// on real dma-bufs: `cam0-fe` (source 0) and `cam1-fe` (source 1) write 16-bit Bayer into their
/// `output0` dma-bufs, and `LiveIsp::lend_from` / `lend_from_source` lend each frame directly to
/// the shared `cam0-isp` (`input_lent = true`, `lent_source = 0|1`), with 0 input copies, 0 lend
/// fallbacks, `counters.lent_by_source == [4, 4, 0, 0]`, and `counters.last_lent_inode` matching
/// the last lent `output0` dma-buf inode.
#[test]
fn fe_to_be_lend_zero_copy_on_dma_heap() {
    use std::os::unix::fs::MetadataExt;
    use std::sync::Arc;
    use std::time::Duration;

    use lemnos_camera_sim::synth::{BLACK, SynthScene, SynthSensor};
    use lemnos_camera_sim::{Memory, Pace, Sim, SimBuffers};
    use lemnos_contract_camera_isp::{
        BayerOrder as IspBayerOrder, CameraIsp, IspInput, IspJob, IspOutput, MAX_OUTPUTS, NO_BUFFER,
    };
    use lemnos_contract_camera_sensor::{CameraSensor, Controls};
    use lemnos_linux_stream::LinuxStreams;
    use styx_format::{ColorRange, ColorSpace, MediaFormat, Resolution};
    use styx_lemnos::{Client, open_frames};
    use styx_pisp::pisp::fe::FrontEnd;
    use styx_pisp::pisp::uapi::{
        AGC_STATS_NUM_ZONES, BlaConfig, Branch, FeAgcStatsConfig, FeAwbStatsConfig,
        FeCdafStatsConfig, FeConfig, fe_enable,
    };
    use styx_pisp::{Geometry, LiveIsp, Output};
    use styx_settings::IspSettings;

    if SimBuffers::dma_heap().is_none() {
        styx_frame::dma_case::unavailable(
            "PiSP FE->BE zero-copy lend",
            "this host has no usable dma-heap",
        );
        return;
    }

    const WAIT: Duration = Duration::from_secs(10);
    const OUTPUT_FE_0: u8 = 2;
    const FRAMES_PER_CAM: u64 = 4;

    let sim = Sim::builder()
        .pace(Pace::Demand)
        .memory(Memory::DmaHeap)
        .synth(SynthSensor::default().scene(SynthScene::Flat(1.0)))
        .synth(SynthSensor::default().scene(SynthScene::Flat(0.5)))
        .pisp()
        .shared_back_end()
        .start()
        .expect("start dual-cam sim with shared PiSP BE on DmaHeap");

    let client = Client::connect(sim.socket(), "styx-pisp-fe-be-lend").expect("connect");
    let devices = client.list().expect("list");
    let be_dev = devices
        .iter()
        .find(|d| d.name == "cam0-isp")
        .expect("cam0-isp")
        .clone();

    let platform = Arc::new(LinuxStreams);
    let mut cams = Vec::new();
    let mut width = 0u32;
    let mut height = 0u32;
    let mut fe_stride = 0u32;
    let mut fe_cfg_bytes = Vec::new();

    for idx in 0..2usize {
        let sensor_name = format!("cam{idx}-sensor");
        let fe_name = format!("cam{idx}-fe");
        let fe_dev = devices
            .iter()
            .find(|d| d.name == fe_name)
            .expect("camN-fe")
            .clone();

        let mut sensor = client
            .open::<dyn CameraSensor>(&sensor_name)
            .expect("open camN-sensor");
        let mut fe = client
            .open::<dyn CameraIsp>(&fe_name)
            .expect("open camN-fe");

        sensor.select_mode(0).expect("select_mode(0)");
        let mode = sensor.mode(0).expect("mode(0)");
        let w = mode.link.width;
        let h = mode.link.height;
        width = w;
        height = h;

        fe.set_input(IspInput {
            width: w,
            height: h,
            bayer: IspBayerOrder::Rggb,
            bit_depth: 10,
        })
        .expect("fe set_input");
        let out0_layout = fe
            .set_output(
                OUTPUT_FE_0,
                IspOutput {
                    width: w,
                    height: h,
                    fourcc: FourCc::RG16.to_u32(),
                    pad_bytes: 0,
                },
            )
            .expect("fe set_output");
        fe_stride = out0_layout.stride;
        let cfg_layout = fe.config_layout(0).expect("fe config_layout(0)");

        let fe_cfg_stream = client
            .open_stream_writable(fe_dev.index, "config", platform.clone())
            .expect("open fe config");
        let fe_stats_stream = client
            .open_stream(fe_dev.index, "statistics", platform.clone())
            .expect("open fe statistics");
        let fe_out0 = open_frames::<()>(&client, fe_dev.index, "output0", FourCc::RG16, w, h)
            .expect("open fe output0")
            .numbered_by_job();

        let exp =
            ((4_000u64 * 1_000_000) << mode.exposure_fraction_bits) / u64::from(mode.line_time_ps);
        sensor
            .set_controls(Controls {
                exposure: Some(exp as u32),
                analogue_gain: Some(mode.analogue_gain.unity),
                frame_length: None,
                digital_gain: None,
            })
            .expect("set controls");

        fe.start().expect("fe start");
        sensor.start().expect("sensor start");

        if fe_cfg_bytes.is_empty() {
            let mut fe_builder = FrontEnd::new(w as u16, h as u16, BayerOrder::Rggb);
            fe_builder.set_output_format(
                Branch::Zero,
                ImageFormatConfig {
                    format: formats::BAYER16,
                    ..Default::default()
                },
            );
            let blc = BLACK << 6;
            fe_builder.set_blc(BlaConfig {
                black_level_r: blc,
                black_level_gr: blc,
                black_level_gb: blc,
                black_level_b: blc,
                ..Default::default()
            });
            fe_builder.set_awb_stats(FeAwbStatsConfig {
                r_hi: u16::MAX,
                g_hi: u16::MAX,
                b_hi: u16::MAX,
                ..Default::default()
            });
            fe_builder.set_agc_stats(FeAgcStatsConfig {
                weights: [0x11; AGC_STATS_NUM_ZONES / 2],
                ..Default::default()
            });
            fe_builder.set_cdaf_stats(FeCdafStatsConfig::default());
            fe_builder.enable(
                fe_enable::output(0)
                    | fe_enable::AWB_STATS
                    | fe_enable::AGC_STATS
                    | fe_enable::CDAF_STATS
                    | fe_enable::BLC,
                true,
            );
            let prepared = fe_builder.prepare().expect("prepare FE config");
            fe_cfg_bytes = vec![0u8; FeConfig::SIZE];
            prepared
                .write_to(&mut fe_cfg_bytes)
                .expect("encode FE config");
        }

        cams.push((
            sensor,
            fe,
            cfg_layout.layout,
            fe_cfg_stream,
            fe_stats_stream,
            fe_out0,
        ));
    }

    let res = Resolution::new(width, height).expect("resolution");
    let half = Resolution::new(width / 2, height / 2).expect("half resolution");
    let geom = Geometry {
        input: ImageFormatConfig {
            width: width as u16,
            height: height as u16,
            stride: fe_stride as i32,
            format: formats::BAYER16,
            ..Default::default()
        },
        bayer: BayerOrder::Rggb,
        outputs: [
            Output {
                media: MediaFormat::new(FourCc::NV12, res, ColorSpace::Bt601, ColorRange::Full),
                stride_align: 16,
            },
            Output {
                media: MediaFormat::new(FourCc::NV12, half, ColorSpace::Bt601, ColorRange::Full),
                stride_align: 16,
            },
        ],
        tdn: None,
        slice_at: None,
    };
    let mut live_be = LiveIsp::<()>::open(&client, &be_dev, &geom, WAIT).expect("open LiveIsp");
    assert_eq!(
        live_be.lent_sources(),
        2,
        "shared cam0-isp advertises 2 lent sources"
    );
    assert!(
        live_be.lend_from(cams[0].5.pool()),
        "cam0-isp accepts source 0 (cam0-fe output0)"
    );
    assert!(
        live_be.lend_from_source(1, cams[1].5.pool()),
        "cam0-isp accepts source 1 (cam1-fe output0)"
    );
    assert!(
        !live_be.lend_from_source(2, cams[0].5.pool()),
        "out-of-range lent source is refused"
    );

    let settings = IspSettings::neutral(f64::from(BLACK) / 1023.0);
    let mut last_fe_inode = 0u64;
    let total = FRAMES_PER_CAM * 2;

    for step in 0..total {
        let cam_idx = (step % 2) as usize;
        let id = step + 1;
        let slot = ((step / 2) % 4) as u32;
        let (_, _, layout, fe_cfg_stream, fe_stats_stream, fe_out0) = &mut cams[cam_idx];

        fe_cfg_stream
            .write(slot, 0, &fe_cfg_bytes)
            .expect("write fe cfg");
        let mut outputs = [NO_BUFFER; MAX_OUTPUTS];
        outputs[usize::from(OUTPUT_FE_0)] = slot;
        let fe_job = IspJob {
            identity: id,
            layout: *layout,
            config_buffer: slot,
            input_buffer: NO_BUFFER,
            outputs,
            input_lent: false,
            lent_buffer: 0,
            lent_source: 0,
        };
        let mut encoded = [0u8; job::JOB_CAPACITY];
        let n = job::encode_job(&fe_job, &mut encoded).expect("encode fe IspJob");
        assert!(fe_cfg_stream.post_job(&encoded[..n]).expect("post fe job"));

        let fe_raw = fe_out0
            .next(WAIT)
            .expect("fe out0 next")
            .expect("fe out0 frame");
        assert_eq!(fe_raw.id(), id);
        let fd = fe_raw
            .memory()
            .fd()
            .expect("fe output0 is a dma-buf")
            .try_clone_to_owned()
            .expect("dup dmabuf fd");
        last_fe_inode = std::fs::File::from(fd)
            .metadata()
            .expect("fstat dmabuf fd")
            .ino();

        let st = fe_stats_stream
            .next_frame(WAIT)
            .expect("fe stats next")
            .expect("fe stats frame");
        assert_eq!(st.identity(), id);
        fe_stats_stream.release(st).expect("release fe stats");

        live_be
            .post(id, &settings, 0.004, &fe_raw)
            .expect("post lent BE job");
        let done = live_be
            .wait()
            .expect("wait BE job")
            .expect("completed BE job");
        assert_eq!(done.identity, id);
        let y_nonzero = done.outputs[0]
            .read()
            .expect("read nv12 output0")
            .plane(0)
            .expect("luma plane")
            .row_bytes(0, width as usize)
            .expect("row 0")
            .iter()
            .any(|&b| b > 0);
        assert!(
            y_nonzero,
            "lent BE output0 frame {id} (cam{cam_idx}) has non-zero luma"
        );
        drop(done);
        drop(fe_raw);
    }

    let counters = live_be.counters().expect("be counters");
    assert_eq!(live_be.lent(), total, "all frames posted as lent");
    assert_eq!(live_be.input_copies(), 0, "zero input copies on lend path");
    assert_eq!(live_be.lend_fallbacks(), 0, "zero lend fallbacks");
    assert_eq!(counters.jobs, total);
    assert_eq!(counters.lent, total);
    assert_eq!(
        counters.lent_by_source,
        [FRAMES_PER_CAM, FRAMES_PER_CAM, 0, 0]
    );
    assert_eq!(counters.last_lent_inode, last_fe_inode);
    assert_eq!(counters.dropped, 0);
    assert_eq!(counters.errors, 0);

    live_be.stop().expect("stop BE");
    for (mut sensor, mut fe, ..) in cams {
        let _ = fe.stop();
        let _ = sensor.stop();
    }
    drop((client, sim));
}
