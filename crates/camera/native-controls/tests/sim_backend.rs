//! The delay proof on Lemnos's simulated backend: `lemnos-camera-sim` in lock-step mode, the
//! synthetic sensor through its `camera.sensor/1` contract, and frames read as leases.
//!
//! The sensor's delays are non-zero and differ between runs (exposure 2 and gain 1, then exposure
//! 1 and gain 2). Native controls posts each step during the frame its delay says before its
//! target frame, and the simulated sensor latches each frame with the values that have landed on
//! it. Every frame is checked two ways: its brightness above the black level (`SimInfo::black`
//! under `LAW_BLACK64`) against the exposure and gain in force on it, and its `FrameMetadata` and
//! `sim.camera/1` latched codes against the same values. A step must show on its target frame,
//! not one earlier or later, 48 times for exposure, 48 for gain and 48 for the two posted
//! together. The run is lock-step and deterministic, and the values cycle (4 exposures, 3 gains:
//! the pairs repeat every 12 steps), so 48 steps are four full cycles of every transition.

use crate::common;

use std::sync::Arc;
use std::time::Duration;

use common::{START, code_for_milli, code_for_us, shown_us};
use lemnos_camera_sim::synth::{SynthSensor, decode_embedded};
use lemnos_camera_sim::{Memory, Pace, Sim};
use lemnos_contract_camera_receiver::{CameraReceiver, Packing};
use lemnos_contract_camera_sensor::{CameraSensor, EmbeddedData};
use lemnos_contract_sim_camera::{LAW_BLACK64, SimCamera as SimControl};
use lemnos_linux_stream::LinuxStreams;
use styx_controls::{Control, ControlValue, Update};
use styx_format::FourCc;
use styx_frame::FrameLease;
use styx_lemnos::{Client, find_chain, open_frames};
use styx_native_controls::NativeControls;

/// Frames between two steps. More than the largest delay, so steps never share a post frame.
const SPACING: u64 = 4;
/// Steps per phase: exposure only, gain only, then both posted together. Four cycles of 12.
const STEPS: u64 = 48;
const WIDTH: usize = 320;
const HEIGHT: usize = 40;
const ROW_BYTES: usize = WIDTH * 10 / 8;
/// Exposures and gains each step takes, cycling. Adjacent steps always differ, and the largest
/// product keeps every sample below full scale, so the brightness is never clipped.
const EXPOSURES_US: [u32; 4] = [5_000, 8_000, 10_000, 12_000];
const GAINS_MILLI: [u32; 3] = [1_000, 1_500, 1_250];

/// One step: the frame it shows on, and the values it sets (each optional).
#[derive(Debug, Clone, Copy)]
struct Step {
    target: u64,
    exposure_us: Option<u32>,
    gain_milli: Option<u32>,
}

/// The schedule: exposure-only steps, then gain-only steps, then both together.
fn schedule() -> Vec<Step> {
    let mut steps = Vec::new();
    let mut target = SPACING - 1;
    for i in 0..STEPS {
        steps.push(Step {
            target,
            exposure_us: Some(EXPOSURES_US[(i % 4) as usize]),
            gain_milli: None,
        });
        target += SPACING;
    }
    for i in 0..STEPS {
        steps.push(Step {
            target,
            exposure_us: None,
            gain_milli: Some(GAINS_MILLI[(i % 3) as usize]),
        });
        target += SPACING;
    }
    for i in 0..STEPS {
        steps.push(Step {
            target,
            exposure_us: Some(EXPOSURES_US[((i + 1) % 4) as usize]),
            gain_milli: Some(GAINS_MILLI[((i + 2) % 3) as usize]),
        });
        target += SPACING;
    }
    steps
}

/// Decodes a frame's `pRAA` plane into 10-bit samples.
fn samples(lease: &FrameLease) -> Vec<u16> {
    let read = lease.read().expect("mapped for the CPU");
    let plane = read.plane(0).expect("plane 0");
    let mut out = Vec::with_capacity(WIDTH * HEIGHT);
    for y in 0..HEIGHT {
        let row = plane.row_bytes(y, ROW_BYTES).expect("row");
        for group in row.as_chunks::<5>().0 {
            for i in 0..4 {
                let high = u16::from(group[i]) << 2;
                let low = u16::from(group[4] >> (2 * i)) & 3;
                out.push(high | low);
            }
        }
    }
    out
}

fn mean(samples: &[u16]) -> f64 {
    samples.iter().map(|&s| f64::from(s)).sum::<f64>() / samples.len() as f64
}

