//! The preview as an Orion topic (feature `orion`): each JPEG is one byte sample, a
//! [`PreviewHeader`] then the JPEG, so a viewer anywhere Orion reaches (on the board, or a PC over
//! `orion+tcp` or WebSocket) subscribes by name. Nothing is encoded while the topic has no
//! subscribers: the frame is dropped and counted `idle`.
//!
//! The Orion session is not `Send`: it is made, used and dropped on the preview's thread. That
//! thread connects (and keeps trying, without end, until the preview is dropped), declares the
//! topic, takes in what the comm core sends every 250 ms between frames, and reconnects when the
//! connection breaks, after which Orion declares the topic again.
//!
//! The JPEG is written straight after the header, into a buffer of the size limit: one that does
//! not fit is not published (`too_big`), and the quality is lowered by 10 for the next frame, down
//! to 20. The encoder's tables are made again on that change only. (A frame the encoder cannot
//! take never gets here: [`crate::Preview::offer`] refuses it.)

#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use orion::topics::{FieldId, OnSubscribe, Publisher, TopicDecl};
use orion::{Address, Orion};
use shm_sample_time::SampleTime;
use styx_format::FourCc;
use styx_frame::FrameLease;
use styx_jpeg::JpegEncoder;

use crate::encode::{Failure, passthrough_mjpeg, with_input};
use crate::header::{FrameMeta, HEADER_LEN, PreviewHeader};
use crate::scale::{Downscale, dims};
use crate::worker::Output;

/// The topic's one field: header and JPEG.
const PREVIEW: FieldId = FieldId(0);
/// How often the session is serviced while idle or between frames: keeps subscriber discovery
/// responsive without waking the worker thread on every 120 FPS frame.
const TICK: Duration = Duration::from_millis(50);
/// Minimum interval between non-blocking Orion pumps during active streaming, avoiding a
/// `pump(Duration::ZERO)` syscall on every single frame at 120 FPS while keeping subscriber
/// discovery responsive.
const PUMP_INTERVAL: Duration = Duration::from_millis(25);
/// The longest wait between tries after Orion refused the topic.
const BACKOFF_MAX: Duration = Duration::from_secs(5);
/// After how long a preview counts as stale, ms.
const EXPIRY_MS: u32 = 5_000;
/// The lowest quality the size limit lowers to.
const QUALITY_FLOOR: u8 = 20;
/// What quality drops by after a JPEG over the limit.
const QUALITY_STEP: u8 = 10;
/// The largest JPEG a sample carries: an off-board subscriber's queue is 128 KiB, so two samples
/// never fill it alone.
pub const MAX_JPEG_BYTES: usize = 96 * 1024;

/// Where a preview topic is published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrionTarget {
    /// The comm core.
    pub address: Address,
    /// This program's name on it.
    pub program: String,
    /// The topic's name.
    pub topic: String,
    /// The largest JPEG, in bytes; at most [`MAX_JPEG_BYTES`].
    pub max_bytes: usize,
}

/// The session and the declared topic.
struct Live {
    orion: Orion,
    publisher: Publisher,
}

/// Cached mapping from `CLOCK_MONOTONIC` to `CLOCK_REALTIME`, refreshed periodically so
/// per-frame headers avoid clock syscalls in steady state.
#[derive(Clone, Copy)]
struct ClockAnchor {
    mono_ns: u64,
    wall_ns: u64,
}

const ANCHOR_REFRESH_NS: u64 = 10_000_000_000;

impl ClockAnchor {
    fn now() -> Self {
        let mono_ns = SampleTime::now().as_nanos();
        let wall_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        Self { mono_ns, wall_ns }
    }

    fn wall_of(self, monotonic_ns: u64) -> u64 {
        if monotonic_ns >= self.mono_ns {
            self.wall_ns.saturating_add(monotonic_ns - self.mono_ns)
        } else {
            self.wall_ns.saturating_sub(self.mono_ns - monotonic_ns)
        }
    }
}

