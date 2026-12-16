//! `styx-measure sync`: how far apart two or more cameras of one board take their frames.
//!
//! Each camera's frame socket is read in its own thread for the run, and each frame's time is
//! kept. The report distinguishes a matching exposure middle from a receiver stamp or a time
//! the metadata cannot confirm. Every frame of the first camera is paired with
//! the frame of each other camera nearest in time, within half the first camera's frame period;
//! the offset is the other camera's time less the first's. Frame counters (ids skipped) come from
//! the frames' own ids.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use styx_controls::{FrameMetadata, Hop};
use styx_socket::Reader;

/// What `sync` was asked to do.
#[derive(Debug, Clone)]
pub struct SyncArgs {
    pub sockets: Vec<PathBuf>,
    pub seconds: f64,
    /// Every pair's offset, one row per first-camera frame.
    pub csv: Option<PathBuf>,
}

/// One camera's run.
#[derive(Debug, Clone, Default)]
pub struct Camera {
    pub socket: String,
    /// Frame times, in the order read (ascending), `CLOCK_MONOTONIC` ns.
    pub times: Vec<u64>,
    /// Frames whose time is their exposure's middle.
    pub mid_exposure: u64,
    /// Frames with the receiver's time and no exposure stamp.
    pub sensor_stamp: u64,
    /// Frames with readable metadata but neither timing hop.
    pub unstamped: u64,
    /// Frames whose exposure (or, without one, receiver) stamp disagrees with the entry.
    pub stamp_mismatch: u64,
    /// Frames without decodable metadata.
    pub metadata_refused: u64,
    /// Ids skipped between frames read: frames this reader never saw.
    pub skipped: u64,
}

impl Camera {
    fn record(&mut self, time: u64, user: &[u8]) {
        self.times.push(time);
        let Some(meta) = FrameMetadata::from_bytes(user) else {
            self.metadata_refused += 1;
            return;
        };
        match (meta.hops.get(Hop::Exposure), meta.hops.get(Hop::Sensor)) {
            (Some(t), _) if t == time => self.mid_exposure += 1,
            (None, Some(t)) if t == time => self.sensor_stamp += 1,
            (None, None) => self.unstamped += 1,
            _ => self.stamp_mismatch += 1,
        }
    }

    fn stamps(&self) -> String {
        format!(
            "mid_exposure={} sensor_stamp={} unstamped={} stamp_mismatch={} metadata_refused={}",
            self.mid_exposure,
            self.sensor_stamp,
            self.unstamped,
            self.stamp_mismatch,
            self.metadata_refused
        )
    }

    /// The median time between frames, ns; 0 with fewer than two.
    pub fn period_ns(&self) -> u64 {
        let mut gaps: Vec<u64> = self.times.windows(2).map(|w| w[1] - w[0]).collect();
        if gaps.is_empty() {
            return 0;
        }
        gaps.sort_unstable();
        gaps[gaps.len() / 2]
    }
}

/// Offsets from the first camera to another.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Offsets {
    /// Signed, ns, one per paired first-camera frame.
    pub ns: Vec<i64>,
    /// First-camera frames with no frame of the other within half a period.
    pub unpaired: u64,
}

impl Offsets {
    /// `|offset|` at percentile `p` (0 to 100), ns.
    pub fn abs_percentile(&self, p: usize) -> u64 {
        let mut abs: Vec<u64> = self.ns.iter().map(|o| o.unsigned_abs()).collect();
        if abs.is_empty() {
            return 0;
        }
        abs.sort_unstable();
        abs[((abs.len() - 1) * p) / 100]
    }

    pub fn worst(&self) -> u64 {
        self.ns.iter().map(|o| o.unsigned_abs()).max().unwrap_or(0)
    }

    pub fn mean(&self) -> f64 {
        if self.ns.is_empty() {
            return 0.0;
        }
        self.ns.iter().map(|&o| o as f64).sum::<f64>() / self.ns.len() as f64
    }
}

/// Pairs each of `first`'s times with the nearest of `other`'s (both ascending) within
/// `half_period` ns.
pub fn pair(first: &[u64], other: &[u64], half_period: u64) -> Offsets {
    let mut out = Offsets::default();
    for &t in first {
        let at = other.partition_point(|&o| o < t);
        let near = [at.checked_sub(1), Some(at)]
            .into_iter()
            .flatten()
            .filter_map(|i| other.get(i))
            .map(|&o| o as i64 - t as i64)
            .min_by_key(|o| o.unsigned_abs());
        match near {
            Some(o) if o.unsigned_abs() <= half_period => out.ns.push(o),
            _ => out.unpaired += 1,
        }
    }
    out
}

