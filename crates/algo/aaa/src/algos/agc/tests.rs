use core::time::Duration;

use super::*;
use crate::frame::Flicker;
use crate::stats::StatsAccumulator;

/// A uniform grey frame of luma `y`.
fn grey(y: f64) -> Statistics {
    let mut a = StatsAccumulator::new(4, 3, 64, 1.0);
    for zy in 0..3 {
        for zx in 0..4 {
            for _ in 0..4 {
                a.add(zx, zy, y, y, y);
            }
        }
    }
    a.finish()
}

fn prepared(tuning: AgcTuning) -> Agc {
    let mut agc = Agc::new(tuning).unwrap();
    agc.prepare(&CameraConfig::default()).unwrap();
    agc
}

fn meta(frame: u64, ms: f64, gain: f64) -> FrameMetadata {
    FrameMetadata::new(
        frame,
        Duration::from_secs_f64(ms * 1e-3),
        gain,
        Duration::from_millis(33),
    )
}

fn no_constraints() -> AgcTuning {
    let mut t = AgcTuning::default();
    t.constraint_modes.insert("normal".into(), Vec::new());
    t
}

#[test]
fn start_up_moves_straight_to_target_and_names_the_landing_frame() {
    let mut agc = prepared(no_constraints());
    let mut p = Params::default();
    agc.process(&grey(0.04), &meta(7, 10.0, 1.0), &mut p);
    let r = p.sensor.unwrap();
    assert_eq!(r.frame, 7 + 2 + 2);
    // Target ~0.16 from 0.04: four times the total exposure.
    let total = r.exposure.as_secs_f64() * r.analogue_gain * p.digital_gain;
    assert!((total / 0.040 - 1.0).abs() < 0.05, "{total}");
    // A frame still in flight asks for the same total: the request stays as it was.
    let before = p.sensor;
    agc.process(&grey(0.04), &meta(8, 10.0, 1.0), &mut p);
    assert_eq!(p.sensor, before);
    assert!(!p.ae.locked);
    // The change landed and the frame is on target: locked after LOCK_FRAMES such frames.
    let (t, g) = (r.exposure.as_secs_f64() * 1e3, r.analogue_gain);
    agc.process(&grey(0.16 / p.digital_gain), &meta(11, t, g), &mut p);
    assert!(!p.ae.locked);
    agc.process(&grey(0.16 / p.digital_gain), &meta(12, t, g), &mut p);
    assert!(p.ae.locked, "{:?}", p.ae);
    assert_eq!(p.sensor, before);
}

#[test]
fn exposure_profile_splits_time_then_gain() {
    let agc = prepared(no_constraints());
    let m = meta(0, 1.0, 1.0);
    // 20 ms total: exposure up to the 10 ms stage, then gain to 2.
    let s = agc.divide(0.020, 0.020, (None, None), Some(&m));
    assert!((s.exposure - 0.010).abs() < 1e-9 && (s.analogue_gain - 2.0).abs() < 1e-9);
    // 5 ms: exposure only.
    let s = agc.divide(0.005, 0.005, (None, None), Some(&m));
    assert!((s.exposure - 0.005).abs() < 1e-9 && s.analogue_gain == 1.0);
    // Beyond the profile's last stage (66.666 ms, gain 8): digital gain, capped at 4.
    let s = agc.divide(20.0, 20.0, (None, None), Some(&m));
    assert_eq!(s.analogue_gain, 8.0);
    assert_eq!(s.digital_gain, 4.0);
}

#[test]
fn flicker_snaps_exposure_to_whole_periods() {
    let agc = prepared(no_constraints());
    let mut m = meta(0, 1.0, 1.0);
    m.controls.flicker = Flicker::Mains60;
    let s = agc.divide(0.030, 0.030, (None, None), Some(&m));
    let periods = s.exposure / (1.0 / 120.0);
    assert!((periods - periods.round()).abs() < 1e-3, "{}", s.exposure);
    assert!((s.exposure * s.analogue_gain - 0.030).abs() < 1e-9);
    // Shorter than a period: left alone.
    let s = agc.divide(0.004, 0.004, (None, None), Some(&m));
    assert!((s.exposure - 0.004).abs() < 1e-9);
}

#[test]
fn a_scene_change_in_flight_replaces_the_request() {
    let mut agc = prepared(no_constraints());
    let mut p = Params::default();
    agc.process(&grey(0.04), &meta(0, 10.0, 1.0), &mut p);
    let first = p.sensor.unwrap();
    // Frame 1, still at 10 ms, is twice as bright: the scene changed, ask again.
    agc.process(&grey(0.08), &meta(1, 10.0, 1.0), &mut p);
    let second = p.sensor.unwrap();
    assert_eq!(second.frame, 1 + 2 + 2);
    let total = |r: SensorRequest| r.exposure.as_secs_f64() * r.analogue_gain;
    assert!((total(second) / total(first) - 0.5).abs() < 0.03);
}

