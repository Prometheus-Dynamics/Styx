//! A camera whose frames stop with nothing said about it comes back: the silence is recorded, and
//! the camera is opened again until frames come. Three ways to it: a daemon that answers and makes
//! no frames, a daemon that answers nothing, and a daemon that is gone (killed, so nothing was
//! written to the ring, or stopped cleanly) with a new one on its socket path. After each, the
//! service holds as many memfds and dma-bufs as on a fresh start.
//!
//! Where the daemon must be stopped or killed it is `lemnos-camera-sim` in a child process: this
//! test binary run again as its host ([`sim_host`], a no-op unless `STYX_SIM_HOST` is set). The
//! service connects through a symlink that is pointed at each new daemon's socket.
//!
//! Every wait has a deadline and fails saying what it waited for.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim};
use styx_native_run::SystemClock;
use styx_select::listing::{LibcameraLister, ListError, Listed, V4l2Lister};
use styx_service::{Config, Deps, Discard, Listers, Service};

const CAM: &str = "lemnos:cam0-sensor";
const WAIT: Duration = Duration::from_secs(30);
/// How long frames may take to resume: a silence's bound, its record, a start and the backoff.
const RESUME: Duration = Duration::from_secs(40);
const HOST_ENV: &str = "STYX_SIM_HOST";

/// The simulated daemon's host, run by the tests below as a child process. Starts the sim, says
/// its socket on stdout, and stops it cleanly when a line comes on stdin (or is killed).
#[test]
fn sim_host() {
    if std::env::var_os(HOST_ENV).is_none() {
        return;
    }
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .start()
        .expect("start simulated camera");
    println!("SOCKET {}", sim.socket().display());
    std::io::stdout().flush().expect("flush");
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    drop(sim);
    std::process::exit(0);
}

/// A daemon in a child process.
struct Daemon {
    child: Child,
    stdin: Option<ChildStdin>,
    socket: PathBuf,
    /// Where the sim keeps its socket: one that is killed leaves it behind.
    _dir: tempfile::TempDir,
}