/// Reads `socket` for `run`, keeping each frame's time.
fn read(socket: PathBuf, run: Duration) -> Result<Camera, String> {
    let name = socket.display().to_string();
    let stream = std::os::unix::net::UnixStream::connect(&socket)
        .map_err(|e| format!("{name}: connect: {e}"))?;
    let mut reader = Reader::connect(stream).map_err(|e| format!("{name}: handshake: {e}"))?;
    let mut camera = Camera {
        socket: name.clone(),
        ..Camera::default()
    };
    let mut last_id = None;
    let end = Instant::now() + run;
    while Instant::now() < end {
        match reader.next_frame() {
            Ok(Some(frame)) => {
                let lease = frame.lease();
                let (id, t) = (lease.id(), lease.entry().timestamp_ns);
                if let Some(last) = last_id
                    && id > last + 1
                {
                    camera.skipped += id - last - 1;
                }
                last_id = Some(id);
                camera.record(t, frame.user());
            }
            Ok(None) => {
                let _ = reader.wait(Some(Duration::from_millis(20)));
            }
            Err(e) => return Err(format!("{name}: {e}")),
        }
    }
    Ok(camera)
}

/// The run: every camera read at once, then the offsets from the first.
pub fn run(args: &SyncArgs) -> Result<(Vec<Camera>, Vec<Offsets>), String> {
    let run = Duration::from_secs_f64(args.seconds);
    let threads: Vec<_> = args
        .sockets
        .iter()
        .cloned()
        .map(|s| std::thread::spawn(move || read(s, run)))
        .collect();
    let cameras = threads
        .into_iter()
        .map(|t| {
            t.join()
                .map_err(|_| "a reader thread panicked".to_string())?
        })
        .collect::<Result<Vec<_>, _>>()?;
    let half = cameras[0].period_ns() / 2;
    let offsets = cameras[1..]
        .iter()
        .map(|c| pair(&cameras[0].times, &c.times, half))
        .collect();
    Ok((cameras, offsets))
}

/// The report, one line per camera and one per pair.
pub fn table(cameras: &[Camera], offsets: &[Offsets]) -> String {
    let mut out = String::new();
    for c in cameras {
        out.push_str(&format!(
            "camera {} frames={} skipped={} {} period_us={:.1}\n",
            c.socket,
            c.times.len(),
            c.skipped,
            c.stamps(),
            c.period_ns() as f64 / 1e3
        ));
    }
    for (c, o) in cameras[1..].iter().zip(offsets) {
        out.push_str(&format!(
            "offset {} - {}: paired={} unpaired={} p50_us={:.1} p99_us={:.1} worst_us={:.1} mean_us={:.1}\n",
            c.socket,
            cameras[0].socket,
            o.ns.len(),
            o.unpaired,
            o.abs_percentile(50) as f64 / 1e3,
            o.abs_percentile(99) as f64 / 1e3,
            o.worst() as f64 / 1e3,
            o.mean() / 1e3
        ));
    }
    out
}

