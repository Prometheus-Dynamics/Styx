//! The service's journal: every warning, error and state change of a camera as one line on
//! stderr (the journal under systemd), with the camera's id and the reason. No line per frame.
//!
//! A thread of its own ([`watch`]) reads each camera's status four times a second and writes what
//! changed: its state (`state streaming -> backoff: <reason>`), its health, a new error while the
//! state stays, and failures that came and went between two reads (`3 failures since the last
//! line: <reason>`). It reads the status the control socket shows, so it needs neither the scan
//! (which waits on the daemon) nor the control socket's clients (the bridge, Orion): a stuck
//! client or daemon leaves a line all the same. A camera that changes often is limited
//! ([`PER_WINDOW`] lines in [`WINDOW`]); the lines left out are counted on the next one. A control
//! write the camera refused or did not answer is a line too ([`note`]), limited per camera and
//! kind: the first, then a count.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::service::Shared;
use crate::slot::{CameraStatus, Health, State};

/// How often the watcher reads the cameras' status.
pub(crate) const EVERY: Duration = Duration::from_millis(250);
/// The window a camera's lines are counted in.
pub(crate) const WINDOW: Duration = Duration::from_secs(10);
/// The most lines one camera writes in a window; more are counted, not written.
pub(crate) const PER_WINDOW: u32 = 8;
/// Lines kept in memory for [`recent`] (tests read them; the journal has them all).
const KEPT: usize = 256;

static RECENT: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static NOTES: Mutex<BTreeMap<String, Limit>> = Mutex::new(BTreeMap::new());

/// Writes one line to stderr and keeps it for [`recent`].
pub(crate) fn line(text: &str) {
    eprintln!("styx-service: {text}");
    let mut kept = RECENT.lock().unwrap_or_else(PoisonError::into_inner);
    if kept.len() == KEPT {
        kept.pop_front();
    }
    kept.push_back(text.to_string());
}

/// The service's latest journal lines in this process, oldest first, without the
/// `styx-service: ` prefix. For tests: the journal itself has every line.
#[doc(hidden)]
pub fn recent() -> Vec<String> {
    RECENT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .cloned()
        .collect()
}

/// A line limited per window: how many were written in it and how many left out.
#[derive(Debug, Clone, Copy)]
struct Limit {
    since: Instant,
    written: u32,
    left_out: u64,
}

impl Limit {
    fn new(now: Instant) -> Self {
        Self {
            since: now,
            written: 0,
            left_out: 0,
        }
    }

    /// Whether a line may go out now, with the count of those left out before it (once).
    fn admit(&mut self, now: Instant, per_window: u32) -> Option<u64> {
        if now.duration_since(self.since) >= WINDOW {
            self.since = now;
            self.written = 0;
        }
        if self.written >= per_window {
            self.left_out += 1;
            return None;
        }
        self.written += 1;
        Some(std::mem::take(&mut self.left_out))
    }
}

/// The text with every run of digits as `#`: two reasons that differ only in a count or a time
/// are the same reason.
fn shape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_digits = false;
    for c in text.chars() {
        if c.is_ascii_digit() {
            if !in_digits {
                out.push('#');
            }
            in_digits = true;
        } else {
            in_digits = false;
            out.push(c);
        }
    }
    out
}

fn left_out_suffix(left_out: u64) -> String {
    if left_out == 0 {
        String::new()
    } else {
        format!(" ({left_out} earlier lines left out)")
    }
}

/// A control write on camera `id` the camera refused or did not answer: one line, the first of
/// a kind and then one a window with the count since.
pub(crate) fn note(id: &str, kind: &str, text: &str) {
    let now = Instant::now();
    let key = format!("{id}\u{0}{kind}");
    let admitted = NOTES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(key)
        .or_insert_with(|| Limit::new(now))
        .admit(now, 1);
    if let Some(left_out) = admitted {
        let more = if left_out == 0 {
            String::new()
        } else {
            format!(" ({left_out} more since the last line)")
        };
        line(&format!("camera {id}: {kind}: {text}{more}"));
    }
}

/// What the watcher last saw of one camera.
#[derive(Debug)]
struct Seen {
    state: State,
    health: String,
    error: Option<String>,
    total_failures: u64,
    isp_stall: Option<String>,
    limit: Limit,
}