impl Daemon {
    fn start() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("sd")
            .tempdir()
            .expect("a scratch folder");
        let mut child = Command::new(std::env::current_exe().expect("this test binary"))
            .args([
                &own_test("sim_host"),
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(HOST_ENV, "1")
            .env("TMPDIR", dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the daemon's host");
        let stdin = child.stdin.take();
        let mut out = BufReader::new(child.stdout.take().expect("its stdout"));
        let deadline = Instant::now() + WAIT;
        let socket = loop {
            let mut line = String::new();
            let n = out.read_line(&mut line).expect("read the host's stdout");
            assert!(n > 0, "the daemon's host ended before saying its socket");
            // The harness has written `test sim_host ... ` on the same line.
            if let Some((_, path)) = line.trim_end().split_once("SOCKET ") {
                break PathBuf::from(path);
            }
            assert!(
                Instant::now() < deadline,
                "waited {WAIT:?} for the daemon's socket"
            );
        };
        // The rest of its output is drained so it never blocks on a full pipe.
        std::thread::spawn(move || {
            let mut sink = String::new();
            while out.read_line(&mut sink).is_ok_and(|n| n > 0) {
                sink.clear();
            }
        });
        Self {
            child,
            stdin,
            socket,
            _dir: dir,
        }
    }

    /// Sends the daemon a signal by name (`STOP`, `CONT`).
    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .args([format!("-{name}"), self.child.id().to_string()])
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -{name}: {status}");
    }

    /// SIGKILL: the daemon writes nothing, not to its rings and not to its clients.
    fn kill(mut self) {
        self.child.kill().expect("kill the daemon");
        let _ = self.child.wait();
    }

    /// A clean stop: the sim's service stops as lemnosd's does on SIGTERM.
    fn stop(mut self) {
        let mut stdin = self.stdin.take().expect("its stdin");
        let _ = writeln!(stdin, "stop");
        drop(stdin);
        let status = self.child.wait().expect("wait for the daemon");
        assert!(status.success(), "the daemon's host stopped with {status}");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Points `link` at `target`, replacing it in one rename.
fn point(link: &Path, target: &Path) {
    let next = link.with_extension("next");
    let _ = std::fs::remove_file(&next);
    std::os::unix::fs::symlink(target, &next).expect("symlink");
    std::fs::rename(&next, link).expect("rename the symlink into place");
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

fn own_test(name: &str) -> String {
    match module_path!().split_once("::") {
        Some((_, module)) => format!("{module}::{name}"),
        None => name.to_string(),
    }
}

/// One test at a time: each counts this process's descriptors.
fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The rest of the line after `key=`: the status line ends with `last_error=`.
fn rest<'a>(line: &'a str, key: &str) -> &'a str {
    line.split_once(&format!("{key}=")).map_or("", |(_, v)| v)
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

/// This process's open fds by kind: memfds, dma-bufs, sockets, the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Fds {
    memfd: usize,
    dmabuf: usize,
    socket: usize,
    other: usize,
}

fn fds() -> Fds {
    let mut out = Fds::default();
    for entry in std::fs::read_dir("/proc/self/fd")
        .expect("/proc/self/fd")
        .flatten()
    {
        let Ok(target) = std::fs::read_link(entry.path()) else {
            continue;
        };
        let target = target.to_string_lossy();
        if target.starts_with("/memfd:") {
            out.memfd += 1;
        } else if target.starts_with("/dmabuf:") || target.contains("dmabuf") {
            out.dmabuf += 1;
        } else if target.starts_with("socket:") {
            out.socket += 1;
        } else {
            out.other += 1;
        }
    }
    out
}

struct Fixture {
    service: Service,
    control: PathBuf,
    link: PathBuf,
    dir: tempfile::TempDir,
}

impl Fixture {
    /// The service on the daemon at `socket`, with `extra` in the camera's config.
    fn start(socket: &Path, extra: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("styx-silence-")
            .tempdir()
            .expect("a scratch folder");
        let link = dir.path().join("lemnosd.sock");
        point(&link, socket);
        let text = format!(
            "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
             diagnostics_dir = \"{}\"\n\
             [camera.\"{CAM}\"]\nfps_milli = 60000\n{extra}\n",
            dir.path().display(),
            link.display(),
            dir.path().join("diagnostics").display()
        );
        let deps = Deps {
            clock: Arc::new(SystemClock::default()),
            listers: Listers {
                native: Arc::new(styx_service::Daemon::new(link.clone())),
                libcamera: Arc::new(NoLister),
                v4l2: Arc::new(NoLister),
            },
            outlets: Arc::new(Discard),
        };
        let service =
            Service::start(Config::parse(&text).expect("config"), deps).expect("start the service");
        let control = service.control_socket().to_path_buf();
        Self {
            service,
            control,
            link,
            dir,
        }
    }

    /// The silences' records, oldest first. One is written on a thread of its own, so `count` are
    /// waited for.
    fn records(&self, count: usize) -> Vec<String> {
        let deadline = Instant::now() + WAIT;
        loop {
            let mut paths: Vec<PathBuf> = std::fs::read_dir(self.dir.path().join("diagnostics"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .collect();
            paths.sort();
            let texts: Vec<String> = paths
                .iter()
                .map(|p| std::fs::read_to_string(p).expect("read a record"))
                .collect();
            // The threads come last.
            if texts.len() >= count && texts.iter().all(|t| t.contains("\nthread ")) {
                return texts;
            }
            assert!(
                Instant::now() < deadline,
                "waited {WAIT:?} for {count} records, have {paths:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Once frames flow and the camera's buffers are mapped: this process's descriptors.
    fn settled_fds(&self) -> Fds {
        std::thread::sleep(Duration::from_millis(500));
        fds()
    }

    fn line(&self) -> String {
        ask(&self.control, "list")
            .into_iter()
            .find(|l| l.split_ascii_whitespace().nth(1) == Some(CAM))
            .unwrap_or_default()
    }

    /// Waits until the camera's line satisfies `ok`, for at most `bound`.
    fn wait(&self, what: &str, bound: Duration, ok: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + bound;
        loop {
            let line = self.line();
            if ok(&line) {
                return line;
            }
            assert!(
                Instant::now() < deadline,
                "waited {bound:?} for {what}; the status line is: {line}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for `count` more frames than `from` with the camera streaming.
    fn frames_past(&self, what: &str, bound: Duration, from: u64, count: u64) -> String {
        self.wait(what, bound, |line| {
            field(line, "state") == Some("streaming")
                && field(line, "frames")
                    .and_then(|v| v.parse::<u64>().ok())
                    .is_some_and(|n| n >= from + count)
        })
    }
}

#[test]
fn a_camera_that_goes_silent_is_recorded_and_opened_again_until_its_frames_come_back() {
    if std::env::var_os(HOST_ENV).is_some() {
        return;
    }
    let _alone = alone();
    let rig = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .start()
        .expect("start simulated camera");
    let fixture = Fixture::start(rig.socket(), "");
    fixture.frames_past("the first frames", WAIT, 0, 30);
    let fresh = fixture.settled_fds();
    let starts = number(&fixture.line(), "starts");

    // The daemon answers every call and its receiver makes no frame: nothing says why.
    rig.receiver_silent(true);
    let line = fixture.wait("the first reopen", RESUME, |l| {
        rest(l, "last_error").contains("silent, reopening, attempt 1: no frame for ")
    });
    let ms: u64 = rest(&line, "last_error")
        .rsplit_once("no frame for ")
        .and_then(|(_, t)| t.strip_suffix(" ms"))
        .and_then(|t| t.parse().ok())
        .expect("the silence in ms");
    assert!(ms > 3_000, "not before its bound: {line}");
    // It stays silent: it is opened again and again, one failure each. The control socket answers
    // all the while (each of these lines is its answer).
    let line = fixture.wait("the third reopen", RESUME, |l| {
        rest(l, "last_error").contains("silent, reopening, attempt 3: ")
    });
    assert!(
        rest(&line, "health").starts_with("failed_(silent,_reopening,_attempt_3:_"),
        "{line}"
    );
    assert_eq!(number(&line, "starts"), starts, "none has started: {line}");

    // One record: the first reopen's. The others would push it out.
    let records = fixture.records(1);
    assert_eq!(records.len(), 1, "{records:?}");
    for fact in [
        CAM,
        "no frame for ",
        "last frame ",
        "buffers: ",
        "session: state Streaming",
        "frame stream: generation ",
        "daemon connection (after ",
        "daemon health (after ",
        "daemon devices (after ",
        "descriptors: ",
        "thread ",
    ] {
        assert!(records[0].contains(fact), "{fact:?} in:\n{}", records[0]);
    }
    assert!(!records[0].contains("no answer"), "{}", records[0]);

    rig.receiver_silent(false);
    let from = number(&fixture.line(), "frames");
    let line = fixture.frames_past("frames after the silence", RESUME, from, 30);
    assert_eq!(field(&line, "health"), Some("healthy"), "{line}");
    let now = fixture.settled_fds();
    assert_eq!(
        (now.memfd, now.dmabuf),
        (fresh.memfd, fresh.dmabuf),
        "after the reopens, against a fresh start: {now:?} against {fresh:?}"
    );
    println!(
        "proof: silent_ms={ms} first={fresh:?} after={now:?}\n{}",
        records[0]
    );
    fixture.service.shutdown();
}

#[test]
fn a_camera_configured_to_be_silent_is_left_as_it_is() {
    if std::env::var_os(HOST_ENV).is_some() {
        return;
    }
    let _alone = alone();
    let rig = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .start()
        .expect("start simulated camera");
    let fixture = Fixture::start(rig.socket(), "reopen_when_silent = false");
    let line = fixture.frames_past("the first frames", WAIT, 0, 30);
    let starts = number(&line, "starts");
    rig.receiver_silent(true);
    let line = fixture.wait("a silence past the bound", RESUME, |l| {
        rest(l, "last_error").starts_with("no frame for ")
    });
    std::thread::sleep(Duration::from_secs(4));
    let after = fixture.line();
    assert_eq!(number(&after, "starts"), starts, "{line}, then {after}");
    rig.receiver_silent(false);
    let from = number(&after, "frames");
    let back = fixture.frames_past("frames after the silence", WAIT, from, 30);
    assert_eq!(number(&back, "starts"), starts, "{back}");
    fixture.service.shutdown();
}

#[test]
fn a_camera_on_a_daemon_that_answers_nothing_comes_back_when_it_answers() {
    if std::env::var_os(HOST_ENV).is_some() {
        return;
    }
    let _alone = alone();
    let daemon = Daemon::start();
    let fixture = Fixture::start(&daemon.socket, "");
    fixture.frames_past("the first frames", WAIT, 0, 30);
    let fresh = fixture.settled_fds();
    let starts = number(&fixture.line(), "starts");

    daemon.signal("STOP");
    let line = fixture.wait("the reopen", RESUME, |l| {
        rest(l, "last_error").contains("silent, reopening, attempt 1: no frame for ")
    });
    assert!(
        field(&line, "health").is_some_and(|h| h.starts_with("failed")),
        "{line}"
    );
    let records = fixture.records(1);
    assert!(
        records[0].contains("daemon health (after ") && records[0].contains("no answer: "),
        "the record says the daemon did not answer:\n{}",
        records[0]
    );
    let asked = Instant::now();
    fixture.line();
    let took = asked.elapsed();
    assert!(took < Duration::from_secs(2), "the status took {took:?}");

    daemon.signal("CONT");
    let from = number(&fixture.line(), "frames");
    let line = fixture.frames_past("frames once the daemon answers", RESUME, from, 30);
    assert!(number(&line, "starts") > starts, "{line}");
    let now = fixture.settled_fds();
    assert_eq!(
        (now.memfd, now.dmabuf),
        (fresh.memfd, fresh.dmabuf),
        "after the reopen, against a fresh start: {now:?} against {fresh:?}"
    );
    println!("proof: {line}\n{}", records[0]);
    fixture.service.shutdown();
}

/// How the daemon goes away.
#[derive(Clone, Copy, Debug)]
enum Away {
    Killed,
    Stopped,
}

/// When the new daemon is at the socket's path: `ready` before the old one goes, so a lost
/// connection is made again at once, with no look at it in between; else a moment after.
fn a_camera_resumes_on_a_new_daemon_after_its_daemon_goes(away: Away, ready: bool) {
    let first = Daemon::start();
    let fixture = Fixture::start(&first.socket, "");
    let line = fixture.frames_past("the first frames", WAIT, 0, 30);
    let fresh = fixture.settled_fds();
    let before = number(&line, "frames");

    let second = Daemon::start();
    // The client makes a connection again at once when it stood a second.
    std::thread::sleep(Duration::from_millis(1_500));
    if ready {
        point(&fixture.link, &second.socket);
    }
    let gone = Instant::now();
    match away {
        Away::Killed => first.kill(),
        Away::Stopped => first.stop(),
    }
    if !ready {
        point(&fixture.link, &second.socket);
    }

    // The stream ends with the daemon's connection, so the end is known at once: the watch for
    // silence has no part in it.
    fixture.wait("the end of the stream", RESUME, |l| {
        field(l, "state") != Some("streaming") || number(l, "starts") >= 2
    });
    let known = gone.elapsed();
    let line = fixture.line();
    let from = number(&line, "frames").max(before);
    let resumed = fixture.frames_past(
        &format!("frames on the new daemon after the first was {away:?}"),
        RESUME,
        from,
        30,
    );
    assert!(
        number(&resumed, "starts") >= 2,
        "the camera was started again on the new daemon: {resumed}"
    );

    println!(
        "proof: {away:?}, the new daemon ready {ready}: the end known after {known:?}, 30 frames after {:?}",
        gone.elapsed()
    );
    assert!(
        !fixture.dir.path().join("diagnostics").exists(),
        "the end was known, not found by silence"
    );

    // The dead daemon's memory is given back: as many memfds and dma-bufs as a fresh start.
    let now = fixture.settled_fds();
    assert_eq!(
        (now.memfd, now.dmabuf, now.socket),
        (fresh.memfd, fresh.dmabuf, fresh.socket),
        "memfds, dma-bufs and sockets after the restart against a fresh start's: {now:?} against {fresh:?}"
    );

    fixture.service.shutdown();
    drop(second);
}

/// Killed, then stopped cleanly: one after the other, since both count this process's fds.
#[test]
fn a_camera_resumes_on_a_new_daemon_after_its_daemon_is_killed_or_stopped() {
    if std::env::var_os(HOST_ENV).is_some() {
        return;
    }
    let _alone = alone();
    for ready in [false, true] {
        a_camera_resumes_on_a_new_daemon_after_its_daemon_goes(Away::Killed, ready);
        a_camera_resumes_on_a_new_daemon_after_its_daemon_goes(Away::Stopped, ready);
    }
}
