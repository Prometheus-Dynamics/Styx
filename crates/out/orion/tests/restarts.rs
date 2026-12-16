//! Every `styx.<camera>` action answers again after any one program it needs is restarted: the
//! daemon (lemnosd, here its simulator), styx-service, the bridge, Orion's node logic, and all of
//! Orion. Each is killed (`SIGKILL`), not asked to stop, and a new one is started in its place.
//!
//! Orion is the real one, its comm core and node logic, in this process. The daemon and the
//! service are this test binary run again as their hosts ([`daemon_host`], [`service_host`],
//! no-ops unless [`HOST_ENV`] is set), and the bridge is its own program. Each finds the one it
//! needs through a symlink, pointed at the new one.
//!
//! The actions are called as a person calls one, `styx.<camera>.<verb>` on the resource
//! `styx.<camera>`: the form Orion's `orion action run … --resource` sends.

#![cfg(all(target_os = "linux", feature = "control"))]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim};
use orion::actions::{ActionCall, Finished, Outcome, Target};
use orion::provider::ResourceState;
use orion::{Address, Orion};
use orion_comm_app::{CommCore, CommSettings};
use orion_config::Source;
use orion_node_app::{Node, NodeSettings};
use styx_native_run::SystemClock;
use styx_orion::control::{ControlsReply, ListReply, camera_resource_name, code};
use styx_select::listing::{LibcameraLister, ListError, Listed, V4l2Lister};
use styx_service::{Config, Deps, Discard, Listers, Service};
use tokio::sync::oneshot;

const CAMERA: &str = "lemnos:cam0-sensor";
/// How long anything may take to work again.
const WAIT: Duration = Duration::from_secs(30);
/// What a host is to run: the daemon's scratch folder, or the service's config.
const HOST_ENV: &str = "STYX_RESTARTS_HOST";

/// The simulated daemon, in a child process.
#[test]
fn daemon_host() {
    if std::env::var_os(HOST_ENV).is_none() {
        return;
    }
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .start()
        .expect("start simulated camera");
    say(sim.socket());
    drop(sim);
    std::process::exit(0);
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

/// styx-service, in a child process.
#[test]
fn service_host() {
    let Some(dir) = std::env::var_os(HOST_ENV).map(PathBuf::from) else {
        return;
    };
    let daemon = dir.join("lemnosd.sock");
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"{CAMERA}\"]\nfps_milli = 60000\n",
        dir.join("styx").display(),
        daemon.display(),
    );
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(SystemClock::default()),
            listers: Listers {
                native: Arc::new(styx_service::Daemon::new(daemon)),
                libcamera: Arc::new(NoLister),
                v4l2: Arc::new(NoLister),
            },
            outlets: Arc::new(Discard),
        },
    )
    .expect("start styx-service");
    say(service.control_socket());
    service.shutdown();
    std::process::exit(0);
}

/// A host says its socket, then waits for its stdin to end.
fn say(socket: &Path) {
    println!("SOCKET {}", socket.display());
    std::io::stdout().flush().expect("flush");
    let _ = std::io::stdin().read_line(&mut String::new());
}

/// A program in a child process, killed when dropped.
struct Program {
    child: Child,
    _stdin: Option<ChildStdin>,
    /// What a killed one leaves behind is in here.
    _dir: tempfile::TempDir,
}

