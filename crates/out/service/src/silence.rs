//! A camera that goes silent comes back.
//!
//! A camera whose backend still says it streams, with no frame for too long, is reopened: the
//! attempt ends as a failure, and the worker's capped backoff opens it again, for as long as it
//! stays silent. This is the backstop for a fault no one reported, so what the silence looked
//! like is kept first ([`evidence`], [`keep`]): a reopen destroys it.
//!
//! **When a frame is expected** ([`styx_select::Capture::expects_frames`]): the backend streams,
//! and nothing has said why there are no frames. Not while the backend reports the camera failed
//! and retries it (an unplugged camera), nor while its consumer holds every buffer, nor in a
//! replay (its frames come when the recording says); a stopped camera has no attempt to end. A
//! camera that is silent by design (one set to an external trigger) says so in its config:
//! `reopen_when_silent = false`.
//!
//! **How long** ([`bound`]): three seconds, or ten frame periods if that is longer; five seconds
//! for a stream's first frame. Only time spent waiting for a frame counts, at most [`TURN_MAX`] a
//! wait: a process that was stopped or starved did not see a silence.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use styx_select::Capture;

use crate::slot::CameraStatus;

/// The shortest silence that reopens a camera that has delivered a frame.
pub(crate) const REOPEN_AFTER: Duration = Duration::from_secs(3);
/// The shortest for a stream that has not delivered its first frame.
pub(crate) const FIRST_FRAME: Duration = Duration::from_secs(5);
/// A silence is also at least this many frame periods.
const PERIODS: u32 = 10;
/// The most one wait adds to a silence.
const TURN_MAX: Duration = Duration::from_millis(200);

/// The files kept of each kind, and their bytes in all: the oldest go first.
const FILES_MAX: usize = 64;
const BYTES_MAX: u64 = 8 << 20;
const FILE_MAX: usize = 256 << 10;

/// The silence of one stream. A frame resets it, with no clock read; only a wait that ended with
/// none reads the time.
#[derive(Debug, Default)]
pub(crate) struct Watch {
    quiet: Duration,
    waited_at: Option<Duration>,
    delivered: bool,
}

impl Watch {
    /// A frame came.
    pub(crate) fn frame(&mut self) {
        self.quiet = Duration::ZERO;
        self.waited_at = None;
        self.delivered = true;
    }

    /// A wait ended at `now` with no frame. How long the silence is, once it is past the shortest
    /// bound; nothing while no frame is expected.
    pub(crate) fn waited(&mut self, now: Duration, expected: bool) -> Option<Duration> {
        if !expected {
            self.quiet = Duration::ZERO;
            self.waited_at = None;
            return None;
        }
        if let Some(before) = self.waited_at.replace(now) {
            self.quiet += now.saturating_sub(before).min(TURN_MAX);
        }
        (self.quiet > self.shortest()).then_some(self.quiet)
    }

    fn shortest(&self) -> Duration {
        if self.delivered {
            REOPEN_AFTER
        } else {
            FIRST_FRAME
        }
    }

    /// The silence that reopens this camera, at `milli` thousandths of a frame a second.
    pub(crate) fn bound(&self, milli: Option<u32>) -> Duration {
        let period = milli.filter(|&m| m > 0).map_or(Duration::ZERO, |m| {
            Duration::from_nanos(1_000_000_000_000 / u64::from(m))
        });
        self.shortest().max(period * PERIODS)
    }
}

/// How a silent camera's failure and health read.
pub(crate) const SILENT: &str = "silent, reopening";

/// A silence as a failure's text.
pub(crate) fn text(quiet: Duration) -> String {
    format!("no frame for {} ms", quiet.as_millis())
}

/// The text of the `attempt`th reopen in a row of a camera that went silent, for `why`.
pub(crate) fn reopening(attempt: u32, why: &str) -> String {
    format!("{SILENT}, attempt {attempt}: {why}")
}

/// What a silence looked like, before the reopen takes it away.
pub(crate) struct Evidence {
    /// One line each; together, the journal's record.
    pub facts: Vec<String>,
    /// More lines, for the file.
    pub detail: Vec<String>,
}

/// What a record is of: a camera that went silent, or one its consumers hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Silence,
    Held,
}

impl Kind {
    /// What its files' names start with.
    const fn prefix(self) -> &'static str {
        match self {
            Self::Silence => "silence-",
            Self::Held => "held-",
        }
    }

    /// What its journal line says.
    const fn says(self) -> &'static str {
        match self {
            Self::Silence => SILENT,
            Self::Held => "held",
        }
    }
}

