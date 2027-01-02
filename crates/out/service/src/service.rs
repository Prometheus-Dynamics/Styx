//! The service: the scan that lists cameras and starts their workers, the workers, and the
//! control socket, run together until [`Service::shutdown`] (or drop).

use std::fmt;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use styx_native_run::Backoff;
use styx_select::listing::{LibcameraLister, ListError, Listed, NativeLister, V4l2Lister};
use styx_select::{Backend, Config as SelectConfig};
use styx_socket::{HANDSHAKE_TIMEOUT, Limits};

use crate::access::{self, Access};
use crate::config::{CameraConfig, Config, ConfigError};
use crate::isp::IspSocket;
use crate::outlet::Outlets;
use crate::slot::{CameraStatus, Command, Publish, Slot};

/// The three backends' listers. The binary passes the real ones; tests pass simulated ones.
pub struct Listers {
    pub native: Arc<dyn NativeLister + Send + Sync>,
    pub libcamera: Arc<dyn LibcameraLister + Send + Sync>,
    pub v4l2: Arc<dyn V4l2Lister + Send + Sync>,
}

impl fmt::Debug for Listers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Listers").finish_non_exhaustive()
    }
}

/// What a service runs on.
pub struct Deps {
    /// Time for the backoff waits. The real one waits; a test one records the waits.
    pub clock: Arc<dyn styx_native_run::Clock + Send + Sync>,
    pub listers: Listers,
    pub outlets: Arc<dyn Outlets>,
}

impl fmt::Debug for Deps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Deps")
            .field("listers", &self.listers)
            .finish_non_exhaustive()
    }
}

/// Sorted slot registry keyed by camera id, avoiding `BTreeMap<String, Arc<Slot>>` bloat.
#[derive(Default)]
pub(crate) struct SlotMap(Vec<(String, Arc<Slot>)>);

impl SlotMap {
    pub(crate) fn get(&self, id: &str) -> Option<&Arc<Slot>> {
        self.0
            .binary_search_by(|(k, _)| k.as_str().cmp(id))
            .ok()
            .map(|i| &self.0[i].1)
    }

    pub(crate) fn contains_key(&self, id: &str) -> bool {
        self.0
            .binary_search_by(|(k, _)| k.as_str().cmp(id))
            .is_ok()
    }

