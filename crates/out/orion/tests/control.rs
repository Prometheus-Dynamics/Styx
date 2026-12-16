//! End-to-end proof of the `styx-orion` control bridge (`styx.*`):
//!
//! Spins up:
//! - an in-process Orion comm core (`Broker`, `BrokerBuffers`, `RecordService`, `ActionService`),
//! - a real `styx-service` backed by `lemnos-camera-sim` (`SynthSensor` + PiSP ISP + 3A),
//! - `styx_orion::control::ControlBridge` mirroring the service onto `styx.*`.
//!
//! Proves over real Orion RPCs, topics and provider records:
//! - `styx.list`, `styx.cameras` topic, `orion.resources("styx.")` and `styx.<cam>.status` topic,
//! - `styx.modes` & `styx.switch_mode` (plus invalid-mode refusal),
//! - `styx.controls` & `styx.set_control` (AE, exposure, gain, AWB, colour_temperature, plus
//!   out-of-range refusal carrying `Outcome::Rejected` + `code::RANGE`),
//! - `styx.set_isp_outputs` (reconfiguring processed ISP output 1 at run time),
//! - `styx.record.start`, `styx.record.status`, `styx.record.stop` producing a valid `.styxrec`
//!   recording verified by `styx_record::Replay`, plus busy refusal on double-start,
//! - `styx.stop` & `styx.start` manual camera control and resource state transitions,
//! - per-camera resource actions (`Target::Resource("styx.<cam>")`).

#![cfg(all(target_os = "linux", feature = "control"))]

use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim};
use orion::actions::{ActionCall, Outcome, Target};
use orion::provider::ResourceState;
use orion::topics::FieldId;
use orion::{Address, Orion};
use styx_native_run::Clock;
use styx_orion::control::{
    BridgeCallError, BridgeConfig, CameraSummary, ControlBridge, ControlBridgeClient,
    ControlsReply, IspSecondAsk, ModesReply, RecordStartAsk, SetIspOutputsAsk, SetPhaseAsk,
    StreamKind, SwitchModeAsk, TOPIC_CAMERAS, camera_resource_name, code,
};
use styx_record::Replay;
use styx_select::listing::{LibcameraLister, ListError, Listed, V4l2Lister};
use styx_service::{Config, Deps, Discard, Listers, Service};

const CAMERA: &str = "lemnos:cam0-sensor";

#[derive(Debug)]
struct RealClock(Instant);

impl RealClock {
    fn new() -> Self {
        Self(Instant::now())
    }
}

