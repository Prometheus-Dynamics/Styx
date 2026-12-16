//! A producer killed outright (SIGKILL: no destructor, no end written to its ring). Its readers
//! get the frames published before the kill, then the end, as from a clean stop; one asleep on
//! its doorbell, which nobody will ring again, wakes for it.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use shm_ring::SampleTime;
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, packed_layouts};
use styx_socket::{Limits, Producer, ProducerConfig, ReadError, Reader, StreamEnd};

const CHILD_SOCKET: &str = "STYX_SOCKET_TEST_KILLED_PRODUCER";
const FRAMES: u64 = 3;
/// How soon a reader must know.
const PROMPT: Duration = Duration::from_secs(3);

/// The child process: a producer that takes one reader, publishes [`FRAMES`] frames and waits to
/// be killed. It does nothing unless the parent started it with a socket path in the environment.
#[test]
#[ignore = "a child role: its parent test runs it, with --ignored"]
fn killed_producer_child() {
    let Some(path) = std::env::var_os(CHILD_SOCKET) else {
        return;
    };
    let listener = UnixListener::bind(path).expect("bind");
    println!("READY");
    let mut producer: Producer<()> = Producer::new(ProducerConfig {
        payload: 256,
        buffers: 8,
        history: 8,
    })
    .expect("producer");
    let (stream, _) = listener.accept().expect("accept");
    producer
        .accept(stream, Limits::default())
        .expect("handshake");
    let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(16, 16).expect("a size"));
    let layouts = packed_layouts(FourCc::GREY, 16, 16, None, None).expect("layouts");
    for id in 1..=FRAMES {
        let entry = FrameEntry::new(id, SampleTime::now().as_nanos(), format, layouts);
        let lease = producer.begin(entry).expect("a buffer is free");
        producer.publish(lease).expect("publish");
    }
    println!("SENT");
    std::io::stdout().flush().expect("flush");
    let mut word = String::new();
    let _ = std::io::stdin().read_line(&mut word);
}

/// Starts the producer and attaches a reader to it, once it has published.
fn start() -> (tempfile::TempDir, Child, Reader) {
    let dir = tempfile::Builder::new()
        .prefix("styx-sock-")
        .tempdir()
        .expect("a scratch folder");
    let path = dir.path().join("killed.sock");
    let (_, module) = module_path!().split_once("::").expect("a module of all.rs");
    let mut child = Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "--ignored",
            &format!("{module}::killed_producer_child"),
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_SOCKET, &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("producer process");
    let mut out = BufReader::new(child.stdout.take().expect("child stdout"));
    let mut until = |word: &str| {
        let mut line = String::new();
        while !line.contains(word) {
            line.clear();
            assert_ne!(out.read_line(&mut line).expect("child output"), 0, "ended");
        }
    };
    until("READY");
    let reader = Reader::connect(UnixStream::connect(&path).expect("connect")).expect("handshake");
    until("SENT");
    (dir, child, reader)
}

fn kill(child: &mut Child) {
    child.kill().expect("kill the producer");
    child.wait().expect("reap it");
}

/// A reader that polls, as a graph's source does: the frames, then the end.
#[test]
fn a_killed_producers_reader_gets_its_frames_then_the_end() {
    let (_dir, mut child, mut reader) = start();
    kill(&mut child);
    let killed = Instant::now();
    let mut ids = Vec::new();
    let end = loop {
        match reader.next_frame() {
            Ok(Some(frame)) => ids.push(frame.lease().id()),
            Ok(None) => {
                assert!(killed.elapsed() < PROMPT, "no end in {PROMPT:?}");
                reader.wait(Some(Duration::from_millis(16))).expect("wait");
            }
            Err(end) => break end,
        }
    };
    assert_eq!(end, ReadError::Ended(StreamEnd::Closed));
    // The reader attached before or while they were published: it has the newest, whatever else.
    assert_eq!(ids.last(), Some(&FRAMES), "{ids:?}");
    assert_eq!(reader.next_frame().err(), Some(end), "sticky");
}

/// A reader asleep with no time limit is woken, and told.
#[test]
fn a_reader_asleep_when_its_producer_is_killed_wakes() {
    let (_dir, mut child, mut reader) = start();
    while let Some(frame) = reader.latest().expect("it runs") {
        drop(frame);
    }
    let (done, woke) = std::sync::mpsc::channel();
    let sleeper = std::thread::spawn(move || {
        let end = loop {
            reader.wait(None).expect("wait");
            match reader.next_frame() {
                Ok(_) => {}
                Err(end) => break end,
            }
        };
        let _ = done.send(end);
    });
    std::thread::sleep(Duration::from_millis(100));
    kill(&mut child);
    let end = woke.recv_timeout(PROMPT).expect("woken by the kill");
    assert_eq!(end, ReadError::Ended(StreamEnd::Closed));
    sleeper.join().expect("the sleeper");
}