/// Looks at a camera that gives no frames (`what`): its status, `holders` of its buffers, what
/// the backend says of itself and of the daemon behind it (one call, bounded by its deadline),
/// and this process's threads and descriptors.
pub(crate) fn evidence(
    what: &str,
    status: &CameraStatus,
    holders: Vec<String>,
    capture: &dyn Capture,
) -> Evidence {
    let last = status.last_frame.as_ref().map_or_else(
        || "none".to_string(),
        |f| format!("{} at {} ns", f.id, f.timestamp_ns),
    );
    let mut facts = vec![
        format!(
            "{what}, now {} ns, frames {}, last frame {last}",
            styx_socket::clock_ns(),
            status.frames,
        ),
        format!(
            "state {}, starts {}, failures {} in a row and {} in all, last error {:?}",
            status.state, status.starts, status.failures, status.total_failures, status.last_error
        ),
    ];
    facts.extend(holders);
    facts.extend(capture.diagnose());
    facts.push(descriptors());
    Evidence {
        facts,
        detail: threads(),
    }
}

/// This process's open descriptors, counted by what they are.
fn descriptors() -> String {
    let (mut memfd, mut dmabuf, mut socket, mut other) = (0, 0, 0, 0);
    for entry in std::fs::read_dir("/proc/self/fd")
        .into_iter()
        .flatten()
        .flatten()
    {
        let Ok(target) = std::fs::read_link(entry.path()) else {
            continue;
        };
        let target = target.to_string_lossy();
        if target.starts_with("/memfd:") {
            memfd += 1;
        } else if target.contains("dmabuf") {
            dmabuf += 1;
        } else if target.starts_with("socket:") {
            socket += 1;
        } else {
            other += 1;
        }
    }
    format!("descriptors: {memfd} memfd, {dmabuf} dma-buf, {socket} socket, {other} other")
}

/// This process's threads: name, state, where in the kernel each waits, and the call it is in.
fn threads() -> Vec<String> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir("/proc/self/task")
        .into_iter()
        .flatten()
        .flatten()
    {
        let read = |name: &str| {
            std::fs::read_to_string(entry.path().join(name))
                .map(|t| t.trim().to_string())
                .unwrap_or_default()
        };
        // `<tid> (<name>) <state> ...`, and a name may hold anything.
        let stat = read("stat");
        let state = stat
            .rsplit_once(") ")
            .and_then(|(_, rest)| rest.chars().next())
            .unwrap_or('?');
        out.push(format!(
            "thread {} {}: state {state}, in {}, call {}",
            entry.file_name().to_string_lossy(),
            read("comm"),
            read("wchan"),
            read("syscall"),
        ));
    }
    for i in 1..out.len() {
        let mut j = i;
        while j > 0 && out[j] < out[j - 1] {
            out.swap(j, j - 1);
            j -= 1;
        }
    }
    out
}

impl Evidence {
    /// Keeps it: a journal line, and with a `dir` a file of it all.
    pub(crate) fn keep(&self, dir: Option<&Path>, id: &str, kind: Kind) {
        let facts = self.facts.join("; ");
        crate::journal::line(&format!("camera {id}: {}: {facts}", kind.says()));
        if let Some(dir) = dir {
            keep(dir, id, kind, self);
        }
    }
}

/// Writes the evidence of camera `id` to a new file in `dir`, on a thread of its own: a slow disk
/// holds up no camera. A file that cannot be written is a journal line.
fn keep(dir: &Path, id: &str, kind: Kind, evidence: &Evidence) {
    let mut text = format!("camera {id}\n");
    for line in evidence.facts.iter().chain(&evidence.detail) {
        let _ = writeln!(text, "{line}");
    }
    let (dir, id) = (dir.to_path_buf(), id.to_string());
    let spawned = std::thread::Builder::new()
        .name("styx-evidence".to_string())
        .spawn({
            let id = id.clone();
            move || {
                if let Err(e) = write(&dir, &id, kind, &text) {
                    crate::journal::note(
                        &id,
                        "evidence not kept",
                        &format!("{}: {e}", dir.display()),
                    );
                }
            }
        });
    if let Err(e) = spawned {
        crate::journal::note(&id, "evidence not kept", &e.to_string());
    }
}

