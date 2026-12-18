//! Native cameras on Lemnos's simulated backend, through the real socket.
//!
//! `lemnos-camera-sim` runs `lemnosd` in this process with its simulated sensor, receiver and PiSP
//! chain. [`styx_native::discover`] lists the board's devices through `lemnos-client` and resolves
//! every sensor to its camera.

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim, SimBuilder};
use lemnos_contract_camera_sensor::LinkCheck;
use styx_lemnos::{ChainError, Client, connect};
use styx_native::{Camera, Discovery, Refusal, discover};

fn isp_names(camera: &Camera) -> Vec<&str> {
    camera.isps().iter().map(|d| d.name.as_str()).collect()
}

fn discover_on(builder: SimBuilder) -> Discovery {
    let sim = builder
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .start()
        .expect("start simulated board");
    let client: Client = connect(sim.socket(), "styx-native-test").expect("connect");
    let found = discover(&client).expect("discover");
    drop(client);
    drop(sim);
    found
}

#[test]
fn one_sensor_on_the_simulated_board_is_one_camera() {
    let found = discover_on(Sim::builder().synth(SynthSensor::default()).pisp());
    assert_eq!(found.cameras.len(), 1, "{found:?}");
    assert!(found.refused.is_empty(), "{:?}", found.refused);
    let camera = &found.cameras[0];
    assert_eq!(camera.name(), "cam0-sensor");
    assert_eq!(camera.sensor().name, "cam0-sensor");
    assert_eq!(camera.receiver().name, "cam0-receiver");
    assert_eq!(isp_names(camera), ["cam0-fe", "cam0-isp"]);
    println!(
        "one-sensor board: cameras={} refused={} camera={} receiver={} isps={:?}",
        found.cameras.len(),
        found.refused.len(),
        camera.name(),
        camera.receiver().name,
        isp_names(camera),
    );
}

#[test]
fn two_sensors_on_the_simulated_board_are_two_cameras() {
    let found = discover_on(
        Sim::builder()
            .synth(SynthSensor::default())
            .synth(SynthSensor::default())
            .pisp()
            .shared_back_end(),
    );
    let names: Vec<&str> = found.cameras.iter().map(|c| c.name()).collect();
    assert_eq!(names, ["cam0-sensor", "cam1-sensor"], "{found:?}");
    assert!(found.refused.is_empty(), "{:?}", found.refused);
    assert_eq!(found.cameras[0].receiver().name, "cam0-receiver");
    assert_eq!(isp_names(&found.cameras[0]), ["cam0-fe", "cam0-isp"]);
    assert_eq!(found.cameras[1].receiver().name, "cam1-receiver");
    assert_eq!(isp_names(&found.cameras[1]), ["cam1-fe", "cam0-isp"]);
    println!(
        "two-sensor board: cameras={} refused={} names={names:?}",
        found.cameras.len(),
        found.refused.len(),
    );
}

#[test]
fn an_unlinked_sensor_is_refused_and_the_linked_one_still_found() {
    // cam0-sensor has no link; cam1-sensor links to its receiver.
    let found = discover_on(
        Sim::builder()
            .synth(SynthSensor::default().unlinked())
            .synth(SynthSensor::default()),
    );
    let names: Vec<&str> = found.cameras.iter().map(|c| c.name()).collect();
    assert_eq!(names, ["cam1-sensor"], "{found:?}");
    assert_eq!(
        found.refused,
        [(
            "cam0-sensor".to_string(),
            Refusal::Chain(ChainError::NotLinked("cam0-sensor".into()))
        )]
    );
}

#[test]
fn a_receiver_fed_by_this_sensor_confirms_the_link() {
    let found = discover_on(
        Sim::builder().synth(
            SynthSensor::default()
                .identity("cam-a")
                .receiver_source("cam-a"),
        ),
    );
    assert!(found.refused.is_empty(), "{:?}", found.refused);
    assert_eq!(found.cameras.len(), 1);
    assert_eq!(found.cameras[0].link(), &LinkCheck::Confirmed);
    assert_eq!(found.cameras[0].identity(), Some("cam-a"));
}

#[test]
fn a_receiver_fed_by_another_sensor_refuses_the_camera_naming_both() {
    let found = discover_on(
        Sim::builder().synth(
            SynthSensor::default()
                .identity("cam-a")
                .receiver_source("cam-b"),
        ),
    );
    assert!(found.cameras.is_empty(), "{found:?}");
    let [(name, refusal)] = found.refused.as_slice() else {
        panic!("one refusal: {:?}", found.refused);
    };
    assert_eq!(name, "cam0-sensor");
    assert_eq!(
        refusal,
        &Refusal::Mismatch {
            sensor: "cam0-sensor".into(),
            identity: "cam-a".into(),
            receiver: "cam0-receiver".into(),
            source: "cam-b".into(),
        }
    );
    let text = refusal.to_string();
    assert!(text.contains("cam-a") && text.contains("cam-b"), "{text}");
}

#[test]
fn an_empty_source_is_nothing_wired_and_refuses_the_camera() {
    let found = discover_on(
        Sim::builder().synth(SynthSensor::default().identity("cam-a").receiver_source("")),
    );
    assert!(found.cameras.is_empty(), "{found:?}");
    assert_eq!(
        found.refused,
        [(
            "cam0-sensor".to_string(),
            Refusal::Unwired {
                sensor: "cam0-sensor".into(),
                receiver: "cam0-receiver".into(),
            }
        )]
    );
}

#[test]
fn a_receiver_that_cannot_say_leaves_the_boards_link_standing() {
    // The receiver cannot say what is wired (NOT_SUPPORTED), so it cannot contradict the link the
    // board states: the link stands.
    let found = discover_on(Sim::builder().synth(SynthSensor::default()));
    assert!(found.refused.is_empty(), "{:?}", found.refused);
    assert_eq!(*found.cameras[0].link(), LinkCheck::Confirmed);
}

#[test]
fn a_sensor_with_no_identity_is_unknown_and_never_a_mismatch() {
    // The sensor has no identity (NOT_SUPPORTED) and the receiver names one: still unknown, never a
    // match and never a mismatch.
    let found = discover_on(Sim::builder().synth(SynthSensor::default().receiver_source("cam-b")));
    assert!(found.refused.is_empty(), "{:?}", found.refused);
    assert!(matches!(found.cameras[0].link(), LinkCheck::Unknown(_)));
}
