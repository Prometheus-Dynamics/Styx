//! Orion control bridge mirroring `styx-service` onto `styx.*` resources, topics and actions.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use orion::Orion;
use orion::actions::{ActionDecl, Admits, Outcome, Policy, Registration, Request, Target};
use orion::provider::{Resource, ResourceState};
use orion::topics::{Field, FieldId, FieldType, OnSubscribe, Publisher, SampleTime, TopicDecl};
use styx_control_client::{ControlClient, Options as ControlOptions};
use styx_control_proto::CameraLine;

use crate::control::record::{RecordLimits, RecordingManager};
use crate::control::wire::{
    ACTION_CONTROLS, ACTION_LIST, ACTION_MODES, ACTION_RECORD_START, ACTION_RECORD_STATUS,
    ACTION_RECORD_STOP, ACTION_SET_CONTROL, ACTION_SET_ISP_OUTPUTS, ACTION_SET_PHASE,
    ACTION_SET_PREVIEW, ACTION_START, ACTION_STOP, ACTION_SWITCH_MODE, AckReply, AppliedReply,
    CameraAsk, CameraSummary, ControlsReply, ListReply, MAX_REPLY_BYTES, ModesReply, RESOURCE_KIND,
    RecordStartAsk, RecordStatusAsk, RecordStatusListReply, SetControlAsk, SetControlReply,
    SetControlTarget, SetIspOutputsAsk, SetIspOutputsReply, SetPhaseAsk, SetPreviewAsk,
    SetPreviewReply, SwitchModeAsk, SwitchModeReply, TOPIC_CAMERAS, camera_resource_name, code,
    map_control_error,
};

/// Maximum payload bytes per field on `styx.cameras`.
const CAMERAS_MAX_PAYLOAD: u32 = 32 * 1024;
/// Maximum payload bytes per field on `styx.<camera>.status`.
const STATUS_MAX_PAYLOAD: u32 = 256;
/// A camera's `state` while `styx-service` does not answer.
const UNREACHABLE: &str = "unreachable";
/// History depth for latest-value state topics.
const LATEST_HISTORY: u32 = 2;

const fn text_field(name: &'static str) -> Field<'static> {
    Field {
        name,
        ty: FieldType::Text,
        unit: "",
        type_name: "",
    }
}

const fn int_field(name: &'static str) -> Field<'static> {
    Field {
        name,
        ty: FieldType::Int,
        unit: "",
        type_name: "",
    }
}

const fn int_field_unit(name: &'static str, unit: &'static str) -> Field<'static> {
    Field {
        name,
        ty: FieldType::Int,
        unit,
        type_name: "",
    }
}

const fn float_field_unit(name: &'static str, unit: &'static str) -> Field<'static> {
    Field {
        name,
        ty: FieldType::Float,
        unit,
        type_name: "",
    }
}

const fn bool_field(name: &'static str) -> Field<'static> {
    Field {
        name,
        ty: FieldType::Bool,
        unit: "",
        type_name: "",
    }
}

/// Fields of the `styx.cameras` topic.
pub const CAMERAS_FIELDS: [Field<'static>; 3] = [
    int_field("generation"),
    int_field("count"),
    text_field("cameras_json"),
];

/// Fields of each camera's `styx.<camera>.status` topic.
pub const CAMERA_STATUS_FIELDS: [Field<'static>; 18] = [
    text_field("state"),
    text_field("owner"),
    text_field("health"),
    int_field("frames"),
    int_field("controls_seq"),
    text_field("isp"),
    text_field("isp_3a"),
    text_field("ae_state"),
    int_field("colour_temperature"),
    bool_field("recording"),
    text_field("last_error"),
    int_field_unit("preview_bytes_per_sec", "B/s"),
    float_field_unit("preview_mbps", "Mbps"),
    int_field_unit("preview_avg_frame_bytes", "B"),
    float_field_unit("preview_achieved_fps", "fps"),
    // The phase lock: `off`, `slewing`, `locked`, or empty on a camera whose config has none.
    text_field("phase"),
    int_field_unit("phase_err_us", "us"),
    int_field("phase_nudges"),
];

/// Configuration for [`ControlBridge`].
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    /// Path to `styx-service`'s Unix control socket.
    pub control_socket: PathBuf,
    /// Options passed to [`ControlClient`].
    pub control_options: ControlOptions,
    /// How often [`ControlBridge::step`] refreshes the mirrored camera list & status topics.
    pub poll_interval: Duration,
    /// Who may invoke `styx.*` Orion actions. Defaults to local processes and granted operators
    /// (`Admits::LOCAL | Admits::OPERATOR`).
    pub policy: Policy,
    /// The one directory `styx.record.start` writes in (`control::record::RecordingsDir`): a
    /// path asked for is a file in it, and anything that leads out of it is refused. `None` (the
    /// default) records nothing.
    pub recordings: Option<PathBuf>,
}

impl BridgeConfig {
    /// Configuration for `control_socket` with sensible defaults (250 ms poll, local + operator).
    #[must_use]
    pub fn new(control_socket: impl Into<PathBuf>) -> Self {
        Self {
            control_socket: control_socket.into(),
            // A service that was gone a while is found again within a second of its return.
            control_options: ControlOptions {
                retry_cap: Duration::from_secs(1),
                ..ControlOptions::default()
            },
            poll_interval: Duration::from_millis(250),
            policy: Policy::new(Admits::LOCAL.and(Admits::OPERATOR)),
            recordings: None,
        }
    }
}