/// One file, and the oldest of the others removed past the bounds. One writer at a time.
fn write(dir: &Path, id: &str, kind: Kind, text: &str) -> std::io::Result<()> {
    static ONE: Mutex<u64> = Mutex::new(0);
    let mut count = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    *count += 1;
    std::fs::create_dir_all(dir)?;
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let id: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(64)
        .collect();
    // The process and its count keep the name new where a board's clock is not set.
    let path = dir.join(format!(
        "{}{seconds:010}-{}-{count}-{id}.txt",
        kind.prefix(),
        std::process::id()
    ));
    let mut end = text.len().min(FILE_MAX);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    std::fs::write(&path, &text[..end])?;
    prune(dir, kind, &path)
}

/// Removes the oldest evidence files of one kind in `dir` past [`FILES_MAX`] and [`BYTES_MAX`],
/// never `newest`.
fn prune(dir: &Path, kind: Kind, newest: &Path) -> std::io::Result<()> {
    let mut files: Vec<(SystemTime, PathBuf, u64)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(kind.prefix())
            && name.ends_with(".txt")
            && entry.path() != newest
            && let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            files.push((
                meta.modified().unwrap_or(UNIX_EPOCH),
                entry.path(),
                meta.len(),
            ));
        }
    }
    for i in 1..files.len() {
        let mut j = i;
        while j > 0 && files[j] < files[j - 1] {
            files.swap(j, j - 1);
            j -= 1;
        }
    }
    let mut kept = 1;
    let mut bytes = std::fs::metadata(newest)?.len();
    for (_, path, len) in files.into_iter().rev() {
        kept += 1;
        bytes += len;
        if kept > FILES_MAX || bytes > BYTES_MAX {
            std::fs::remove_file(path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TURN: Duration = Duration::from_millis(100);

    /// Waits without a frame, a turn at a time, until the silence is past `bound`'s; the number
    /// of turns, or `None` in `most`.
    fn turns(watch: &mut Watch, milli: Option<u32>, expected: bool, most: u32) -> Option<u32> {
        (1..=most).find(|&n| {
            watch
                .waited(TURN * n, expected)
                .is_some_and(|quiet| quiet > watch.bound(milli))
        })
    }

    #[test]
    fn a_silence_is_three_seconds_of_waiting_after_a_frame_and_five_before_the_first() {
        let mut watch = Watch::default();
        assert_eq!(turns(&mut watch, Some(60_000), true, 100), Some(52));
        let mut watch = Watch::default();
        watch.frame();
        assert_eq!(turns(&mut watch, Some(60_000), true, 100), Some(32));
    }

    #[test]
    fn a_frame_ends_the_silence_and_a_new_one_starts_from_nothing() {
        let mut watch = Watch::default();
        watch.frame();
        assert_eq!(turns(&mut watch, None, true, 30), None);
        watch.frame();
        assert_eq!(turns(&mut watch, None, true, 30), None);
    }

    #[test]
    fn a_camera_not_expected_to_send_frames_is_never_silent() {
        let mut watch = Watch::default();
        watch.frame();
        assert_eq!(turns(&mut watch, None, false, 1_000), None);
        // Nor does the time before count once frames are expected again.
        assert_eq!(turns(&mut watch, None, true, 30), None);
    }

    #[test]
    fn a_slow_camera_is_given_ten_of_its_frame_periods() {
        // A frame every two seconds.
        let mut watch = Watch::default();
        watch.frame();
        assert_eq!(watch.bound(Some(500)), Duration::from_secs(20));
        assert_eq!(turns(&mut watch, Some(500), true, 300), Some(202));
    }

    #[test]
    fn a_process_that_was_stopped_saw_no_silence() {
        let mut watch = Watch::default();
        watch.frame();
        assert_eq!(watch.waited(Duration::from_secs(1), true), None);
        assert_eq!(watch.waited(Duration::from_secs(3_600), true), None);
    }

    #[test]
    fn evidence_files_are_bounded_and_the_oldest_go_first() {
        let dir = tempfile::tempdir().expect("a scratch folder");
        std::fs::write(dir.path().join("other.txt"), "kept").expect("another file");
        for n in 0..FILES_MAX + 5 {
            let long = "x".repeat(2 * FILE_MAX);
            write(dir.path(), &format!("cam:{n}"), Kind::Silence, &long).expect("write");
        }
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read the folder")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        // 8 MiB of 256 KiB files.
        assert_eq!(names.len(), 32 + 1, "{names:?}");
        assert!(names.contains(&"other.txt".to_string()), "{names:?}");
        assert!(
            names
                .iter()
                .any(|n| n.ends_with(&format!("-cam-{}.txt", FILES_MAX + 4))),
            "the newest stays: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.ends_with("-cam-0.txt")),
            "{names:?}"
        );
    }
}