/// The camera watcher: compares each status with the last one seen and says what changed.
#[derive(Debug, Default)]
pub(crate) struct Watcher {
    seen: BTreeMap<String, Seen>,
}

impl Watcher {
    /// The lines for what changed since the last call, for the cameras in `statuses`.
    pub(crate) fn observe(&mut self, statuses: &[CameraStatus], now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        for status in statuses {
            let health = health_line(&status.health);
            let error = status.last_error.as_deref().map(str::to_string);
            let Some(seen) = self.seen.get_mut(&status.id) else {
                lines.push(format!(
                    "camera {}: {}{}",
                    status.id,
                    status.state,
                    reason(status)
                ));
                self.seen.insert(
                    status.id.clone(),
                    Seen {
                        state: status.state,
                        health,
                        error,
                        total_failures: status.total_failures,
                        isp_stall: status.isp.stall.clone(),
                        limit: Limit::new(now),
                    },
                );
                continue;
            };
            let mut said: Vec<String> = Vec::new();
            if seen.state != status.state {
                said.push(format!(
                    "state {} -> {}{}",
                    seen.state,
                    status.state,
                    reason(status)
                ));
            } else if status.total_failures > seen.total_failures {
                said.push(format!(
                    "{} failures since the last line{}",
                    status.total_failures - seen.total_failures,
                    reason(status)
                ));
            } else if !matches!(status.state, State::Streaming | State::RawOnly)
                && error.as_deref().map(shape) != seen.error.as_deref().map(shape)
                && let Some(error) = &error
            {
                said.push(format!("{}: {error}", status.state));
            }
            if shape(&health) != shape(&seen.health) {
                said.push(format!("health {health}"));
            }
            match (&seen.isp_stall, &status.isp.stall) {
                (None, Some(now)) => said.push(format!("isp held up: {now}")),
                (Some(was), None) => said.push(format!("isp held up, ended: {was}")),
                _ => {}
            }
            seen.isp_stall.clone_from(&status.isp.stall);
            seen.state = status.state;
            seen.health = health;
            seen.error = error;
            seen.total_failures = status.total_failures;
            for text in said {
                if let Some(left_out) = seen.limit.admit(now, PER_WINDOW) {
                    lines.push(format!(
                        "camera {}: {text}{}",
                        status.id,
                        left_out_suffix(left_out)
                    ));
                }
            }
        }
        let listed: Vec<&str> = statuses.iter().map(|s| s.id.as_str()).collect();
        self.seen.retain(|id, _| {
            let kept = listed.contains(&id.as_str());
            if !kept {
                lines.push(format!("camera {id}: no longer served"));
            }
            kept
        });
        lines
    }
}

fn health_line(health: &Health) -> String {
    health.to_string()
}

/// `: <last error>` for a camera with no frames, with its failures in a row.
fn reason(status: &CameraStatus) -> String {
    if matches!(status.state, State::Streaming | State::RawOnly) {
        return String::new();
    }
    let mut out = String::new();
    if let Some(error) = &status.last_error {
        out.push_str(": ");
        out.push_str(error);
    }
    if status.failures > 0 {
        out.push_str(&format!(" (failures in a row {})", status.failures));
    }
    out
}