impl Clock for RealClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }

    fn wait(&self, duration: Duration, cancel: &AtomicBool) {
        let end = Instant::now() + duration;
        while !cancel.load(Ordering::Acquire) && Instant::now() < end {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[derive(Debug)]
struct NoLister;

impl V4l2Lister for NoLister {
    fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

impl LibcameraLister for NoLister {
    fn list_libcamera(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

fn wait_until<T>(timeout: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(val) = f() {
            return val;
        }
        assert!(Instant::now() < deadline, "condition timed out");
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn orion_control_bridge_mirrors_service_controls_modes_isp_and_recording() {
    let dir = common::dir("control");
    let orion_socket = dir.path().join("orion.sock");
    let recordings = dir.path().join("rec");
    std::fs::create_dir(&recordings).expect("the recordings folder");
    let rec_path = recordings.join("capture.styxrec");

    // 1. Start in-process Orion comm core with topics, records, and actions.
    let (started, stop_comm) = common::comm_core(orion_socket.clone());
    started.recv().expect("comm core started");

    // 2. Start simulated native camera with PiSP ISP + real styx-service.
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .receiver_buffers(12)
        .synth(SynthSensor::default())
        .pisp()
        .start()
        .expect("start simulated camera with PiSP");

    let socket_dir = dir.path().join("styx");
    let cfg_text = format!(
        "socket_dir = \"{}\"\n\
         lemnos_socket = \"{}\"\n\
         cameras = [\"{CAMERA}\"]\n\
         scan_ms = 50\n\
         [camera.\"{CAMERA}\"]\n\
         width = 320\n\
         height = 40\n\
         fps_milli = 60000\n\
         isp = \"auto\"\n\
         isp_format = \"NV12\"\n\
         isp_second = \"NV12:160x20\"\n\
         aaa = true\n\
         phase_lock = true\n\
         [camera.\"{CAMERA}\".preview]\n\
         fps_milli = 60000\n\
         max_width = 160\n\
         quality = 60\n\
         topic = \"styx.test.preview\"\n\
         orion = \"unix:{}\"\n",
        socket_dir.display(),
        sim.socket().display(),
        orion_socket.display(),
    );
    let service = Service::start(
        Config::parse(&cfg_text).expect("parse service config"),
        Deps {
            clock: Arc::new(RealClock::new()),
            listers: Listers {
                native: Arc::new(styx_service::Daemon::new(sim.socket().to_path_buf())),
                libcamera: Arc::new(NoLister),
                v4l2: Arc::new(NoLister),
            },
            outlets: Arc::new(Discard),
        },
    )
    .expect("start styx-service");
    let control_socket = service.control_socket().to_path_buf();

    // 3. Start ControlBridge in its own thread.
    let bridge_stop = Arc::new(AtomicBool::new(false));
    let bridge_ready = Arc::new(AtomicBool::new(false));
    let bridge_thread = {
        let orion_socket = orion_socket.clone();
        let control_socket = control_socket.clone();
        let stop = Arc::clone(&bridge_stop);
        let ready = Arc::clone(&bridge_ready);
        let recordings = recordings.clone();
        thread::spawn(move || {
            let orion =
                Orion::connect(&Address::Local(orion_socket), "styx-bridge").expect("bridge orion");
            let mut cfg = BridgeConfig::new(control_socket);
            cfg.poll_interval = Duration::from_millis(50);
            cfg.recordings = Some(recordings);
            let mut bridge = ControlBridge::start(orion, cfg).expect("start control bridge");
            ready.store(true, Ordering::Release);
            bridge.run(&stop).expect("run control bridge");
        })
    };
    wait_until(Duration::from_secs(5), || {
        bridge_ready.load(Ordering::Acquire).then_some(())
    });

    // 4. Connect an Orion caller client and wait for cam0 to stream with ISP sockets ready.
    let caller_orion =
        Orion::connect(&Address::Local(orion_socket), "caller").expect("caller orion");
    let client = ControlBridgeClient::local(caller_orion.clone());

    let cam_summary = wait_until(Duration::from_secs(15), || {
        let list = client.list().ok()?;
        let cam = list.cameras.into_iter().find(|c| c.id == CAMERA)?;
        (cam.state.as_deref() == Some("streaming")
            && cam.socket.is_some()
            && cam.isp0_socket.is_some()
            && cam.frames.unwrap_or(0) >= 3)
            .then_some(cam)
    });
    assert_eq!(cam_summary.owner.as_deref(), Some("native"));
    assert_eq!(cam_summary.resource, camera_resource_name(CAMERA));
    assert!(cam_summary.isp1_socket.is_some());

    // 5. Verify mirrored Orion provider resource and `styx.cameras` + `styx.<cam>.status` topics.
    let resources = wait_until(Duration::from_secs(5), || {
        let found = caller_orion.resources("styx.").ok()?;
        let cam_res = found.iter().find(|r| r.name == cam_summary.resource)?;
        (cam_res.state == ResourceState::Ready).then_some(found)
    });
    let cam_res = resources
        .iter()
        .find(|r| r.name == cam_summary.resource)
        .expect("camera resource mirrored");
    assert_eq!(cam_res.kind, "styx.camera");
    assert!(
        cam_res
            .labels
            .iter()
            .any(|(k, v)| k == "styx.camera_id" && v == CAMERA)
    );
    assert!(
        cam_res
            .topics
            .iter()
            .any(|t| t == &format!("{}.status", cam_summary.resource))
    );
    assert!(
        cam_res
            .actions
            .iter()
            .any(|a| a == &format!("{}.set_control", cam_summary.resource))
    );

    let mut cam_sub = caller_orion
        .subscribe(TOPIC_CAMERAS)
        .expect("subscribe styx.cameras");
    let cameras_json = wait_until(Duration::from_secs(5), || {
        let _ = cam_sub.wait(Duration::from_millis(50));
        cam_sub
            .latest(FieldId(2))
            .and_then(|s| std::str::from_utf8(s.payload).ok().map(str::to_owned))
    });
    let parsed_cams: Vec<CameraSummary> =
        serde_json::from_str(&cameras_json).expect("decode styx.cameras json");
    assert_eq!(parsed_cams.len(), 1);
    assert_eq!(parsed_cams[0].id, CAMERA);

    // 6. Verify `styx.modes` & per-camera resource action `styx.<cam>.modes`.
    let modes = client.modes(CAMERA).expect("styx.modes");
    assert!(!modes.modes.is_empty(), "sim sensor must list modes");
    assert!(modes.modes.iter().any(|m| m.current));

    let res_target = Target::Resource(cam_summary.resource.parse().expect("resource name"));
    let mut res_run = caller_orion
        .run(&ActionCall {
            name: &format!("{}.modes", cam_summary.resource),
            target: res_target.clone(),
            args: b"{}",
            deadline_ms: 5_000,
            detached: false,
        })
        .expect("run per-camera modes action");
    let res_fin = res_run.finish(Duration::from_secs(5)).expect("finish");
    assert_eq!(res_fin.outcome, Outcome::Succeeded);
    let res_modes: ModesReply = serde_json::from_slice(&res_fin.output).expect("decode modes");
    assert_eq!(res_modes, modes);

    // 7. Verify `styx.controls` & `styx.set_control` (exposure, gain, all 12 3A/ISP controls
    //    including float controls ev/brightness/contrast/saturation) plus out-of-range refusal.
    let controls_before = client.controls(CAMERA).expect("styx.controls");
    for expected in [
        "exposure",
        "gain",
        "ae",
        "ev",
        "ae_exposure_max_us",
        "ae_gain_max",
        "awb",
        "red_gain",
        "blue_gain",
        "colour_temperature",
        "flicker",
        "brightness",
        "contrast",
        "saturation",
    ] {
        assert!(
            controls_before.standard.iter().any(|c| c.name == expected),
            "expected {expected} control in {:?}",
            controls_before.standard
        );
    }
    let ev = controls_before
        .standard
        .iter()
        .find(|c| c.name == "ev")
        .expect("ev");
    assert_eq!(ev.range_text.as_deref(), Some("-8..8"));
    assert_eq!(
        ev.range,
        Some(styx_orion::control::SpanSummary::FloatRange {
            min: -8.0,
            max: 8.0
        })
    );
    let brightness = controls_before
        .standard
        .iter()
        .find(|c| c.name == "brightness")
        .expect("brightness");
    assert_eq!(brightness.range_text.as_deref(), Some("-1..1"));
    assert_eq!(
        brightness.range,
        Some(styx_orion::control::SpanSummary::FloatRange {
            min: -1.0,
            max: 1.0
        })
    );
    let flicker = controls_before
        .standard
        .iter()
        .find(|c| c.name == "flicker")
        .expect("flicker");
    assert_eq!(flicker.range_text.as_deref(), Some("off|50|60|auto"));
    assert_eq!(
        flicker.value,
        styx_orion::control::ControlValueSummary::Text {
            value: "off".to_owned()
        }
    );
    assert_eq!(flicker.auto, Some(true));
    assert_eq!(
        flicker.range,
        Some(styx_orion::control::SpanSummary::Enum {
            options: vec!["off".into(), "50".into(), "60".into(), "auto".into()],
        })
    );
    let colour = controls_before
        .standard
        .iter()
        .find(|c| c.name == "colour")
        .expect("colour");
    assert_eq!(
        colour.range,
        Some(styx_orion::control::SpanSummary::Enum {
            options: vec!["colour".into(), "mono".into()],
        })
    );
    let rotation = controls_before
        .standard
        .iter()
        .find(|c| c.name == "rotation")
        .expect("rotation");
    assert_eq!(
        rotation.range,
        Some(styx_orion::control::SpanSummary::Enum {
            options: vec!["0".into(), "90".into(), "180".into(), "270".into()],
        })
    );

    let seq_before = controls_before.seq.unwrap_or(0);

    client
        .set_named(CAMERA, "ae", "off", 0)
        .expect("disable AE");
    client
        .set_named(CAMERA, "exposure", "5000", 0)
        .expect("set manual exposure");
    client
        .set_named(CAMERA, "gain", "2000", 0)
        .expect("set manual gain");
    client
        .set_named(CAMERA, "awb", "off", 0)
        .expect("disable AWB");
    client
        .set_named(CAMERA, "colour_temperature", "4500", 0)
        .expect("set colour temperature");
    client
        .set_named(CAMERA, "brightness", "0.25", 0)
        .expect("set brightness");
    client
        .set_named(CAMERA, "contrast", "1.5", 0)
        .expect("set contrast");
    client
        .set_named(CAMERA, "saturation", "1.25", 0)
        .expect("set saturation");

    let controls_after: ControlsReply = wait_until(Duration::from_secs(5), || {
        let c = client.controls(CAMERA).ok()?;
        (c.seq.unwrap_or(0) > seq_before).then_some(c)
    });
    assert!(controls_after.seq.unwrap_or(0) > seq_before);
    let got_contrast = controls_after
        .standard
        .iter()
        .find(|c| c.name == "contrast")
        .expect("contrast after set");
    assert_eq!(
        got_contrast.value,
        styx_orion::control::ControlValueSummary::Text {
            value: "1.50".to_owned()
        }
    );
    let got_saturation = controls_after
        .standard
        .iter()
        .find(|c| c.name == "saturation")
        .expect("saturation after set");
    assert_eq!(
        got_saturation.value,
        styx_orion::control::ControlValueSummary::Text {
            value: "1.25".to_owned()
        }
    );

    // Out-of-range value must come back cleanly as Rejected with code::RANGE.
    let range_err = client
        .set_named(CAMERA, "exposure", "999999999", 0)
        .expect_err("out-of-range exposure must be rejected");
    match range_err {
        BridgeCallError::Action {
            outcome,
            code: err_code,
            ..
        } => {
            assert_eq!(outcome, Outcome::Rejected);
            assert_eq!(err_code, code::RANGE);
        }
        other => panic!("unexpected error variant: {other:?}"),
    }

    // 8a. The Cameras page's auto set on a control with no auto (Atlas on the board, round 8):
    //     listed auto=false, refused at once with the reason, and the bridge answers the next
    //     set as usual.
    for name in ["brightness", "contrast", "saturation", "sharpness"] {
        let listed = controls_after
            .standard
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("{name} listed"));
        assert_eq!(listed.auto, Some(false), "{name} has no auto");
    }
    for name in ["brightness", "saturation"] {
        let ask: styx_orion::control::SetControlAsk = serde_json::from_str(&format!(
            r#"{{"camera":"{CAMERA}","name":"{name}","value":{{"kind":"auto"}}}}"#
        ))
        .expect("the Cameras page shape");
        match client.set_control(&ask) {
            Err(BridgeCallError::Action {
                outcome, detail, ..
            }) => {
                assert_eq!(outcome, Outcome::Rejected, "{name}: {detail}");
                assert!(detail.contains(&format!("{name} has no auto")), "{detail}");
            }
            other => panic!("{name} auto must be refused, got {other:?}"),
        }
    }
    client
        .set_named(CAMERA, "awb", "on", 0)
        .expect("the bridge answers after the refusals");

    // 8a. `styx.set_phase` (the config has `phase_lock = true`): a grid is taken and the lock's
    //     state reaches the listing; half a grid is refused as invalid; off is taken.
    assert_eq!(cam_summary.phase.as_deref(), Some("off"));
    client
        .set_phase(&SetPhaseAsk {
            camera: CAMERA.to_owned(),
            reference_ns: Some(1_000),
            period_ns: Some(16_666_667),
        })
        .expect("a grid");
    let phased = wait_until(Duration::from_secs(5), || {
        let cam = client
            .list()
            .ok()?
            .cameras
            .into_iter()
            .find(|c| c.id == CAMERA)?;
        matches!(cam.phase.as_deref(), Some("slewing" | "locked")).then_some(cam)
    });
    assert!(phased.phase_err_us.is_some(), "{phased:?}");
    match client
        .set_phase(&SetPhaseAsk {
            camera: CAMERA.to_owned(),
            reference_ns: Some(1_000),
            period_ns: None,
        })
        .expect_err("half a grid")
    {
        BridgeCallError::Action { code: c, .. } => assert_eq!(c, code::INVALID),
        other => panic!("unexpected error variant: {other:?}"),
    }
    client
        .set_phase(&SetPhaseAsk {
            camera: CAMERA.to_owned(),
            ..Default::default()
        })
        .expect("off");
    wait_until(Duration::from_secs(5), || {
        let cam = client
            .list()
            .ok()?
            .cameras
            .into_iter()
            .find(|c| c.id == CAMERA)?;
        (cam.phase.as_deref() == Some("off")).then_some(())
    });

    // 8b. Verify `styx.set_preview` query + runtime tuning (fps_milli, max_width, quality) +
    //     out-of-range refusal.
    let preview_initial = client
        .set_preview(&styx_orion::control::SetPreviewAsk {
            camera: CAMERA.to_owned(),
            ..Default::default()
        })
        .expect("query initial preview settings");
    assert_eq!(preview_initial.topic, "styx.test.preview");
    assert_eq!(preview_initial.fps_milli, 60_000);
    assert_eq!(preview_initial.max_width, 160);
    assert_eq!(preview_initial.quality, 60);

    let preview_tuned = client
        .set_preview(&styx_orion::control::SetPreviewAsk {
            camera: CAMERA.to_owned(),
            fps_milli: Some(120_000),
            max_width: Some(320),
            quality: Some(75),
        })
        .expect("tune preview live");
    assert_eq!(preview_tuned.topic, "styx.test.preview");
    assert_eq!(preview_tuned.fps_milli, 120_000);
    assert_eq!(preview_tuned.max_width, 320);
    assert_eq!(preview_tuned.quality, 75);

    // Partial update preserves untouched fields.
    let preview_limited = client
        .set_preview(&styx_orion::control::SetPreviewAsk {
            camera: CAMERA.to_owned(),
            fps_milli: Some(15_000),
            max_width: None,
            quality: None,
        })
        .expect("limit preview fps only");
    assert_eq!(preview_limited.fps_milli, 15_000);
    assert_eq!(preview_limited.max_width, 320);
    assert_eq!(preview_limited.quality, 75);

    let preview_range_err = client
        .set_preview(&styx_orion::control::SetPreviewAsk {
            camera: CAMERA.to_owned(),
            fps_milli: Some(120_001),
            ..Default::default()
        })
        .expect_err("fps above 120_000 must be rejected");
    match preview_range_err {
        BridgeCallError::Action {
            outcome,
            code: err_code,
            ..
        } => {
            assert_eq!(outcome, Outcome::Rejected);
            assert_eq!(err_code, code::RANGE);
        }
        other => panic!("unexpected error variant: {other:?}"),
    }

    // 8. Verify `styx.set_isp_outputs`: disable second output, then re-enable it.
    let isp_off = client
        .set_isp_outputs(&SetIspOutputsAsk {
            camera: CAMERA.to_owned(),
            format: None,
            size: None,
            second: Some(IspSecondAsk::Off),
        })
        .expect("disable ISP output 1");
    assert_eq!(isp_off.state, "changed");
    assert_eq!(isp_off.output1, None);

    let isp_on = client
        .set_isp_outputs(&SetIspOutputsAsk {
            camera: CAMERA.to_owned(),
            format: None,
            size: None,
            second: Some(IspSecondAsk::Enabled {
                format: "NV12".to_owned(),
                width: 160,
                height: 20,
            }),
        })
        .expect("re-enable ISP output 1");
    assert_eq!(isp_on.state, "changed");
    assert_eq!(isp_on.output1.as_deref(), Some("NV12:160x20"));

    // 9. Verify `styx.switch_mode`: switch to another listed mode (if >1) or current mode, and
    //    verify an impossible mode is rejected cleanly.
    let target_mode = modes
        .modes
        .iter()
        .find(|m| !m.current)
        .unwrap_or(&modes.modes[0]);
    let switched = client
        .switch_mode(&SwitchModeAsk {
            camera: CAMERA.to_owned(),
            width: target_mode.width,
            height: target_mode.height,
            fps_milli: 0,
            format: target_mode.format.clone(),
        })
        .expect("switch_mode");
    assert!(!switched.pending);
    assert_eq!(
        (switched.width, switched.height),
        (target_mode.width, target_mode.height)
    );

    let bad_mode = client
        .switch_mode(&SwitchModeAsk {
            camera: CAMERA.to_owned(),
            width: 9999,
            height: 9999,
            fps_milli: 0,
            format: None,
        })
        .expect_err("bogus mode must be rejected");
    assert!(matches!(bad_mode, BridgeCallError::Action { .. }));

    // 10. Verify `styx.record.start`, `styx.record.status`, `styx.record.stop` + replay check.
    // A path out of the recordings directory is refused with its reason, and nothing is made.
    for (asked, why) in [
        ("../escape.styxrec".to_owned(), "`..`"),
        (
            dir.path().join("escape.styxrec").display().to_string(),
            "outside",
        ),
    ] {
        match client.record_start(CAMERA, StreamKind::Isp0, &asked) {
            Err(BridgeCallError::Action {
                outcome,
                code: err_code,
                detail,
            }) => {
                assert_eq!(
                    (outcome, err_code),
                    (Outcome::Rejected, code::ACCESS),
                    "{asked}"
                );
                assert!(detail.contains(why), "{asked}: {detail}");
            }
            other => panic!("{asked}: {other:?}"),
        }
    }
    assert!(!dir.path().join("escape.styxrec").exists());
    let started_rec = client
        .record_start(CAMERA, StreamKind::Isp0, &rec_path.display().to_string())
        .expect("start recording isp0");
    assert!(started_rec.active);
    assert_eq!(started_rec.camera, CAMERA);
    assert_eq!(started_rec.stream, StreamKind::Isp0);

    // Concurrent second start on the same camera must be rejected with BUSY.
    let dup_err = client
        .record_start(CAMERA, StreamKind::Raw, &rec_path.display().to_string())
        .expect_err("second recording on same camera must be rejected");
    match dup_err {
        BridgeCallError::Action {
            outcome,
            code: err_code,
            ..
        } => {
            assert_eq!(outcome, Outcome::Rejected);
            assert_eq!(err_code, code::BUSY);
        }
        other => panic!("unexpected error variant: {other:?}"),
    }

    // Wait for several frames to be written.
    let active_status = wait_until(Duration::from_secs(5), || {
        let list = client.record_status(Some(CAMERA)).ok()?;
        let st = list.recordings.into_iter().next()?;
        (st.active && st.frames >= 5).then_some(st)
    });
    assert!(active_status.frames >= 5);

    let stopped_rec = client.record_stop(CAMERA).expect("stop recording");
    assert!(!stopped_rec.active);
    assert!(stopped_rec.frames >= 5);
    assert!(stopped_rec.written_bytes > 0);
    assert_eq!(stopped_rec.error, None);

    // 11. Verify preview bandwidth telemetry mapping on CameraSummary (populated on the live
    //     bridge camera that has `styx.test.preview`, and None on a camera without a preview).
    let listed_final = client.list().expect("list");
    let cam_entry = listed_final
        .cameras
        .iter()
        .find(|c| c.id == CAMERA)
        .expect("camera listed");
    assert_eq!(
        cam_entry.preview_topic.as_deref(),
        Some("styx.test.preview")
    );
    assert!(cam_entry.preview_bytes_per_sec.is_some());
    assert!(cam_entry.preview_mbps.is_some());
    assert!(cam_entry.preview_avg_frame_bytes.is_some());
    assert!(cam_entry.preview_achieved_fps.is_some());
    assert!(
        cam_entry.buffers.is_some() && cam_entry.reserve.is_some(),
        "the raw ring reaches styx.list: {cam_entry:?}"
    );
    // The ring and mode fields reach the summary from the service's list line, raw and per
    // processed output (an output that is not up is none).
    let line = styx_control_proto::parse_camera_line(
        "camera cam_r buffers=8 reserve=2 reclaimed=40 reserve_cuts=1 mode=3 format=YUYV bits=8 \
         mode_reason=exact mode_text=v4l2_chosen_automatically isp_buffers=6/- isp_reserve=3/- \
         isp_reserve_cuts=0/- last_error=-",
    )
    .expect("a camera line");
    let rings = CameraSummary::from_line(&line, false);
    // The exposure in force reaches styx.list beside the gain.
    let exposed = CameraSummary::from_line(
        &styx_control_proto::parse_camera_line(
            "camera cam_e exposure_requested=8000 exposure_applied=7980 gain_applied=4875 \
             last_error=-",
        )
        .expect("a camera line"),
        false,
    );
    assert_eq!(
        (
            exposed.exposure_requested,
            exposed.exposure_applied,
            exposed.gain_applied
        ),
        (Some(8000), Some(7980), Some(4875))
    );
    assert_eq!(
        (
            rings.buffers,
            rings.reserve,
            rings.reclaimed,
            rings.reserve_cuts
        ),
        (Some(8), Some(2), Some(40), Some(1))
    );
    assert_eq!(
        (rings.mode, rings.format.as_deref(), rings.bits),
        (Some(3), Some("YUYV"), Some(8))
    );
    assert_eq!(
        rings.mode_text.as_deref(),
        Some("v4l2_chosen_automatically")
    );
    assert_eq!(
        (
            rings.isp0_buffers,
            rings.isp0_reserve,
            rings.isp0_reserve_cuts
        ),
        (Some(6), Some(3), Some(0))
    );
    assert_eq!((rings.isp1_buffers, rings.isp1_reserve), (None, None));
    let json = serde_json::to_string(&rings).expect("json");
    assert!(
        json.contains("\"isp0_reserve\":3") && !json.contains("isp1_reserve"),
        "{json}"
    );

    let mut with_preview = styx_control_proto::CameraLine {
        id: "cam_prev".into(),
        preview: Some("cam_prev.preview".into()),
        preview_viewers: Some(1),
        preview_encode_us: Some(950),
        preview_bytes_per_sec: Some(1_500_000),
        preview_avg_frame_bytes: Some(12_500),
        preview_achieved_fps_milli: Some(120_000),
        ..Default::default()
    };
    let summary = CameraSummary::from_line(&with_preview, false);
    assert_eq!(summary.preview_topic.as_deref(), Some("cam_prev.preview"));
    assert_eq!(summary.preview_bytes_per_sec, Some(1_500_000));
    assert_eq!(summary.preview_mbps, Some(12.0));
    assert_eq!(summary.preview_avg_frame_bytes, Some(12_500));
    assert_eq!(summary.preview_achieved_fps, Some(120.0));
    with_preview.preview = None;
    let without_preview = CameraSummary::from_line(&with_preview, false);
    assert_eq!(without_preview.preview_bytes_per_sec, None);
    assert_eq!(without_preview.preview_mbps, None);

    // Prove the recorded .styxrec file is valid and replays real frames.
    let mut replay = Replay::open(&rec_path).expect("open recorded styxrec");
    let mut replayed = 0_u64;
    while let Some(_frame) = replay.next_frame().expect("replay frame") {
        replayed += 1;
    }
    assert_eq!(replayed, stopped_rec.frames);
    assert!(!replay.truncated());

    // A recording that stops by itself: before its frames' bytes would pass three frames, and
    // after a second of the camera's time. Each says why it ended.
    let span = replay.header().payload;
    for (name, max_seconds, max_bytes, why) in [
        ("limited-bytes.styxrec", None, Some(3 * span), "max_bytes"),
        ("limited-time.styxrec", Some(1), None, "max_seconds"),
    ] {
        let path = recordings.join(name);
        let started = client
            .record_start_with(&RecordStartAsk {
                camera: CAMERA.to_owned(),
                stream: StreamKind::Isp0,
                path: path.display().to_string(),
                queue_bytes: None,
                max_seconds,
                max_bytes,
            })
            .expect("start a limited recording");
        assert!(started.active);
        let ended = wait_until(Duration::from_secs(10), || {
            let list = client.record_status(Some(CAMERA)).ok()?;
            let st = list.recordings.into_iter().next()?;
            (!st.active).then_some(st)
        });
        assert_eq!(ended.ended.as_deref(), Some(why), "{ended:?}");
        assert_eq!(ended.error, None, "{ended:?}");
        let mut limited = Replay::open(&path).expect("open the limited recording");
        let mut times = Vec::new();
        while let Some(frame) = limited.next_frame().expect("replay frame") {
            times.push(frame.timestamp_ns());
        }
        assert_eq!(times.len() as u64, ended.frames, "{why}");
        if max_bytes.is_some() {
            assert_eq!(ended.frames, 3, "three frames' bytes");
        } else {
            let length = times.last().expect("a frame") - times[0];
            assert!(length < 1_000_000_000, "under a second: {length} ns");
            assert!(ended.frames > 3, "{ended:?}");
        }
    }

    // 11. Verify `styx.stop` and `styx.start` manual camera control.
    client.stop(CAMERA).expect("styx.stop");
    wait_until(Duration::from_secs(5), || {
        let found = caller_orion.resources("styx.").ok()?;
        let cam_res = found.iter().find(|r| r.name == cam_summary.resource)?;
        (cam_res.state == ResourceState::Pending).then_some(())
    });

    client.start(CAMERA).expect("styx.start");
    wait_until(Duration::from_secs(10), || {
        let found = caller_orion.resources("styx.").ok()?;
        let cam_res = found.iter().find(|r| r.name == cam_summary.resource)?;
        (cam_res.state == ResourceState::Ready).then_some(())
    });

    // Clean teardown.
    bridge_stop.store(true, Ordering::Release);
    bridge_thread.join().expect("bridge thread exits cleanly");
    drop(service);
    drop(sim);
    let _ = stop_comm.send(());
}
