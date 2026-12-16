//! What the Orion tests share: an in-process comm core (Orion's broker on a Unix socket, as
//! styx-orion's tests start it), a 1280 x 800 NV12 source and a preview of it to 640 wide.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use orion::Address;
use orion_broker::{Broker, BrokerConfig};
use orion_server::{Admits, Comm, Limits as CommLimits, Policy, Security};
use orion_unix::UnixCarrier;
use styx_preview::{FrameMeta, OrionTarget, Preview, PreviewConfig};
use styx_socket::{Frame, Producer, Reader};

use super::{connect, next_frame, now_ns, publish, source};

pub const WIDTH: u32 = 1280;
pub const HEIGHT: u32 = 800;
pub const META: FrameMeta = FrameMeta {
    delivered_fps_milli: 59_940,
    exposure_us: 2_500,
    gain_milli: 1_250,
};

/// The comm core on `socket`, until `stop` is sent.
pub fn comm_core(socket: PathBuf) -> (mpsc::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
    let (ready, started) = mpsc::channel();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        tokio::task::LocalSet::new().block_on(&runtime, async move {
            let comm = Comm::new(
                "board".parse().expect("name"),
                Security::Off,
                None,
                CommLimits::default(),
            );
            let anyone = Policy::new(Admits::ANYONE).without_grant();
            let config = BrokerConfig {
                declare: anyone,
                subscribe: anyone,
                ..BrokerConfig::default()
            };
            comm.add_service(Broker::new("board".parse().expect("name"), config));
            let unix = UnixCarrier::bind(&socket, Some(0o600), &[]).expect("socket");
            tokio::task::spawn_local({
                let comm = comm.clone();
                async move { comm.serve(unix).await }
            });
            ready.send(()).expect("ready");
            let _ = stopped.await;
        });
    });
    (started, stop)
}

/// Waits until `done` holds, for at most a minute: a guard against a hang, not a tolerance.
pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// A 1280 x 800 NV12 source, a reader of it, and a preview to 640 wide on the topic `topic`.
pub fn setup(
    socket: &Path,
    topic: &str,
    max_bytes: usize,
) -> (Producer, Reader, Preview<(), Frame>) {
    let mut producer = source(WIDTH, HEIGHT, 4);
    let reader = connect(&mut producer);
    let config = PreviewConfig::new(WIDTH, HEIGHT)
        .max_fps(1000.0)
        .quality(60)
        .scale_width(640);
    let preview = Preview::orion(
        config,
        OrionTarget {
            address: Address::Local(socket.to_path_buf()),
            program: "camera".into(),
            topic: topic.into(),
            max_bytes,
        },
    )
    .expect("preview");
    (producer, reader, preview)
}

/// Publishes one source frame and offers it with [`META`].
pub fn feed(producer: &mut Producer, reader: &mut Reader, preview: &Preview<(), Frame>, id: u64) {
    assert!(
        publish(producer, WIDTH, HEIGHT, id, now_ns()),
        "a free source buffer"
    );
    let frame = next_frame(reader);
    let share = frame.lease().share();
    preview.offer_held_meta(frame, &share, META);
}
