//! The version of Styx's inter-process surface, `styx-ipc`: the frame socket's handshake and ring
//! entry, the producer's state page, and (in the service) the control socket's requests and
//! answers. It is published by the control socket (`version`, and `ipc=` on `list`'s control
//! line), here, and in the C header (`STYX_IPC_MAJOR`, `STYX_IPC_MINOR`, `STYX_IPC_VERSION`).
//!
//! The promise, from the first release: a minor version only adds (a request, an answer's key, a
//! state word); a reader of an older minor of the same major keeps working. A major version may
//! remove or change anything. Nothing is released yet, so the version stays at 2.0 and does not
//! move until a release is cut: the service's tests hold the surface as it is now
//! (`tests/styx-ipc.surface`, updated in the same commit as any change to it), and from a release
//! on, they fail a change since the released surface that the bump does not allow.

use crate::state;
use crate::wire;

/// The major version: what may break.
pub const IPC_MAJOR: u16 = 2;
/// The minor version: what was added within the major.
pub const IPC_MINOR: u16 = 0;
/// `<major>.<minor>`, as the control socket says it.
pub const IPC_VERSION: &str = "2.0";

/// This crate's part of the surface, one item per line: the frame socket's handshake and entry
/// layout and the state page's words. A changed value is a removed item and an added one.
pub fn wire_surface() -> Vec<String> {
    let mut items = vec![
        format!("frame-socket handshake_version={}", wire::VERSION),
        format!("frame-socket offer_bytes={}", wire::OFFER_LEN),
        format!("frame-socket record_bytes={}", wire::RECORD_LEN),
        format!("frame-socket ack_bytes={}", wire::ACK_LEN),
        format!("frame-socket entry_meta_max={}", wire::META_MAX),
        format!("frame-socket user_max={}", wire::USER_MAX),
        format!("frame-socket descriptors_max={}", wire::MAX_DESCRIPTORS),
    ];
    for (name, word) in state::WORDS {
        items.push(format!("state-page word {name}={word}"));
    }
    items.push(format!(
        "state-page isp_reason_bytes={}",
        state::ISP_REASON_BYTES
    ));
    items
}