/// Runs the schedule on a synthetic sensor with `delays` and embedded registers enabled, and
/// checks every frame against pixel brightness, `FrameMetadata`, `sim.camera/1` latched codes,
/// and the receiver's `embedded` register stream (`"LEMB"` v1).
fn run(delays: [u8; 3]) {
    let sensor_cfg = SynthSensor::default()
        .delays(delays)
        .expect("valid delays")
        .embedded_registers();
    let sim = Sim::builder()
        .pace(Pace::Lockstep)
        .memory(Memory::Memfd)
        .synth(sensor_cfg)
        .start()
        .expect("start simulated camera");

    let client = Client::connect(sim.socket(), "styx-native-controls-test").expect("connect");
    let chain = find_chain(&client.list().expect("list")).expect("chain");
    let mut sensor = client
        .open::<dyn CameraSensor>(&chain.sensor.name)
        .expect("sensor contract");
    let mut receiver = client
        .open::<dyn CameraReceiver>(&chain.receiver.name)
        .expect("receiver contract");
    let mut control = client
        .open::<dyn SimControl>("sim-control")
        .expect("sim-control");

    let sim_info = control.info().expect("sim info");
    assert_eq!(sim_info.law, LAW_BLACK64, "rendering law is LEMNOS-BLACK64");
    let black = f64::from(sim_info.black);

    let sensor_info = sensor.info().expect("sensor info");
    assert_eq!(
        sensor_info.embedded_data,
        EmbeddedData::Registers,
        "synthetic sensor advertises embedded registers"
    );
    let mut emb_name = [0u8; 32];
    let emb_len = receiver
        .embedded_stream(&mut emb_name)
        .expect("embedded_stream");
    let emb_stream_name = std::str::from_utf8(&emb_name[..emb_len]).expect("utf8 stream name");
    assert_eq!(emb_stream_name, "embedded");

    let mode = sensor.mode(0).expect("mode 0");
    assert_eq!(mode.exposure_delay, delays[0]);
    assert_eq!(mode.gain_delay, delays[1]);
    assert_eq!(mode.frame_length_delay, delays[2]);

    sensor.select_mode(0).expect("select_mode");
    let layout = receiver
        .configure(mode.link, Packing::Packed)
        .expect("configure receiver");
    let mut controls = NativeControls::new(&mode, START).expect("native controls");
    controls.prepare(&mut sensor).expect("initial values");
    let mut frames = open_frames(
        &client,
        chain.receiver.index,
        "frames",
        FourCc::RGGB10P,
        layout.width,
        layout.height,
    )
    .expect("open frame stream");
    let mut embedded = client
        .open_stream(
            chain.receiver.index,
            emb_stream_name,
            Arc::new(LinuxStreams),
        )
        .expect("open embedded stream");
    receiver.start().expect("receiver start");
    sensor.start().expect("sensor start");

    let steps = schedule();
    let last = steps.last().expect("steps").target + 2;
    // Exposure and gain in force on each frame, from the schedule alone.
    let mut exposure_us = vec![START.exposure_us; (last + 1) as usize];
    let mut gain_milli = vec![START.gain_milli; (last + 1) as usize];
    let (mut exp, mut gain) = (START.exposure_us, START.gain_milli);
    let mut next_step = 0;
    for n in 0..=last {
        while next_step < steps.len() && steps[next_step].target == n {
            if let Some(e) = steps[next_step].exposure_us {
                exp = e;
            }
            if let Some(g) = steps[next_step].gain_milli {
                gain = g;
            }
            next_step += 1;
        }
        exposure_us[n as usize] = exp;
        gain_milli[n as usize] = gain;
    }

    let ref_exposure_code = code_for_us(u64::from(START.exposure_us));
    let ref_gain_code = code_for_milli(u64::from(START.gain_milli));
    let mut base_signal = None;
    let mut request_at: std::collections::BTreeMap<u64, Vec<Step>> = Default::default();
    for step in &steps {
        // Requested three frames before its target, so both delays post it on time (3 > 2).
        request_at.entry(step.target - 3).or_default().push(*step);
    }
    let mut landed = 0u64;

    for k in 0..=last {
        let granted = control.grant(0).expect("grant frame");
        assert_eq!(granted, k, "lock-step grant matches frame id");
        let lease = frames
            .next(Duration::from_secs(10))
            .expect("next")
            .expect("a frame");
        assert_eq!(lease.id(), k, "frames arrive in order");
        // Frame k is read: the values written now are written during frame k.
        controls.frame_start(&mut sensor, k).expect("frame start");
        let mut updates = Vec::new();
        for step in request_at.get(&k).into_iter().flatten() {
            if let Some(e) = step.exposure_us {
                updates.push(Update {
                    control: Control::Exposure,
                    value: ControlValue::Manual(e),
                    frame: step.target,
                });
            }
            if let Some(g) = step.gain_milli {
                updates.push(Update {
                    control: Control::Gain,
                    value: ControlValue::Manual(g),
                    frame: step.target,
                });
            }
        }
        if !updates.is_empty() {
            let landings = controls
                .request(&mut sensor, &updates)
                .expect("request accepted");
            for landing in landings.iter() {
                assert!(!landing.late(), "frame {k}: {landing:?} is late");
                assert_eq!(
                    landing.frame, landing.requested,
                    "{:?} lands on its target",
                    landing.control
                );
                landed += 1;
            }
        }
        // Check the frame that was read, against the schedule and the sensor's latched codes.
        let n = k as usize;
        let e = exposure_us[n];
        let g = gain_milli[n];
        let want_exp_code = code_for_us(u64::from(e)) as u32;
        let want_gain_code = code_for_milli(u64::from(g)) as u32;
        let latched = control.latched(0, k, 1_000).expect("latched codes");
        assert_eq!(
            latched.exposure, want_exp_code,
            "frame {k}: exposure code latched by the sensor"
        );
        assert_eq!(
            latched.analogue_gain, want_gain_code,
            "frame {k}: gain code latched by the sensor"
        );

        // S2: prove the control schedule directly against the sensor's embedded registers stream.
        let emb = embedded
            .next_frame(Duration::from_secs(10))
            .expect("embedded next_frame")
            .expect("embedded buffer arrived");
        assert_eq!(emb.sequence(), k, "frame {k}: embedded sequence");
        assert_eq!(
            emb.timestamp_ns(),
            lease.timestamp_ns(),
            "frame {k}: embedded timestamp matches frame"
        );
        let reg = decode_embedded(embedded.bytes(&emb)).expect("decode LEMB v1 embedded registers");
        assert_eq!(reg.sequence, k, "frame {k}: embedded reg sequence");
        assert_eq!(
            reg.exposure, want_exp_code,
            "frame {k}: embedded exposure matches control schedule"
        );
        assert_eq!(
            reg.analogue_gain, want_gain_code,
            "frame {k}: embedded gain matches control schedule"
        );
        assert_eq!(
            reg.line_time_ps, mode.line_time_ps,
            "frame {k}: embedded line_time_ps"
        );
        embedded.release(emb).expect("release embedded buffer");

        let native = controls.metadata(k, lease.timestamp_ns());
        assert!(
            shown_us(u64::from(want_exp_code)).contains(&native.exposure_us),
            "frame {k}: native exposure {}",
            native.exposure_us
        );
        assert_eq!(native.analogue_gain_milli, g, "frame {k}: native gain");

        // Under LAW_BLACK64, the signal above `black` scales linearly with exposure * gain:
        // frame 0 fixes the base signal, and every later frame must match it.
        let image_mean = mean(&samples(&lease));
        let scale = f64::from(want_exp_code) / ref_exposure_code as f64 * f64::from(want_gain_code)
            / ref_gain_code as f64;
        let base = *base_signal.get_or_insert((image_mean - black) / scale);
        let expected = black + base * scale;
        assert!(
            (image_mean - expected).abs() <= 1.0,
            "frame {k}: mean {image_mean:.2}, expected {expected:.2} (black {black}) at exposure {e} us, gain {g} milli",
        );

        frames.release(lease);
    }
    assert_eq!(frames.held_drops(), 0, "no frame was dropped");
    assert_eq!(
        landed,
        4 * STEPS,
        "every requested value landed: exposure, gain, and both together"
    );
    eprintln!(
        "proof: delays exposure={} gain={} steps={} frames={} landings={landed} held_drops=0",
        delays[0],
        delays[1],
        steps.len(),
        last + 1
    );
    let _ = sensor.stop();
    let _ = receiver.stop();
    drop(embedded);
    drop(frames);
    drop((sensor, receiver, control, client));
    drop(sim);
}

#[test]
fn exposure_2_gain_1_steps_land_on_their_frame() {
    run([2, 1, 2]);
}

#[test]
fn exposure_1_gain_2_steps_land_on_their_frame() {
    run([1, 2, 2]);
}