/// Why starting or stepping a [`ControlBridge`] failed.
#[derive(Debug)]
pub enum ControlBridgeError {
    Orion(orion::Error),
}

impl std::fmt::Display for ControlBridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Orion(err) => write!(f, "orion: {err}"),
        }
    }
}

impl std::error::Error for ControlBridgeError {}

impl From<orion::Error> for ControlBridgeError {
    fn from(err: orion::Error) -> Self {
        Self::Orion(err)
    }
}

impl From<orion::ClientError> for ControlBridgeError {
    fn from(err: orion::ClientError) -> Self {
        Self::Orion(orion::Error::Client(err))
    }
}

impl From<orion::topics::TopicError> for ControlBridgeError {
    fn from(err: orion::topics::TopicError) -> Self {
        Self::Orion(orion::Error::Topic(err))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusSnapshot {
    resource_state: ResourceState,
    state: String,
    owner: String,
    health: String,
    frames: i64,
    controls_seq: i64,
    isp: String,
    isp_3a: String,
    ae_state: String,
    colour_temperature: i64,
    recording: bool,
    last_error: String,
    preview_bytes_per_sec: i64,
    preview_avg_frame_bytes: i64,
    preview_achieved_fps_milli: i64,
    phase: String,
    phase_err_us: i64,
    phase_nudges: i64,
}

impl StatusSnapshot {
    fn resource_state_for(state: &str) -> ResourceState {
        match state {
            // A held camera works: its consumers have its buffers. A raw-only one gives frames,
            // and its health says the pictures are missing. An idle one is closed because nobody
            // reads it, and opens for the first reader.
            "streaming" | "held" | "raw-only" | "idle" => ResourceState::Ready,
            "off" | "stopped" | "starting" => ResourceState::Pending,
            _ => ResourceState::Failed,
        }
    }

    fn from_line(line: &CameraLine, recording: bool) -> Self {
        let state = line.state.clone().unwrap_or_default();
        let resource_state = Self::resource_state_for(&state);
        let has_preview = line.preview.is_some();
        Self {
            resource_state,
            state,
            owner: line.owner.clone().unwrap_or_default(),
            health: line.health.clone().unwrap_or_default(),
            frames: i64::try_from(line.frames.unwrap_or(0)).unwrap_or(i64::MAX),
            controls_seq: i64::try_from(line.controls_seq.unwrap_or(0)).unwrap_or(i64::MAX),
            isp: line.isp.clone().unwrap_or_default(),
            isp_3a: line.isp_3a.clone().unwrap_or_default(),
            ae_state: line.ae_state.clone().unwrap_or_default(),
            colour_temperature: i64::from(line.colour_temperature.unwrap_or(0)),
            recording,
            last_error: line.last_error.clone().unwrap_or_default(),
            preview_bytes_per_sec: if has_preview {
                i64::try_from(line.preview_bytes_per_sec.unwrap_or(0)).unwrap_or(i64::MAX)
            } else {
                0
            },
            preview_avg_frame_bytes: if has_preview {
                i64::from(line.preview_avg_frame_bytes.unwrap_or(0))
            } else {
                0
            },
            preview_achieved_fps_milli: if has_preview {
                i64::from(line.preview_achieved_fps_milli.unwrap_or(0))
            } else {
                0
            },
            phase: line.phase.clone().unwrap_or_default(),
            phase_err_us: line.phase_err_us.unwrap_or(0),
            phase_nudges: i64::try_from(line.phase_nudges.unwrap_or(0)).unwrap_or(i64::MAX),
        }
    }

    fn matches_line(&self, line: &CameraLine, recording: bool) -> bool {
        let state = line.state.as_deref().unwrap_or("");
        let has_preview = line.preview.is_some();
        self.resource_state == Self::resource_state_for(state)
            && self.state == state
            && self.owner == line.owner.as_deref().unwrap_or("")
            && self.health == line.health.as_deref().unwrap_or("")
            && self.frames == i64::try_from(line.frames.unwrap_or(0)).unwrap_or(i64::MAX)
            && self.controls_seq
                == i64::try_from(line.controls_seq.unwrap_or(0)).unwrap_or(i64::MAX)
            && self.isp == line.isp.as_deref().unwrap_or("")
            && self.isp_3a == line.isp_3a.as_deref().unwrap_or("")
            && self.ae_state == line.ae_state.as_deref().unwrap_or("")
            && self.colour_temperature == i64::from(line.colour_temperature.unwrap_or(0))
            && self.recording == recording
            && self.last_error == line.last_error.as_deref().unwrap_or("")
            && self.preview_bytes_per_sec
                == if has_preview {
                    i64::try_from(line.preview_bytes_per_sec.unwrap_or(0)).unwrap_or(i64::MAX)
                } else {
                    0
                }
            && self.preview_avg_frame_bytes
                == if has_preview {
                    i64::from(line.preview_avg_frame_bytes.unwrap_or(0))
                } else {
                    0
                }
            && self.preview_achieved_fps_milli
                == if has_preview {
                    i64::from(line.preview_achieved_fps_milli.unwrap_or(0))
                } else {
                    0
                }
            && self.phase == line.phase.as_deref().unwrap_or("")
            && self.phase_err_us == line.phase_err_us.unwrap_or(0)
            && self.phase_nudges
                == i64::try_from(line.phase_nudges.unwrap_or(0)).unwrap_or(i64::MAX)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CameraLabelsKey {
    id: String,
    owner: Option<String>,
    socket: Option<PathBuf>,
    isp: Option<String>,
    isp_sockets: [Option<PathBuf>; 2],
    isp_outputs: [Option<String>; 2],
}

impl CameraLabelsKey {
    fn from_line(cam: &CameraLine) -> Self {
        Self {
            id: cam.id.clone(),
            owner: cam.owner.clone(),
            socket: cam.socket.clone(),
            isp: cam.isp.clone(),
            isp_sockets: cam.isp_sockets.clone(),
            isp_outputs: cam.isp_outputs.clone(),
        }
    }

    fn matches(&self, cam: &CameraLine) -> bool {
        self.id == cam.id
            && self.owner == cam.owner
            && self.socket == cam.socket
            && self.isp == cam.isp
            && self.isp_sockets == cam.isp_sockets
            && self.isp_outputs == cam.isp_outputs
    }
}

struct MirroredCamera {
    resource_name: String,
    resource: Resource,
    status: Publisher,
    last: StatusSnapshot,
    labels_key: CameraLabelsKey,
}

/// Bridges `styx-service` onto Orion under `styx.*`:
///
/// - Topic `styx.cameras`: latest-value snapshot (`generation`, `count`, `cameras_json`).
/// - Per-camera resources `styx.<camera>` (kind `styx.camera`) with labels, [`ResourceState`],
///   topic `styx.<camera>.status`, and per-camera actions `styx.<camera>.<verb>`.
/// - Node-level actions `styx.list`, `styx.modes`, `styx.switch_mode`, `styx.controls`,
///   `styx.set_control`, `styx.set_isp_outputs`, `styx.set_preview`, `styx.set_phase`, `styx.start`, `styx.stop`,
///   `styx.record.start`, `styx.record.stop`, `styx.record.status`.
pub struct ControlBridge {
    orion: Orion,
    client: ControlClient,
    recordings: RecordingManager,
    recordings_dir: Option<PathBuf>,
    policy: Policy,
    poll_interval: Duration,
    last_poll: Option<Instant>,
    requests: Registration,
    cameras_topic: Publisher,
    cameras_generation: i64,
    last_cameras_json: String,
    /// The cameras as last listed, as `styx.cameras` says them.
    summaries: Vec<CameraSummary>,
    mirrored: BTreeMap<String, MirroredCamera>,
    resource_to_camera: BTreeMap<String, String>,
}

impl std::fmt::Debug for ControlBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlBridge")
            .field("control_socket", &self.client.path())
            .field("cameras", &self.mirrored.len())
            .field("generation", &self.cameras_generation)
            .finish_non_exhaustive()
    }
}

impl ControlBridge {
    /// Connects the bridge onto `orion`, registers all node-level `styx.*` actions, declares
    /// `styx.cameras`, and performs an initial best-effort camera mirror sync.
    pub fn start(orion: Orion, config: BridgeConfig) -> Result<Self, ControlBridgeError> {
        let node = orion.welcomed().node;
        let target = Target::Node(node);

        let decls: [(&str, &str); 13] = [
            (ACTION_LIST, "List Styx cameras and copy counters (JSON)"),
            (
                ACTION_MODES,
                "List sensor modes and size ranges for a camera",
            ),
            (
                ACTION_SWITCH_MODE,
                "Switch a camera's sensor mode at run time",
            ),
            (
                ACTION_CONTROLS,
                "List a camera's standard and device controls",
            ),
            (
                ACTION_SET_CONTROL,
                "Set a camera's exposure, gain, AE, AWB, ISP or device control",
            ),
            (
                ACTION_SET_ISP_OUTPUTS,
                "Configure a camera's processed ISP outputs (format, size, second)",
            ),
            (
                ACTION_SET_PREVIEW,
                "Tune a camera's live preview fps_milli, max_width, and/or quality",
            ),
            (
                ACTION_SET_PHASE,
                "Put a camera's frames on a time grid (reference_ns, period_ns), or off",
            ),
            (ACTION_START, "Start a camera manually"),
            (ACTION_STOP, "Stop a camera manually"),
            (
                ACTION_RECORD_START,
                "Start recording a camera's frame stream to a .styxrec file",
            ),
            (ACTION_RECORD_STOP, "Stop an active camera recording"),
            (
                ACTION_RECORD_STATUS,
                "Query active and finished camera recordings",
            ),
        ];

        let mut registration = None;
        for (name, description) in decls {
            let reg = orion.register_action(
                &ActionDecl {
                    name,
                    target: target.clone(),
                    description,
                },
                config.policy,
            )?;
            registration = Some(reg);
        }

        let cameras_topic = orion.declare(&TopicDecl {
            name: TOPIC_CAMERAS,
            fields: &CAMERAS_FIELDS,
            history: LATEST_HISTORY,
            expiry_ms: 0,
            max_payload: CAMERAS_MAX_PAYLOAD,
            on_subscribe: OnSubscribe::Latest,
        })?;

        let mut bridge = Self {
            orion,
            client: ControlClient::with_options(config.control_socket, config.control_options),
            recordings: RecordingManager::new(),
            recordings_dir: config.recordings,
            policy: config.policy,
            poll_interval: config.poll_interval,
            last_poll: None,
            requests: registration.expect("at least one action is registered"),
            cameras_topic,
            cameras_generation: 0,
            last_cameras_json: String::new(),
            summaries: Vec::new(),
            mirrored: BTreeMap::new(),
            resource_to_camera: BTreeMap::new(),
        };

        // Initial best-effort mirror (a not-yet-running styx-service is retried on step).
        let _ = bridge.refresh_mirror();
        Ok(bridge)
    }

    /// Drives the bridge once: handles incoming Orion action requests for up to `wait` and
    /// refreshes the camera mirror whenever `poll_interval` has elapsed.
    pub fn step(&mut self, wait: Duration) -> Result<(), ControlBridgeError> {
        let now = Instant::now();
        let refresh_due = self
            .last_poll
            .is_none_or(|prev| now.duration_since(prev) >= self.poll_interval);
        if refresh_due {
            self.refresh_mirror()?;
            self.last_poll = Some(Instant::now());
        }

        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let next = if left.is_zero() {
                self.requests.poll()?
            } else {
                self.requests.wait(left.min(self.poll_interval))?
            };
            match next {
                Some(Request::Run {
                    call,
                    name,
                    target,
                    args,
                    ..
                }) => {
                    self.handle_run(call, &name, &target, &args)?;
                }
                Some(Request::Cancel { call, .. }) => {
                    // All control calls complete synchronously inside handle_run.
                    let _ = call;
                }
                Some(Request::CallerGone { .. }) => {}
                None => break,
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        Ok(())
    }

    /// Runs [`Self::step`] in a loop until `stop` becomes `true`, stopping recordings cleanly
    /// before returning.
    pub fn run(&mut self, stop: &AtomicBool) -> Result<(), ControlBridgeError> {
        while !stop.load(Ordering::Acquire) {
            self.step(Duration::from_millis(25))?;
        }
        self.recordings.stop_all();
        Ok(())
    }

    /// Forces an immediate mirror refresh from `styx-service` onto Orion topics and resources.
    pub fn refresh_mirror(&mut self) -> Result<(), ControlBridgeError> {
        let listing = match self.client.list() {
            Ok(listing) => listing,
            Err(error) => return self.service_gone(&error.to_string()),
        };

        let mut summaries_changed = self.last_cameras_json.is_empty()
            || listing.cameras.len() != self.summaries.len();

        for (i, cam) in listing.cameras.iter().enumerate() {
            let recording = self.recordings.is_recording(&cam.id);
            if !summaries_changed && !self.summaries[i].matches_line(cam, recording) {
                summaries_changed = true;
            }
            self.sync_camera_resource(cam, recording)?;
        }

        // Withdraw resources for cameras that disappeared (zero allocations when none vanished).
        if self.mirrored.keys().any(|id| {
            !listing.cameras.iter().any(|cam| cam.id == *id)
        }) {
            let gone: Vec<String> = self
                .mirrored
                .keys()
                .filter(|id| !listing.cameras.iter().any(|cam| cam.id == **id))
                .cloned()
                .collect();
            for id in gone {
                if let Some(mut old) = self.mirrored.remove(&id) {
                    self.resource_to_camera.remove(&old.resource_name);
                    let _ = publish_gone(&mut old.status);
                    let _ = old.resource.withdraw();
                }
            }
        }

        if summaries_changed {
            self.summaries.clear();
            self.summaries.reserve(listing.cameras.len());
            for cam in &listing.cameras {
                let recording = self.recordings.is_recording(&cam.id);
                self.summaries.push(CameraSummary::from_line(cam, recording));
            }
            self.publish_cameras()?;
        }
        Ok(())
    }

    /// `styx-service` does not answer, so nothing is known of its cameras: they stay listed, with
    /// their actions (which say why they fail), and none reads ready until it answers again.
    fn service_gone(&mut self, why: &str) -> Result<(), ControlBridgeError> {
        let mut changed = self.last_cameras_json.is_empty();
        for camera in self.mirrored.values_mut() {
            if camera.last.state == UNREACHABLE {
                continue;
            }
            changed = true;
            let mut now = camera.last.clone();
            now.resource_state = ResourceState::Failed;
            now.state = UNREACHABLE.to_owned();
            now.health = "failed".to_owned();
            now.last_error = format!("styx-service: {why}");
            camera.resource.set_state(now.resource_state)?;
            publish_status_fields(&mut camera.status, Some(&camera.last), &now)?;
            camera.last = now;
        }
        for summary in &mut self.summaries {
            if summary.state.as_deref() != Some(UNREACHABLE) {
                changed = true;
                summary.state = Some(UNREACHABLE.to_owned());
            }
        }
        if changed {
            self.publish_cameras()?;
        }
        Ok(())
    }

    /// Publishes `styx.cameras` when what it lists has changed.
    fn publish_cameras(&mut self) -> Result<(), ControlBridgeError> {
        let summaries = &self.summaries;
        let json = serde_json::to_string(summaries).unwrap_or_else(|_| "[]".to_owned());
        if json != self.last_cameras_json {
            self.cameras_generation += 1;
            let time = SampleTime::now();
            self.cameras_topic
                .publish(FieldId(0), time, &self.cameras_generation.to_le_bytes())?;
            let count = i64::try_from(summaries.len()).unwrap_or(i64::MAX);
            self.cameras_topic
                .publish(FieldId(1), time, &count.to_le_bytes())?;
            let bounded = cut_utf8(&json, CAMERAS_MAX_PAYLOAD as usize);
            self.cameras_topic
                .publish(FieldId(2), time, bounded.as_bytes())?;
            self.last_cameras_json = json;
        }
        Ok(())
    }

    fn sync_camera_resource(
        &mut self,
        cam: &CameraLine,
        recording: bool,
    ) -> Result<(), ControlBridgeError> {
        let needs_republish = self
            .mirrored
            .get(&cam.id)
            .is_some_and(|existing| !existing.labels_key.matches(cam));
        if needs_republish && let Some(old) = self.mirrored.remove(&cam.id) {
            self.resource_to_camera.remove(&old.resource_name);
            let _ = old.resource.withdraw();
        }

        if let Some(existing) = self.mirrored.get_mut(&cam.id) {
            if existing.last.matches_line(cam, recording) {
                return Ok(());
            }
            let snapshot = StatusSnapshot::from_line(cam, recording);
            if existing.last.resource_state != snapshot.resource_state {
                existing.resource.set_state(snapshot.resource_state)?;
            }
            publish_status_fields(&mut existing.status, Some(&existing.last), &snapshot)?;
            existing.last = snapshot;
            return Ok(());
        }

        let snapshot = StatusSnapshot::from_line(cam, recording);

        let labels_key = CameraLabelsKey::from_line(cam);
        let labels = camera_labels(cam);

        let resource_name = camera_resource_name(&cam.id);
        let provider = self.orion.provider();
        let mut describing = provider.resource(&resource_name, RESOURCE_KIND)?;
        for (k, v) in &labels {
            describing = describing.label(k, v);
        }
        let mut status = describing.topic_with(&TopicDecl {
            name: "status",
            fields: &CAMERA_STATUS_FIELDS,
            history: LATEST_HISTORY,
            expiry_ms: 0,
            max_payload: STATUS_MAX_PAYLOAD,
            on_subscribe: OnSubscribe::Latest,
        })?;
        for (verb, desc) in [
            ("modes", "List sensor modes and size ranges"),
            ("switch_mode", "Switch sensor mode at run time"),
            ("controls", "List standard and device controls"),
            (
                "set_control",
                "Set exposure, gain, AE, AWB, ISP or device control",
            ),
            ("set_isp_outputs", "Configure processed ISP outputs"),
            (
                "set_preview",
                "Tune live preview fps_milli, max_width, and/or quality",
            ),
            (
                "set_phase",
                "Put the frames on a time grid (reference_ns, period_ns), or off",
            ),
            ("start", "Start the camera manually"),
            ("stop", "Stop the camera manually"),
            ("record.start", "Start recording this camera to .styxrec"),
            ("record.stop", "Stop recording this camera"),
            ("record.status", "Query this camera's recording status"),
        ] {
            describing.action(verb, desc, self.policy)?;
        }
        let resource = describing
            .publish(snapshot.resource_state)
            .map_err(|u| ControlBridgeError::from(u.error))?;
        publish_status_fields(&mut status, None, &snapshot)?;

        self.resource_to_camera
            .insert(resource_name.clone(), cam.id.clone());
        self.mirrored.insert(
            cam.id.clone(),
            MirroredCamera {
                resource_name,
                resource,
                status,
                last: snapshot,
                labels_key,
            },
        );
        Ok(())
    }

    #[inline(never)]
    fn handle_run(
        &mut self,
        call: u64,
        name: &str,
        target: &Target,
        args: &[u8],
    ) -> Result<(), ControlBridgeError> {
        let resource_cam = match target {
            Target::Resource(res) => self.resource_to_camera.get(res.as_str()).cloned(),
            Target::Node(_) => None,
        };
        let verb = canonical_verb(name, target);
        let (outcome, status_code, output, detail) = match verb {
            Some("list") => self.act_list(),
            Some("modes") => self.act_modes(args, resource_cam.as_deref()),
            Some("switch_mode") => self.act_switch_mode(args, resource_cam.as_deref()),
            Some("controls") => self.act_controls(args, resource_cam.as_deref()),
            Some("set_control") => self.act_set_control(args, resource_cam.as_deref()),
            Some("set_isp_outputs") => self.act_set_isp_outputs(args, resource_cam.as_deref()),
            Some("set_preview") => self.act_set_preview(args, resource_cam.as_deref()),
            Some("set_phase") => self.act_set_phase(args, resource_cam.as_deref()),
            Some("start") => self.act_start(args, resource_cam.as_deref()),
            Some("stop") => self.act_stop(args, resource_cam.as_deref()),
            Some("record.start") => self.act_record_start(args, resource_cam.as_deref()),
            Some("record.stop") => self.act_record_stop(args, resource_cam.as_deref()),
            Some("record.status") => self.act_record_status(args, resource_cam.as_deref()),
            _ => (
                Outcome::Rejected,
                code::NOT_FOUND,
                Vec::new(),
                format!("unknown styx action: {name}"),
            ),
        };
        self.requests
            .finish_with_code(call, outcome, status_code, &output, &detail)?;
        // Immediately reflect state-mutating actions onto Orion topics & resources.
        if outcome == Outcome::Succeeded
            && matches!(
                verb,
                Some(
                    "switch_mode"
                        | "set_control"
                        | "set_isp_outputs"
                        | "set_preview"
                        | "set_phase"
                        | "start"
                        | "stop"
                        | "record.start"
                        | "record.stop"
                )
            )
        {
            let _ = self.refresh_mirror();
        }
        Ok(())
    }

    #[inline(never)]
    fn act_list(&mut self) -> (Outcome, u32, Vec<u8>, String) {
        match self.client.list() {
            Ok(listing) => {
                let reply =
                    ListReply::from_listing(&listing, |id| self.recordings.is_recording(id));
                json_ok(&reply)
            }
            Err(err) => err_reply(map_control_error(&err)),
        }
    }

    #[inline(never)]
    fn act_modes(
        &mut self,
        args: &[u8],
        default_cam: Option<&str>,
    ) -> (Outcome, u32, Vec<u8>, String) {
        let camera = match parse_camera_arg(args, default_cam) {
            Ok(cam) => cam,
            Err(e) => return e,
        };
        match self.client.mode_listing(&camera) {
            Ok(listing) => json_ok(&ModesReply::from(&listing)),
            Err(err) => err_reply(map_control_error(&err)),
        }
    }

    #[inline(never)]
    fn act_switch_mode(
        &mut self,
        args: &[u8],
        default_cam: Option<&str>,
    ) -> (Outcome, u32, Vec<u8>, String) {
        let mut ask: SwitchModeAsk = match parse_json(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if let Err(e) = fill_camera(&mut ask.camera, default_cam) {
            return e;
        }
        match self.client.switch_mode(
            &ask.camera,
            ask.width,
            ask.height,
            ask.fps_milli,
            ask.format.as_deref(),
        ) {
            Ok(answer) => json_ok(&SwitchModeReply::from(answer)),
            Err(err) => err_reply(map_control_error(&err)),
        }
    }

    #[inline(never)]
    fn act_controls(
        &mut self,
        args: &[u8],
        default_cam: Option<&str>,
    ) -> (Outcome, u32, Vec<u8>, String) {
        let camera = match parse_camera_arg(args, default_cam) {
            Ok(cam) => cam,
            Err(e) => return e,
        };
        match self.client.controls(&camera) {
            Ok(answer) => json_ok(&ControlsReply::from(&answer)),
            Err(err) => err_reply(map_control_error(&err)),
        }
    }

    #[inline(never)]
    fn act_set_control(
        &mut self,
        args: &[u8],
        default_cam: Option<&str>,
    ) -> (Outcome, u32, Vec<u8>, String) {
        let mut ask: SetControlAsk = match parse_json(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if let Err(e) = fill_camera(&mut ask.camera, default_cam) {
            return e;
        }
        let result = match &ask.target {
            SetControlTarget::Named { name, value } => {
                self.client
                    .set_named_applied(&ask.camera, name, value, ask.frame)
            }
            SetControlTarget::Device { id, value } => self
                .client
                .set_device(&ask.camera, *id, *value)
                .map(|()| None),
            SetControlTarget::DeviceReal { id, value } => self
                .client
                .set_device_real(&ask.camera, *id, *value)
                .map(|()| None),
        };
        match result {
            Ok(applied) => json_ok(&SetControlReply {
                ok: true,
                applied: applied.map(AppliedReply::from),
            }),
            Err(err) => err_reply(map_control_error(&err)),
        }
    }

    #[inline(never)]
    fn act_set_isp_outputs(
        &mut self,
        args: &[u8],
        default_cam: Option<&str>,
    ) -> (Outcome, u32, Vec<u8>, String) {
        let mut ask: SetIspOutputsAsk = match parse_json(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if let Err(e) = fill_camera(&mut ask.camera, default_cam) {
            return e;
        }
        match self.client.set_isp_outputs(&ask.camera, &ask.as_isp_ask()) {
            Ok(answer) => json_ok(&SetIspOutputsReply::from(answer)),
            Err(err) => err_reply(map_control_error(&err)),
        }
    }

    #[inline(never)]
    fn act_set_preview(
        &mut self,
        args: &[u8],
        default_cam: Option<&str>,
    ) -> (Outcome, u32, Vec<u8>, String) {
        let mut ask: SetPreviewAsk = match parse_json(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if let Err(e) = fill_camera(&mut ask.camera, default_cam) {
            return e;
        }
        match self.client.set_preview(&ask.camera, &ask.to_client_ask()) {
            Ok(answer) => json_ok(&SetPreviewReply::from(answer)),
            Err(err) => err_reply(map_control_error(&err)),
        }
    }

    #[inline(never)]
    fn act_set_phase(
        &mut self,
        args: &[u8],
        default_cam: Option<&str>,
    ) -> (Outcome, u32, Vec<u8>, String) {
        let mut ask: SetPhaseAsk = match parse_json(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if let Err(e) = fill_camera(&mut ask.camera, default_cam) {
            return e;
        }
        let grid = match (ask.reference_ns, ask.period_ns) {
            (Some(reference_ns), Some(period_ns)) if period_ns > 0 => {
                Some((reference_ns, period_ns))
            }
            (None, None) => None,
            _ => {
                return (
                    Outcome::Rejected,
                    code::INVALID,
                    Vec::new(),
                    "set_phase: reference_ns and period_ns (above 0) together, or neither for off"
                        .to_owned(),
                );
            }
        };
        match self.client.set_phase(&ask.camera, grid) {
            Ok(()) => json_ok(&AckReply { ok: true }),
            Err(err) => err_reply(map_control_error(&err)),
        }
    }

    #[inline(never)]
    fn act_start(
        &mut self,
        args: &[u8],
        default_cam: Option<&str>,
    ) -> (Outcome, u32, Vec<u8>, String) {
        let camera = match parse_camera_arg(args, default_cam) {
            Ok(cam) => cam,
            Err(e) => return e,
        };
        match self.client.start(&camera) {
            Ok(()) => json_ok(&AckReply { ok: true }),
            Err(err) => err_reply(map_control_error(&err)),
        }
    }

    #[inline(never)]
    fn act_stop(
        &mut self,
        args: &[u8],
        default_cam: Option<&str>,
    ) -> (Outcome, u32, Vec<u8>, String) {
        let camera = match parse_camera_arg(args, default_cam) {
            Ok(cam) => cam,
            Err(e) => return e,
        };
        match self.client.stop(&camera) {
            Ok(()) => json_ok(&AckReply { ok: true }),
            Err(err) => err_reply(map_control_error(&err)),
        }
    }

    #[inline(never)]
    fn act_record_start(
        &mut self,
        args: &[u8],
        default_cam: Option<&str>,
    ) -> (Outcome, u32, Vec<u8>, String) {
        let mut ask: RecordStartAsk = match parse_json(args) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if let Err(e) = fill_camera(&mut ask.camera, default_cam) {
            return e;
        }
        let camera_line = match self.client.camera(&ask.camera) {
            Ok(cam) => cam,
            Err(err) => return err_reply(map_control_error(&err)),
        };
        match self.recordings.start(
            &camera_line,
            ask.stream,
            PathBuf::from(&ask.path),
            ask.queue_bytes,
            RecordLimits {
                seconds: ask.max_seconds.filter(|&s| s > 0),
                bytes: ask.max_bytes.filter(|&b| b > 0),
            },
            self.recordings_dir.as_deref(),
        ) {
            Ok(status) => json_ok(&status),
            Err(err) => (err.outcome, err.code, Vec::new(), err.detail),
        }
    }

    #[inline(never)]
    fn act_record_stop(
        &mut self,
        args: &[u8],
        default_cam: Option<&str>,
    ) -> (Outcome, u32, Vec<u8>, String) {
        let camera = match parse_camera_arg(args, default_cam) {
            Ok(cam) => cam,
            Err(e) => return e,
        };
        match self.recordings.stop(&camera) {
            Ok(status) => json_ok(&status),
            Err(err) => (err.outcome, err.code, Vec::new(), err.detail),
        }
    }

    #[inline(never)]
    fn act_record_status(
        &mut self,
        args: &[u8],
        default_cam: Option<&str>,
    ) -> (Outcome, u32, Vec<u8>, String) {
        let ask: RecordStatusAsk = if args.is_empty() {
            RecordStatusAsk::default()
        } else {
            match parse_json(args) {
                Ok(v) => v,
                Err(e) => return e,
            }
        };
        let camera = ask
            .camera
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(default_cam);
        match self.recordings.status(camera) {
            Ok(recordings) => json_ok(&RecordStatusListReply { recordings }),
            Err(err) => (err.outcome, err.code, Vec::new(), err.detail),
        }
    }
}

impl Drop for ControlBridge {
    fn drop(&mut self) {
        self.recordings.stop_all();
        let mirrored = std::mem::take(&mut self.mirrored);
        for (_, mut cam) in mirrored {
            let _ = publish_gone(&mut cam.status);
            let _ = cam.resource.withdraw();
        }
    }
}

fn canonical_verb<'a>(name: &'a str, target: &Target) -> Option<&'a str> {
    match target {
        Target::Node(_) => name.strip_prefix("styx."),
        Target::Resource(res) => name
            .strip_prefix(res.as_str())
            .and_then(|rest| rest.strip_prefix('.')),
    }
}

fn camera_labels(cam: &CameraLine) -> Vec<(String, String)> {
    let mut labels = vec![("styx.camera_id".to_owned(), cam.id.clone())];
    if let Some(owner) = &cam.owner {
        labels.push(("styx.owner".to_owned(), owner.clone()));
    }
    if let Some(sock) = &cam.socket {
        labels.push(("styx.socket".to_owned(), sock.display().to_string()));
    }
    if let Some(isp) = &cam.isp {
        labels.push(("styx.isp".to_owned(), isp.clone()));
    }
    if let Some(sock) = &cam.isp_sockets[0] {
        labels.push(("styx.isp0_socket".to_owned(), sock.display().to_string()));
    }
    if let Some(sock) = &cam.isp_sockets[1] {
        labels.push(("styx.isp1_socket".to_owned(), sock.display().to_string()));
    }
    if let Some(out0) = &cam.isp_outputs[0] {
        labels.push(("styx.isp_out0".to_owned(), out0.clone()));
    }
    if let Some(out1) = &cam.isp_outputs[1] {
        labels.push(("styx.isp_out1".to_owned(), out1.clone()));
    }
    labels
}

fn publish_status_fields(
    publisher: &mut Publisher,
    prev: Option<&StatusSnapshot>,
    s: &StatusSnapshot,
) -> Result<(), ControlBridgeError> {
    let time = SampleTime::now();
    let max = STATUS_MAX_PAYLOAD as usize;
    if prev.is_none_or(|p| p.state != s.state) {
        publisher.publish(FieldId(0), time, cut_utf8(&s.state, max).as_bytes())?;
    }
    if prev.is_none_or(|p| p.owner != s.owner) {
        publisher.publish(FieldId(1), time, cut_utf8(&s.owner, max).as_bytes())?;
    }
    if prev.is_none_or(|p| p.health != s.health) {
        publisher.publish(FieldId(2), time, cut_utf8(&s.health, max).as_bytes())?;
    }
    if prev.is_none_or(|p| p.frames != s.frames) {
        publisher.publish(FieldId(3), time, &s.frames.to_le_bytes())?;
    }
    if prev.is_none_or(|p| p.controls_seq != s.controls_seq) {
        publisher.publish(FieldId(4), time, &s.controls_seq.to_le_bytes())?;
    }
    if prev.is_none_or(|p| p.isp != s.isp) {
        publisher.publish(FieldId(5), time, cut_utf8(&s.isp, max).as_bytes())?;
    }
    if prev.is_none_or(|p| p.isp_3a != s.isp_3a) {
        publisher.publish(FieldId(6), time, cut_utf8(&s.isp_3a, max).as_bytes())?;
    }
    if prev.is_none_or(|p| p.ae_state != s.ae_state) {
        publisher.publish(FieldId(7), time, cut_utf8(&s.ae_state, max).as_bytes())?;
    }
    if prev.is_none_or(|p| p.colour_temperature != s.colour_temperature) {
        publisher.publish(FieldId(8), time, &s.colour_temperature.to_le_bytes())?;
    }
    if prev.is_none_or(|p| p.recording != s.recording) {
        publisher.publish(FieldId(9), time, &[u8::from(s.recording)])?;
    }
    if prev.is_none_or(|p| p.last_error != s.last_error) {
        publisher.publish(FieldId(10), time, cut_utf8(&s.last_error, max).as_bytes())?;
    }
    if prev.is_none_or(|p| p.preview_bytes_per_sec != s.preview_bytes_per_sec) {
        let preview_mbps = s.preview_bytes_per_sec as f64 * 8.0 / 1_000_000.0;
        publisher.publish(FieldId(11), time, &s.preview_bytes_per_sec.to_le_bytes())?;
        publisher.publish(FieldId(12), time, &preview_mbps.to_le_bytes())?;
    }
    if prev.is_none_or(|p| p.preview_avg_frame_bytes != s.preview_avg_frame_bytes) {
        publisher.publish(FieldId(13), time, &s.preview_avg_frame_bytes.to_le_bytes())?;
    }
    if prev.is_none_or(|p| p.preview_achieved_fps_milli != s.preview_achieved_fps_milli) {
        let preview_fps = s.preview_achieved_fps_milli as f64 / 1000.0;
        publisher.publish(FieldId(14), time, &preview_fps.to_le_bytes())?;
    }
    if prev.is_none_or(|p| p.phase != s.phase) {
        publisher.publish(FieldId(15), time, cut_utf8(&s.phase, max).as_bytes())?;
    }
    if prev.is_none_or(|p| p.phase_err_us != s.phase_err_us) {
        publisher.publish(FieldId(16), time, &s.phase_err_us.to_le_bytes())?;
    }
    if prev.is_none_or(|p| p.phase_nudges != s.phase_nudges) {
        publisher.publish(FieldId(17), time, &s.phase_nudges.to_le_bytes())?;
    }
    Ok(())
}

fn publish_gone(publisher: &mut Publisher) -> Result<(), ControlBridgeError> {
    let time = SampleTime::now();
    publisher.publish(FieldId(0), time, b"gone")?;
    publisher.publish(FieldId(9), time, &[0])?;
    Ok(())
}

fn cut_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[inline(never)]
fn json_parse_err(e: serde_json::Error) -> (Outcome, u32, Vec<u8>, String) {
    (
        Outcome::Rejected,
        code::INVALID,
        Vec::new(),
        format!("invalid JSON arguments: {e}"),
    )
}

fn parse_json<T: serde::de::DeserializeOwned>(
    args: &[u8],
) -> Result<T, (Outcome, u32, Vec<u8>, String)> {
    serde_json::from_slice(args).map_err(json_parse_err)
}

fn parse_camera_arg(
    args: &[u8],
    default_cam: Option<&str>,
) -> Result<String, (Outcome, u32, Vec<u8>, String)> {
    let mut camera = if args.is_empty() {
        String::new()
    } else {
        let ask: CameraAsk = parse_json(args)?;
        ask.camera
    };
    fill_camera(&mut camera, default_cam)?;
    Ok(camera)
}

fn fill_camera(
    camera: &mut String,
    default_cam: Option<&str>,
) -> Result<(), (Outcome, u32, Vec<u8>, String)> {
    if camera.is_empty()
        && let Some(default) = default_cam
    {
        *camera = default.to_owned();
    }
    if camera.is_empty() {
        return Err((
            Outcome::Rejected,
            code::INVALID,
            Vec::new(),
            "camera id is required".to_owned(),
        ));
    }
    Ok(())
}

#[inline(never)]
fn json_reply_result(res: Result<Vec<u8>, serde_json::Error>) -> (Outcome, u32, Vec<u8>, String) {
    match res {
        Ok(bytes) if bytes.len() <= MAX_REPLY_BYTES => {
            (Outcome::Succeeded, 0, bytes, String::new())
        }
        Ok(bytes) => (
            Outcome::Failed,
            code::SERVICE,
            Vec::new(),
            format!(
                "reply is {} bytes, over the {} byte Orion limit",
                bytes.len(),
                MAX_REPLY_BYTES
            ),
        ),
        Err(e) => (
            Outcome::Failed,
            code::SERVICE,
            Vec::new(),
            format!("encode reply: {e}"),
        ),
    }
}

fn json_ok<T: serde::Serialize>(value: &T) -> (Outcome, u32, Vec<u8>, String) {
    json_reply_result(serde_json::to_vec(value))
}

fn err_reply(mapped: (Outcome, u32, String)) -> (Outcome, u32, Vec<u8>, String) {
    (mapped.0, mapped.1, Vec::new(), mapped.2)
}