impl Program {
    /// Runs `host`, one of the tests above, and gives the socket it says.
    fn host(host: &str, what: &Path) -> (Self, PathBuf) {
        let dir = scratch();
        let mut child = Command::new(std::env::current_exe().expect("this test binary"))
            .args([&format!("restarts::{host}"), "--exact", "--nocapture"])
            .env(HOST_ENV, what)
            .env("TMPDIR", dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start a host");
        let stdin = child.stdin.take();
        let mut out = BufReader::new(child.stdout.take().expect("its stdout"));
        let socket = loop {
            let mut line = String::new();
            let n = out.read_line(&mut line).expect("read the host's stdout");
            assert!(n > 0, "{host} ended before saying its socket");
            // The harness has written `test … ` on the same line.
            if let Some((_, path)) = line.trim_end().split_once("SOCKET ") {
                break PathBuf::from(path);
            }
        };
        // The rest is drained, so it never blocks on a full pipe.
        std::thread::spawn(move || {
            let mut sink = String::new();
            while out.read_line(&mut sink).is_ok_and(|n| n > 0) {
                sink.clear();
            }
        });
        let program = Self {
            child,
            _stdin: stdin,
            _dir: dir,
        };
        (program, socket)
    }

    fn bridge(dir: &Path) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_styx-orion-bridge"))
            .arg("--control-socket")
            .arg(dir.join("styx/control.sock"))
            .arg("--orion")
            .arg(format!("unix:{}", dir.join("orion.sock").display()))
            .env_remove("STATE_DIRECTORY")
            .spawn()
            .expect("start the bridge");
        Self {
            child,
            _stdin: None,
            _dir: scratch(),
        }
    }
}

impl Drop for Program {
    /// `SIGKILL`: it says nothing to anyone.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("sr")
        .tempdir()
        .expect("a scratch folder")
}

/// Points `link` at `target`, replacing it in one rename.
fn point(link: &Path, target: &Path) {
    let next = link.with_extension("next");
    let _ = std::fs::remove_file(&next);
    std::os::unix::fs::symlink(target, &next).expect("symlink");
    std::fs::rename(&next, link).expect("rename the symlink into place");
}

/// A part of Orion on a thread of its own, until it is dropped.
struct Part {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Part {
    fn run<F: Future<Output = ()>>(
        run: impl FnOnce(oneshot::Receiver<()>) -> F + Send + 'static,
    ) -> Self {
        let (stop, stopped) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            tokio::task::LocalSet::new().block_on(&runtime, run(stopped));
        });
        Self {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        let _ = self.stop.take().map(|stop| stop.send(()));
        let _ = self.thread.take().map(JoinHandle::join);
    }
}

/// Orion on a board: the comm core and node logic, as their own programs are, on a socket in a
/// folder of their own.
struct Board {
    node: Option<Part>,
    _comm: Part,
    settings: NodeSettings,
    dir: tempfile::TempDir,
}

impl Board {
    fn start() -> Self {
        use std::os::unix::fs::MetadataExt;
        let dir = scratch();
        let path = dir.path().display();
        let uid = std::fs::metadata(dir.path()).expect("the folder").uid();
        let text = format!(
            "node.name = board\nsocket = {path}/o.sock\nsocket.node_uids = {uid}\n\
             state.dir = {path}/state\nkeys.dir = {path}/keys\nfiles.dir = {path}/files\n"
        );
        let source = || Source::parse(&text, Vec::new()).expect("orion.conf");
        let comm = CommSettings::from_source_with_view(&mut source(), &dir.path().join("security"))
            .expect("the comm core's settings");
        let mut settings = NodeSettings::from_source(&mut source()).expect("node logic's settings");
        settings.config = comm.config.clone();
        let (tell, up) = mpsc::channel();
        let comm = Part::run(move |stopped| async move {
            let core = CommCore::start(comm).await.expect("the comm core starts");
            let _ = tell.send(());
            let _ = stopped.await;
            drop(core);
        });
        up.recv().expect("the comm core starts");
        let mut board = Self {
            node: None,
            _comm: comm,
            settings,
            dir,
        };
        board.start_node();
        board
    }

    fn start_node(&mut self) {
        let settings = self.settings.clone();
        self.node = Some(Part::run(|stopped| async move {
            let mut node = Node::load(settings).expect("node logic starts");
            node.run(async {
                let _ = stopped.await;
            })
            .await;
        }));
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("o.sock")
    }
}

/// A caller of actions, who connects again when Orion goes.
struct Caller {
    link: PathBuf,
    orion: Option<Orion>,
}