/// Every pair's offset, ns: one row per first-camera frame, a column per other camera (empty when
/// unpaired).
pub fn csv(cameras: &[Camera]) -> String {
    let half = cameras[0].period_ns() / 2;
    let mut out = String::from("first_ns");
    for i in 1..cameras.len() {
        out.push_str(&format!(",offset{i}_ns"));
    }
    out.push('\n');
    for &t in &cameras[0].times {
        out.push_str(&t.to_string());
        for c in &cameras[1..] {
            let o = pair(&[t], &c.times, half);
            out.push(',');
            if let Some(ns) = o.ns.first() {
                out.push_str(&ns.to_string());
            }
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receiver_time_is_distinct_from_an_unreadable_or_conflicting_stamp() {
        let mut camera = Camera::default();
        let mut meta = FrameMetadata::default();
        let mut bytes = [0; styx_controls::WIRE_BYTES];
        camera.record(10, &[]);
        meta.to_bytes(&mut bytes);
        camera.record(20, &bytes);
        meta.hops.set(Hop::Sensor, 30);
        meta.to_bytes(&mut bytes);
        camera.record(30, &bytes);
        meta.hops.set(Hop::Exposure, 40);
        meta.hops.set(Hop::Sensor, 50);
        meta.to_bytes(&mut bytes);
        camera.record(40, &bytes);
        camera.record(50, &bytes);
        assert_eq!(camera.times, [10, 20, 30, 40, 50]);
        assert_eq!(
            camera.stamps(),
            "mid_exposure=1 sensor_stamp=1 unstamped=1 stamp_mismatch=1 metadata_refused=1"
        );
    }

    #[test]
    fn each_frame_pairs_with_the_nearest_within_half_a_period() {
        let first = [1_000, 2_000, 3_000, 4_000];
        let other = [1_030, 1_990, 3_400, 9_000];
        let o = pair(&first, &other, 500);
        assert_eq!(o.ns, vec![30, -10, 400]);
        assert_eq!(o.unpaired, 1, "4000 has nothing within 500");
        assert_eq!(o.worst(), 400);
        assert_eq!(o.abs_percentile(50), 30);
        assert_eq!(o.abs_percentile(100), 400);
    }

    #[test]
    fn the_period_is_the_median_gap() {
        let c = Camera {
            times: vec![0, 100, 200, 350, 450],
            ..Camera::default()
        };
        assert_eq!(c.period_ns(), 100);
    }
}

/// `styx-measure grid`: how far one camera's frames fall from a grid in shared time.
///
/// Shared time is the wall clock, which Orion's time sync keeps the same on every board: a
/// frame's shared time is its `CLOCK_MONOTONIC` time plus the wall clock less the monotonic one,
/// read as the frame is taken. The grid is every whole multiple of `period_ns` in shared time; a
/// frame's error is its shared time less the nearest grid point. With `--lock on` the camera is
/// first put on that grid through the service's `phase` request (its exposure middles at the grid
/// points: `phase <camera> shared <period>`); `--lock off` takes it off.
#[derive(Debug, Clone)]
pub struct GridArgs {
    pub socket: PathBuf,
    pub period_ns: u64,
    pub seconds: f64,
    /// Seconds read and dropped before the run: the lock's slew after `--lock on`.
    pub settle: f64,
    pub lock: Option<(PathBuf, String, bool)>,
    pub csv: Option<PathBuf>,
}

/// One camera's run against the grid.
#[derive(Debug, Clone, Default)]
pub struct GridRun {
    pub camera: Camera,
    /// Each frame's error from the grid, ns, in order.
    pub errors: Vec<i64>,
    /// The wall clock less the monotonic one at each frame, ns.
    pub wall_offsets: Vec<i64>,
    /// The `phase` request sent, and its answer.
    pub sent: Option<(String, String)>,
}

/// `shared_ns` less the nearest whole multiple of `period_ns`.
pub fn grid_error(shared_ns: i128, period_ns: u64) -> i64 {
    let p = i128::from(period_ns.max(1));
    let r = shared_ns.rem_euclid(p);
    (if r > p / 2 { r - p } else { r }) as i64
}

/// The wall clock less the monotonic one now, ns: the monotonic clock read either side of the
/// wall clock, and their middle taken.
pub fn wall_minus_monotonic_ns() -> i64 {
    let before = crate::clock::monotonic_ns();
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64);
    let after = crate::clock::monotonic_ns();
    wall - (before / 2 + after / 2) as i64
}

/// The first grid point after `monotonic_now`, in this board's monotonic time, for the given
/// wall-less-monotonic offset.
pub fn next_grid_point(monotonic_now: u64, wall_offset: i64, period_ns: u64) -> u64 {
    let shared = i128::from(monotonic_now) + i128::from(wall_offset);
    let p = i128::from(period_ns.max(1));
    let next = (shared.div_euclid(p) + 1) * p;
    (next - i128::from(wall_offset)) as u64
}

/// The run: the lock set or taken off if asked, the settle, then the frames.
pub fn grid_run(args: &GridArgs) -> Result<GridRun, String> {
    let mut out = GridRun::default();
    if let Some((control, camera, on)) = &args.lock {
        let request = if *on {
            format!("phase {camera} shared {}", args.period_ns)
        } else {
            format!("phase {camera} off")
        };
        let answer = crate::control::ask(control, &request)
            .map_err(|e| format!("{}: {e}", control.display()))?;
        let last = answer.last().cloned().unwrap_or_default();
        if last != "ok" {
            return Err(format!("{request}: {}", answer.join(" | ")));
        }
        out.sent = Some((request, last));
    }
    let name = args.socket.display().to_string();
    let stream = std::os::unix::net::UnixStream::connect(&args.socket)
        .map_err(|e| format!("{name}: connect: {e}"))?;
    let mut reader = Reader::connect(stream).map_err(|e| format!("{name}: handshake: {e}"))?;
    out.camera.socket = name.clone();
    let start = Instant::now();
    let settle = Duration::from_secs_f64(args.settle);
    let end = start + settle + Duration::from_secs_f64(args.seconds);
    let mut last_id = None;
    while Instant::now() < end {
        match reader.next_frame() {
            Ok(Some(frame)) => {
                let lease = frame.lease();
                let (id, t) = (lease.id(), lease.entry().timestamp_ns);
                let offset = wall_minus_monotonic_ns();
                if start.elapsed() < settle {
                    continue;
                }
                if let Some(last) = last_id
                    && id > last + 1
                {
                    out.camera.skipped += id - last - 1;
                }
                last_id = Some(id);
                out.camera.record(t, frame.user());
                out.wall_offsets.push(offset);
                out.errors.push(grid_error(
                    i128::from(t) + i128::from(offset),
                    args.period_ns,
                ));
            }
            Ok(None) => {
                let _ = reader.wait(Some(Duration::from_millis(20)));
            }
            Err(e) => return Err(format!("{name}: {e}")),
        }
    }
    Ok(out)
}

/// The run's report.
pub fn grid_table(run: &GridRun, period_ns: u64) -> String {
    let errors = Offsets {
        ns: run.errors.clone(),
        unpaired: 0,
    };
    let c = &run.camera;
    let median = c.period_ns();
    let jitter = Offsets {
        ns: c
            .times
            .windows(2)
            .map(|w| (w[1] - w[0]) as i64 - median as i64)
            .collect(),
        unpaired: 0,
    };
    let (lo, hi) = (
        run.wall_offsets.iter().min().copied().unwrap_or(0),
        run.wall_offsets.iter().max().copied().unwrap_or(0),
    );
    let mut out = String::new();
    if let Some((request, answer)) = &run.sent {
        out.push_str(&format!("sent {request}: {answer}\n"));
    }
    out.push_str(&format!(
        "camera {} frames={} skipped={} {} period_us={:.3} period_jitter_p99_us={:.1} period_jitter_worst_us={:.1}\n",
        c.socket,
        c.times.len(),
        c.skipped,
        c.stamps(),
        median as f64 / 1e3,
        jitter.abs_percentile(99) as f64 / 1e3,
        jitter.worst() as f64 / 1e3,
    ));
    out.push_str(&format!(
        "grid period_ns={period_ns} p50_us={:.1} p99_us={:.1} worst_us={:.1} mean_us={:.1} wall_offset_moved_us={:.1}\n",
        errors.abs_percentile(50) as f64 / 1e3,
        errors.abs_percentile(99) as f64 / 1e3,
        errors.worst() as f64 / 1e3,
        errors.mean() / 1e3,
        (hi - lo) as f64 / 1e3,
    ));
    out
}

/// Each frame: its monotonic time, the wall offset and its error, ns.
pub fn grid_csv(run: &GridRun) -> String {
    let mut out = String::from("monotonic_ns,wall_offset_ns,error_ns\n");
    for ((t, o), e) in run
        .camera
        .times
        .iter()
        .zip(&run.wall_offsets)
        .zip(&run.errors)
    {
        out.push_str(&format!("{t},{o},{e}\n"));
    }
    out
}

#[cfg(test)]
mod grid_tests {
    use super::*;

    #[test]
    fn a_frame_error_is_its_distance_to_the_nearest_grid_point() {
        assert_eq!(grid_error(1_000_000 * 3 + 10, 1_000_000), 10);
        assert_eq!(grid_error(1_000_000 * 3 - 10, 1_000_000), -10);
        assert_eq!(grid_error(500_001, 1_000_000), -499_999);
        assert_eq!(grid_error(-10, 1_000_000), -10, "before the epoch too");
    }

    #[test]
    fn the_next_grid_point_lands_on_the_grid_in_shared_time() {
        let (now, offset, p) = (5_123_456_789_u64, 1_700_000_000_000_000_123_i64, 8_333_333);
        let at = next_grid_point(now, offset, p);
        assert!(at > now && at - now <= p);
        assert_eq!(grid_error(i128::from(at) + i128::from(offset), p), 0);
    }
}