#[test]
fn large_changes_after_start_up_are_not_damped() {
    let t = AgcTuning {
        startup_frames: 0,
        ..no_constraints()
    };
    let mut agc = prepared(t);
    let mut p = Params::default();
    agc.filtered = 0.010;
    // Twice too dark: straight to 20 ms.
    agc.process(&grey(0.08), &meta(0, 10.0, 1.0), &mut p);
    let r = p.sensor.unwrap();
    let total = r.exposure.as_secs_f64() * r.analogue_gain;
    assert!((total / 0.020 - 1.0).abs() < 0.03, "{total}");
}

#[test]
fn damping_after_start_up() {
    let t = AgcTuning {
        startup_frames: 0,
        full_step: 0.0,
        ..no_constraints()
    };
    let mut agc = prepared(t);
    let mut p = Params::default();
    agc.filtered = 0.010;
    // Twice too dark: target 20 ms, damped at speed 0.2 -> 12 ms (10 ms at gain 1.2).
    agc.process(&grey(0.08), &meta(0, 10.0, 1.0), &mut p);
    let r = p.sensor.unwrap();
    let total = r.exposure.as_secs_f64() * r.analogue_gain;
    assert!((total - 0.012).abs() < 5e-4, "{total}");
}

#[test]
fn upper_constraint_limits_highlights() {
    let t = AgcTuning {
        default_constraint_mode: "highlight".into(),
        ..Default::default()
    };
    let mut agc = prepared(t);
    // Mostly dark with a bright top 5%: the mean says brighten, the highlights say no.
    let mut a = StatsAccumulator::new(4, 3, 64, 1.0);
    for i in 0..100 {
        let v = if i < 95 { 0.02 } else { 0.7 };
        a.add(i % 4, (i / 4) % 3, v, v, v);
    }
    let (gain, target_y, _) =
        agc.compute_gain(&a.finish(), &meta(0, 10.0, 1.0), &Params::default());
    assert!(gain <= 0.8 / 0.7 + 0.05, "{gain}");
    assert_eq!(target_y, 0.8);
}

#[test]
fn fixed_values_and_ae_off() {
    let mut agc = prepared(no_constraints());
    let mut p = Params::default();
    let mut m = meta(0, 10.0, 2.0);
    m.controls.exposure = Some(Duration::from_millis(5));
    m.controls.analogue_gain = Some(3.0);
    agc.process(&grey(0.5), &m, &mut p);
    let r = p.sensor.unwrap();
    assert!((r.exposure.as_secs_f64() - 0.005).abs() < 1e-9 && r.analogue_gain == 3.0);
    // AE off freezes the last values whatever the image does.
    let mut m = meta(20, 5.0, 3.0);
    m.controls.ae_enable = false;
    agc.process(&grey(0.01), &m, &mut p);
    let r = p.sensor.unwrap();
    assert!((r.exposure.as_secs_f64() - 0.005).abs() < 1e-9 && r.analogue_gain == 3.0);
}

#[test]
fn frame_duration_follows_exposure_within_limits() {
    let mut agc = Agc::new(no_constraints()).unwrap();
    let margin = Duration::from_micros(500);
    agc.prepare(&CameraConfig {
        exposure_margin: margin,
        frame_duration_limits: (Duration::from_millis(20), Duration::from_millis(50)),
        ..Default::default()
    })
    .unwrap();
    let mut p = Params::default();
    agc.process(&grey(0.005), &meta(0, 30.0, 1.0), &mut p);
    let r = p.sensor.unwrap();
    assert!(r.exposure <= Duration::from_micros(49_501));
    assert!(r.frame_duration + Duration::from_micros(1) >= r.exposure + margin);
    let mut m = meta(10, 1.0, 1.0);
    m.controls.frame_duration_limits = Some((Duration::from_millis(25), Duration::from_millis(30)));
    agc.process(&grey(0.005), &m, &mut p);
    let r = p.sensor.unwrap();
    assert!(r.frame_duration <= Duration::from_millis(30));
    assert!(r.exposure <= Duration::from_micros(29_501));
}

#[test]
fn unsettled_first_frames_are_left_out() {
    let mut agc = Agc::new(no_constraints()).unwrap();
    agc.prepare(&CameraConfig {
        unsettled_frames: 1,
        ..Default::default()
    })
    .unwrap();
    agc.warm_start(&WarmStart {
        total_exposure: 0.010,
        exposure: Duration::from_millis(10),
        analogue_gain: 1.0,
        ..Default::default()
    });
    let mut p = Params::default();
    agc.initial(&mut p);
    let start = p.sensor;
    // Frame 0 reads 15% bright (black level settling): no new request, no lock.
    agc.process(&grey(0.16 * 1.15), &meta(0, 10.0, 1.0), &mut p);
    assert_eq!(p.sensor, start);
    assert!(!p.ae.locked);
    agc.process(&grey(0.16), &meta(1, 10.0, 1.0), &mut p);
    assert!(!p.ae.locked);
    agc.process(&grey(0.16), &meta(2, 10.0, 1.0), &mut p);
    assert!(p.ae.locked);
    assert_eq!(p.sensor, start);
    // Even a frame 0 three times too bright is left out (it may be a cut-short exposure).
    agc.prepare(&CameraConfig {
        unsettled_frames: 1,
        ..Default::default()
    })
    .unwrap();
    agc.initial(&mut p);
    let start = p.sensor;
    agc.process(&grey(0.48), &meta(0, 1.0, 1.0), &mut p);
    assert_eq!(p.sensor, start);
}