impl Caller {
    fn orion(&mut self) -> Result<&Orion, String> {
        if self.orion.is_none() {
            let orion = Orion::connect(&Address::Local(self.link.clone()), "caller")
                .map_err(|e| e.to_string())?;
            self.orion = Some(orion);
        }
        Ok(self.orion.as_ref().expect("connected"))
    }

    /// Runs `name` on `target`; what went wrong otherwise.
    fn run(&mut self, name: &str, target: Option<Target>) -> Result<Finished, String> {
        let orion = self.orion()?;
        let target = target.unwrap_or_else(|| Target::Node(orion.welcomed().node));
        let ended = orion
            .run(&ActionCall {
                name,
                target,
                args: b"{}",
                deadline_ms: 5_000,
                detached: false,
            })
            .map_err(|e| e.to_string())
            .and_then(|mut run| {
                run.finish(Duration::from_secs(8))
                    .map_err(|e| e.to_string())
            });
        if ended.is_err() {
            self.orion = None;
        }
        ended
    }

    /// Runs the camera's `verb` on its resource.
    fn camera(&mut self, verb: &str) -> Result<Finished, String> {
        let resource = camera_resource_name(CAMERA);
        let target = Target::Resource(resource.parse().expect("a resource name"));
        self.run(&format!("{resource}.{verb}"), Some(target))
    }

    /// The camera's resource: its state and the actions it offers.
    fn resource(&mut self) -> Result<(ResourceState, Vec<String>), String> {
        let found = self.orion()?.resources("styx.");
        let found = match found {
            Ok(found) => found,
            Err(e) => {
                self.orion = None;
                return Err(e.to_string());
            }
        };
        found
            .into_iter()
            .find(|r| r.name == camera_resource_name(CAMERA))
            .map(|r| (r.state, r.actions))
            .ok_or_else(|| "no such resource".to_string())
    }

    /// Whether everything works: the camera streams, its resource is ready and offers its
    /// actions, and one of them, called on the resource, answers for the camera.
    fn works(&mut self) -> Result<(), String> {
        let list = self.run("styx.list", None)?;
        let reply: ListReply = serde_json::from_slice(&list.output)
            .map_err(|_| format!("styx.list: {:?} {}", list.outcome, list.detail))?;
        let state = reply
            .cameras
            .iter()
            .find(|c| c.id == CAMERA)
            .and_then(|c| c.state.clone());
        if state.as_deref() != Some("streaming") {
            return Err(format!("the camera is {state:?}"));
        }
        let (state, actions) = self.resource()?;
        if state != ResourceState::Ready {
            return Err(format!("its resource is {state:?}"));
        }
        for verb in ["controls", "set_control", "switch_mode", "record.status"] {
            let name = format!("{}.{verb}", camera_resource_name(CAMERA));
            if !actions.contains(&name) {
                return Err(format!("its resource does not offer {name}: {actions:?}"));
            }
        }
        let controls = self.camera("controls")?;
        let reply: ControlsReply = serde_json::from_slice(&controls.output)
            .map_err(|_| format!("controls: {:?} {}", controls.outcome, controls.detail))?;
        if reply.standard.is_empty() {
            return Err("no controls".to_string());
        }
        // One that only the resource's own registration answers.
        let modes = self.camera("modes")?;
        (modes.outcome == Outcome::Succeeded)
            .then_some(())
            .ok_or_else(|| format!("modes: {:?} {}", modes.outcome, modes.detail))
    }