/// The watcher's thread: every [`EVERY`] until the service shuts down.
pub(crate) fn watch(shared: &Arc<Shared>) {
    let mut watcher = Watcher::default();
    while !shared.shutdown.load(Ordering::Acquire) {
        let statuses: Vec<CameraStatus> = shared
            .slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(|slot| slot.snapshot())
            .collect();
        for text in watcher.observe(&statuses, Instant::now()) {
            line(&text);
        }
        let until = Instant::now() + EVERY;
        while Instant::now() < until && !shared.shutdown.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(id: &str, state: State, error: Option<&str>, failures: u64) -> CameraStatus {
        let (commands, _) = std::sync::mpsc::channel();
        let mut s = crate::slot::Slot::new(id.to_string(), Default::default(), commands).snapshot();
        s.state = state;
        s.last_error = error.map(str::to_string);
        s.total_failures = failures;
        s
    }

    #[test]
    fn a_change_of_state_health_or_error_is_one_line_and_a_quiet_camera_none() {
        let mut w = Watcher::default();
        let t = Instant::now();
        let first = w.observe(&[status("cam0", State::Streaming, None, 0)], t);
        assert_eq!(first, vec!["camera cam0: streaming"]);
        assert!(
            w.observe(&[status("cam0", State::Streaming, None, 0)], t)
                .is_empty()
        );
        let down = w.observe(
            &[status(
                "cam0",
                State::Backoff,
                Some("lemnos: connect: refused"),
                1,
            )],
            t,
        );
        assert_eq!(
            down,
            vec!["camera cam0: state streaming -> backoff: lemnos: connect: refused"]
        );
        // The same reason with another number is the same reason.
        let mut s = status("cam0", State::Backoff, Some("no frame for 2100 ms"), 1);
        assert_eq!(
            w.observe(&[s.clone()], t),
            vec!["camera cam0: backoff: no frame for 2100 ms"]
        );
        s.last_error = Some("no frame for 2350 ms".to_string());
        assert!(w.observe(&[s.clone()], t).is_empty());
        // Failures that came and went between two reads.
        s.total_failures = 4;
        assert_eq!(
            w.observe(&[s], t),
            vec!["camera cam0: 3 failures since the last line: no frame for 2350 ms"]
        );
        let mut back = status("cam0", State::Streaming, None, 4);
        back.health = Health::Failed("no frame for 2500 ms since frame 12".to_string());
        assert_eq!(
            w.observe(&[back.clone()], t),
            vec![
                "camera cam0: state backoff -> streaming",
                "camera cam0: health failed (no frame for 2500 ms since frame 12)"
            ]
        );
        back.health = Health::Healthy;
        assert_eq!(w.observe(&[back], t), vec!["camera cam0: health healthy"]);
        assert_eq!(w.observe(&[], t), vec!["camera cam0: no longer served"]);
    }

    #[test]
    fn a_soft_isp_frame_held_up_is_a_line_as_it_begins_and_as_it_ends() {
        let mut w = Watcher::default();
        let t = Instant::now();
        let mut s = status("cam0", State::Streaming, None, 0);
        let _ = w.observe(&[s.clone()], t);
        s.isp.stall = Some("soft ISP helper 2 in band 7 for 1000 ms".to_string());
        assert_eq!(
            w.observe(&[s.clone()], t),
            vec!["camera cam0: isp held up: soft ISP helper 2 in band 7 for 1000 ms"]
        );
        s.isp.stall = Some("soft ISP helper 2 in band 7 for 2000 ms".to_string());
        assert!(
            w.observe(&[s.clone()], t).is_empty(),
            "one line while it lasts"
        );
        s.isp.stall = None;
        assert_eq!(
            w.observe(&[s], t),
            vec!["camera cam0: isp held up, ended: soft ISP helper 2 in band 7 for 2000 ms"]
        );
    }

    #[test]
    fn a_camera_that_flaps_is_limited_and_the_lines_left_out_are_counted() {
        let mut w = Watcher::default();
        let t = Instant::now();
        let _ = w.observe(&[status("cam0", State::Streaming, None, 0)], t);
        let mut written = 0;
        for i in 0..40u64 {
            let state = if i % 2 == 0 {
                State::Backoff
            } else {
                State::Streaming
            };
            written += w
                .observe(&[status("cam0", state, Some("x"), i + 1)], t)
                .len();
        }
        assert_eq!(written, PER_WINDOW as usize);
        let later = t + WINDOW;
        let lines = w.observe(&[status("cam0", State::Backoff, Some("x"), 41)], later);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].ends_with(&format!("({} earlier lines left out)", 40 - PER_WINDOW)),
            "{lines:?}"
        );
    }

    #[test]
    fn a_refused_control_write_is_the_first_line_then_one_a_window_with_the_count() {
        let id = "journal-test-cam";
        for _ in 0..5 {
            note(id, "control set exposure", "the camera did not answer");
        }
        let mine: Vec<String> = recent()
            .into_iter()
            .filter(|l| l.starts_with(&format!("camera {id}:")))
            .collect();
        assert_eq!(
            mine,
            vec![format!(
                "camera {id}: control set exposure: the camera did not answer"
            )]
        );
    }
}