#[test]
fn exposure_and_gain_caps_hold_ae_below_them() {
    let agc = prepared(no_constraints());
    let mut m = meta(0, 1.0, 1.0);
    m.controls.exposure_max = Some(Duration::from_millis(4));
    m.controls.gain_max = Some(3.0);
    // 20 ms wanted: time stops at 4 ms, gain at 3 (analogue and digital together).
    let s = agc.divide(0.020, 0.020, (None, None), Some(&m));
    assert!((s.exposure - 0.004).abs() < 1e-9, "{s:?}");
    assert!(s.analogue_gain * s.digital_gain <= 3.0 + 1e-9, "{s:?}");
    // A manual exposure is clamped to the ceiling too; the ranges reported say so.
    m.controls.exposure = Some(Duration::from_millis(9));
    let mut agc = prepared(no_constraints());
    let mut p = Params::default();
    agc.process(&grey(0.04), &m, &mut p);
    assert_eq!(p.sensor.unwrap().exposure, Duration::from_millis(4));
    assert_eq!(p.ae.exposure_range.1, Duration::from_millis(4));
    assert_eq!(p.ae.gain_range.1, 3.0);
}

#[test]
fn a_metering_region_weighs_only_its_zones() {
    let w = metering::region_weights(
        MeteringRegion {
            x: 0.5,
            y: 0.0,
            width: 0.5,
            height: 0.5,
        },
        4,
        2,
    );
    assert_eq!(w, vec![0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0]);
    // Smaller than a zone: the zone under its centre.
    let w = metering::region_weights(
        MeteringRegion {
            x: 0.1,
            y: 0.6,
            width: 0.01,
            height: 0.01,
        },
        4,
        2,
    );
    assert_eq!(w, vec![0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]);
    // AE follows the region: a bright quarter metered alone asks for less exposure.
    let bright_quarter = {
        let mut a = StatsAccumulator::new(4, 3, 64, 1.0);
        for zy in 0..3 {
            for zx in 0..4 {
                let y = if zx >= 2 && zy == 0 { 0.8 } else { 0.04 };
                for _ in 0..4 {
                    a.add(zx, zy, y, y, y);
                }
            }
        }
        a.finish()
    };
    let total = |region| {
        let mut agc = prepared(no_constraints());
        let mut m = meta(7, 10.0, 1.0);
        m.controls.metering_region = region;
        let mut p = Params::default();
        agc.process(&bright_quarter, &m, &mut p);
        let r = p.sensor.unwrap();
        r.exposure.as_secs_f64() * r.analogue_gain * p.digital_gain
    };
    let quarter = Some(MeteringRegion {
        x: 0.5,
        y: 0.0,
        width: 0.5,
        height: 1.0 / 3.0,
    });
    assert!(total(quarter) < total(None) / 2.0);
}

/// Tables of `gain` everywhere on a 4x3 grid (the test frames' zones).
fn shading(gain: f64) -> crate::params::LensShading {
    crate::params::LensShading {
        width: 4,
        height: 3,
        r: vec![gain; 12],
        g: vec![gain; 12],
        b: vec![gain; 12],
        generation: 0,
    }
}

/// The total exposure the first frame of luma `y` asks for, with `p`'s lens shading.
fn first_total(y: f64, before_lsc: bool, p: &mut Params) -> f64 {
    let mut agc = prepared(no_constraints());
    let mut stats = grey(y);
    stats.before_lsc = before_lsc;
    agc.process(&stats, &meta(7, 10.0, 1.0), p);
    let r = p.sensor.unwrap();
    r.exposure.as_secs_f64() * r.analogue_gain * p.digital_gain
}

#[test]
fn statistics_before_lens_shading_are_metered_with_its_gains() {
    // Without shading, a frame at 0.08 asks for twice the exposure (target 0.16).
    let plain = first_total(0.08, true, &mut Params::default());
    assert!((plain / 0.020 - 1.0).abs() < 0.05, "{plain}");
    // The ISP doubles every pixel with its lens shading: the picture is on target already.
    let mut p = Params {
        lens_shading: Some(shading(2.0)),
        ..Params::default()
    };
    let shaded = first_total(0.08, true, &mut p);
    assert!((shaded / 0.010 - 1.0).abs() < 0.05, "{shaded}");
    // Statistics taken after lens shading already have it: the tables are not applied twice.
    let mut p = Params {
        lens_shading: Some(shading(2.0)),
        ..Params::default()
    };
    let after = first_total(0.08, false, &mut p);
    assert!((after / 0.020 - 1.0).abs() < 0.05, "{after}");
}