    /// Waits until everything works after `what`, saying how long it took.
    fn works_after(&mut self, what: &str) {
        let began = Instant::now();
        let mut said = Vec::<String>::new();
        loop {
            match self.works() {
                Ok(()) => break,
                Err(why) => {
                    if said.last() != Some(&why) {
                        said.push(why);
                    }
                }
            }
            assert!(
                began.elapsed() < WAIT,
                "not working {WAIT:?} after {what}: {said:#?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        println!("proof: {what}: {:?}; until then {said:?}", began.elapsed());
    }
}

#[test]
fn a_cameras_actions_answer_again_after_each_program_is_restarted() {
    if std::env::var_os(HOST_ENV).is_some() {
        return;
    }
    let dir = scratch();
    let (lemnosd_link, orion_link) = (
        dir.path().join("lemnosd.sock"),
        dir.path().join("orion.sock"),
    );

    let mut board = Board::start();
    point(&orion_link, &board.socket());
    let (mut daemon, socket) = Program::host("daemon_host", dir.path());
    point(&lemnosd_link, &socket);
    let (mut service, _) = Program::host("service_host", dir.path());
    let mut bridge = Program::bridge(dir.path());
    let mut caller = Caller {
        link: orion_link.clone(),
        orion: None,
    };
    caller.works_after("the first start");

    // Each killed, the next started, and the first gone before anything is asked.
    drop(daemon);
    let (next, socket) = Program::host("daemon_host", dir.path());
    daemon = next;
    point(&lemnosd_link, &socket);
    // The camera reads streaming until it knows its daemon is gone.
    std::thread::sleep(Duration::from_secs(3));
    caller.works_after("a new lemnosd");

    drop(service);
    service = Program::host("service_host", dir.path()).0;
    caller.works_after("a new styx-service");

    drop(bridge);
    bridge = Program::bridge(dir.path());
    caller.works_after("a new bridge");

    board.node = None;
    board.start_node();
    caller.works_after("new node logic");

    drop(board);
    board = Board::start();
    point(&orion_link, &board.socket());
    caller.works_after("a new Orion");

    // A board's own start: everything at once, the bridge first.
    drop((bridge, service, daemon, board));
    bridge = Program::bridge(dir.path());
    board = Board::start();
    point(&orion_link, &board.socket());
    let (next, socket) = Program::host("daemon_host", dir.path());
    daemon = next;
    point(&lemnosd_link, &socket);
    service = Program::host("service_host", dir.path()).0;
    caller.works_after("all of them");

    drop((bridge, service, daemon, board));
}

/// While styx-service is gone the camera's resource does not read ready, and its actions say
/// what is wrong: they are there and refused, not missing.
#[test]
fn a_camera_whose_service_is_gone_says_so() {
    if std::env::var_os(HOST_ENV).is_some() {
        return;
    }
    let dir = scratch();
    let board = Board::start();
    point(&dir.path().join("orion.sock"), &board.socket());
    let (daemon, socket) = Program::host("daemon_host", dir.path());
    point(&dir.path().join("lemnosd.sock"), &socket);
    let service = Program::host("service_host", dir.path()).0;
    let bridge = Program::bridge(dir.path());
    let mut caller = Caller {
        link: dir.path().join("orion.sock"),
        orion: None,
    };
    caller.works_after("the first start");

    drop(service);
    let answer = caller.camera("controls").expect("an answer");
    assert_eq!(answer.outcome, Outcome::Failed, "{}", answer.detail);
    assert!(
        [code::UNREACHABLE, code::SERVICE, code::STOPPED].contains(&answer.code),
        "{answer:?}"
    );
    let gone = Instant::now();
    loop {
        let (state, actions) = caller.resource().expect("the resource");
        assert!(!actions.is_empty(), "its actions are still there");
        if state == ResourceState::Failed {
            break;
        }
        assert!(
            gone.elapsed() < WAIT,
            "the resource still reads {state:?} {WAIT:?} after its service was killed"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    println!(
        "proof: the resource reads failed after {:?}",
        gone.elapsed()
    );

    // Long enough away that the bridge tries its socket less often.
    std::thread::sleep(Duration::from_secs(8));
    let service = Program::host("service_host", dir.path()).0;
    caller.works_after("the service's return");
    drop((bridge, service, daemon, board));
}
