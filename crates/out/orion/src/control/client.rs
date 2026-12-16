//! Typed Orion caller for the `styx.*` control bridge.

use std::time::Duration;

use orion::Orion;
use orion::actions::{ActionCall, Outcome, Target};
use orion::types::NodeName;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::control::wire::{
    ACTION_CONTROLS, ACTION_LIST, ACTION_MODES, ACTION_RECORD_START, ACTION_RECORD_STATUS,
    ACTION_RECORD_STOP, ACTION_SET_CONTROL, ACTION_SET_ISP_OUTPUTS, ACTION_SET_PHASE,
    ACTION_SET_PREVIEW, ACTION_START, ACTION_STOP, ACTION_SWITCH_MODE, AckReply, AppliedReply,
    CameraAsk, ControlsReply, ListReply, ModesReply, RecordStartAsk, RecordStatusAsk,
    RecordStatusListReply, RecordStatusReply, SetControlAsk, SetControlReply, SetControlTarget,
    SetIspOutputsAsk, SetIspOutputsReply, SetPhaseAsk, SetPreviewAsk, SetPreviewReply, StreamKind,
    SwitchModeAsk, SwitchModeReply,
};

/// Default timeout for a `styx.*` Orion action call.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a [`ControlBridgeClient`] call failed.
#[derive(Debug)]
pub enum BridgeCallError {
    /// Orion transport or session error.
    Orion(orion::Error),
    /// The action ended with a non-`Succeeded` outcome.
    Action {
        outcome: Outcome,
        code: u32,
        detail: String,
    },
    /// Reply payload was not valid JSON for the expected response type.
    Decode(serde_json::Error),
}

impl std::fmt::Display for BridgeCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Orion(err) => write!(f, "orion: {err}"),
            Self::Action {
                outcome,
                code,
                detail,
            } => write!(f, "action {outcome:?} (code {code}): {detail}"),
            Self::Decode(err) => write!(f, "decode reply: {err}"),
        }
    }
}

impl std::error::Error for BridgeCallError {}

impl From<orion::Error> for BridgeCallError {
    fn from(err: orion::Error) -> Self {
        Self::Orion(err)
    }
}

impl From<orion::ClientError> for BridgeCallError {
    fn from(err: orion::ClientError) -> Self {
        Self::Orion(orion::Error::Client(err))
    }
}

/// Typed Orion client for calling `styx.*` actions served by [`crate::control::ControlBridge`].
#[derive(Debug, Clone)]
pub struct ControlBridgeClient {
    orion: Orion,
    target: Target,
    timeout: Duration,
}

impl ControlBridgeClient {
    /// Creates a client targeting `styx.*` actions on the local connected Orion node.
    #[must_use]
    pub fn local(orion: Orion) -> Self {
        let node = orion.welcomed().node;
        Self::for_node(orion, node)
    }

