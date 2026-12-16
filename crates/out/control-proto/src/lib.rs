//! The camera service's control protocol: text lines over a Unix socket, one request and its
//! answer at a time.
//!
//! - [`request`] writes the requests.
//! - [`answer`] reads the answers into types.
//! - [`info`] is a camera's controls as types, the same ones an in-process camera gives.
//!
//! An answer is zero or more lines and then `ok`, or one `err <why>` line. The service
//! (styx-service, whose `control` module documents every request) and its client
//! (styx-control-client, which adds the socket, the time limits and the retries) both use this
//! crate. It opens nothing and links no camera code, so a program with a connection of its own
//! can speak the protocol with it alone.

pub mod answer;
pub mod info;
pub mod request;

pub use answer::*;
pub use info::{
    Access, ControlsInfo, DeviceInfo, MenuEntry, NATIVE_TEST_PATTERN, Real, RealValues, RectValues,
    Refusal, Span, StandardInfo, parse_real, real_text,
};

use std::time::Duration;

/// The longest request line, in bytes, newline excluded.
pub const MAX_LINE: usize = 256;
/// The most words in a request.
pub const MAX_TOKENS: usize = 8;
/// The longest camera id a request may name.
pub const MAX_ID: usize = 128;
/// How long a `mode` or `isp` request may take to be answered: the new mode's start, or the return
/// to the mode before.
pub const SWITCH_ANSWER: Duration = Duration::from_secs(20);
