//! Choosing a backend per camera, and reading the chosen camera the same way whichever backend
//! owns it.
//!
//! The chooser ([`select`] and [`plan`], in [`choose`]) takes what each backend lists, through the
//! [`NativeLister`], [`LibcameraLister`] and [`V4l2Lister`] traits, and returns one owner per
//! camera with its reason. The real listers are in [`real`]. [`Capture`] is the one frame, control
//! and status surface; [`adapters`] puts the three backends' streams behind it.
//!
//! A camera's controls ([`controls`]) are styx-control-proto's types, which the control socket's
//! clients read its answers into.
//!
//! Rules, identity and the open questions are in the [`choose`] module documentation and the
//! PR text.

pub mod adapters;
pub mod capture;
pub mod choose;
pub mod listing;
pub mod real;

pub use capture::{
    Capture, CaptureError, Edge, PhaseState, PhaseStatus, PhaseTarget, RateReport, SensorTiming,
    Status,
};
pub use choose::{Config, Plan, Reason, Scope, SelectError, Selected, Skip, Skipped, plan, select};
pub use listing::{Anchor, Backend, LibcameraLister, ListError, Listed, NativeLister, V4l2Lister};
pub use styx_control_proto::info as controls;
pub use styx_control_proto::{
    Access, ControlsInfo, DeviceInfo, MenuEntry, NATIVE_TEST_PATTERN, Real, RealValues, RectValues,
    Refusal, Span, StandardInfo, parse_real, real_text,
};