    pub(crate) fn insert(&mut self, id: String, slot: Arc<Slot>) {
        match self.0.binary_search_by(|(k, _)| k.as_str().cmp(&id)) {
            Ok(i) => self.0[i].1 = slot,
            Err(i) => self.0.insert(i, (id, slot)),
        }
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &Arc<Slot>> {
        self.0.iter().map(|(_, v)| v)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}

/// State every thread of the service reads.
pub(crate) struct Shared {
    pub(crate) shutdown: AtomicBool,
    pub(crate) clock: Arc<dyn styx_native_run::Clock + Send + Sync>,
    pub(crate) backoff: Backoff,
    pub(crate) auto_off: Option<NonZeroU32>,
    pub(crate) lemnos_socket: Option<PathBuf>,
    pub(crate) outlets: Arc<dyn Outlets>,
    pub(crate) config: Config,
    /// The group and modes every socket and socket directory gets.
    pub(crate) access: Access,
    /// The accounts that may change cameras (see `claims`); `None`: whoever may connect.
    pub(crate) control_users: Option<Vec<u32>>,
    pub(crate) control_socket: PathBuf,
    pub(crate) slots: Mutex<SlotMap>,
    /// The last scan's errors, one line for the status. Empty when the scan worked.
    pub(crate) scan_errors: Mutex<String>,
    pub(crate) scan_wake: Mutex<()>,
    pub(crate) scan_cv: Condvar,
    pub(crate) workers: Mutex<Vec<JoinHandle<()>>>,
    /// Shared PiSP back-end hub: alternates back-end jobs fairly across cameras sharing one device.
    pub(crate) back_ends: Arc<crate::be_hub::BackEndHub>,
    /// Shared Vulkan context for `styx-gpu` (probed lazily at most once per service).
    #[cfg(feature = "gpu-isp")]
    pub(crate) gpu_context: std::sync::OnceLock<Result<styx_gpu::GpuContext, String>>,
    /// Optional GPU lease hook (for example, an adapter around Lemnos `gpu-lease/1`).
    #[cfg(feature = "gpu-isp")]
    pub(crate) gpu_lease: Mutex<Option<Arc<dyn styx_gpu::GpuLease>>>,
    /// How long a control connection may sit idle, in milliseconds ([`crate::control::IDLE`]
    /// unless a test shortened it with [`Service::set_control_idle`]).
    pub(crate) control_idle_ms: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why the service could not start.
#[derive(Debug)]
pub enum Error {
    Config(ConfigError),
    /// The control socket could not be made.
    Socket(std::io::Error),
    /// The socket directory or a thread could not be made.
    Io(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Config(e) => write!(f, "{e}"),
            Error::Socket(e) => write!(f, "control socket: {e}"),
            Error::Io(e) => write!(f, "service: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// A running service. Dropping it shuts it down.
pub struct Service {
    shared: Arc<Shared>,
    socket: PathBuf,
    supervisor: Option<JoinHandle<()>>,
    server: Option<JoinHandle<()>>,
    journal: Option<JoinHandle<()>>,
}

impl fmt::Debug for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Service")
            .field("control_socket", &self.socket)
            .finish_non_exhaustive()
    }
}

impl Service {
    /// Starts the service: checks the config, binds the control socket, and starts the scan (the
    /// first scan runs at once) and the control server. Cameras named in the config get a worker
    /// at once, even before any backend lists them.
    pub fn start(config: Config, deps: Deps) -> Result<Self, Error> {
        config.check().map_err(Error::Config)?;
        let backoff = config
            .backoff()
            .map_err(|e| Error::Config(ConfigError::Backoff(e)))?;
        let access = Access::resolve(&config).map_err(Error::Config)?;
        let control_users = crate::claims::resolve(&config).map_err(Error::Config)?;
        access::make_dir(&config.socket_dir, &access).map_err(Error::Io)?;
        let socket = config.control_socket();
        let _ = std::fs::remove_file(&socket);
        // Bound with the configured group and mode before it is reachable (see `access`).
        let listener = access::bind(&socket, &access).map_err(Error::Socket)?;
        listener.set_nonblocking(true).map_err(Error::Socket)?;

        // The back ends' job timeout runs on the service's clock, as its retry waits do: a test
        // steps it, so a busy machine never makes a simulated back end's job late.
        #[cfg(feature = "pisp")]
        let job_clock = {
            let clock = Arc::clone(&deps.clock);
            let now: styx_pisp::live::JobClock = Arc::new(move || clock.now());
            now
        };
        #[cfg(not(feature = "pisp"))]
        let job_clock = ();
        let shared = Arc::new(Shared {
            shutdown: AtomicBool::new(false),
            clock: deps.clock,
            backoff,
            auto_off: config.auto_off_after,
            lemnos_socket: config.lemnos_socket.clone(),
            outlets: deps.outlets,
            config: config.clone(),
            access,
            control_users,
            control_socket: socket.clone(),
            slots: Mutex::new(SlotMap::default()),
            scan_errors: Mutex::new(String::new()),
            scan_wake: Mutex::new(()),
            scan_cv: Condvar::new(),
            workers: Mutex::new(Vec::new()),
            back_ends: Arc::new(crate::be_hub::BackEndHub::new(job_clock)),
            #[cfg(feature = "gpu-isp")]
            gpu_context: std::sync::OnceLock::new(),
            #[cfg(feature = "gpu-isp")]
            gpu_lease: Mutex::new(
                config
                    .lemnos_socket
                    .as_deref()
                    .and_then(|s| LemnosGpuLease::connect(s, "styx-service-gpu-lease"))
                    .map(|l| Arc::new(l) as Arc<dyn styx_gpu::GpuLease>),
            ),
            control_idle_ms: AtomicU64::new(crate::control::IDLE.as_millis() as u64),
        });
        for id in &config.cameras {
            ensure_slot(&shared, id).map_err(Error::Io)?;
        }
        // A recording served as a camera is never listed by a hardware scan: create its slot when
        // its source path is present on disk (cameras explicitly listed in `config.cameras` above
        // always get a slot). A configured replay whose source path does not exist yet is omitted
        // from `list` / `styx.list` until it appears on disk (picked up by `scan()`).
        for (id, settings) in &config.camera {
            if let Some(path) = &settings.replay
                && path.exists()
            {
                ensure_slot(&shared, id).map_err(Error::Io)?;
            }
        }

        let scan_shared = Arc::clone(&shared);
        let listers = deps.listers;
        let supervisor = std::thread::Builder::new()
            .name("styx-scan".to_string())
            .spawn(move || supervise(&scan_shared, &listers))
            .map_err(Error::Io)?;
        // The journal: every camera's state, health and faults as lines on stderr, read from
        // their status on a thread of its own (no frame path, no scan, no control client).
        let journal_shared = Arc::clone(&shared);
        let journal = std::thread::Builder::new()
            .name("styx-journal".to_string())
            .spawn(move || crate::journal::watch(&journal_shared))
            .map_err(Error::Io)?;
        let server_shared = Arc::clone(&shared);
        let server = std::thread::Builder::new()
            .name("styx-control".to_string())
            .spawn(move || crate::control::serve(&listener, &server_shared))
            .map_err(Error::Io)?;
        Ok(Self {
            shared,
            socket,
            supervisor: Some(supervisor),
            server: Some(server),
            journal: Some(journal),
        })
    }

    /// Test only: how long a control connection may sit idle before the service hangs up
    /// (2 s otherwise). For a test of the hang-up that should not wait 2 s; it applies to
    /// connections accepted after the call.
    /// What the control socket answers `line` from the account `uid` with. For tests: only root
    /// claims a camera.
    #[doc(hidden)]
    pub fn ask_as(&self, uid: u32, line: &str) -> Vec<String> {
        let caller = crate::claims::Caller { uid, connection: 0 };
        crate::control::dispatch(line, &self.shared, caller)
    }

    #[doc(hidden)]
    pub fn set_control_idle(&self, idle: Duration) {
        let ms = u64::try_from(idle.as_millis()).unwrap_or(u64::MAX).max(1);
        self.shared.control_idle_ms.store(ms, Ordering::Relaxed);
    }

    /// Sets (or clears) the [`styx_gpu::GpuLease`] consulted before and released after each GPU
    /// ISP frame (for example, an adapter around Lemnos `gpu-lease/1`). Takes effect for camera
    /// ISP attempts opened after this call.
    #[cfg(feature = "gpu-isp")]
    pub fn set_gpu_lease(&self, lease: Option<Arc<dyn styx_gpu::GpuLease>>) {
        *lock(&self.shared.gpu_lease) = lease;
    }

    /// Connects the default [`LemnosGpuLease`] to a `gpu-lease/1` device on `lemnos_socket` when
    /// present (no-op if no socket is configured or no `gpu-lease/1` device is listed).
    #[cfg(feature = "gpu-isp")]
    pub fn attach_default_gpu_lease(&self) -> bool {
        let Some(socket) = self.shared.lemnos_socket.as_deref() else {
            return false;
        };
        if let Some(lease) = LemnosGpuLease::connect(socket, "styx-service-gpu-lease") {
            self.set_gpu_lease(Some(Arc::new(lease)));
            true
        } else {
            false
        }
    }

    /// The control socket's path.
    pub fn control_socket(&self) -> &Path {
        &self.socket
    }

    /// Every camera the service knows, sorted by id.
    pub fn statuses(&self) -> Vec<CameraStatus> {
        lock(&self.shared.slots)
            .values()
            .map(|s| s.snapshot())
            .collect()
    }

    /// The last scan's errors, empty when the scan worked.
    pub fn scan_errors(&self) -> String {
        lock(&self.shared.scan_errors).clone()
    }

    /// Stops every thread and returns once they have ended, or after [`JOIN_WAIT`] with a journal
    /// line for each one still running (held in a call to a device or a service). Cameras are
    /// stopped as their threads end; their devices are released.
    pub fn shutdown(mut self) {
        self.stop_threads();
    }

    fn stop_threads(&mut self) {
        self.shared.shutdown.store(true, Ordering::Release);
        self.shared.scan_cv.notify_all();
        for slot in lock(&self.shared.slots).values() {
            slot.wake.store(true, Ordering::Release);
        }
        let mut handles: Vec<_> = [
            self.supervisor.take(),
            self.server.take(),
            self.journal.take(),
        ]
        .into_iter()
        .flatten()
        .collect();
        handles.append(&mut lock(&self.shared.workers));
        for left in join_all(handles, JOIN_WAIT) {
            crate::journal::line(&format!(
                "stopping: thread {left} has not ended in {} ms: left running",
                JOIN_WAIT.as_millis()
            ));
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop_threads();
    }
}

/// How long a shutdown waits for the service's threads, all of them together: past the 5 s one
/// call to lemnosd may take.
const JOIN_WAIT: Duration = Duration::from_secs(10);

/// Joins `handles`, waiting `wait` in all; the names of the threads that had not ended by then,
/// which run on.
fn join_all(handles: Vec<JoinHandle<()>>, wait: Duration) -> Vec<String> {
    let until = Instant::now() + wait;
    let mut left = Vec::new();
    for handle in handles {
        while !handle.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        if handle.is_finished() {
            let _ = handle.join();
        } else {
            left.push(handle.thread().name().unwrap_or("unnamed").to_string());
        }
    }
    left
}

/// The scan: list, choose, start workers, and wait for the next scan.
fn supervise(shared: &Arc<Shared>, listers: &Listers) {
    while !shared.shutdown.load(Ordering::Acquire) {
        scan(shared, listers);
        let guard = lock(&shared.scan_wake);
        let _ = shared
            .scan_cv
            .wait_timeout(guard, Duration::from_millis(shared.config.scan_ms.max(1)));
    }
}

/// Lists the configured backends (`Config::listed`) and applies the chooser's plan to the slots.
/// A backend that is not listed is not asked: its lister does not run.
fn scan(shared: &Arc<Shared>, listers: &Listers) {
    let mut errors: Vec<String> = Vec::new();
    let mut failed = [false; 3];
    let listed = shared.config.listed();
    let native = if listed.native {
        list(&mut errors, &mut failed[0], || listers.native.list_native())
    } else {
        Vec::new()
    };
    let libcamera = if listed.libcamera {
        list(&mut errors, &mut failed[1], || {
            listers.libcamera.list_libcamera()
        })
    } else {
        Vec::new()
    };
    let v4l2 = if listed.v4l2 {
        list(&mut errors, &mut failed[2], || listers.v4l2.list_v4l2())
    } else {
        Vec::new()
    };

    let present = |name: &str| {
        native
            .iter()
            .chain(&libcamera)
            .chain(&v4l2)
            .any(|item| item.anchors.iter().any(|a| a.is_named(name)))
    };
    let config = &shared.config;
    let select_config = SelectConfig {
        force: config.force.map(|f| f.backend()),
        per_camera: config
            .camera
            .iter()
            .filter(|(name, _)| present(name))
            .filter_map(|(name, c)| c.force.map(|f| (name.clone(), f.backend())))
            .collect(),
        virtual_nodes: config
            .virtual_nodes
            .iter()
            .filter(|name| present(name))
            .cloned()
            .collect(),
    };
    match styx_select::plan(native, libcamera, v4l2, &select_config) {
        Ok(mut plan) => {
            let mut listed: Vec<String> = Vec::new();
            for selected in &mut plan.cameras {
                selected.id = config.served_as(selected).to_string();
            }
            for selected in &plan.cameras {
                if !config.cameras.is_empty() && !config.cameras.contains(&selected.id) {
                    continue;
                }
                // A recording served under this name is not the device a scan lists.
                if replayed(config, &selected.id) {
                    continue;
                }
                if ensure_slot(shared, &selected.id).is_err() {
                    errors.push(format!("camera {}: no worker thread", selected.id));
                    continue;
                }
                if let Some(slot) = lock(&shared.slots).get(&selected.id).cloned() {
                    slot.set_selection(Some(selected));
                }
                listed.push(selected.id.clone());
            }
            // A camera no scan lists is absent, unless its backend could not list at all this
            // time: then the last selection stands, and the attempt reports the backend's error.
            for slot in lock(&shared.slots).values() {
                if listed.contains(&slot.id) || slot.settings.replay.is_some() {
                    continue;
                }
                let keep = slot
                    .selected()
                    .is_some_and(|s| failed[backend_index(s.owner)]);
                if !keep {
                    slot.set_selection(None);
                    // The config names one camera twice: it is served under one of its names.
                    if let Some(served) = plan.cameras.iter().find(|c| c.is_named(&slot.id)) {
                        slot.note_error(format!("this camera is served as {}", served.id));
                    }
                }
            }
        }
        Err(e) => errors.push(e.to_string()),
    }
    // Discover configured replay cameras whose source path appeared on disk after startup.
    for (id, settings) in &config.camera {
        let Some(path) = &settings.replay else {
            continue;
        };
        if lock(&shared.slots).contains_key(id) {
            continue;
        }
        if path.exists() && ensure_slot(shared, id).is_err() {
            errors.push(format!("camera {id}: no worker thread"));
        }
    }
    *lock(&shared.scan_errors) = errors.join("; ");
}

/// Whether camera `id` is a recording the config serves (`replay`).
fn replayed(config: &Config, id: &str) -> bool {
    config.camera.get(id).is_some_and(|c| c.replay.is_some())
}

fn backend_index(backend: Backend) -> usize {
    match backend {
        Backend::Native => 0,
        Backend::Libcamera => 1,
        Backend::V4l2 => 2,
    }
}

fn list(
    errors: &mut Vec<String>,
    failed: &mut bool,
    f: impl FnOnce() -> Result<Vec<Listed>, ListError>,
) -> Vec<Listed> {
    match f() {
        Ok(items) => items,
        Err(e) => {
            errors.push(e.to_string());
            *failed = true;
            Vec::new()
        }
    }
}

/// The slot for `id`, made with its worker thread the first time.
fn ensure_slot(shared: &Arc<Shared>, id: &str) -> std::io::Result<Arc<Slot>> {
    let mut slots = lock(&shared.slots);
    if let Some(slot) = slots.get(id) {
        return Ok(Arc::clone(slot));
    }
    let (tx, rx): (mpsc::Sender<Command>, Receiver<Command>) = mpsc::channel();
    let settings: CameraConfig = shared.config.camera_settings(id);
    let slot = Arc::new(Slot::new(id.to_string(), settings, tx));
    let socket_path = camera_socket(&shared.config.socket_dir, id);
    // Made before the camera can start, so one that says it is publishing has its socket. One
    // that cannot be made now is tried again on its thread.
    let made = listen(&socket_path, shared).ok();
    if made.is_some() {
        slot.set_socket(Some(socket_path.clone()), Publish::Waiting);
    }
    let socket_slot = Arc::clone(&slot);
    let socket_shared = Arc::clone(shared);
    let socket_tx = slot.commands.clone();
    let socket_handle = std::thread::Builder::new()
        .name(format!("styx-socket:{id}"))
        .spawn(move || {
            serve_camera_socket(made, &socket_path, &socket_slot, &socket_tx, &socket_shared);
        })?;
    // A processed stream's sockets, when the config asks for one (`isp`): output 0, and output 1
    // with `isp_second`.
    let outputs = match slot.settings.isp_plan() {
        Ok(Some(plan)) => 1 + usize::from(plan.output1.is_some()),
        _ => 0,
    };
    let mut isp_handles = Vec::new();
    for k in 0..outputs {
        let path = isp_socket(&shared.config.socket_dir, id, k);
        let isp_slot = Arc::clone(&slot);
        let isp_shared = Arc::clone(shared);
        isp_handles.push(
            std::thread::Builder::new()
                .name(format!("styx-isp{k}-socket:{id}"))
                .spawn(move || serve_isp_socket(&path, &isp_slot, k, &isp_shared))?,
        );
    }
    let worker_slot = Arc::clone(&slot);
    let worker_shared = Arc::clone(shared);
    let handle = std::thread::Builder::new()
        .name(format!("styx-camera:{id}"))
        .spawn(move || crate::worker::run(&worker_slot, &rx, &worker_shared))?;
    let mut workers = lock(&shared.workers);
    workers.push(socket_handle);
    workers.extend(isp_handles);
    workers.push(handle);
    drop(workers);
    slots.insert(id.to_string(), Arc::clone(&slot));
    Ok(slot)
}

/// A camera's socket for readers in other processes: `<socket_dir>/cameras/<name>-<hash>.sock`.
/// The name is the camera's id with every byte that is not a letter, digit, `-` or `_` made `_`
/// (and cut to 40 bytes); the hash is FNV-1a of the whole id, so two ids never share a path. It
/// depends only on the id, so a camera that leaves and returns keeps its path.
pub fn camera_socket(socket_dir: &Path, id: &str) -> PathBuf {
    let mut name: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    name.truncate(40);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    socket_dir
        .join("cameras")
        .join(format!("{name}-{hash:016x}.sock"))
}

/// Processed socket `k` of a camera (see `isp`): the camera's socket path with `.isp<k>.sock` in
/// place of `.sock`.
pub fn isp_socket(socket_dir: &Path, id: &str, k: usize) -> PathBuf {
    camera_socket(socket_dir, id).with_extension(format!("isp{k}.sock"))
}

/// Accepts readers on a camera's socket until shutdown. Each reader's handshake runs here, on the
/// socket's thread, never on the camera's: the camera's worker only makes the plan and attaches
/// the finished reader, both quick. A reader that does not answer within the handshake timeout is
/// dropped; a reader that connects while the camera is not publishing is closed, and connects
/// again. One handshake runs at a time per camera, so a stuck reader delays only the readers
/// behind it on this camera's socket.
/// Makes the camera socket at `path`: its directory, the socket with the configured access, and
/// a listener that can be polled.
fn listen(path: &Path, shared: &Shared) -> Result<std::os::unix::net::UnixListener, String> {
    if let Some(dir) = path.parent() {
        access::make_dir(dir, &shared.access).map_err(|e| format!("socket directory: {e}"))?;
    }
    let _ = std::fs::remove_file(path);
    let listener = access::bind(path, &shared.access)
        .map_err(|e| format!("socket {}: {e}", path.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("socket: cannot poll: {e}"))?;
    Ok(listener)
}

fn serve_camera_socket(
    made: Option<std::os::unix::net::UnixListener>,
    path: &Path,
    slot: &Slot,
    tx: &mpsc::Sender<Command>,
    shared: &Shared,
) {
    let listener = match made {
        Some(listener) => listener,
        None => {
            let Some(listener) = bind_retrying(path, shared, |why| {
                slot.set_socket(None, Publish::NotPublishable(why));
            }) else {
                return;
            };
            slot.set_socket(Some(path.to_path_buf()), Publish::Waiting);
            listener
        }
    };
    accept_readers(
        &listener,
        shared,
        |reply| {
            slot.reader_asked();
            tx.send(Command::Handshake(reply)).is_ok()
        },
        |planned, accepted| tx.send(Command::Attach(planned, accepted)).is_ok(),
    );
    let _ = std::fs::remove_file(path);
}

/// Accepts readers on processed socket `k` of a camera (see `isp`) until shutdown, as
/// [`serve_camera_socket`] does for the raw one. A reader that connects while no ISP thread runs
/// is closed, except during a mode switch when the new ISP thread is about to attach.
fn serve_isp_socket(path: &Path, slot: &Slot, k: usize, shared: &Shared) {
    let Some(listener) = bind_retrying(path, shared, |why| {
        slot.set_isp_socket(k, None);
        slot.isp_down(&format!("isp{k} socket: {why}"), styx_socket::clock_ns());
    }) else {
        return;
    };
    slot.set_isp_socket(k, Some(path.to_path_buf()));
    accept_readers(
        &listener,
        shared,
        |reply| {
            slot.reader_asked();
            // During a mode switch, the old ISP thread drops its route before the new attempt
            // spawns its replacement (and a camera closed for want of readers has none until it
            // opens). Wait briefly while `switching` is set so a reader that
            // reconnects immediately on `StreamEnd::Reconfigured` reaches the new ISP thread
            // instead of closing before its offer.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let unanswered = reply.clone();
                if slot.route_isp(IspSocket::Handshake {
                    output: k,
                    reply: reply.clone(),
                }) {
                    break;
                }
                // A camera closed for want of readers opens for this one: wait for its ISP.
                let opening =
                    slot.switching.load(Ordering::Acquire) || slot.opening.load(Ordering::Acquire);
                if !opening
                    || shared.shutdown.load(Ordering::Acquire)
                    || std::time::Instant::now() >= deadline
                {
                    let _ = unanswered.send(None);
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            true
        },
        |planned, accepted| {
            slot.route_isp(IspSocket::Attach {
                output: k,
                planned,
                accepted,
            });
            true
        },
    );
    let _ = std::fs::remove_file(path);
}

/// Makes the socket at `path`, trying again while it cannot be made (the reason goes to `failed`
/// meanwhile): the wait doubles up to five seconds and never ends by itself. `None` at shutdown.
fn bind_retrying(
    path: &Path,
    shared: &Shared,
    failed: impl Fn(String),
) -> Option<std::os::unix::net::UnixListener> {
    let mut delay = Duration::from_millis(250);
    loop {
        match listen(path, shared) {
            Ok(listener) => return Some(listener),
            Err(why) => failed(why),
        }
        let until = std::time::Instant::now() + delay;
        while std::time::Instant::now() < until {
            if shared.shutdown.load(Ordering::Acquire) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        delay = (delay * 2).min(Duration::from_secs(5));
    }
}

/// The accept loop: each reader's plan is asked of the producer's thread (`ask`), the handshake
/// runs here, and the answered reader is sent back to be attached (`attach`). Either returning
/// `false` ends the loop (the camera's thread is gone).
fn accept_readers(
    listener: &std::os::unix::net::UnixListener,
    shared: &Shared,
    ask: impl Fn(mpsc::Sender<Option<(u64, styx_socket::HandshakePlan)>>) -> bool,
    attach: impl Fn(u64, styx_socket::Accepted) -> bool,
) {
    use lemnos_linux_sys::poll::{POLLIN, poll_one};
    use std::os::fd::AsFd;

    while !shared.shutdown.load(Ordering::Acquire) {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(_) => {
                let _ = poll_one(listener.as_fd(), POLLIN, Some(Duration::from_millis(50)));
                continue;
            }
        };
        if stream.set_nonblocking(false).is_err() {
            continue;
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        if !ask(reply_tx) {
            break;
        }
        let Ok(Some((planned, plan))) = reply_rx.recv_timeout(Duration::from_secs(2)) else {
            continue;
        };
        if let Ok(accepted) = plan.run(stream, READER_LIMITS, HANDSHAKE_TIMEOUT)
            && !attach(planned, accepted)
        {
            break;
        }
    }
}

/// The frames one reader may hold at once.
pub(crate) const MAX_HELD: u32 = 4;

/// What each reader may hold of a camera's buffers at once. A reader over this is cut off by the
/// producer (it reconnects). No time limit.
const READER_LIMITS: Limits = Limits {
    max_held: MAX_HELD,
    max_hold: None,
};

/// Default [`styx_gpu::GpuLease`] adapter over Lemnos's `gpu-lease/1` contract.
///
/// Uses the exact wire layout of `lemnos-contract-gpu-lease` (`acquire = 1`, `poll = 2`,
/// `release = 3`) over `lemnos_client::Client::call`, so `styx-service` does not require adding a
/// new workspace git dependency.
#[cfg(feature = "gpu-isp")]
pub struct LemnosGpuLease {
    state: Mutex<LemnosGpuLeaseState>,
    priority: u8,
    max_hold_ms: u32,
}

#[cfg(feature = "gpu-isp")]
struct LemnosGpuLeaseState {
    client: styx_lemnos::Client,
    handle: lemnos_client::Handle,
    held_lease: Option<u32>,
}

#[cfg(feature = "gpu-isp")]
impl fmt::Debug for LemnosGpuLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LemnosGpuLease")
            .field("priority", &self.priority)
            .field("max_hold_ms", &self.max_hold_ms)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "gpu-isp")]
impl LemnosGpuLease {
    pub const TAG: &'static str = "gpu-lease/1";
    const METHOD_ACQUIRE: u16 = 1;
    const METHOD_POLL: u16 = 2;
    const METHOD_RELEASE: u16 = 3;

    /// Connects to `socket` and opens the first device advertising `gpu-lease/1`.
    pub fn connect(socket: &Path, client_name: &str) -> Option<Self> {
        let client = styx_lemnos::connect(socket, client_name).ok()?;
        let entry = client.find(Self::TAG).ok()??;
        let handle = client.open_tag(&entry.name, Self::TAG).ok()?;
        Some(Self {
            state: Mutex::new(LemnosGpuLeaseState {
                client,
                handle,
                held_lease: None,
            }),
            priority: 128,
            max_hold_ms: 50,
        })
    }

    fn encode_acquire(shared: bool, priority: u8, wait: bool, max_hold_ms: u32) -> [u8; 7] {
        let mut args = [0u8; 7];
        args[0] = u8::from(shared);
        args[1] = priority;
        args[2] = u8::from(wait);
        args[3..7].copy_from_slice(&max_hold_ms.to_le_bytes());
        args
    }

    fn decode_ticket(reply: &[u8]) -> Option<(u32, bool, u16)> {
        if reply.len() < 7 {
            return None;
        }
        let lease = u32::from_le_bytes(reply[0..4].try_into().ok()?);
        let held = reply[4] != 0;
        let ahead = u16::from_le_bytes(reply[5..7].try_into().ok()?);
        Some((lease, held, ahead))
    }
}

#[cfg(feature = "gpu-isp")]
impl styx_gpu::GpuLease for LemnosGpuLease {
    fn acquire(&self) -> Result<(), String> {
        let mut guard = lock(&self.state);
        let st = &mut *guard;
        if st.held_lease.is_some() {
            return Ok(());
        }
        let args = Self::encode_acquire(true, self.priority, true, self.max_hold_ms);
        let mut reply = [0u8; 16];
        let n = st
            .client
            .call(&mut st.handle, Self::METHOD_ACQUIRE, &args, &mut reply)
            .map_err(|e| format!("gpu-lease acquire: {e}"))?;
        let (lease, mut held, _ahead) =
            Self::decode_ticket(&reply[..n]).ok_or_else(|| "gpu-lease: short ticket".to_string())?;
        if !held {
            let poll_args = lease.to_le_bytes();
            let mut poll_reply = [0u8; 32];
            for _ in 0..8 {
                let pn = st
                    .client
                    .call(&mut st.handle, Self::METHOD_POLL, &poll_args, &mut poll_reply)
                    .map_err(|e| format!("gpu-lease poll: {e}"))?;
                if pn >= 1 && poll_reply[0] != 0 {
                    held = true;
                    break;
                }
                std::thread::yield_now();
            }
        }
        if !held {
            let _ = st
                .client
                .call(&mut st.handle, Self::METHOD_RELEASE, &lease.to_le_bytes(), &mut []);
            return Err("gpu-lease: queued past wait budget".to_string());
        }
        st.held_lease = Some(lease);
        Ok(())
    }

    fn release(&self) {
        let mut guard = lock(&self.state);
        let st = &mut *guard;
        if let Some(lease) = st.held_lease.take() {
            let _ = st
                .client
                .call(&mut st.handle, Self::METHOD_RELEASE, &lease.to_le_bytes(), &mut []);
        }
    }
}

/// The name of the native lister's connection to the Lemnos daemon, apart from the cameras' own
/// (`worker::CLIENT_NAME`).
pub const SCAN_CLIENT_NAME: &str = "styx-service-scan";

/// The Lemnos daemon as a native lister. One connection, named [`SCAN_CLIENT_NAME`], is kept
/// across scans and asked on each; it is made again only after a scan on it failed (the daemon
/// went away), so a scan never churns connections.
pub struct Daemon {
    socket: PathBuf,
    client: Mutex<Option<styx_lemnos::Client>>,
    connects: AtomicU64,
}

impl Daemon {
    /// A lister of the daemon at `socket`. It connects at its first scan.
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            client: Mutex::new(None),
            connects: AtomicU64::new(0),
        }
    }

    /// The daemon's socket.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The connections made so far: one while the daemon stays up.
    pub fn connects(&self) -> u64 {
        self.connects.load(Ordering::Relaxed)
    }
}

impl fmt::Debug for Daemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Daemon")
            .field("socket", &self.socket)
            .field("connects", &self.connects())
            .finish_non_exhaustive()
    }
}

impl NativeLister for Daemon {
    fn list_native(&self) -> Result<Vec<Listed>, ListError> {
        let mut client = lock(&self.client);
        let connected = match client.take() {
            Some(c) => c,
            None => {
                let made = styx_lemnos::Client::connect(&self.socket, SCAN_CLIENT_NAME)
                    .map_err(|e| ListError::new(Backend::Native, format!("lemnos: {e}")))?;
                self.connects.fetch_add(1, Ordering::Relaxed);
                made
            }
        };
        let listed = styx_select::real::Lemnos { client: &connected }.list_native();
        // A failed scan drops the connection (the daemon may have gone): the next one connects.
        if listed.is_ok() {
            *client = Some(connected);
        }
        listed
    }
}

/// A lister that lists nothing (no daemon configured, or a backend not wanted).
#[derive(Debug, Clone, Copy, Default)]
pub struct Nothing;

impl NativeLister for Nothing {
    fn list_native(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

impl LibcameraLister for Nothing {
    fn list_libcamera(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

impl V4l2Lister for Nothing {
    fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styx_select::Anchor;

    /// One camera a fake V4L2 lister lists, with the two names a device node's camera has.
    struct OneNode;

    impl V4l2Lister for OneNode {
        fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
            Ok(vec![Listed {
                key: "/dev/styx-no-such-node".to_string(),
                anchors: vec![
                    Anchor::VideoNode("/dev/styx-no-such-node".into()),
                    Anchor::Sysfs("/sys/devices/styx-test".into()),
                ],
                virtual_node: false,
            }])
        }
    }

    /// The service over [`OneNode`] with `config` lines, once every camera has been scanned: each
    /// camera's id, its owner and its last error.
    fn scanned(config: &str) -> (tempfile::TempDir, Service) {
        let dir = tempfile::tempdir().expect("a scratch folder");
        let text = format!(
            "socket_dir = \"{}\"\nscan_ms = 10\nbackends = [\"v4l2\"]\n{config}\n",
            dir.path().display()
        );
        let service = Service::start(
            Config::parse(&text).expect("config"),
            Deps {
                clock: Arc::new(styx_native_run::SystemClock::default()),
                listers: Listers {
                    native: Arc::new(Nothing),
                    libcamera: Arc::new(Nothing),
                    v4l2: Arc::new(OneNode),
                },
                outlets: Arc::new(crate::Discard),
            },
        )
        .expect("start the service");
        (dir, service)
    }

    /// Waits for the service's one camera that has an owner, and gives its status.
    fn owned(service: &Service) -> CameraStatus {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let all = service.statuses();
            if let Some(camera) = all.iter().find(|c| c.owner.is_some()) {
                return camera.clone();
            }
            assert!(Instant::now() < until, "no camera was found: {all:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A camera named in the config by its device node is that camera, under that name. Before,
    /// only its most stable name (`sysfs:...`) was it: the named one stayed `absent`, with nothing
    /// said, though the config's own guide gives `/dev/video2` as a name.
    #[test]
    fn a_camera_named_by_its_device_path_is_the_camera_and_keeps_the_name() {
        for named in ["/dev/styx-no-such-node", "video:/dev/styx-no-such-node"] {
            let (_dir, service) = scanned(&format!("cameras = [\"{named}\"]"));
            assert_eq!(owned(&service).id, named);
            assert_eq!(service.statuses().len(), 1);
        }
        // Settings alone name it too, and a camera no one names has its stable name.
        let (_dir, service) = scanned("[camera.\"/dev/styx-no-such-node\"]\nformat = \"YUYV\"");
        assert_eq!(owned(&service).id, "/dev/styx-no-such-node");
        let (_dir, service) = scanned("");
        assert_eq!(owned(&service).id, "sysfs:/sys/devices/styx-test");
    }

    /// A connection to `service`'s control socket as the account `uid`.
    struct As(std::io::BufReader<std::os::unix::net::UnixStream>);

    impl As {
        fn new(service: &Service, uid: u32) -> Self {
            let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("a pair");
            ours.set_read_timeout(Some(Duration::from_secs(20)))
                .expect("timeout");
            let shared = Arc::clone(&service.shared);
            std::thread::spawn(move || {
                let mut scratch = crate::control::ConnScratch::new();
                crate::control::serve_as(uid, theirs, &shared, &mut scratch);
            });
            Self(std::io::BufReader::new(ours))
        }

        /// The last line of the answer.
        fn ask(&mut self, line: &str) -> String {
            use std::io::{BufRead, Write};
            writeln!(self.0.get_mut(), "{line}").expect("send");
            loop {
                let mut answer = String::new();
                let n = self.0.read_line(&mut answer).expect("an answer");
                assert!(n > 0, "hung up before answering {line}");
                if answer.starts_with("ok") || answer.starts_with("err") {
                    return answer.trim_end().to_string();
                }
            }
        }
    }

    /// A camera claimed for one account is that account's to change until the claiming
    /// connection ends, idle or not, however many connections claim.
    #[test]
    fn a_claimed_camera_is_one_accounts_until_the_claiming_connection_ends() {
        const ADDON: u32 = 962;
        const HELIOS: u32 = 900;
        let (_dir, service) = scanned("cameras = [\"cam0\"]\ncontrol_users = [900]");
        service.set_control_idle(Duration::from_millis(50));
        let start = |uid| As::new(&service, uid).ask("start cam0");
        let claimed_by = || {
            let all = service.statuses();
            let cam0 = all.iter().find(|c| c.id == "cam0").expect("cam0");
            cam0.claimed_by.clone()
        };
        let until = |what: &str, ok: &dyn Fn() -> bool| {
            let until = Instant::now() + Duration::from_secs(20);
            while !ok() {
                assert!(Instant::now() < until, "{what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        assert_eq!(start(HELIOS), "ok");
        let refused = "err uid 962 may not change cameras (control_users)";
        assert_eq!(start(ADDON), refused);
        assert_eq!(As::new(&service, ADDON).ask("list"), "ok", "anyone reads");
        assert_eq!(
            As::new(&service, HELIOS).ask("claim cam0 900 helios"),
            "err only root claims cameras"
        );
        assert_eq!(
            As::new(&service, 0).ask("claim cam9 962 photonvision"),
            "err no camera cam9"
        );

        let mut helper = As::new(&service, 0);
        assert_eq!(helper.ask("claim cam0 962 photonvision"), "ok");
        assert_eq!(claimed_by().as_deref(), Some("photonvision"));
        // Idle for many times the hang-up of a connection that claims nothing.
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(start(ADDON), "ok");
        assert_eq!(start(HELIOS), "err camera cam0 is claimed by photonvision");
        assert_eq!(As::new(&service, HELIOS).ask("stop cam0"), "ok");
        assert_eq!(As::new(&service, ADDON).ask("stop cam0"), "ok");
        assert_eq!(
            As::new(&service, 963).ask("stop cam0"),
            refused.replace("962", "963")
        );
        assert_eq!(
            helper.ask("list"),
            "ok",
            "the claiming connection still answers"
        );

        // Another claim takes its place, and the first connection's end does not end it.
        let mut second = As::new(&service, 0);
        assert_eq!(second.ask("claim cam0 963 other"), "ok");
        drop(helper);
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(claimed_by().as_deref(), Some("other"));
        assert_eq!(start(ADDON), "err camera cam0 is claimed by other");
        // Unclaimed by root on any connection, and then claimed again: the claim ends with the
        // connection, at once.
        assert_eq!(As::new(&service, 0).ask("unclaim cam0"), "ok");
        assert_eq!(claimed_by(), None);
        assert_eq!(start(HELIOS), "ok");
        let mut third = As::new(&service, 0);
        assert_eq!(third.ask("claim cam0 962 photonvision"), "ok");
        drop(third);
        until("the claim ends with its connection", &|| {
            claimed_by().is_none()
        });
    }

    /// What was set on a claimed camera goes when the claim is given back, and only then: the
    /// claiming connection's end leaves it, for whoever claims it again in a moment.
    #[test]
    fn a_claims_settings_go_when_it_is_given_back_and_stay_when_its_connection_ends() {
        const ADDON: u32 = 962;
        let (_dir, service) = scanned("cameras = [\"cam0\"]");
        let cam0 = || {
            let all = service.statuses();
            all.into_iter().find(|c| c.id == "cam0").expect("cam0")
        };
        let mode = |uid| {
            assert_eq!(As::new(&service, uid).ask("mode cam0 640x480"), "ok");
            assert!(cam0().mode_asked.is_some());
        };
        let claim = || {
            let mut helper = As::new(&service, 0);
            assert_eq!(helper.ask("claim cam0 962 photonvision"), "ok");
            helper
        };
        let drop_claim = |helper| {
            drop(helper);
            let until = Instant::now() + Duration::from_secs(20);
            while cam0().claimed_by.is_some() {
                assert!(Instant::now() < until, "the claim ends");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let unclaim = || assert_eq!(As::new(&service, 0).ask("unclaim cam0"), "ok");

        let helper = claim();
        mode(ADDON);
        unclaim();
        assert_eq!(cam0().mode_asked, None, "given back: gone with the answer");
        drop(helper);

        // The claimer's connection ends, and it claims again: its mode stands.
        let helper = claim();
        mode(ADDON);
        drop_claim(helper);
        assert!(cam0().mode_asked.is_some(), "its connection ended");
        let helper = claim();
        assert!(cam0().mode_asked.is_some(), "claimed again");
        unclaim();
        assert_eq!(cam0().mode_asked, None);
        drop(helper);

        // It never claims again: the camera is still there to be given back, once.
        let helper = claim();
        mode(ADDON);
        drop_claim(helper);
        unclaim();
        assert_eq!(cam0().mode_asked, None);
        mode(0);
        unclaim();
        assert!(cam0().mode_asked.is_some(), "no claim's: nobody's to undo");

        // Another account claims a camera the last one never gave back: it starts as the config has
        // it.
        let helper = claim();
        mode(ADDON);
        drop_claim(helper);
        assert!(cam0().mode_asked.is_some());
        let mut helper = As::new(&service, 0);
        assert_eq!(helper.ask("claim cam0 963 tracker"), "ok");
        assert_eq!(cam0().mode_asked, None);

        // One turned off stays off.
        let helper = claim();
        assert_eq!(As::new(&service, 0).ask("stop cam0"), "ok");
        unclaim();
        let status = cam0();
        assert_eq!(
            (status.state, status.mode_asked),
            (crate::State::Stopped, None)
        );
        drop(helper);
    }

    /// The config names the camera twice: one name is served and the other says which. A request
    /// for a name that is not the one served is refused with the one that is.
    #[test]
    fn another_name_of_a_served_camera_says_which_name_to_use() {
        let (_dir, service) =
            scanned("cameras = [\"/dev/styx-no-such-node\", \"sysfs:/sys/devices/styx-test\"]");
        let served = owned(&service);
        assert_eq!(served.id, "sysfs:/sys/devices/styx-test", "its own id wins");
        let said = "this camera is served as sysfs:/sys/devices/styx-test";
        let until = Instant::now() + Duration::from_secs(20);
        while !service
            .statuses()
            .iter()
            .any(|c| c.id == "/dev/styx-no-such-node" && c.last_error.as_deref() == Some(said))
        {
            assert!(Instant::now() < until, "{:?}", service.statuses());
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(service);

        let (_dir, service) = scanned("");
        owned(&service);
        let mut control =
            std::os::unix::net::UnixStream::connect(service.control_socket()).expect("connect");
        control
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        std::io::Write::write_all(&mut control, b"controls /dev/styx-no-such-node\n").expect("ask");
        let mut answer = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(control), &mut answer)
            .expect("the answer");
        assert_eq!(
            answer.trim_end(),
            "err no camera /dev/styx-no-such-node: it is served as sysfs:/sys/devices/styx-test"
        );
    }

    /// A thread held in a call without end does not hold the shutdown: the wait ends, the threads
    /// that had ended are joined, and the one held is named. Before, the join had no bound.
    #[test]
    fn a_shutdown_leaves_a_held_thread_after_the_wait_and_names_it() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let thread = |name: &str, body: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new()
                .name(name.to_string())
                .spawn(body)
                .expect("a thread")
        };
        let handles = vec![
            thread(
                "styx-camera:held",
                Box::new(move || {
                    let _ = held.recv();
                }),
            ),
            thread("styx-camera:free", Box::new(|| {})),
        ];
        let (done, left) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _ = done.send(join_all(handles, Duration::from_millis(200)));
        });
        let left = left
            .recv_timeout(Duration::from_secs(20))
            .expect("the shutdown came back with a thread still held");
        assert_eq!(left, ["styx-camera:held"]);
        drop(release);
        waiter.join().expect("the waiter");
    }
}