pub(crate) struct OrionOut {
    target: OrionTarget,
    live: Option<Live>,
    /// When to try again after a refusal, and the wait after the next one.
    retry_at: Instant,
    backoff: Duration,
    /// When the live Orion session was last pumped (throttles per-frame syscalls at high FPS).
    last_pump: Instant,
    /// Cached monotonic-to-wall clock anchor.
    wall_anchor: Option<ClockAnchor>,
    encoder: JpegEncoder,
    scale: Downscale,
    /// Header, then room for a JPEG of the size limit.
    sample: Vec<u8>,
}

impl OrionOut {
    /// Made on the preview's thread. Connects on its first service.
    pub(crate) fn new(target: OrionTarget, quality: u8, scale: Downscale) -> Self {
        let sample = vec![0; HEADER_LEN + target.max_bytes];
        let now = Instant::now();
        Self {
            target,
            live: None,
            retry_at: now,
            backoff: TICK,
            last_pump: now.checked_sub(PUMP_INTERVAL).unwrap_or(now),
            wall_anchor: None,
            encoder: JpegEncoder::new(quality),
            scale,
            sample,
        }
    }

    fn declare(&self, orion: &Orion) -> Result<Publisher, orion::Error> {
        orion.declare(&TopicDecl {
            name: &self.target.topic,
            fields: &orion::fields![preview: Bytes],
            history: 2,
            // A preview older than this is stale: the camera stopped, or the preview did.
            expiry_ms: EXPIRY_MS,
            max_payload: (HEADER_LEN + self.target.max_bytes) as u32,
            // A viewer that subscribes gets the newest preview at once.
            on_subscribe: OnSubscribe::Latest,
        })
    }

    /// Connects and declares; `false` (and the next try put off) when Orion refused.
    fn connect(&mut self, closing: &dyn Fn() -> bool) -> bool {
        let made = Orion::connect_watching(
            &self.target.address,
            &self.target.program,
            orion::Options::default(),
            |_| !closing(),
        )
        .and_then(|orion| {
            self.declare(&orion)
                .map(|publisher| Live { orion, publisher })
        });
        match made {
            Ok(live) => {
                self.live = Some(live);
                self.backoff = TICK;
                true
            }
            Err(_) => {
                self.retry_at = Instant::now() + self.backoff;
                self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
                false
            }
        }
    }

    fn lower_quality(&mut self) {
        let quality = self.encoder.quality();
        let lower = quality.saturating_sub(QUALITY_STEP).max(QUALITY_FLOOR);
        if lower != quality {
            self.encoder = JpegEncoder::new(lower);
        }
    }
    fn service_connection(&mut self, closing: &dyn Fn() -> bool) -> u64 {
        let Some(live) = &self.live else {
            if Instant::now() < self.retry_at || closing() {
                return 0;
            }
            return u64::from(!self.connect(closing));
        };
        let now = Instant::now();
        // When no subscribers are connected yet, pump promptly so a newly subscribed viewer is
        // picked up on the very next frame; once streaming to active viewers, throttle to 40 Hz.
        if live.publisher.subscribers() > 0 && now.duration_since(self.last_pump) < PUMP_INTERVAL {
            return 0;
        }
        self.last_pump = now;
        if live.orion.pump(Duration::ZERO).is_ok() {
            return 0;
        }
        // The connection broke: connect again, and Orion declares the topic again.
        if live.orion.reconnect(|_| !closing()).is_ok() {
            return 1;
        }
        self.live = None;
        self.retry_at = Instant::now() + self.backoff;
        1
    }
}

impl Output for OrionOut {
    fn tick(&self) -> Option<Duration> {
        Some(TICK)
    }

    #[cfg(target_os = "linux")]
    fn service(&mut self, _attach: Vec<UnixStream>, closing: &dyn Fn() -> bool) -> u64 {
        self.service_connection(closing)
    }

