//! Orion control bridge (`styx.*`): mirrors `styx-service` cameras, controls, mode switches,
//! ISP output configuration and `.styxrec` recording onto Orion resources, topics and actions.

mod bridge;
mod client;
mod record;
mod wire;

pub use bridge::{
    BridgeConfig, CAMERA_STATUS_FIELDS, CAMERAS_FIELDS, ControlBridge, ControlBridgeError,
};
pub use client::{BridgeCallError, ControlBridgeClient};
pub use record::{RecordActionError, RecordLimits, RecordingsDir};
pub use wire::{
    ACTION_CONTROLS, ACTION_LIST, ACTION_MODES, ACTION_RECORD_START, ACTION_RECORD_STATUS,
    ACTION_RECORD_STOP, ACTION_SET_CONTROL, ACTION_SET_ISP_OUTPUTS, ACTION_SET_PHASE,
    ACTION_SET_PREVIEW, ACTION_START, ACTION_STOP, ACTION_SWITCH_MODE, AckReply, AppliedReply,
    CameraAsk, CameraSummary, ControlValueSummary, ControlsReply, CopySummary, CutReaderSummary,
    DeviceControlSummary, FROM_NEWEST, IspSecondAsk, IspSizeAsk, ListReply, MAX_REPLY_BYTES,
    MenuEntrySummary, ModeSummary, ModesReply, RESOURCE_KIND, RESOURCE_PREFIX, RangeSummary,
    RecordStartAsk, RecordStatusAsk, RecordStatusListReply, RecordStatusReply, SetControlAsk,
    SetControlReply, SetControlTarget, SetIspOutputsAsk, SetIspOutputsReply, SetPhaseAsk,
    SetPreviewAsk, SetPreviewReply, SpanSummary, StandardControlSummary, StreamKind, SwitchModeAsk,
    SwitchModeReply, TOPIC_CAMERAS, camera_resource_name, code, map_control_error,
};
