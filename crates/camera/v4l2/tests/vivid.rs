//! The `vivid` test driver's capture node, on a machine that has one (a node whose card is
//! `vivid`). Without one, each test records why it did not run and passes.
//!
//! The nodes are chosen from sysfs and probed one by one; a virtual node (OBS's loopback camera on
//! the dev PC) is never opened. The tests share one lock: they use the same device, and the copy
//! test reads a process-wide counter.

#![cfg(target_os = "linux")]

use crate::common;

use std::time::{Duration, Instant};

use styx_controls::{Control, ControlValue};
use styx_format::{ColorRange, ColorSpace, FourCc};
use styx_lemnos::v4l2::v4l2::{BufType, VideoDevice};
use styx_v4l2::{
    Delivery, Device, Queue, Sizes, State, Stream, StreamConfig, copy_counters, probe_input,
    probe_node,
};

/// vivid's "Disconnect" button, in its "Vivid Controls" class.
const DISCONNECT: u32 = 0x00f0_f041;
/// vivid's "OSD Text Mode" menu: 2 turns the counters off, so the picture stands still.
const OSD_TEXT_MODE: u32 = 0x00f0_f001;
const OSD_DISABLED: i64 = 2;
/// V4L2 `V4L2_CID_BRIGHTNESS`.
const BRIGHTNESS: u32 = 0x0098_0900;

/// The tests on the vivid node run one at a time, across every test run on the machine.
fn serial() -> std::fs::File {
    common::device_lock()
}

/// vivid's webcam input: the one that lists discrete sizes (its TV, S-Video and HDMI inputs list
/// ranges).
const WEBCAM_INPUT: u32 = 0;

/// The first vivid capture node, probed on its webcam input. `None` when the machine has none. The
/// input is selected here, not assumed: it is the device's, and another process may have left it
/// on another one.
fn vivid() -> Option<Device> {
    for path in common::physical_nodes().into_iter().map(|node| node.path) {
        let Ok(Some(device)) = probe_node(&path) else {
            continue;
        };
        if !device.card.to_ascii_lowercase().contains("vivid") || device.queue != Queue::Single {
            continue;
        }
        let device = probe_input(&path, WEBCAM_INPUT)
            .expect("vivid's webcam input is selectable")
            .expect("a capture node");
        return Some(device);
    }
    None
}

/// A YUYV stream on the node: the first discrete size it lists for YUYV, or its first size.
fn yuyv_config(device: &Device) -> Option<StreamConfig> {
    let code = FourCc::YUYV;
    let format = device.formats.iter().find(|f| f.code == code)?;
    let Sizes::Discrete(sizes) = &format.sizes else {
        return None;
    };
    let size = sizes.first()?;
    Some(StreamConfig::new(code, size.width, size.height))
}

fn skip(test: &str, why: &str) {
    styx_frame::not_run::not_run("vivid", &format!("styx-v4l2 vivid {test}"), why);
}

/// A node another program streams from is refused naming the process that has it: here this one,
/// with a stream of its own. (A left-over bench held vivid and made the gate red with "Device or
/// resource busy" alone.)
#[test]
fn a_busy_node_is_refused_naming_the_process_that_holds_it() {
    let _guard = serial();
    let Some(device) = vivid() else {
        return skip("busy node", "no vivid capture node on this machine");
    };
    let config = yuyv_config(&device).expect("vivid offers discrete YUYV sizes");
    let first = Stream::start(&device.path, config.clone()).expect("the first stream");
    let refused = Stream::start(&device.path, config).expect_err("a second stream on the node");
    let said = refused.to_string();
    let holder = format!(
        "; {} is open in pid {} (",
        device.path.display(),
        std::process::id()
    );
    assert!(
        said.contains("busy") && said.contains(&holder) && said.contains(", this process)"),
        "{said}"
    );
    first.stop().expect("the stream's thread ended");
}