    #[cfg(not(target_os = "linux"))]
    fn service(&mut self, closing: &dyn Fn() -> bool) -> u64 {
        self.service_connection(closing)
    }

    fn wanted(&self) -> bool {
        self.live
            .as_ref()
            .is_some_and(|live| live.publisher.subscribers() > 0)
    }

    fn emit<M>(
        &mut self,
        frame: &FrameLease<M>,
        meta: FrameMeta,
        _sequence: u64,
        dropped: u64,
    ) -> Result<usize, Failure> {
        if self.live.is_none() {
            return Err(Failure::Publish);
        }
        let (head, body) = self.sample.split_at_mut(HEADER_LEN);
        let ((width, height), len) = if frame.format().code == FourCc::MJPG {
            // Wrap an already-encoded MJPEG frame directly in SPV1 with zero re-encoding.
            passthrough_mjpeg(frame, body)?
        } else {
            let encoder = &mut self.encoder;
            encoder.set_source(frame.format().color, frame.format().range);
            // The only failure left is a JPEG that does not fit the limit: the input was checked.
            let encoded = with_input(frame, &mut self.scale, |input| {
                let len = encoder
                    .encode_fixed(input, body)
                    .map_err(|_| Failure::TooBig)?;
                Ok((dims(input), len))
            });
            match encoded {
                Err(Failure::TooBig) => {
                    self.lower_quality();
                    return Err(Failure::TooBig);
                }
                other => other?,
            }
        };
        let capture_ns = frame.timestamp_ns();
        let capture_wall_ns = wall_clock_of(&mut self.wall_anchor, capture_ns);
        PreviewHeader {
            width: width as u32,
            height: height as u32,
            timestamp_ns: capture_ns,
            sequence: frame.id(),
            dropped,
            meta,
            jpeg_len: len as u32,
            capture_wall_ns,
        }
        .write(head);
        let live = self.live.as_mut().ok_or(Failure::Publish)?;
        let sample_time = if capture_ns != 0 {
            SampleTime::from_nanos(capture_ns)
        } else {
            SampleTime::now()
        };
        live.publisher
            .publish(PREVIEW, sample_time, &self.sample[..HEADER_LEN + len])
            .map_err(|_| Failure::Publish)?;
        Ok(len)
    }

    fn apply_tune(
        &mut self,
        scale_width: Option<u32>,
        quality: Option<u8>,
        max_width: u32,
        max_height: u32,
    ) {
        if let Some(w) = scale_width {
            self.scale
                .set_max(w as usize, max_width as usize, max_height as usize);
        }
        if let Some(q) = quality {
            self.encoder = JpegEncoder::new(q);
        }
    }

    fn readers(&self) -> usize {
        self.live
            .as_ref()
            .map_or(0, |live| live.publisher.subscribers() as usize)
    }
}

fn wall_clock_of(anchor: &mut Option<ClockAnchor>, monotonic_ns: u64) -> u64 {
    if monotonic_ns == 0 {
        return 0;
    }
    let anchor = match *anchor {
        Some(a) if monotonic_ns.saturating_sub(a.mono_ns) < ANCHOR_REFRESH_NS => a,
        _ => *anchor.insert(ClockAnchor::now()),
    };
    anchor.wall_of(monotonic_ns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wall_clock_anchor_maps_offsets_and_handles_zero() {
        let mut anchor = None;
        assert_eq!(wall_clock_of(&mut anchor, 0), 0);
        assert!(anchor.is_none());
        anchor = Some(ClockAnchor {
            mono_ns: 1_000_000_000,
            wall_ns: 1_700_000_000_000_000_000,
        });
        assert_eq!(
            wall_clock_of(&mut anchor, 1_000_005_000),
            1_700_000_000_000_005_000
        );
        assert_eq!(
            wall_clock_of(&mut anchor, 999_995_000),
            1_699_999_999_999_995_000
        );
    }
}
