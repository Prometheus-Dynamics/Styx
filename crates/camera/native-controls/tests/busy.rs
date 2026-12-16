//! Transient `Status::BUSY` from a sensor (for example during a non-blocking reset settle or
//! before the first frame start is counted) defers control posts without dropping them or faulting
//! the stream.

use crate::common::{START, Sensor, code_for_milli, code_for_us, mode, update};

use lemnos_core::Status;
use styx_controls::Control;
use styx_native_controls::{Error, NativeControls};

#[test]
fn a_busy_post_due_during_request_keeps_controls_pending_and_posts_next_frame() {
    let m = mode(2, 1, 2);
    let mut sensor = Sensor::new(&m);
    let mut controls = NativeControls::new(&m, START).expect("new");
    controls.prepare(&mut sensor).expect("prepare");

    sensor.frame = 0;
    controls.frame_start(&mut sensor, 0).expect("frame 0");

    // Sensor enters a transient reset/settle window and answers BUSY to posts.
    sensor.busy = true;
    let want_exp = 12_000;
    let want_gain = 2_000;
    controls
        .request(
            &mut sensor,
            &[
                update(Control::Exposure, want_exp, 0),
                update(Control::Gain, want_gain, 0),
            ],
        )
        .expect("BUSY during request defers cleanly instead of erroring");
    assert!(sensor.posts.is_empty(), "nothing posted while BUSY");

    // Still BUSY on frame 1: frame_start must not fault or drop the deferred controls.
    sensor.frame = 1;
    controls
        .frame_start(&mut sensor, 1)
        .expect("frame 1 while BUSY");
    assert!(sensor.posts.is_empty(), "still nothing posted while BUSY");

    // Settle finishes before frame 2: both deferred controls post and land.
    sensor.busy = false;
    sensor.frame = 2;
    controls
        .frame_start(&mut sensor, 2)
        .expect("frame 2 after BUSY clears");
    assert_eq!(
        sensor.posts.len(),
        2,
        "exposure (delay 2) and gain (delay 1) both posted once BUSY cleared: {:?}",
        sensor.posts
    );
    assert_eq!(sensor.exposure_at(4), code_for_us(want_exp as u64) as u32);
    assert_eq!(sensor.gain_at(3), code_for_milli(want_gain as u64) as u32);
}

#[test]
fn a_busy_post_due_during_frame_start_defers_remaining_lanes_without_duplicating_sent_ones() {
    let m = mode(2, 1, 2);
    let mut sensor = Sensor::new(&m);
    sensor.frame_posts = false;
    let mut controls = NativeControls::new(&m, START).expect("new");
    controls.prepare(&mut sensor).expect("prepare");

    sensor.frame = 0;
    controls.frame_start(&mut sensor, 0).expect("frame 0");

    // Schedule exposure (delay 2 -> post in frame 3) and gain (delay 1 -> post in frame 3) so
    // both become due in frame 3, in two separate posts because their delays differ.
    let want_exp = 14_000;
    let want_gain = 2_500;
    controls
        .request(
            &mut sensor,
            &[
                update(Control::Exposure, want_exp, 5),
                update(Control::Gain, want_gain, 4),
            ],
        )
        .expect("schedule");
    assert!(sensor.posts.is_empty());

    for f in 1..=2 {
        sensor.frame = f;
        controls.frame_start(&mut sensor, f).expect("frame");
    }

    // Allow the first due group (exposure) to succeed, then return BUSY on the second (gain).
    sensor.busy_after_posts = Some(1);
    sensor.frame = 3;
    controls
        .frame_start(&mut sensor, 3)
        .expect("partial BUSY on frame 3 defers gain without faulting");
    assert_eq!(sensor.posts, vec![(3, 5)], "exposure posted once");
    assert_eq!(
        sensor.exposure_at(5),
        code_for_us(want_exp as u64) as u32,
        "exposure landed on frame 5"
    );
    assert_eq!(
        sensor.gain_at(4),
        code_for_milli(START.gain_milli as u64) as u32,
        "gain not yet posted"
    );

    // BUSY clears on frame 4: gain posts now, and exposure is NOT duplicated.
    sensor.busy_after_posts = None;
    sensor.frame = 4;
    controls
        .frame_start(&mut sensor, 4)
        .expect("frame 4 posts deferred gain");
    assert_eq!(
        sensor.posts,
        vec![(3, 5), (4, 4)],
        "exposure was not duplicated; gain posted on frame 4"
    );
    assert_eq!(
        sensor.gain_at(5),
        code_for_milli(want_gain as u64) as u32,
        "deferred gain landed at frame 4 + delay 1"
    );
}

#[test]
fn a_busy_post_values_fallback_defers_and_posts_next_frame() {
    let m = mode(2, 1, 2);
    let mut sensor = Sensor::new(&m);
    sensor.refuse_landings = true;
    let mut controls = NativeControls::new(&m, START).expect("new");
    controls.prepare(&mut sensor).expect("prepare");

    sensor.frame = 0;
    controls.frame_start(&mut sensor, 0).expect("frame 0");

    sensor.busy = true;
    let want_exp = 11_000;
    controls
        .request(&mut sensor, &[update(Control::Exposure, want_exp, 0)])
        .expect("BUSY on fallback post_values defers cleanly");
    assert!(sensor.posts.is_empty());

    sensor.busy = false;
    sensor.frame = 1;
    controls
        .frame_start(&mut sensor, 1)
        .expect("frame 1 posts deferred exposure");
    assert_eq!(sensor.posts.len(), 1);
    assert_eq!(sensor.exposure_at(3), code_for_us(want_exp as u64) as u32);
}

#[test]
fn a_busy_in_force_keeps_last_known_report_without_faulting() {
    let m = mode(2, 1, 2);
    let mut sensor = Sensor::new(&m);
    let mut controls = NativeControls::new(&m, START).expect("new");
    controls.prepare(&mut sensor).expect("prepare");

    sensor.frame = 0;
    controls.frame_start(&mut sensor, 0).expect("frame 0");
    let before = controls.exposure_report();
    assert!(before.applied_us.is_some());

    sensor.busy_in_force = true;
    sensor.frame = 1;
    controls
        .frame_start(&mut sensor, 1)
        .expect("BUSY in_force does not fault");
    assert_eq!(controls.exposure_report(), before);
}

#[test]
fn a_busy_prepare_leaves_controls_ready_to_retry() {
    let m = mode(2, 1, 2);
    let mut sensor = Sensor::new(&m);
    let mut controls = NativeControls::new(&m, START).expect("new");

    sensor.busy = true;
    assert_eq!(
        controls.prepare(&mut sensor),
        Err(Error::Sensor(Status::BUSY))
    );
    assert!(sensor.exposure.is_empty());

    sensor.busy = false;
    controls
        .prepare(&mut sensor)
        .expect("retry prepare succeeds once BUSY clears");
    assert_eq!(
        sensor.exposure_at(0),
        code_for_us(START.exposure_us as u64) as u32
    );
}