#[test]
fn vivid_controls_are_each_mapped_or_passthrough() {
    let _guard = serial();
    let Some(device) = vivid() else {
        return skip("controls", "no vivid capture node on this machine");
    };
    let mapped: Vec<_> = device
        .raw_controls
        .iter()
        .filter(|c| c.mapped.is_some())
        .collect();
    let passthrough: Vec<_> = device
        .raw_controls
        .iter()
        .filter(|c| c.mapped.is_none())
        .collect();
    println!(
        "vivid {} at {}: {} controls, {} mapped to Styx controls, {} passthrough",
        device.card,
        device.path.display(),
        device.raw_controls.len(),
        mapped.len(),
        passthrough.len()
    );
    for c in &mapped {
        println!(
            "  mapped      {:<28} id={:#010x} -> {}",
            c.name,
            c.id,
            c.mapped.unwrap().name()
        );
    }
    assert_eq!(
        mapped.len() + passthrough.len(),
        device.raw_controls.len(),
        "every control is one or the other"
    );
    assert_eq!(
        device.raw_controls.len(),
        77,
        "vivid reports 77 controls on this PC"
    );
    assert!(mapped.iter().any(|c| c.mapped == Some(Control::Brightness)));
    assert!(mapped.iter().any(|c| c.mapped == Some(Control::Hue)));
    assert!(mapped.iter().any(|c| c.mapped == Some(Control::HFlip)));
    assert!(passthrough.iter().any(|c| c.id == DISCONNECT));
}

#[test]
fn a_mapped_control_reaches_the_device_and_the_frame_metadata() {
    let _guard = serial();
    let Some(device) = vivid() else {
        return skip("brightness", "no vivid capture node on this machine");
    };
    let mut config = yuyv_config(&device).expect("vivid's webcam input lists a discrete YUYV size");
    config.controls = vec![(Control::Brightness, ControlValue::Manual(750))];
    let stream = Stream::start(&device.path, config).expect("start");

    let frame = stream
        .frames()
        .recv_timeout(Duration::from_secs(3))
        .expect("a frame");
    assert_eq!(
        frame.meta().control(Control::Brightness),
        ControlValue::Manual(750)
    );

    // vivid's brightness is 0..=255: 750 of 1000 is 191.25, which rounds to 191.
    let raw = stream
        .get_device_control(BRIGHTNESS)
        .expect("read brightness");
    println!("brightness: styx 750 -> device {raw} (0..=255)");
    assert_eq!(raw, 191);

    // A mapped control set by its driver id moves its Styx control too: 10 of 255 is 39 of 1000,
    // read back into the frame metadata.
    stream
        .set_device_control(BRIGHTNESS, 10)
        .expect("set brightness by id");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let frame = stream
            .frames()
            .recv_timeout(Duration::from_secs(3))
            .expect("a frame");
        if frame.meta().control(Control::Brightness) == ControlValue::Manual(39) {
            break;
        }
        assert!(Instant::now() < deadline, "the metadata never showed 39");
    }

    // A passthrough control is set and read back by id.
    stream
        .set_device_control(OSD_TEXT_MODE, OSD_DISABLED)
        .expect("set osd");
    assert_eq!(
        stream.get_device_control(OSD_TEXT_MODE).expect("read osd"),
        OSD_DISABLED
    );
    let passthrough = stream.passthrough().count();
    println!("this stream lists {} passthrough controls", passthrough);
    stream.stop().expect("the stream's thread ended");
}

