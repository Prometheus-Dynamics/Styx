//! The crate's integration tests, one module per file, built as one test binary (a
//! binary per file links the crate and its dependencies once per file).
//! scripts/test-layout.py fails the gate when a tests/*.rs file is in no binary.

mod common;

#[path = "aaa.rs"]
mod aaa;
#[path = "be_fairness.rs"]
mod be_fairness;
#[path = "exit.rs"]
mod exit;
#[path = "isp.rs"]
mod isp;
#[path = "journal.rs"]
mod journal;
#[path = "known_frames.rs"]
mod known_frames;
#[path = "manual_hold.rs"]
mod manual_hold;
#[path = "mode.rs"]
mod mode;
#[cfg(all(unix, feature = "multicall"))]
#[path = "multicall.rs"]
mod multicall;
#[cfg(feature = "preview")]
#[path = "preview.rs"]
mod preview;
#[path = "replay.rs"]
mod replay;
#[path = "service.rs"]
mod service;
#[path = "silence.rs"]
mod silence;
#[path = "socket_access.rs"]
mod socket_access;
#[path = "stall.rs"]
mod stall;
#[path = "steady.rs"]
mod steady;
#[path = "v4l2_modes.rs"]
mod v4l2_modes;
