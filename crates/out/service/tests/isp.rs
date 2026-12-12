//! The processed stream (`isp`) on Lemnos's simulated backend: `lemnos-camera-sim` in this
//! process with a synthetic camera and the real `pisp-be` driver over its simulated block, served
//! by the service, read on `<camera socket>.isp0.sock` by a reader in this process.
//!
//! Its own binary and one test running the cases in order: the back end's input copy counter and
//! this binary's global allocator count are process-wide. Each case has its own daemon and
//! service. The policy's clock is the test's (a manual clock), so the switch, the retry delays and
//! their cap are stepped, not waited for.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim};
use lemnos_client::{Client, RemoteCaller};
use lemnos_contract_camera_isp::{CameraIsp, IspInput, IspOutput};
use lemnos_contract_camera_receiver::BayerOrder;
use lemnos_core::Bound;
use styx_controls::{FrameMetadata, Hop, MadeBy};
use styx_format::FourCc;
use styx_native_run::Clock;
use styx_select::listing::{LibcameraLister, ListError, Listed, V4l2Lister};
use styx_service::{Config, Deps, Discard, Listers, Service, camera_socket, isp_socket};
use styx_socket::{IspActive, ReadError, Reader};

// Allocations are counted per thread, and summed for the camera's ISP thread (named
// `styx-isp:<camera>`) so its steady state can be asserted.
thread_local! {
    static ISP_THREAD: Cell<u8> = const { Cell::new(0) };
    static IN_ALLOC: Cell<bool> = const { Cell::new(false) };
}
static ISP_ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

fn on_isp_thread() -> bool {
    ISP_THREAD
        .try_with(|state| {
            if state.get() == 0 {
                // Looked up once per thread, with this counter off while it runs.
                let isp = IN_ALLOC.try_with(|busy| {
                    busy.set(true);
                    let named = std::thread::current()
                        .name()
                        .is_some_and(|n| n.starts_with("styx-isp:"));
                    busy.set(false);
                    named
                });
                state.set(if isp.unwrap_or(false) { 1 } else { 2 });
            }
            state.get() == 1
        })
        .unwrap_or(false)
}

fn count() {
    if IN_ALLOC.try_with(Cell::get).unwrap_or(true) {
        return;
    }
    if on_isp_thread() {
        ISP_ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
    }
}

struct Counting;

// SAFETY: every call forwards to the system allocator with the same arguments; the only addition
// is a count kept in const-initialised thread-locals and an atomic, which do not allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the caller upholds GlobalAlloc's contract for `layout`; forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from this allocator with `layout`; forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count();
        // SAFETY: `ptr` and `layout` are the caller's, and `new_size` is the caller's; forwarded.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const CAMERA: &str = "lemnos:cam0-sensor";
/// The paced camera's first mode: 320x40 CSI-2 RAW10.
const WIDTH: u64 = 320;
const HEIGHT: u64 = 40;
/// Bytes the back end's input pass reads and writes per frame: RAW10 rows (400 bytes) in, 16-bit
/// rows (640 bytes) out.
const READ_PER_FRAME: u64 = WIDTH * 5 / 4 * HEIGHT;
const WRITTEN_PER_FRAME: u64 = WIDTH * 2 * HEIGHT;

/// The policy's clock: moved by the test. A backoff wait returns after a short real pause.
#[derive(Default)]
struct Manual {
    now: Mutex<Duration>,
}

impl Manual {
    fn advance(&self, by: Duration) {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner) += by;
    }
}