/// Frames are copied out of the mapped buffers: one copy per frame, of the frame's bytes, and the
/// copied bytes equal what the mapped buffer holds. The picture is held still first (no OSD
/// counters, no movement), so the buffer's bytes are the same whenever they are read.
#[test]
fn the_mapped_copy_path_copies_each_frame_once_and_matches_the_buffer() {
    let _guard = serial();
    let Some(device) = vivid() else {
        return skip("mmap copy", "no vivid capture node on this machine");
    };
    let mut config = yuyv_config(&device).expect("vivid's webcam input lists a discrete YUYV size");
    config.copy_mapped = true;
    let (width, height) = (config.width, config.height);
    // The baseline is taken before the stream starts: the stream's whole life is measured.
    let before = copy_counters()[0];
    let (copies0, bytes0) = (before.copies(), before.bytes());
    let stream = Stream::start(&device.path, config).expect("start");
    let status = stream.status();
    println!("delivery={:?}: {}", status.delivery, status.delivery_note);
    assert_eq!(status.delivery, Delivery::Copied, "copy was forced");
    stream
        .set_device_control(OSD_TEXT_MODE, OSD_DISABLED)
        .expect("hold the picture still");
    // Frames already queued still carry the counters: drain them before the measured run.
    let settle = Instant::now() + Duration::from_millis(400);
    while Instant::now() < settle {
        let _ = stream.frames().recv_timeout(Duration::from_millis(50));
    }

    // A second, independent view of the same buffers: its mappings are read after the frames.
    let view = VideoDevice::open(&device.path).expect("second handle on the node");
    let mut mapped_buffers = Vec::new();
    for index in 0..16u32 {
        match view.map_buffer(BufType::VideoCapture, index) {
            Ok(planes) => {
                if let Some(first) = planes.into_iter().next() {
                    mapped_buffers.push(first);
                }
            }
            Err(_) => break,
        }
    }
    println!(
        "mapped {} buffers through a second handle",
        mapped_buffers.len()
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut frames = 0usize;
    let mut span = 0usize;
    let mut matched = 0usize;
    while Instant::now() < deadline {
        let Ok(frame) = stream.frames().recv_timeout(Duration::from_millis(200)) else {
            continue;
        };
        frames += 1;
        span = frame.layouts().span().expect("a span");
        let read = frame.read().expect("a copied frame can be read");
        let bytes = &read.bytes()[..span];
        // Each mapped buffer holds the same still picture: compare against any of them.
        let same = mapped_buffers
            .iter()
            .any(|m| m.as_slice().len() >= span && &m.as_slice()[..span] == bytes);
        if same {
            matched += 1;
        }
    }
    // Finishing joins the worker: every copy made is settled in the counter from here on.
    let status = stream.finish();
    let after = copy_counters()[0];
    let copies = after.copies() - copies0;
    let bytes = after.bytes() - bytes0;
    println!(
        "{width}x{height}: received={frames} sent={} span={span} bytes/frame; copies={copies} \
         bytes={bytes}; received frames matching a mapped buffer={matched}; dropped={}",
        status.frames, status.dropped
    );

    assert!(frames > 10, "frames flowed: {frames}");
    assert_eq!(
        status.dropped, 0,
        "the consumer kept up, so every frame was counted"
    );
    assert!(
        frames as u64 <= status.frames,
        "the consumer cannot receive more than were sent"
    );
    assert_eq!(copies as u64, status.frames, "one copy per frame sent");
    assert_eq!(
        bytes as u64,
        status.frames * span as u64,
        "each frame's bytes counted once"
    );
    assert_eq!(
        matched, frames,
        "every copied frame matches a mapped buffer"
    );
}

#[test]
fn a_disconnected_device_retries_with_capped_backoff_and_comes_back() {
    let _guard = serial();
    let Some(device) = vivid() else {
        return skip("device loss", "no vivid capture node on this machine");
    };
    let config = yuyv_config(&device).expect("vivid's webcam input lists a discrete YUYV size");
    // vivid's Disconnect faults the stream (QBUF fails with ENODEV) and the node opens again at
    // once, so the first retry (250 ms) succeeds. The backoff cap is not reached on this device;
    // its sequence (250 ms doubling to 5 s) is checked by the unit test `backoff_doubles...`.
    let stream = Stream::start(&device.path, config).expect("start");
    let mut frames = 0;
    let warm = Instant::now() + Duration::from_secs(2);
    while Instant::now() < warm {
        if stream
            .frames()
            .recv_timeout(Duration::from_millis(100))
            .is_ok()
        {
            frames += 1;
        }
    }
    println!("before: {frames} frames, state {:?}", stream.status().state);

    let disconnect = stream
        .passthrough()
        .find(|c| c.id == DISCONNECT)
        .map(|c| (c.name.clone(), c.device_control().kind));
    println!("passthrough Disconnect: {disconnect:?}");
    stream
        .set_device_control(DISCONNECT, 1)
        .expect("press Disconnect");

    let mut seen = Vec::new();
    let end = Instant::now() + Duration::from_secs(20);
    let mut back = false;
    while Instant::now() < end {
        let status = stream.status();
        let line = format!("{:?}", status.state);
        if seen.last() != Some(&line) {
            println!("state: {line}");
            seen.push(line);
        }
        if let State::Retrying {
            backoff, attempt, ..
        } = status.state
        {
            assert!(
                backoff <= Duration::from_secs(5),
                "backoff {backoff:?} at attempt {attempt}"
            );
        }
        if status.state == State::Streaming && status.reconnects > 0 {
            back = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut after = 0;
    let recover = Instant::now() + Duration::from_secs(3);
    while Instant::now() < recover && back {
        if stream
            .frames()
            .recv_timeout(Duration::from_millis(100))
            .is_ok()
        {
            after += 1;
        }
    }
    let status = stream.status();
    println!(
        "after: reconnects={} frames after recovery={after} state={:?} control_errors={}",
        status.reconnects, status.state, status.control_errors
    );
    stream.stop().expect("the stream's thread ended");
    assert!(
        back,
        "the stream came back to Streaming within 20 s: {seen:?}"
    );
    assert!(after > 0, "frames flowed again after the reconnect");
    assert!(
        seen.iter().any(|s| s.starts_with("Retrying")),
        "it went through Retrying: {seen:?}"
    );
}

#[test]
fn a_stream_on_a_selected_input_delivers_frames() {
    let _guard = serial();
    let Some(device) = vivid() else {
        return skip("input stream", "no vivid capture node on this machine");
    };
    // vivid lists YUYV as a stepwise range on this PC: take its smallest size.
    let code = FourCc::YUYV;
    let Some(format) = device.formats.iter().find(|f| f.code == code) else {
        return skip("input stream", "vivid lists no YUYV format");
    };
    let (width, height) = match &format.sizes {
        Sizes::Discrete(sizes) => match sizes.first() {
            Some(size) => (size.width, size.height),
            None => return skip("input stream", "vivid lists no YUYV size"),
        },
        Sizes::Stepwise(range) | Sizes::Continuous(range) => range.min,
    };
    let mut config = StreamConfig::new(code, width, height);
    config.input = Some(1);
    let stream = match Stream::start(&device.path, config) {
        Ok(stream) => stream,
        Err(e) => return skip("input stream", &format!("input 1 not selectable: {e}")),
    };
    let frame = stream
        .frames()
        .recv_timeout(Duration::from_secs(3))
        .expect("a frame on input 1");
    println!(
        "input 1 frame: {}x{}",
        frame.format().resolution.width,
        frame.format().resolution.height
    );
    assert_eq!(stream.status().state, State::Streaming);
}

/// The stream's controls are the node's own: every control as `VIDIOC_QUERYCTRL` and
/// `VIDIOC_QUERYMENU` give it on a second handle, the Styx controls in their units over the
/// driver's range, and a change another user of the node makes is read again (a control event).
#[test]
fn the_streams_controls_are_the_nodes_own_and_follow_another_users_change() {
    use styx_lemnos::v4l2::v4l2::{ControlValue as Raw, Controls, MenuValue};
    use styx_v4l2::StandardRange;

    let _guard = serial();
    let Some(device) = vivid() else {
        return skip("controls answer", "no vivid capture node on this machine");
    };
    let config = yuyv_config(&device).expect("vivid's webcam input lists a discrete YUYV size");
    let (width, height) = (config.width, config.height);
    let stream = Stream::start(&device.path, config).expect("start");
    let (generation, controls) = stream.controls();
    let other = VideoDevice::open(&device.path).expect("a second handle on the node");
    other
        .set_control(BRIGHTNESS, Raw::Integer(128))
        .expect("brightness back to its default");

    // Every control the driver describes, field for field, with its menu's labels.
    let infos = other.query_controls().expect("query the controls");
    assert_eq!(controls.devices.len(), infos.len());
    for info in &infos {
        let ours = controls
            .devices
            .iter()
            .find(|c| c.id == info.id)
            .unwrap_or_else(|| panic!("{} is listed", info.name));
        assert_eq!(
            (
                ours.name.as_str(),
                ours.min,
                ours.max,
                ours.step,
                ours.default
            ),
            (
                info.name.as_str(),
                info.minimum,
                info.maximum,
                info.step,
                info.default
            ),
            "{}",
            info.name
        );
        assert_eq!(
            (ours.read_only, ours.inactive, ours.grabbed, ours.disabled),
            (
                info.flags
                    .contains(styx_lemnos::v4l2::v4l2::ControlFlags::READ_ONLY),
                info.flags
                    .contains(styx_lemnos::v4l2::v4l2::ControlFlags::INACTIVE),
                info.flags
                    .contains(styx_lemnos::v4l2::v4l2::ControlFlags::GRABBED),
                info.flags
                    .contains(styx_lemnos::v4l2::v4l2::ControlFlags::DISABLED),
            ),
            "{}",
            info.name
        );
        if info.is_menu() {
            let labels: Vec<(i64, String)> = other
                .query_menu(info)
                .expect("query the menu")
                .into_iter()
                .map(|item| {
                    let label = match item.value {
                        MenuValue::Name(name) => name,
                        MenuValue::Integer(value) => value.to_string(),
                    };
                    (i64::from(item.index), label)
                })
                .collect();
            let ours: Vec<(i64, String)> = ours
                .menu
                .iter()
                .map(|item| (item.value, item.name.clone()))
                .collect();
            assert_eq!(ours, labels, "{}", info.name);
        }
    }

    // A standard control in its unit: brightness is 0..1000 over the driver's 0..255, its default
    // converted the same way.
    let brightness_info = infos
        .iter()
        .find(|i| i.id == BRIGHTNESS)
        .expect("brightness");
    let span = brightness_info.maximum - brightness_info.minimum;
    let normalised = |raw: i64| {
        u32::try_from(((raw - brightness_info.minimum) * 1000 + span / 2) / span).expect("u32")
    };
    let brightness = controls
        .standard
        .iter()
        .find(|c| c.control == Control::Brightness)
        .expect("brightness is a standard control here");
    assert_eq!(
        brightness.range,
        Some(StandardRange::Manual { min: 0, max: 1000 })
    );
    assert_eq!(
        brightness.default,
        Some(ControlValue::Manual(normalised(brightness_info.default)))
    );
    assert_eq!(
        brightness.step, None,
        "one driver step is 1000/255: no whole step"
    );
    // The frame rate from the intervals the format lists.
    let rate = controls
        .standard
        .iter()
        .find(|c| c.control == Control::FrameRate)
        .expect("vivid takes a frame interval");
    let intervals = other
        .frame_intervals(styx_lemnos::v4l2::FourCc::new(b"YUYV"), width, height)
        .expect("intervals");
    let styx_lemnos::v4l2::v4l2::FrameIntervals::Discrete(list) = intervals else {
        panic!("vivid's webcam lists discrete intervals")
    };
    let rates: Vec<u32> = list
        .iter()
        .map(|f| u32::try_from(u64::from(f.denominator) * 1000 / u64::from(f.numerator)).unwrap())
        .collect();
    assert_eq!(
        rate.range,
        Some(StandardRange::Manual {
            min: *rates.iter().min().unwrap(),
            max: *rates.iter().max().unwrap()
        })
    );

    // Another user of the node sets brightness: the stream reads its controls again.
    other
        .set_control(BRIGHTNESS, Raw::Integer(200))
        .expect("set brightness on the second handle");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let (now, controls) = stream.controls();
        let value = controls
            .devices
            .iter()
            .find(|c| c.id == BRIGHTNESS)
            .and_then(|c| c.value);
        if now > generation && value == Some(200) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the change on the other handle was not read (generation {now}, value {value:?})"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    other
        .set_control(BRIGHTNESS, Raw::Integer(128))
        .expect("brightness back to its default");
    stream.stop().expect("the stream's thread ended");
}

/// A consumer that keeps the newest frames, as the service's ring keeps 2, gives the oldest back
/// on its own thread a little after each new frame comes (the ring's publish). With 3 buffers the
/// driver then has none queued at the next frame unless that buffer is queued again before it:
/// the stream must not wait for the next frame to do so. On Raze #2 a USB camera with 4 buffers,
/// whose frame stays in the driver for its whole period, lost every third frame this way (30 fps
/// sent, 20.2 delivered).
#[test]
fn a_buffer_given_back_between_frames_is_queued_again_before_the_next_frame() {
    let _guard = serial();
    let Some(device) = vivid() else {
        return skip("requeue", "no vivid capture node on this machine");
    };
    let Some(mut config) = yuyv_config(&device) else {
        return skip("requeue", "vivid lists no discrete YUYV size");
    };
    config.buffers = 3;
    let stream = Stream::start(&device.path, config).expect("stream");
    if stream.status().delivery != Delivery::Dmabuf {
        return skip(
            "requeue",
            "vivid's buffers do not export: frames are copied",
        );
    }
    let mut kept = std::collections::VecDeque::new();
    let (mut first, mut last, mut gaps) = (None, 0u64, 0u64);
    for _ in 0..60 {
        let frame = stream
            .frames()
            .recv_timeout(Duration::from_secs(3))
            .expect("a frame");
        let id = frame.entry().id;
        if first.is_none() {
            first = Some(id);
        } else {
            gaps += u64::from(id != last + 1);
        }
        last = id;
        kept.push_back(frame);
        // The ring's publish, a little after the frame came: the oldest of 3 goes back.
        std::thread::sleep(Duration::from_millis(3));
        if kept.len() > 2 {
            kept.pop_front();
        }
    }
    let first = first.expect("frames");
    println!("requeue: ids {first}..={last}, {gaps} gaps");
    // A buffer queued only at the next frame loses every second or third one: 20 gaps or more. A
    // gap or two is a thread of this test held off the CPU for a frame, on a machine at load 100.
    assert!(
        gaps < 10,
        "frames {first}..={last}: {gaps} gaps for want of a queued buffer"
    );
}

/// A stream's frames carry the colour the driver declares: vivid's webcam input is set to each of
/// a camera's usual declarations, and left as it was found.
#[test]
fn frames_are_labelled_with_the_colour_the_driver_declares() {
    use styx_lemnos::v4l2::v4l2::{ControlValue as Raw, Controls};
    use {ColorRange as R, ColorSpace as C};

    /// The settings found, put back.
    struct Found(VideoDevice, Vec<(u32, i32)>);
    impl Drop for Found {
        fn drop(&mut self) {
            for &(id, value) in &self.1 {
                let _ = self.0.set_control(id, Raw::Integer(value));
            }
        }
    }

    let _guard = serial();
    let Some(device) = vivid() else {
        return skip("colour", "no vivid capture node on this machine");
    };
    let config = yuyv_config(&device).expect("vivid's webcam input lists a discrete YUYV size");
    let other = VideoDevice::open(&device.path).expect("a second handle on the node");
    let infos = other.query_controls().expect("query the controls");
    // vivid's menus: the colorspace (2 sRGB, 1 Rec. 709), the encoding (0 default, 1 BT.601,
    // 2 Rec. 709) and the quantization (0 default, 1 full, 2 limited).
    let ids = ["Colorspace", "Y'CbCr Encoding", "Quantization"].map(|name| {
        infos
            .iter()
            .find(|i| i.name == name)
            .unwrap_or_else(|| panic!("vivid has {name}"))
            .id
    });
    let found = ids.map(|id| {
        let value = other.control(id).expect("read").as_i64().expect("a menu");
        (id, i32::try_from(value).expect("a menu's index"))
    });
    let found = Found(other, found.to_vec());

    for (set, want) in [
        ([2, 0, 0], (C::Bt601, R::Limited)),
        ([1, 0, 0], (C::Bt709, R::Limited)),
        ([2, 2, 0], (C::Bt709, R::Limited)),
        ([2, 1, 1], (C::Bt601, R::Full)),
    ] {
        for (id, value) in ids.into_iter().zip(set) {
            found.0.set_control(id, Raw::Integer(value)).expect("set");
        }
        let stream = Stream::start(&device.path, config.clone()).expect("start");
        let deadline = Instant::now() + Duration::from_secs(10);
        let format = loop {
            assert!(Instant::now() < deadline, "no frame in 10 s");
            if let Ok(frame) = stream.frames().recv_timeout(Duration::from_secs(1)) {
                break *frame.format();
            }
        };
        assert_eq!((format.color, format.range), want, "declared {set:?}");
        stream.stop().expect("the stream's thread ended");
    }
}