    /// Creates a client targeting `styx.*` actions on `node`.
    #[must_use]
    pub const fn for_node(orion: Orion, node: NodeName) -> Self {
        Self {
            orion,
            target: Target::Node(node),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Overrides the per-call timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Lists all cameras and copy counters (`styx.list`).
    pub fn list(&self) -> Result<ListReply, BridgeCallError> {
        self.call_raw(ACTION_LIST, &[])
    }

    /// Lists sensor modes and V4L2 ranges for `camera` (`styx.modes`).
    pub fn modes(&self, camera: &str) -> Result<ModesReply, BridgeCallError> {
        self.call(
            ACTION_MODES,
            &CameraAsk {
                camera: camera.to_owned(),
            },
        )
    }

    /// Switches `camera`'s sensor mode (`styx.switch_mode`).
    pub fn switch_mode(&self, ask: &SwitchModeAsk) -> Result<SwitchModeReply, BridgeCallError> {
        self.call(ACTION_SWITCH_MODE, ask)
    }

    /// Lists standard and device controls for `camera` (`styx.controls`).
    pub fn controls(&self, camera: &str) -> Result<ControlsReply, BridgeCallError> {
        self.call(
            ACTION_CONTROLS,
            &CameraAsk {
                camera: camera.to_owned(),
            },
        )
    }

    /// Sets a standard, 3A/ISP named, or device control (`styx.set_control`).
    pub fn set_control(&self, ask: &SetControlAsk) -> Result<(), BridgeCallError> {
        self.set_control_applied(ask).map(|_| ())
    }

    /// [`Self::set_control`], with the value applied when it was outside what the mode allows now
    /// and the service applied its nearest bound (`None`: applied as asked).
    pub fn set_control_applied(
        &self,
        ask: &SetControlAsk,
    ) -> Result<Option<AppliedReply>, BridgeCallError> {
        let reply: SetControlReply = self.call(ACTION_SET_CONTROL, ask)?;
        Ok(reply.applied)
    }

    /// Convenience helper: sets a named control (`exposure`, `gain`, `ae`, `awb`, `ev`,
    /// `colour_temperature`, `flicker`, etc.) on `camera`.
    pub fn set_named(
        &self,
        camera: &str,
        name: &str,
        value: &str,
        frame: u64,
    ) -> Result<(), BridgeCallError> {
        self.set_control(&SetControlAsk {
            camera: camera.to_owned(),
            target: SetControlTarget::Named {
                name: name.to_owned(),
                value: value.to_owned(),
            },
            frame,
        })
    }

    /// Configures `camera`'s processed ISP outputs (`styx.set_isp_outputs`).
    pub fn set_isp_outputs(
        &self,
        ask: &SetIspOutputsAsk,
    ) -> Result<SetIspOutputsReply, BridgeCallError> {
        self.call(ACTION_SET_ISP_OUTPUTS, ask)
    }

    /// Tunes `camera`'s live preview pacing, width, and/or JPEG quality (`styx.set_preview`).
    pub fn set_preview(&self, ask: &SetPreviewAsk) -> Result<SetPreviewReply, BridgeCallError> {
        self.call(ACTION_SET_PREVIEW, ask)
    }

    /// Puts `camera`'s frames on a time grid, or takes it away (`styx.set_phase`).
    pub fn set_phase(&self, ask: &SetPhaseAsk) -> Result<(), BridgeCallError> {
        let _: AckReply = self.call(ACTION_SET_PHASE, ask)?;
        Ok(())
    }

    /// Starts `camera` manually (`styx.start`).
    pub fn start(&self, camera: &str) -> Result<(), BridgeCallError> {
        let _: AckReply = self.call(
            ACTION_START,
            &CameraAsk {
                camera: camera.to_owned(),
            },
        )?;
        Ok(())
    }

    /// Stops `camera` manually (`styx.stop`).
    pub fn stop(&self, camera: &str) -> Result<(), BridgeCallError> {
        let _: AckReply = self.call(
            ACTION_STOP,
            &CameraAsk {
                camera: camera.to_owned(),
            },
        )?;
        Ok(())
    }

    /// Starts recording `camera`'s `stream` socket to `path` (`styx.record.start`).
    pub fn record_start(
        &self,
        camera: &str,
        stream: StreamKind,
        path: &str,
    ) -> Result<RecordStatusReply, BridgeCallError> {
        self.call(
            ACTION_RECORD_START,
            &RecordStartAsk {
                camera: camera.to_owned(),
                stream,
                path: path.to_owned(),
                queue_bytes: None,
                max_seconds: None,
                max_bytes: None,
            },
        )
    }

    /// Starts a recording as `ask` says (`styx.record.start`), limits included.
    pub fn record_start_with(
        &self,
        ask: &RecordStartAsk,
    ) -> Result<RecordStatusReply, BridgeCallError> {
        self.call(ACTION_RECORD_START, ask)
    }

    /// Stops an active recording for `camera` (`styx.record.stop`).
    pub fn record_stop(&self, camera: &str) -> Result<RecordStatusReply, BridgeCallError> {
        self.call(
            ACTION_RECORD_STOP,
            &CameraAsk {
                camera: camera.to_owned(),
            },
        )
    }

    /// Queries active and finished recordings (`styx.record.status`).
    pub fn record_status(
        &self,
        camera: Option<&str>,
    ) -> Result<RecordStatusListReply, BridgeCallError> {
        self.call(
            ACTION_RECORD_STATUS,
            &RecordStatusAsk {
                camera: camera.map(str::to_owned),
            },
        )
    }

    fn call<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        name: &str,
        req: &Req,
    ) -> Result<Resp, BridgeCallError> {
        let args = serde_json::to_vec(req).map_err(BridgeCallError::Decode)?;
        self.call_raw(name, &args)
    }

    fn call_raw<Resp: DeserializeOwned>(
        &self,
        name: &str,
        args: &[u8],
    ) -> Result<Resp, BridgeCallError> {
        let deadline_ms = u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX);
        let mut run = self.orion.run(&ActionCall {
            name,
            target: self.target.clone(),
            args,
            deadline_ms,
            detached: false,
        })?;
        let finished = run.finish(self.timeout)?;
        if finished.outcome != Outcome::Succeeded {
            return Err(BridgeCallError::Action {
                outcome: finished.outcome,
                code: finished.code,
                detail: finished.detail,
            });
        }
        serde_json::from_slice(&finished.output).map_err(BridgeCallError::Decode)
    }
}