impl Clock for Manual {
    fn now(&self) -> Duration {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait(&self, _for: Duration, _cancel: &AtomicBool) {
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[derive(Debug)]
struct Nothing;

impl V4l2Lister for Nothing {
    fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

impl LibcameraLister for Nothing {
    fn list_libcamera(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

/// One case's daemon, service and folder.
struct Rig {
    _dir: tempfile::TempDir,
    sim: Sim,
    lemnos: PathBuf,
    service: Option<Service>,
    control: PathBuf,
    socket_dir: PathBuf,
    clock: Arc<Manual>,
}

impl Rig {
    /// The rig with a receiver pool roomy enough for the ISP's share at a hand-off of 2.
    fn start(camera_keys: &str) -> Self {
        Self::start_with(camera_keys, 12)
    }

    /// The rig with `buffers` in the receiver's pool.
    fn start_with(camera_keys: &str, buffers: u32) -> Self {
        let sim = Sim::builder()
            .pace(Pace::Real)
            .memory(Memory::Memfd)
            .receiver_buffers(buffers)
            .synth(SynthSensor::default())
            .pisp()
            .start()
            .expect("start simulated camera with PiSP");
        Self::start_on(sim, camera_keys)
    }

    fn start_on(sim: Sim, camera_keys: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("styx-isp-")
            .tempdir()
            .expect("a scratch folder");
        let lemnos = sim.socket().to_path_buf();
        let socket_dir = dir.path().join("styx");
        let text = format!(
            "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\ncameras = [\"{CAMERA}\"]\nscan_ms = 100\n\
             [camera.\"{CAMERA}\"]\nwidth = 320\nheight = 40\nfps_milli = 120000\n{camera_keys}",
            socket_dir.display(),
            lemnos.display()
        );
        let clock = Arc::new(Manual::default());
        let service = Service::start(
            Config::parse(&text).expect("config"),
            Deps {
                clock: clock.clone(),
                listers: Listers {
                    native: Arc::new(styx_service::Daemon::new(lemnos.clone())),
                    libcamera: Arc::new(Nothing),
                    v4l2: Arc::new(Nothing),
                },
                outlets: Arc::new(Discard),
            },
        )
        .expect("start the service");
        let control = service.control_socket().to_path_buf();
        Self {
            _dir: dir,
            sim,
            lemnos,
            service: Some(service),
            control,
            socket_dir,
            clock,
        }
    }

    fn line(&self) -> String {
        ask(&self.control, "list")
            .into_iter()
            .find(|l| l.starts_with(&format!("camera {CAMERA} ")))
            .unwrap_or_default()
    }

    /// The camera's line and the `pisp-be-input` copy line, from one `list`.
    fn snapshot(&self) -> (String, Option<styx_service::control::CopyLine>) {
        let answer = ask(&self.control, "list");
        let line = answer
            .iter()
            .find(|l| l.starts_with(&format!("camera {CAMERA} ")))
            .cloned()
            .unwrap_or_default();
        let copy = answer
            .iter()
            .filter_map(|l| styx_service::control::parse_copy_line(l))
            .find(|c| c.site == "pisp-be-input");
        (line, copy)
    }

    fn wait_for(&self, what: &str, ok: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let line = self.line();
            if ok(&line) {
                return line;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {line}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// [`set_back_end_input`] with no job in flight. Stopping the back end drops a job posted
    /// and not yet finished; the service then waits its job timeout on its own clock, which this
    /// test moves only where it means to. So the receiver is silenced, the ISP answers every
    /// frame it was given (`isp_made`'s asked count reaches `frames`), the input is set, and the
    /// receiver makes frames again. The frames not made meanwhile are counted (`skipped`).
    fn set_back_end_input_between_jobs(
        &self,
        width: u32,
        height: u32,
    ) -> (Client, Bound<dyn CameraIsp, RemoteCaller>) {
        self.sim.receiver_silent(true);
        self.wait_for("the ISP to answer every frame", |l| {
            field(l, "isp_made")
                .and_then(|v| v.split('/').nth(1))
                .and_then(|v| v.parse::<u64>().ok())
                == Some(number(l, "frames"))
        });
        let starter = set_back_end_input(&self.lemnos, width, height);
        self.sim.receiver_silent(false);
        starter
    }

    /// As [`Self::wait_for`], moving the service's clock on by `step` between looks: for what
    /// waits on that clock (the back end's job timeout).
    fn stepping_until(&self, what: &str, step: Duration, ok: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let line = self.line();
            if ok(&line) {
                return line;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {line}"
            );
            self.clock.advance(step);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn isp_reader(&self, k: usize) -> Reader {
        let path = isp_socket(&self.socket_dir, CAMERA, k);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(stream) = UnixStream::connect(&path)
                && let Ok(reader) = Reader::connect(stream)
            {
                return reader;
            }
            assert!(Instant::now() < deadline, "no reader on {}", path.display());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn raw_reader(&self) -> Reader {
        let path = camera_socket(&self.socket_dir, CAMERA);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(stream) = UnixStream::connect(&path)
                && let Ok(reader) = Reader::connect(stream)
            {
                return reader;
            }
            assert!(Instant::now() < deadline, "no raw reader");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(service) = self.service.take() {
            service.shutdown();
        }
    }
}

fn ask(control: &Path, line: &str) -> Vec<String> {
    let mut stream = UnixStream::connect(control).expect("connect to the control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    writeln!(stream, "{line}").expect("send");
    let mut reader = BufReader::new(stream);
    let mut out = Vec::new();
    loop {
        let mut answer = String::new();
        let n = reader.read_line(&mut answer).expect("read the answer");
        assert!(n > 0, "the control socket closed before answering {line:?}");
        let answer = answer.trim_end().to_string();
        let last = answer == "ok" || answer.starts_with("err");
        out.push(answer);
        if last {
            return out;
        }
    }
}

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_ascii_whitespace()
        .find_map(|w| w.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

fn number(line: &str, key: &str) -> u64 {
    field(line, key)
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("{key} in {line}"))
}

/// One frame a reader took: its raw frame's id, what made it, and its format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Took {
    id: u64,
    made_by: MadeBy,
    code: FourCc,
    width: u32,
    height: u32,
    transfer: styx_format::Transfer,
}

/// The next frame on `reader`, waiting up to five seconds.
fn take(reader: &mut Reader) -> Result<Took, ReadError> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(frame) = reader.next_frame()? {
            let lease = frame.lease();
            let format = lease.format();
            return Ok(Took {
                id: lease.id(),
                made_by: MadeBy::of(frame.user()).expect("a metadata blob with its made-by byte"),
                code: format.code,
                width: format.resolution.width.get(),
                height: format.resolution.height.get(),
                transfer: format.transfer,
            });
        }
        assert!(Instant::now() < deadline, "no frame within 5 s");
        let _ = reader.wait(Some(Duration::from_millis(5)));
    }
}

/// Frames until `stop` says enough (at most `max`), in order.
fn take_while(reader: &mut Reader, max: usize, stop: impl Fn(&[Took]) -> bool) -> Vec<Took> {
    let mut got = Vec::new();
    while got.len() < max && !stop(&got) {
        got.push(take(reader).expect("the processed stream stays up"));
    }
    got
}

/// The raw ids missing between consecutive frames, in all.
fn missing(frames: &[Took]) -> u64 {
    frames
        .windows(2)
        .map(|w| w[1].id.saturating_sub(w[0].id + 1))
        .sum()
}

/// Frames the service and `reader` counted as not delivered, since the service started: raw ids
/// the camera's stream skipped, raw frames the ISP skipped, pictures of output `k` not published
/// for want of a buffer, and frames `reader` passed (overwritten or past its limit). A frame a
/// reader misses is one of these, however busy the machine is: a test that finds more missing
/// than this found a frame lost uncounted.
fn counted_losses(line: &str, k: usize, reader: &Reader) -> u64 {
    let dropped = field(line, "isp_dropped")
        .and_then(|v| v.split('/').nth(k))
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("isp_dropped in {line}"));
    let stats = reader.stats();
    number(line, "skipped") + number(line, "isp_skipped") + dropped + stats.skipped + stats.limited
}

/// The frames the ISP made, from `isp_made=<made>/<asked>`.
fn made(line: &str) -> u64 {
    field(line, "isp_made")
        .and_then(|v| v.split('/').next())
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("isp_made in {line}"))
}

/// The largest run of raw ids missing between consecutive frames.
fn largest_gap(frames: &[Took]) -> u64 {
    frames
        .windows(2)
        .map(|w| w[1].id.saturating_sub(w[0].id + 1))
        .max()
        .unwrap_or(0)
}

/// Opens `cam0-isp` and starts it as another client so the service's open is refused (`Busy`).
fn hold_back_end(socket: &Path) -> (Client, Bound<dyn CameraIsp, RemoteCaller>) {
    let client = Client::connect(socket, "isp-test-holder").expect("connect");
    let mut isp = client.open::<dyn CameraIsp>("cam0-isp").expect("cam0-isp");
    isp.set_input(IspInput {
        width: 320,
        height: 40,
        bit_depth: 16,
        bayer: BayerOrder::Rggb,
    })
    .expect("set_input");
    isp.set_output(
        0,
        IspOutput {
            width: 320,
            height: 40,
            fourcc: u32::from_le_bytes(*b"NV12"),
            pad_bytes: 0,
        },
    )
    .expect("set_output");
    isp.start().expect("start holder");
    (client, isp)
}

/// Restarts `cam0-isp` with a different input geometry so real `lemnos-driver-pisp` refuses jobs
/// built for `320x40` with `reason::BAD_CONFIG` (`bad-config`), or restores `320x40` so jobs
/// complete again on the same open streams. The client is handed back: the back end stops when the
/// client that started it goes away.
fn set_back_end_input(
    socket: &Path,
    width: u32,
    height: u32,
) -> (Client, Bound<dyn CameraIsp, RemoteCaller>) {
    let client = Client::connect(socket, "isp-test-input").expect("connect");
    let mut isp = client.open::<dyn CameraIsp>("cam0-isp").expect("cam0-isp");
    isp.stop().expect("stop cam0-isp");
    isp.set_input(IspInput {
        width,
        height,
        bit_depth: 16,
        bayer: BayerOrder::Rggb,
    })
    .expect("set_input");
    isp.start().expect("start cam0-isp");
    (client, isp)
}

/// Stops `cam0-isp` so posted jobs stop completing until the service reopens it.
fn stop_back_end(socket: &Path) {
    let client = Client::connect(socket, "isp-test-stop").expect("connect");
    let mut isp = client.open::<dyn CameraIsp>("cam0-isp").expect("cam0-isp");
    isp.stop().expect("stop cam0-isp");
}

#[test]
fn the_processed_stream_on_the_simulated_back_end() {
    back_end_frames_with_the_copy_counted_and_none_allocated();
    refusals_switch_to_soft_with_no_gap_and_tries_double_to_the_cap_then_switch_back();
    a_busy_back_end_starts_on_soft_and_pisp_alone_has_no_stream();
    readers_on_both_sockets_and_raw_each_keep_their_own_reserve();
    nine_buffers_run_the_isp_at_a_hand_off_of_one_and_leave_raw_readers_a_frame();
    eight_buffers_refuse_the_isp_by_name_and_the_raw_stream_runs();
    every_frame_carries_its_hop_stamps_in_order();
    the_outputs_of_one_job_share_the_entry_id();
    the_outputs_change_at_run_time_and_only_the_processed_sockets_end();
    the_soft_isp_refuses_a_size_it_does_not_make_and_nothing_changes();
    a_back_end_that_stops_answering_is_opened_again_and_makes_the_frames();
    rotation_turns_the_processed_pictures_on_both_isps();
    colour_mono_gives_neutral_chroma_with_no_reconnect();
    a_camera_nobody_reads_is_closed_and_opens_for_its_first_reader();
    an_isp1_readers_first_frame_from_a_closed_camera();
}

/// Case 17: the time an `isp1` reader waits for its first frame when it opens a closed camera
/// (`close_unread_after_ms = 500`, the simulated 320x40 sensor at 120 fps, `auto` ISP), ten opens,
/// each from the reader's connect to its first processed frame in hand. Printed for the record
/// (`--nocapture`); bounded loosely.
fn an_isp1_readers_first_frame_from_a_closed_camera() {
    let rig =
        Rig::start("isp = \"auto\"\nisp_second = \"NV12:160x20\"\nclose_unread_after_ms = 500\n");
    let idle = |l: &str| field(l, "state") == Some("idle");
    let path = isp_socket(&rig.socket_dir, CAMERA, 1);
    let mut times = Vec::new();
    for _ in 0..10 {
        rig.stepping_until("the camera to close", Duration::from_millis(100), idle);
        let asked = Instant::now();
        let mut isp1 = Reader::connect(UnixStream::connect(&path).expect("connect to isp1"))
            .expect("the isp1 reader that opened the camera is answered");
        let took = take(&mut isp1).expect("an isp1 frame");
        times.push(asked.elapsed());
        assert_eq!((took.width, took.height), (160, 20));
    }
    times.sort();
    let (median, max) = (times[times.len() / 2], times[times.len() - 1]);
    println!(
        "simulated PiSP camera, isp1 reader: first frame median {median:?}, max {max:?} of 10 opens"
    );
    assert!(max < Duration::from_secs(3), "{times:?}");
}

/// Case 16: `close_unread_after_ms`. Nobody reads the camera, so it starts closed: listed `idle`,
/// no frame made. A processed reader's first connect opens it and takes the ISP's frames; once it
/// leaves, the camera closes again after the set time on the service's clock and makes no frame.
/// A raw reader's first connect opens it again.
fn a_camera_nobody_reads_is_closed_and_opens_for_its_first_reader() {
    let rig = Rig::start("isp = \"auto\"\nclose_unread_after_ms = 500\n");
    let idle = |l: &str| field(l, "state") == Some("idle");
    let line = rig.wait_for("the unread camera to stay closed", idle);
    assert_eq!(number(&line, "frames"), 0, "{line}");
    assert_eq!(number(&line, "starts"), 0, "{line}");

    // One connect: the reader waits for the camera to open and its ISP to answer.
    let path = isp_socket(&rig.socket_dir, CAMERA, 0);
    let mut isp = Reader::connect(UnixStream::connect(&path).expect("connect to isp0"))
        .expect("the processed reader that opened the camera is answered");
    take(&mut isp).expect("a processed frame");
    let line = rig.line();
    assert_eq!(field(&line, "state"), Some("streaming"), "{line}");
    assert_eq!(number(&line, "starts"), 1, "{line}");

    // Read, it stays open however long the clock runs.
    rig.clock.advance(Duration::from_secs(5));
    take(&mut isp).expect("a processed frame after the close time");
    assert_eq!(field(&rig.line(), "state"), Some("streaming"));

    drop(isp);
    let line = rig.stepping_until("the camera to close", Duration::from_millis(100), idle);
    let frames = number(&line, "frames");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        number(&rig.line(), "frames"),
        frames,
        "a closed camera made frames"
    );

    let path = camera_socket(&rig.socket_dir, CAMERA);
    let mut raw = Reader::connect(UnixStream::connect(&path).expect("connect to the raw socket"))
        .expect("the raw reader that opened the camera is answered");
    next_raw(&mut raw);
    let line = rig.line();
    assert_eq!(field(&line, "state"), Some("streaming"), "{line}");
    assert_eq!(number(&line, "starts"), 2, "{line}");
    drop(raw);
    rig.stepping_until(
        "the camera to close again",
        Duration::from_millis(100),
        idle,
    );
}

/// Case 1: `auto` with a back end. Frames on isp0 are the back end's, in output 0's format and
/// size; the input pass is counted with the bytes it read and wrote; the ISP thread allocates
/// nothing per frame once running.
fn back_end_frames_with_the_copy_counted_and_none_allocated() {
    let rig = Rig::start("isp = \"auto\"\n");
    let line = rig.wait_for("isp=pisp", |l| field(l, "isp") == Some("pisp"));
    assert_eq!(field(&line, "isp_asked"), Some("auto"));
    assert_eq!(field(&line, "isp_form"), Some("raw10-unpack-to-bayer16"));
    assert_eq!(
        field(&line, "isp_3a"),
        Some("none"),
        "no 3A: a stated limit"
    );
    let mut reader = rig.isp_reader(0);
    let warm = take_while(&mut reader, 10, |_| false);
    assert!(warm.iter().all(|t| t.made_by == MadeBy::Pisp), "{warm:?}");
    assert!(
        warm.iter()
            .all(|t| (t.code, t.width, t.height) == (FourCc::NV12, 320, 40)),
        "output 0's format and size: {warm:?}"
    );
    let state = reader.isp();
    assert_eq!(
        state.active,
        IspActive::Pisp,
        "the state page names the ISP"
    );
    // No 3A: the back end's gamma block is its sRGB curve, and no curve is sent.
    assert!(
        warm.iter()
            .all(|t| t.transfer == styx_format::Transfer::Srgb),
        "{warm:?}"
    );
    assert_eq!(reader.tone(), None);

    // Steady state: the ISP thread's allocations over 60 frames.
    let before_alloc = ISP_ALLOCATIONS.load(Ordering::Relaxed);
    let (start, before) = rig.snapshot();
    let before = before.expect("the pisp-be-input copy line");
    let made_before = made(&start);
    let start = field(&start, "isp_published").unwrap_or("-").to_string();
    let steady = take_while(&mut reader, 60, |_| false);
    let after_alloc = ISP_ALLOCATIONS.load(Ordering::Relaxed);
    let (line, after) = rig.snapshot();
    let after = after.expect("the pisp-be-input copy line");
    let passes = after.copies - before.copies;
    let made = made(&line) - made_before;
    // A pass per frame the back end made, both read from one `list` each time: they differ only
    // by the jobs in flight at the two reads (passed in, not yet out), at most the back end's 8
    // buffers. How many frames this reader took meanwhile does not enter: a busy machine slows
    // the reader, not the counts. The bytes per pass are exact.
    assert!(
        passes.abs_diff(made) <= 8,
        "a pass per frame made: {passes} passes, {made} made"
    );
    assert_eq!(
        after.bytes - before.bytes,
        passes * WRITTEN_PER_FRAME,
        "bytes written"
    );
    assert_eq!(
        after.bytes_read.expect("bytes_read") - before.bytes_read.expect("bytes_read"),
        passes * READ_PER_FRAME,
        "bytes read"
    );
    // Every frame the reader did not get is counted (see `counted_losses`).
    let missing = missing(&steady);
    let counted = counted_losses(&line, 0, &reader);
    assert!(
        missing <= counted,
        "{missing} frames missing, {counted} counted: {:?} {line}",
        gaps(&steady)
    );
    let allocations = after_alloc - before_alloc;
    println!(
        "proof: case 1 frames={} passes={passes} made={made} missing={missing} counted={counted} \
         read/frame={READ_PER_FRAME} written/frame={WRITTEN_PER_FRAME} \
         isp_thread_allocations={allocations} published {start}->{} skipped={}",
        steady.len(),
        field(&line, "isp_published").unwrap_or("-"),
        number(&line, "isp_skipped"),
    );
    assert_eq!(allocations, 0, "the ISP thread allocates nothing per frame");
}

/// Case 3 with the switch rules: three refusals in a row switch to the soft ISP (each refused
/// frame made by the soft ISP, so the isp0 reader sees no gap from them); the back end is tried
/// after the first delay, refused tries double it to the cap, and the first completed try switches
/// back, on the same producer (the reader stays connected).
fn refusals_switch_to_soft_with_no_gap_and_tries_double_to_the_cap_then_switch_back() {
    let rig = Rig::start(
        "isp = \"auto\"\nisp_refusals = 3\nisp_retry_start_ms = 100\nisp_retry_cap_ms = 400\n",
    );
    rig.wait_for("isp=pisp", |l| field(l, "isp") == Some("pisp"));
    let mut reader = rig.isp_reader(0);
    let mut seen = take_while(&mut reader, 5, |_| false);
    assert!(seen.iter().all(|t| t.made_by == MadeBy::Pisp));

    // Change cam0-isp's configured input size to 640x40 so real lemnos-driver-pisp refuses every
    // 320x40 job with `bad-config`.
    let _wrong = rig.set_back_end_input_between_jobs(640, 40);
    // Three refused jobs, then frames on the soft ISP: the clock does not move, so no try.
    seen.extend(take_while(&mut reader, 200, |got| {
        got.iter().filter(|t| t.made_by == MadeBy::Soft).count() >= 6
    }));
    let line = rig.wait_for("the switch", |l| field(l, "isp") == Some("soft"));
    assert_eq!(number(&line, "isp_refused"), 3, "{line}");
    assert_eq!(field(&line, "isp_switches"), Some("1/0"), "{line}");
    assert!(
        field(&line, "isp_reason").is_some_and(|r| r.contains("bad-config")),
        "the reason is readable: {line}"
    );
    assert_ne!(
        field(&line, "isp_reason_at"),
        Some("-"),
        "with its time: {line}"
    );
    let page = reader.isp();
    assert_eq!(
        (page.active, page.to_soft, page.refused),
        (IspActive::Soft, 1, 3)
    );
    assert!(page.reason().contains("bad-config"), "{}", page.reason());

    // Tries: every one refused while cam0-isp still expects 640x40. The delay doubles
    // 100 -> 200 -> 400 and holds at the cap.
    let ms = Duration::from_millis;
    for (refused, (delay, label)) in (3..).zip([
        (100, "first"),
        (200, "doubled"),
        (400, "doubled to the cap"),
        (400, "held at the cap"),
    ]) {
        // Short of the delay: no try.
        rig.clock.advance(ms(delay - 1));
        seen.extend(take_while(&mut reader, 4, |_| false));
        assert_eq!(
            number(&rig.line(), "isp_refused"),
            refused,
            "{label}: no try before {delay} ms"
        );
        rig.clock.advance(ms(1));
        rig.wait_for(label, |l| number(l, "isp_refused") == refused + 1);
        seen.extend(take_while(&mut reader, 4, |_| false));
    }
    assert_eq!(
        field(&rig.line(), "isp_switches"),
        Some("1/0"),
        "tries are not switches"
    );

    // Restore cam0-isp's input to 320x40: the next try completes and the camera switches back.
    let _right = set_back_end_input(&rig.lemnos, 320, 40);
    rig.clock.advance(ms(400));
    seen.extend(take_while(&mut reader, 300, |got| {
        got.iter()
            .rev()
            .take(5)
            .filter(|t| t.made_by == MadeBy::Pisp)
            .count()
            == 5
    }));
    let line = rig.wait_for("the switch back", |l| field(l, "isp") == Some("pisp"));
    assert_eq!(field(&line, "isp_switches"), Some("1/1"), "{line}");
    assert_eq!(reader.isp().to_pisp, 1);

    // What the isp0 reader saw, in order: back end, soft (the refused frames and the delay), back
    // end, on one connection. At each switch the frames are consecutive or one apart (the rule),
    // beyond frames counted lost (`counted_losses`: a busy machine may lose one there too).
    // Anywhere, a missing frame is accounted for.
    let runs = seen
        .windows(2)
        .filter(|w| w[0].made_by != w[1].made_by)
        .count();
    assert_eq!(runs, 2, "pisp -> soft -> pisp: {:?}", made_by_runs(&seen));
    assert!(
        seen.iter()
            .all(|t| t.transfer == styx_format::Transfer::Srgb),
        "both ISPs' frames say sRGB without 3A"
    );
    let at_switch = seen
        .windows(2)
        .filter(|w| w[0].made_by != w[1].made_by)
        .map(|w| w[1].id.saturating_sub(w[0].id + 1))
        .max()
        .unwrap_or(0);
    let missing = missing(&seen);
    let line = rig.line();
    let counted = counted_losses(&line, 0, &reader);
    assert!(
        at_switch <= 1 + counted,
        "gap {at_switch} at a switch, {counted} counted: {:?} {line}",
        gaps(&seen)
    );
    assert!(
        missing <= counted,
        "{missing} frames missing, {counted} counted: {:?} {line}",
        gaps(&seen)
    );
    println!(
        "proof: case 3 frames={} runs={:?} largest_gap={} at_switch={at_switch} missing={missing} \
         reader_skipped={} gaps>1={:?} {line}",
        seen.len(),
        made_by_runs(&seen),
        largest_gap(&seen),
        reader.stats().skipped,
        gaps(&seen),
    );
}

/// Each gap larger than one frame: the frames either side, with what made them.
fn gaps(frames: &[Took]) -> Vec<(u64, &'static str, u64, &'static str)> {
    frames
        .windows(2)
        .filter(|w| w[1].id > w[0].id + 2)
        .map(|w| (w[0].id, w[0].made_by.name(), w[1].id, w[1].made_by.name()))
        .collect()
}

/// What made consecutive runs of frames, with their lengths.
fn made_by_runs(frames: &[Took]) -> Vec<(&'static str, usize)> {
    let mut runs: Vec<(&'static str, usize)> = Vec::new();
    for t in frames {
        match runs.last_mut() {
            Some((name, n)) if *name == t.made_by.name() => *n += 1,
            _ => runs.push((t.made_by.name(), 1)),
        }
    }
    runs
}

/// Case 2 and 4: a back end that is busy at open (held started by another client). With `auto` the
/// soft ISP runs from the first frame with the refusal as the reason, and once the holder stops it
/// a try opens it and the camera switches to it (the producers are made again over its buffers, so
/// the reader connects again). With `pisp` there is no processed stream: the raw socket is
/// unaffected, the camera's state says so with the reason, and the back end is tried until it
/// opens, with nothing restarted (on a Raze, 2026-12-10, it was tried once and never again).
fn a_busy_back_end_starts_on_soft_and_pisp_alone_has_no_stream() {
    {
        let sim = Sim::builder()
            .pace(Pace::Real)
            .memory(Memory::Memfd)
            .receiver_buffers(12)
            .synth(SynthSensor::default())
            .pisp()
            .start()
            .expect("start simulated camera with PiSP");
        let (holder_client, mut holder_isp) = hold_back_end(sim.socket());
        let rig = Rig::start_on(sim, "isp = \"auto\"\nisp_retry_start_ms = 100\n");
        let line = rig.wait_for("isp=soft", |l| field(l, "isp") == Some("soft"));
        assert!(
            field(&line, "isp_reason").is_some_and(|r| r != "-"),
            "the back end's refusal is the reason: {line}"
        );
        let mut reader = rig.isp_reader(0);
        let frames = take_while(&mut reader, 10, |_| false);
        assert!(
            frames.iter().all(|t| t.made_by == MadeBy::Soft),
            "{frames:?}"
        );
        holder_isp.stop().expect("release cam0-isp");
        drop((holder_isp, holder_client));
        rig.clock.advance(Duration::from_millis(100));
        let line = rig.wait_for("the back end opened", |l| field(l, "isp") == Some("pisp"));
        assert_eq!(field(&line, "isp_switches"), Some("0/1"), "{line}");
        // The pool changed: this reader's stream ends, and a new reader gets the back end's frames.
        let ended = (0..200).find_map(|_| take(&mut reader).err());
        println!("proof: case 2 the reader at the reopen saw {ended:?}");
        let mut again = rig.isp_reader(0);
        let frames = take_while(&mut again, 5, |_| false);
        assert!(
            frames.iter().all(|t| t.made_by == MadeBy::Pisp),
            "{frames:?}"
        );
    }
    {
        let sim = Sim::builder()
            .pace(Pace::Real)
            .memory(Memory::Memfd)
            .receiver_buffers(12)
            .synth(SynthSensor::default())
            .pisp()
            .start()
            .expect("start simulated camera with PiSP");
        let (holder_client, mut holder_isp) = hold_back_end(sim.socket());
        let rig = Rig::start_on(sim, "isp = \"pisp\"\n");
        let line = rig.wait_for("the reason", |l| {
            field(l, "isp_reason").is_some_and(|r| r != "-")
        });
        assert_eq!(field(&line, "isp"), Some("none"), "{line}");
        // The raw stream runs.
        let mut raw = rig.raw_reader();
        assert!(take(&mut raw).is_ok());
        let before = number(&rig.line(), "frames");
        rig.wait_for("raw frames", |l| number(l, "frames") > before + 10);
        // A reader on isp0 is closed at its handshake: nothing is published.
        let path = isp_socket(&rig.socket_dir, CAMERA, 0);
        let stream = UnixStream::connect(&path).expect("the socket exists");
        assert!(
            Reader::connect(stream).is_err(),
            "no processed stream to read"
        );
        assert_eq!(field(&rig.line(), "isp_published"), Some("0/0"));
        let line = rig.wait_for("raw-only", |l| field(l, "state") == Some("raw-only"));
        assert!(
            field(&line, "health").is_some_and(|h| h.contains("no_processed_picture")),
            "{line}"
        );
        let starts = number(&line, "starts");
        holder_isp.stop().expect("release cam0-isp");
        drop((holder_isp, holder_client));
        let line = rig.stepping_until("the pictures", Duration::from_secs(1), |l| {
            field(l, "isp") == Some("pisp") && field(l, "state") == Some("streaming")
        });
        assert_eq!(number(&line, "starts"), starts, "nothing restarted: {line}");
        let mut pictures = rig.isp_reader(0);
        assert!(take(&mut pictures).is_ok());
    }
}

/// Case 6: two readers on isp0, one on isp1 and one on raw all take frames; each producer has its
/// own pool and reserve.
fn readers_on_both_sockets_and_raw_each_keep_their_own_reserve() {
    let rig = Rig::start("isp = \"auto\"\nisp_second = \"NV12:160x20\"\n");
    rig.wait_for("isp=pisp", |l| field(l, "isp") == Some("pisp"));
    let mut a = rig.isp_reader(0);
    let mut b = rig.isp_reader(0);
    let mut second = rig.isp_reader(1);
    let mut raw = rig.raw_reader();
    for _ in 0..20 {
        let (x, y) = (take(&mut a).expect("a"), take(&mut b).expect("b"));
        assert_eq!((x.width, y.width), (320, 320));
        let s = take(&mut second).expect("isp1");
        assert_eq!((s.code, s.width, s.height), (FourCc::NV12, 160, 20));
        assert!(take(&mut raw).is_ok());
    }
    let line = rig.line();
    assert_eq!(field(&line, "isp_readers"), Some("2/1"), "{line}");
    // Each output's ring is in the status: its buffers, a reserve under them, and no reader of
    // these, which each take every frame, cut off for it.
    for key in ["isp_buffers", "isp_reserve", "isp_reserve_cuts"] {
        let value = field(&line, key).unwrap_or("-");
        assert!(
            value.split('/').all(|v| v.parse::<u64>().is_ok()),
            "{key}={value}: {line}"
        );
    }
    let per = |key| -> Vec<u64> {
        field(&line, key)
            .unwrap_or("-")
            .split('/')
            .filter_map(|v| v.parse().ok())
            .collect()
    };
    let (buffers, reserve) = (per("isp_buffers"), per("isp_reserve"));
    assert!(
        buffers.iter().zip(&reserve).all(|(b, r)| r < b),
        "reserve under buffers: {line}"
    );
    assert_eq!(per("isp_reserve_cuts"), [0, 0], "{line}");
    println!("proof: case 6 {line}");
}

/// Case 7: nine receiver buffers. The native hold keeps 5, so the ISP runs at a hand-off of 1
/// (2 raw frames), the raw producer's reserve is 7, and a raw reader may hold 1 older frame while
/// it takes the next.
fn nine_buffers_run_the_isp_at_a_hand_off_of_one_and_leave_raw_readers_a_frame() {
    let rig = Rig::start_with("isp = \"auto\"\n", 9);
    rig.wait_for("isp=pisp", |l| field(l, "isp") == Some("pisp"));
    let line = rig.wait_for("buffers=9", |l| field(l, "buffers") == Some("9"));
    assert_eq!(field(&line, "reserve"), Some("7"), "{line}");
    let mut isp = rig.isp_reader(0);
    let mut raw = rig.raw_reader();
    let held = next_raw(&mut raw);
    for _ in 0..30 {
        let newer = next_raw(&mut raw);
        assert!(newer.lease().id() > held.lease().id());
        drop(newer);
        assert_eq!(take(&mut isp).expect("isp0 keeps up").made_by, MadeBy::Pisp);
    }
    drop(held);
    let line = rig.line();
    assert_eq!(
        field(&line, "reserve_cuts"),
        Some("0"),
        "the held frame was never cut: {line}"
    );
    // The service's own Lemnos reader never found itself at its declared hold (Lemnos's `AtLimit`,
    // which only the reader counts): the hold arithmetic for 9 buffers holds with a raw reader
    // keeping a frame. The field is the one the board sheet's P4.c reads.
    assert_eq!(
        field(&line, "lemnos_at_limit"),
        Some("0"),
        "the service's reader stayed within its hold: {line}"
    );
    println!("proof: case 7 {line}");
}

/// Case 8: eight receiver buffers. The native hold keeps 5; the ISP's 2 would leave raw readers
/// nothing, so `isp` is refused by name and the raw stream runs at its own reserve.
fn eight_buffers_refuse_the_isp_by_name_and_the_raw_stream_runs() {
    let rig = Rig::start_with("isp = \"auto\"\n", 8);
    let line = rig.wait_for("isp refused", |l| {
        field(l, "isp_reason")
            .is_some_and(|r| r.starts_with("isp_refused:_the_camera's_pool_has_8_buffers"))
    });
    assert_eq!(field(&line, "isp"), Some("none"), "{line}");
    let mut raw = rig.raw_reader();
    for _ in 0..20 {
        next_raw(&mut raw);
    }
    let line = rig.line();
    assert_eq!(field(&line, "buffers"), Some("8"), "{line}");
    assert_eq!(field(&line, "reserve"), Some("5"), "{line}");
    assert_eq!(field(&line, "isp_published"), Some("0/0"), "{line}");
    println!("proof: case 8 {line}");
}

/// The next raw frame, held, waiting up to five seconds.
fn next_raw(reader: &mut Reader) -> styx_socket::Frame {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(frame) = reader.next_frame().expect("the raw stream stays up") {
            return frame;
        }
        assert!(Instant::now() < deadline, "no raw frame within 5 s");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The stamps of the steps a published frame passed from the receiver on (every hop but
/// [`Hop::Exposure`], which the rig's camera has no timing for), in order.
fn hops(frame: &styx_socket::Frame) -> [Option<u64>; 4] {
    let meta = FrameMetadata::from_bytes(frame.user()).expect("a version 3 metadata blob");
    assert_eq!(
        meta.hops.get(Hop::Exposure),
        None,
        "no timing: no exposure stamp"
    );
    [Hop::Sensor, Hop::Dequeued, Hop::IspDone, Hop::Queued].map(|hop| meta.hops.get(hop))
}

/// The next frame on `reader`, held, waiting up to five seconds.
fn next_on(reader: &mut Reader) -> styx_socket::Frame {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(frame) = reader.next_frame().expect("the stream stays up") {
            return frame;
        }
        assert!(Instant::now() < deadline, "no frame within 5 s");
        let _ = reader.wait(Some(Duration::from_millis(5)));
    }
}

/// Case 9: hop stamps (PV's per-stage latency). A raw frame carries the sensor's time, its
/// dequeue and its queueing, in that order, and no ISP stamp; a processed frame on either output,
/// of the back end or of the soft ISP, carries all four in order, its sensor and dequeue stamps
/// the raw frame's. Every stamp is on `CLOCK_MONOTONIC` and not in the future.
fn every_frame_carries_its_hop_stamps_in_order() {
    let in_order = |stamps: &[u64]| stamps.windows(2).all(|w| w[0] <= w[1]);
    for (isp, made) in [("auto", MadeBy::Pisp), ("soft", MadeBy::Soft)] {
        let rig = Rig::start(&format!("isp = \"{isp}\"\nisp_second = \"NV12:160x20\"\n"));
        let want = if made == MadeBy::Pisp { "pisp" } else { "soft" };
        rig.wait_for(want, |l| field(l, "isp") == Some(want));
        let mut raw = rig.raw_reader();
        let mut outs = [rig.isp_reader(0), rig.isp_reader(1)];
        for _ in 0..10 {
            let frame = next_on(&mut raw);
            let [sensor, dequeued, isp_done, queued] = hops(&frame);
            let now = styx_socket::clock_ns();
            let (sensor, dequeued, queued) = (
                sensor.expect("raw: the sensor's time"),
                dequeued.expect("raw: dequeued"),
                queued.expect("raw: queued"),
            );
            assert_eq!(isp_done, None, "raw: no ISP stamp");
            assert_eq!(
                sensor,
                frame.lease().timestamp_ns(),
                "raw: the frame's own time"
            );
            assert!(
                in_order(&[sensor, dequeued, queued, now]),
                "raw: {:?}",
                hops(&frame)
            );
            for (k, out) in outs.iter_mut().enumerate() {
                let frame = next_on(out);
                assert_eq!(MadeBy::of(frame.user()), Some(made), "{isp} output {k}");
                let stamps = hops(&frame);
                let all: Vec<u64> = stamps
                    .iter()
                    .map(|s| s.unwrap_or_else(|| panic!("{isp} output {k}: {stamps:?}")))
                    .collect();
                assert!(
                    in_order(&[all[0], all[1], all[2], all[3], styx_socket::clock_ns()]),
                    "{isp} output {k}: {stamps:?}"
                );
            }
        }
        println!("proof: case 9 {isp} {}", rig.line());
    }
}

/// Case 10: the outputs of one ISP job share the entry id (PV pairs pyramid levels by it). Frames
/// read from isp0 and isp1, on the back end and on the soft ISP: the ids seen on both name the
/// same job, so for each the entry time and the metadata (sensor time, hops of the raw frame) are
/// the same on both outputs; and the outputs keep in step, most ids being seen on both.
fn the_outputs_of_one_job_share_the_entry_id() {
    for (isp, want) in [("auto", "pisp"), ("soft", "soft")] {
        let rig = Rig::start(&format!("isp = \"{isp}\"\nisp_second = \"NV12:160x20\"\n"));
        rig.wait_for(want, |l| field(l, "isp") == Some(want));
        let mut first = rig.isp_reader(0);
        let mut second = rig.isp_reader(1);
        let entry = |frame: &styx_socket::Frame| {
            let meta = FrameMetadata::from_bytes(frame.user()).expect("metadata");
            let sensor = meta.hops.get(Hop::Sensor);
            let queued = meta.hops.get(Hop::Queued).expect("queued hop");
            (
                (
                    frame.lease().id(),
                    frame.lease().timestamp_ns(),
                    meta.sensor_timestamp_ns,
                    sensor,
                ),
                queued,
            )
        };
        // Output 1's picture of a job is queued before output 0's, so when output 0's comes,
        // output 1's is on its ring: read output 1 up to the same id.
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for _ in 0..30 {
            let x = entry(&next_on(&mut first));
            loop {
                let y = entry(&next_on(&mut second));
                let at_or_past = y.0.0 >= x.0.0;
                b.push(y);
                if at_or_past {
                    break;
                }
            }
            a.push(x);
        }
        let shared: Vec<_> = a
            .iter()
            .filter_map(|x| b.iter().find(|y| y.0.0 == x.0.0).map(|y| (x, y)))
            .collect();
        // An id of output 0 missing on output 1, from the first id output 1's reader (connected
        // second) took, is a picture that reader passed or output 1 did not publish, each
        // counted; a busy machine changes how many, not whether.
        let from = b.first().map_or(0, |y| y.0.0);
        let unshared = a
            .iter()
            .filter(|x| x.0.0 >= from && !b.iter().any(|y| y.0.0 == x.0.0))
            .count() as u64;
        let counted = counted_losses(&rig.line(), 1, &second);
        assert!(
            unshared <= counted,
            "{isp}: {unshared} ids of output 0 not on output 1, {counted} counted: {a:?} {b:?}"
        );
        for (x, y) in &shared {
            assert_eq!(
                x.0, y.0,
                "{isp}: id {} names one job on both outputs",
                x.0.0
            );
            assert!(
                y.1 <= x.1,
                "{isp}: id {} output 1 must be queued before output 0 (isp1={} > isp0={})",
                x.0.0,
                y.1,
                x.1
            );
        }
        println!(
            "proof: case 10 {isp}: {} of 30 ids on both outputs, each the same job, {unshared} \
             not, {counted} counted",
            shared.len()
        );
    }
}

/// Reads `reader` until its stream ends; the end must be `Reconfigured`.
fn until_reconfigured(reader: &mut Reader, which: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match reader.next_frame() {
            Ok(Some(_)) => {}
            Ok(None) => {
                let _ = reader.wait(Some(Duration::from_millis(5)));
            }
            Err(e) => {
                assert!(
                    e.is_reconfigured(),
                    "{which} ended as {e}, not reconfigured"
                );
                return;
            }
        }
        assert!(Instant::now() < deadline, "{which} did not end within 5 s");
    }
}

/// Case 11: `isp <cam> size=.. second=off` on the back end. The answer names the outputs, the
/// new generation and the 3A loop; both processed sockets end as reconfigured; a new isp0 reader
/// takes frames at the new size; the raw reader never sees an end. A second output larger than the
/// first and a format the ISP has no layout for are refused, and the outputs in force run on.
fn the_outputs_change_at_run_time_and_only_the_processed_sockets_end() {
    let rig = Rig::start("isp = \"auto\"\nisp_second = \"NV12:160x20\"\n");
    let line = rig.wait_for("isp=pisp", |l| field(l, "isp") == Some("pisp"));
    let line = if field(&line, "isp_out0") == Some("-") {
        rig.wait_for("isp_out0", |l| field(l, "isp_out0") != Some("-"))
    } else {
        line
    };
    assert_eq!(field(&line, "isp_out0"), Some("NV12:raw"), "{line}");
    assert_eq!(field(&line, "isp_out1"), Some("NV12:160x20"), "{line}");
    assert_eq!(field(&line, "isp_out_asked"), Some("no"), "{line}");
    assert_eq!(field(&line, "isp_changes"), Some("0"), "{line}");
    let mut first = rig.isp_reader(0);
    let mut second = rig.isp_reader(1);
    let mut raw = rig.raw_reader();
    for _ in 0..5 {
        assert_eq!(take(&mut first).expect("isp0").width, 320);
        take(&mut second).expect("isp1");
        next_raw(&mut raw);
    }

    // Refused: nothing changes, and the readers read on.
    let answer = ask(&rig.control, &format!("isp {CAMERA} second=NV12:640x80"));
    assert_eq!(
        answer,
        [
            "err isp: the second output (640x80) is larger than the first (320x40); nothing changed (output0=NV12:raw output1=NV12:160x20 in force)"
        ]
    );
    let answer = ask(&rig.control, &format!("isp {CAMERA} format=ZZZZ"));
    assert_eq!(answer.len(), 1, "{answer:?}");
    assert!(
        answer[0].starts_with("err isp: ")
            && answer[0]
                .ends_with("nothing changed (output0=NV12:raw output1=NV12:160x20 in force)"),
        "{answer:?}"
    );
    for _ in 0..5 {
        assert_eq!(take(&mut first).expect("isp0 after a refusal").width, 320);
        take(&mut second).expect("isp1 after a refusal");
    }
    assert_eq!(field(&rig.line(), "isp_changes"), Some("0"));

    // Changed: output 0 to half size, output 1 off.
    let answer = ask(
        &rig.control,
        &format!("isp {CAMERA} size=160x20 second=off"),
    );
    assert_eq!(answer.len(), 2, "{answer:?}");
    assert_eq!(answer[1], "ok");
    let parsed = styx_service::control::parse_isp_answer(&answer[0]).expect("an isp line");
    assert_eq!(parsed.state, "changed", "{answer:?}");
    assert_eq!(parsed.output0, "NV12:160x20");
    assert_eq!(parsed.output1, None);
    assert_eq!(parsed.generations.len(), 1, "{answer:?}");
    assert_eq!(parsed.aaa.as_deref(), Some("off"), "no 3A on this camera");
    until_reconfigured(&mut first, "isp0");
    until_reconfigured(&mut second, "isp1");
    let mut again = rig.isp_reader(0);
    for _ in 0..10 {
        let took = take(&mut again).expect("isp0 at the new size");
        assert_eq!(
            (took.code, took.width, took.height),
            (FourCc::NV12, 160, 20)
        );
        assert_eq!(took.made_by, MadeBy::Pisp, "{}", rig.line());
    }
    // The raw socket never ended: its reader takes frames on, with no gap past the change.
    let before = next_raw(&mut raw).lease().id();
    for _ in 0..10 {
        let id = next_raw(&mut raw).lease().id();
        assert!(id > before);
    }
    let line = rig.line();
    assert_eq!(field(&line, "isp"), Some("pisp"), "{line}");
    assert_eq!(field(&line, "isp_out0"), Some("NV12:160x20"), "{line}");
    assert_eq!(field(&line, "isp_out1"), Some("off"), "{line}");
    assert_eq!(field(&line, "isp_out_asked"), Some("yes"), "{line}");
    assert_eq!(field(&line, "isp_changes"), Some("1"), "{line}");
    // Asking what is in force changes nothing.
    assert_eq!(
        ask(&rig.control, &format!("isp {CAMERA} size=160x20")),
        ["unchanged output0=NV12:160x20 output1=off", "ok"]
    );
    println!("proof: case 11 {line}");
}

/// Case 12: the soft ISP alone. A size it does not make (not full or half) is refused by its own
/// check and the outputs in force run on; half size is made.
fn the_soft_isp_refuses_a_size_it_does_not_make_and_nothing_changes() {
    let rig = Rig::start("isp = \"soft\"\nisp_format = \"RGB3\"\n");
    rig.wait_for("isp=soft", |l| field(l, "isp") == Some("soft"));
    let mut first = rig.isp_reader(0);
    assert_eq!(take(&mut first).expect("isp0").width, 320);
    let answer = ask(&rig.control, &format!("isp {CAMERA} size=100x10"));
    assert_eq!(answer.len(), 1, "{answer:?}");
    assert!(
        answer[0].starts_with("err isp: soft ISP: ")
            && answer[0].ends_with("nothing changed (output0=RGB3:raw output1=off in force)"),
        "{answer:?}"
    );
    for _ in 0..5 {
        assert_eq!(take(&mut first).expect("isp0 after a refusal").width, 320);
    }
    let answer = ask(&rig.control, &format!("isp {CAMERA} size=160x20"));
    assert!(
        answer[0].starts_with("isp-changed output0=RGB3:160x20 output1=off generation="),
        "{answer:?}"
    );
    until_reconfigured(&mut first, "isp0");
    let mut again = rig.isp_reader(0);
    for _ in 0..5 {
        let took = take(&mut again).expect("isp0 at half size");
        assert_eq!(
            (took.code, took.width, took.height),
            (FourCc::new(*b"RGB3"), 160, 20)
        );
        assert_eq!(took.made_by, MadeBy::Soft);
    }
    let line = rig.line();
    assert_eq!(field(&line, "isp_changes"), Some("1"), "{line}");
    println!("proof: case 12 {line}");
}

/// Case 13: the back end stops answering (the simulated ISP's gate holds its jobs past the job
/// timeout), so it is closed and the soft ISP makes the frames. Once it answers again, the try
/// after the delay opens it again on the same lemnosd, and its jobs complete: the camera switches
/// back (TODO D10: the reopen used to lose the jobs' completions).
fn a_back_end_that_stops_answering_is_opened_again_and_makes_the_frames() {
    let rig = Rig::start(
        "isp = \"auto\"\nisp_refusals = 1\nisp_retry_start_ms = 100\nisp_retry_cap_ms = 400\n",
    );
    rig.wait_for("isp=pisp", |l| field(l, "isp") == Some("pisp"));
    let mut reader = rig.isp_reader(0);
    assert!(
        take_while(&mut reader, 5, |_| false)
            .iter()
            .all(|t| t.made_by == MadeBy::Pisp)
    );
    // Stop cam0-isp behind the service so its next posted job times out (`stalled`), closing the
    // back end and switching to the soft ISP; after the retry delay the service reopens cam0-isp
    // on the same lemnosd and switches back.
    stop_back_end(&rig.lemnos);
    // The job timeout runs on the service's clock: step it until the stalled job times out. A
    // step is half the first retry delay (100 ms), so a look comes between the switch and the
    // try after it.
    let line = rig.stepping_until("the switch to soft", Duration::from_millis(50), |l| {
        field(l, "isp") == Some("soft")
    });
    assert!(
        field(&line, "isp_reason").is_some_and(|r| r.contains("stalled")),
        "the back end stopped answering: {line}"
    );
    take_while(&mut reader, 5, |_| false);
    rig.clock.advance(Duration::from_millis(100));
    // The reopened back end has new buffers: its producers are made again, and readers connect
    // again (as at case 2's reopen).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match reader.next_frame() {
            Ok(_) => {
                assert!(Instant::now() < deadline, "isp0 was not made again");
                let _ = reader.wait(Some(Duration::from_millis(5)));
            }
            Err(e) => {
                assert!(
                    matches!(e, ReadError::Ended(_)),
                    "isp0 ended at the reopen: {e}"
                );
                break;
            }
        }
    }
    let mut reader = rig.isp_reader(0);
    let seen = take_while(&mut reader, 300, |got| {
        got.iter()
            .rev()
            .take(10)
            .filter(|t| t.made_by == MadeBy::Pisp)
            .count()
            == 10
    });
    let line = rig.wait_for("the switch back", |l| field(l, "isp") == Some("pisp"));
    assert_eq!(field(&line, "isp_switches"), Some("1/1"), "{line}");
    assert!(
        seen.iter()
            .rev()
            .take(10)
            .all(|t| t.made_by == MadeBy::Pisp),
        "the reopened back end makes the frames: {:?}",
        made_by_runs(&seen)
    );
    println!("proof: case 13 {line}");
}

/// The `control <name> ..` line of `controls <camera>`.
fn control_line(control: &Path, name: &str) -> String {
    let answer = ask(control, &format!("controls {CAMERA}"));
    let prefix = format!("control {name} ");
    answer
        .into_iter()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no {name} control"))
}

/// The `copy` line of site `site` in `list`.
fn copies_at(control: &Path, site: &str) -> u64 {
    let answer = ask(control, "list");
    let line = answer
        .iter()
        .find(|l| l.starts_with("copy ") && l.ends_with(&format!("site={site}")))
        .unwrap_or_else(|| panic!("no copy line for {site}: {answer:?}"));
    number(line, "copies")
}

/// Case 14: `set <cam> rotation <deg> 0` on the back end and on the soft ISP. The processed
/// sockets end as reconfigured and come back turned: a quarter turn swaps width and height, a half
/// keeps them; each turned picture is counted at the rotate site; the `rotation` control reads the
/// turn back; a rotation that is not a right angle is refused and changes nothing; 0 turns nothing.
fn rotation_turns_the_processed_pictures_on_both_isps() {
    for (keys, isp, made_by) in [
        (
            "isp = \"auto\"\nisp_second = \"NV12:160x20\"\n",
            "pisp",
            MadeBy::Pisp,
        ),
        ("isp = \"soft\"\n", "soft", MadeBy::Soft),
    ] {
        let rig = Rig::start(keys);
        rig.wait_for(isp, |l| field(l, "isp") == Some(isp));
        let rotation = control_line(&rig.control, "rotation");
        assert!(rotation.contains(" range=0|90|180|270 "), "{rotation}");
        assert!(rotation.ends_with(" value=0"), "{rotation}");
        let mut first = rig.isp_reader(0);
        let took = take(&mut first).expect("isp0");
        assert_eq!((took.width, took.height), (320, 40));

        assert_eq!(
            ask(&rig.control, &format!("set {CAMERA} rotation 45 0")),
            ["err rotation=45 is not 0, 90, 180 or 270"]
        );
        assert_eq!(take(&mut first).expect("isp0 after a refusal").width, 320);

        let before = copies_at(&rig.control, "styx-service: rotate");
        assert_eq!(
            ask(&rig.control, &format!("set {CAMERA} rotation 90 0")),
            ["ok"]
        );
        until_reconfigured(&mut first, "isp0");
        let mut turned = rig.isp_reader(0);
        for _ in 0..5 {
            let took = take(&mut turned).expect("isp0 turned");
            assert_eq!(
                (took.code, took.width, took.height),
                (FourCc::NV12, 40, 320)
            );
            assert_eq!(took.made_by, made_by, "{}", rig.line());
        }
        assert!(control_line(&rig.control, "rotation").ends_with(" value=90"));
        assert!(copies_at(&rig.control, "styx-service: rotate") >= before + 5);
        if isp == "pisp" {
            // Output 1 is turned too.
            let mut second = rig.isp_reader(1);
            let took = take(&mut second).expect("isp1 turned");
            assert_eq!((took.width, took.height), (20, 160));
        }

        assert_eq!(
            ask(&rig.control, &format!("set {CAMERA} rotation 180 0")),
            ["ok"]
        );
        until_reconfigured(&mut turned, "isp0");
        let mut half = rig.isp_reader(0);
        assert_eq!(take(&mut half).expect("isp0 half turned").width, 320);

        assert_eq!(
            ask(&rig.control, &format!("set {CAMERA} rotation 0 0")),
            ["ok"]
        );
        until_reconfigured(&mut half, "isp0");
        let mut plain = rig.isp_reader(0);
        take(&mut plain).expect("isp0 unturned");
        let at = copies_at(&rig.control, "styx-service: rotate");
        for _ in 0..5 {
            assert_eq!(take(&mut plain).expect("isp0 unturned").height, 40);
        }
        assert_eq!(
            copies_at(&rig.control, "styx-service: rotate"),
            at,
            "0 copies nothing"
        );
        println!("proof: case 14 {isp} {}", rig.line());
    }
}

/// Whether every chroma sample of the NV12 frame on `reader` is neutral (128, give or take one).
fn neutral_chroma(reader: &mut Reader) -> bool {
    let frame = next_on(reader);
    let lease = frame.lease();
    let read = lease.read().expect("a readable frame");
    let format = lease.format();
    let (w, h) = (
        format.resolution.width.get() as usize,
        format.resolution.height.get() as usize,
    );
    let uv = read.plane(1).expect("NV12's chroma plane");
    (0..h / 2).all(|row| {
        uv.row_bytes(row, w)
            .expect("a chroma row")
            .iter()
            .all(|&c| c.abs_diff(128) <= 1)
    })
}

/// Case 15: `set <cam> colour mono 0` on the soft ISP. From a later frame every chroma sample is
/// neutral, on the same reader (no reconnect); `colour` reads the choice back; `colour` again
/// gives colour back; another word is refused.
fn colour_mono_gives_neutral_chroma_with_no_reconnect() {
    let rig = Rig::start("isp = \"soft\"\n");
    rig.wait_for("isp=soft", |l| field(l, "isp") == Some("soft"));
    assert!(control_line(&rig.control, "colour").ends_with(" value=colour"));
    let mut reader = rig.isp_reader(0);
    assert!(
        (0..10).any(|_| !neutral_chroma(&mut reader)),
        "the synthetic picture has colour to take away"
    );
    assert_eq!(
        ask(&rig.control, &format!("set {CAMERA} colour sepia 0")),
        ["err colour takes colour or mono"]
    );
    assert_eq!(
        ask(&rig.control, &format!("set {CAMERA} colour mono 0")),
        ["ok"]
    );
    assert!(control_line(&rig.control, "colour").ends_with(" value=mono"));
    assert!(
        (0..30).any(|_| neutral_chroma(&mut reader)),
        "no neutral picture within 30 frames of mono"
    );
    for _ in 0..5 {
        assert!(neutral_chroma(&mut reader), "a colour picture after mono");
    }
    assert_eq!(
        ask(&rig.control, &format!("set {CAMERA} colour colour 0")),
        ["ok"]
    );
    assert!(
        (0..30).any(|_| !neutral_chroma(&mut reader)),
        "no colour picture within 30 frames of colour"
    );
    println!("proof: case 15 {}", rig.line());
}
