//! Hardware 2D blitter facade wrapping `styx-scale::{Lemnos, LemnosConvert}` with strict
//! pre-flight capability filtering, runtime `bytes == 0` / failure fallback to [`Software`], and
//! exponential backoff before retrying hardware.
//!
//! Pre-flight rules (defense in depth alongside Lemnos driver guards):
//! - **`k230-gsdma` / `gsdma`:** skip for any resize (`src_size != dst_size`) or format conversion
//!   (`src_fmt != dst_fmt`); use only for 1:1 copy or 90/180/270° rotation.
//! - **V4L2 RGA (`rga3`, `rga2`, `rga`):** skip for `GREY` / `L8`, blend or fill ops,
//!   `< 128×128` or `> 8×` scale factor on RGA3, and `< 34×34` or `> 16×` scale factor on RGA2.
//! - **`/dev/rga` (MultiRga):** skip when source or destination memory is not DMA-BUF.
//! - On any runtime HW failure (including `bytes == 0` / empty completion), fall back transparently
//!   to [`Software`] and apply exponential backoff before retrying hardware.

use std::fmt;
use std::path::Path as FsPath;
use std::time::{Duration, Instant};

use styx_codec_api::{CodecError, Converter};
use styx_format::FourCc;
use styx_frame::{FrameLease, MemoryKind};
use styx_scale::{Lemnos, LemnosConvert, Path as ScalePath, Rotation as ScaleRotation, Software};

use crate::turn::Rotation;

fn to_scale_rotation(rotation: Rotation) -> ScaleRotation {
    match rotation {
        Rotation::R0 => ScaleRotation::R0,
        Rotation::R90 => ScaleRotation::R90,
        Rotation::R180 => ScaleRotation::R180,
        Rotation::R270 => ScaleRotation::R270,
    }
}

fn is_gsdma_device(name: &str, driver: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let d = driver.to_ascii_lowercase();
    n.contains("k230-gsdma")
        || d.contains("k230-gsdma")
        || n.contains("gsdma")
        || d.contains("gsdma")
}

/// Which 2D blitter operation is being requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlitOp {
    /// Same-size copy or pixel format conversion.
    CopyOrConvert,
    /// Resize (same format or combined resize+CSC).
    Resize,
    /// Orthogonal rotation with an explicit angle (`0°`/`90°`/`180°`/`270°`).
    Rotate(Rotation),
    /// Alpha blend (not supported by V4L2 RGA).
    Blend,
    /// Solid fill (not supported by V4L2 RGA).
    Fill,
}

/// Hardware backend family classified from device/driver name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlitterKind {
    K230Gsdma,
    V4l2Rga3,
    V4l2Rga2,
    MultiRga,
    Other,
}

impl BlitterKind {
    /// Classifies a Lemnos `image.scaler/1` or `image.convert/1` device.
    #[must_use]
    pub fn classify(name: &str, driver: &str) -> Self {
        let n = name.to_ascii_lowercase();
        let d = driver.to_ascii_lowercase();
        if is_gsdma_device(name, driver) {
            Self::K230Gsdma
        } else if n.contains("multi") || d.contains("multi") || n.contains("/dev/rga") || d.contains("dev-rga") {
            Self::MultiRga
        } else if n.contains("rga3") || d.contains("rga3") {
            Self::V4l2Rga3
        } else if n.contains("rga2") || d.contains("rga2") || n.contains("rga") || d.contains("rga") {
            Self::V4l2Rga2
        } else {
            Self::Other
        }
    }
}

/// Parameters inspected by [`preflight_ok`] before submitting a job to a hardware blitter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlitRequest {
    pub op: BlitOp,
    pub src_format: FourCc,
    pub dst_format: FourCc,
    pub src_size: (u32, u32),
    pub dst_size: (u32, u32),
    pub src_memory: MemoryKind,
    pub dst_memory: MemoryKind,
}

fn is_grey_or_l8(code: FourCc) -> bool {
    let bytes = code.to_u32().to_le_bytes();
    code == FourCc::GREY || bytes == *b"L8  "
}

fn scale_factor_exceeds(src: (u32, u32), dst: (u32, u32), max_ratio: u32) -> bool {
    let exceeds = |a: u32, b: u32| {
        if a == 0 || b == 0 {
            return true;
        }
        let (hi, lo) = if a >= b { (a, b) } else { (b, a) };
        hi > lo.saturating_mul(max_ratio)
    };
    exceeds(src.0, dst.0) || exceeds(src.1, dst.1)
}

/// Strict pre-flight capability check for a hardware blitter.
///
/// Returns `Ok(())` when the device may safely execute `req`, or `Err(reason)` when the caller
/// must skip hardware and use software fallback.
pub fn preflight_ok(kind: BlitterKind, req: &BlitRequest) -> Result<(), &'static str> {
    let is_resize = req.src_size != req.dst_size;
    let is_csc = req.src_format != req.dst_format;

    match kind {
        BlitterKind::K230Gsdma => {
            if is_csc {
                return Err("k230-gsdma does not perform format conversion (CSC)");
            }
            if let BlitOp::Rotate(rotation) = req.op {
                let expected = if rotation.swaps() {
                    (req.src_size.1, req.src_size.0)
                } else {
                    req.src_size
                };
                if req.dst_size != expected {
                    return Err("k230-gsdma rotation destination dimensions do not match angle");
                }
                return Ok(());
            }
            if is_resize || req.op == BlitOp::Resize {
                return Err("k230-gsdma has no hardware resize capability");
            }
            Ok(())
        }
        BlitterKind::V4l2Rga3 | BlitterKind::V4l2Rga2 => {
            if matches!(req.op, BlitOp::Blend | BlitOp::Fill) {
                return Err("V4L2 RGA does not support blend or fill");
            }
            if is_grey_or_l8(req.src_format) || is_grey_or_l8(req.dst_format) {
                return Err("V4L2 RGA does not support GREY/L8");
            }
            let (min_side, max_ratio) = match kind {
                BlitterKind::V4l2Rga3 => (128, 8),
                BlitterKind::V4l2Rga2 => (34, 16),
                _ => unreachable!(),
            };
            if req.src_size.0 < min_side
                || req.src_size.1 < min_side
                || req.dst_size.0 < min_side
                || req.dst_size.1 < min_side
            {
                return Err("V4L2 RGA minimum dimension not met");
            }
            if scale_factor_exceeds(req.src_size, req.dst_size, max_ratio) {
                return Err("V4L2 RGA scale factor limit exceeded");
            }
            Ok(())
        }
        BlitterKind::MultiRga => {
            if req.src_memory != MemoryKind::Dmabuf || req.dst_memory != MemoryKind::Dmabuf {
                return Err("/dev/rga requires DMA-BUF memory for both src and dst");
            }
            if matches!(req.op, BlitOp::Blend | BlitOp::Fill) {
                return Err("MultiRga blend/fill path not enabled");
            }
            Ok(())
        }
        BlitterKind::Other => Ok(()),
    }
}

/// Exponential backoff state for hardware blitter failures (`bytes == 0`, timeout, refusal).
#[derive(Debug, Clone)]
pub struct BlitterBackoff {
    first: Duration,
    cap: Duration,
    failures: u32,
    retry_after: Option<Instant>,
}

impl Default for BlitterBackoff {
    fn default() -> Self {
        Self::new(Duration::from_millis(250), Duration::from_secs(5))
    }
}

impl BlitterBackoff {
    #[must_use]
    pub const fn new(first: Duration, cap: Duration) -> Self {
        Self {
            first,
            cap,
            failures: 0,
            retry_after: None,
        }
    }

    #[must_use]
    pub fn allow(&self, now: Instant) -> bool {
        self.retry_after.is_none_or(|t| now >= t)
    }

    pub fn record_success(&mut self) {
        self.failures = 0;
        self.retry_after = None;
    }

    pub fn record_failure(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        let shift = self.failures.saturating_sub(1).min(8);
        let delay = self
            .first
            .saturating_mul(1u32 << shift)
            .min(self.cap);
        self.retry_after = Some(now + delay);
    }

    #[must_use]
    pub const fn failures(&self) -> u32 {
        self.failures
    }
}

enum HwBackend {
    Scaler(Lemnos),
    Convert(LemnosConvert),
}

impl HwBackend {
    fn kind(&self) -> BlitterKind {
        match self {
            Self::Scaler(s) => BlitterKind::classify(s.device_name(), s.device_driver()),
            Self::Convert(c) => BlitterKind::classify(c.device_name(), c.device_driver()),
        }
    }

    fn device_name(&self) -> &str {
        match self {
            Self::Scaler(s) => s.device_name(),
            Self::Convert(c) => c.device_name(),
        }
    }

    fn blit<M>(
        &mut self,
        op: BlitOp,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        match (self, op) {
            (Self::Scaler(s), BlitOp::Rotate(rot)) => {
                s.convert_rotated(input, output, to_scale_rotation(rot))
            }
            (Self::Convert(c), BlitOp::Rotate(Rotation::R0)) => Converter::convert(c, input, output),
            (Self::Convert(_), BlitOp::Rotate(rot)) => Err(CodecError::Rejected(format!(
                "image.convert/1 does not support rotation {}°",
                rot.degrees()
            ))),
            (Self::Scaler(s), _) => Converter::convert(s, input, output),
            (Self::Convert(c), _) => Converter::convert(c, input, output),
        }
    }
}

/// Statistics tracked by a [`Blitter`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlitterStats {
    pub hw_jobs: u64,
    pub sw_jobs: u64,
    pub preflight_skips: u64,
    pub hw_fallbacks: u64,
}

/// 2D blitter combining optional Lemnos hardware (`image.scaler/1` or `image.convert/1`) with
/// automatic pre-flight filtering, runtime SW fallback, and exponential backoff.
pub struct Blitter {
    hw: Option<HwBackend>,
    sw: Software,
    backoff: BlitterBackoff,
    stats: BlitterStats,
    last_reason: Option<String>,
}

impl fmt::Debug for Blitter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Blitter")
            .field("hw_device", &self.hw.as_ref().map(HwBackend::device_name))
            .field("backoff_failures", &self.backoff.failures())
            .field("stats", &self.stats)
            .field("last_reason", &self.last_reason)
            .finish()
    }
}

impl Blitter {
    /// Software-only blitter for `src -> dst`.
    #[must_use]
    pub fn software_only(src: FourCc, dst: FourCc) -> Self {
        Self {
            hw: None,
            sw: Software::new(src, dst, ScalePath::Fast),
            backoff: BlitterBackoff::default(),
            stats: BlitterStats::default(),
            last_reason: None,
        }
    }

    /// Opens a scaler or format converter over `lemnos_socket` when available and suitable for
    /// `src_fmt -> dst_fmt` and `src_size -> dst_size`; otherwise constructs a software-only
    /// blitter without failing.
    pub fn open(
        lemnos_socket: Option<&FsPath>,
        client_name: &str,
        src_fmt: FourCc,
        dst_fmt: FourCc,
        src_size: Option<(u32, u32)>,
        dst_size: Option<(u32, u32)>,
    ) -> Self {
        let hw = lemnos_socket.and_then(|socket| {
            if src_fmt == dst_fmt {
                let s = Lemnos::open_for_sizes(socket, client_name, src_fmt, src_size, dst_size)
                    .ok()?;
                Some(HwBackend::Scaler(s))
            } else if src_size.is_some() && src_size == dst_size {
                let c = LemnosConvert::open(socket, client_name, src_fmt, dst_fmt).ok()?;
                Some(HwBackend::Convert(c))
            } else {
                None
            }
        });
        Self {
            hw,
            sw: Software::new(src_fmt, dst_fmt, ScalePath::Fast),
            backoff: BlitterBackoff::default(),
            stats: BlitterStats::default(),
            last_reason: None,
        }
    }

    /// Opens a blitter configured for an explicit orthogonal rotation angle (allowing
    /// `k230-gsdma` when quarter turns swap width and height).
    pub fn open_for_rotation(
        lemnos_socket: Option<&FsPath>,
        client_name: &str,
        fmt: FourCc,
        rotation: Rotation,
    ) -> Self {
        let hw = lemnos_socket.and_then(|socket| {
            let s = Lemnos::open_for_rotation(socket, client_name, fmt, to_scale_rotation(rotation))
                .ok()?;
            Some(HwBackend::Scaler(s))
        });
        Self {
            hw,
            sw: Software::new(fmt, fmt, ScalePath::Fast),
            backoff: BlitterBackoff::default(),
            stats: BlitterStats::default(),
            last_reason: None,
        }
    }

    /// Whether a hardware blitter backend is currently attached.
    #[must_use]
    pub fn has_hw(&self) -> bool {
        self.hw.is_some()
    }

    /// Hardware device name when attached.
    #[must_use]
    pub fn hw_device_name(&self) -> Option<&str> {
        self.hw.as_ref().map(HwBackend::device_name)
    }

    /// Cumulative job/skip/fallback counters.
    #[must_use]
    pub const fn stats(&self) -> BlitterStats {
        self.stats
    }

    /// Last pre-flight skip or runtime HW fallback reason.
    #[must_use]
    pub fn last_reason(&self) -> Option<&str> {
        self.last_reason.as_deref()
    }

    /// Runs `input -> output` using hardware when attached, pre-flight approves, and backoff has
    /// expired; otherwise falls back cleanly to [`Software`].
    pub fn blit<M>(
        &mut self,
        op: BlitOp,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        let req = BlitRequest {
            op,
            src_format: input.format().code,
            dst_format: output.format().code,
            src_size: (
                input.format().resolution.width.get(),
                input.format().resolution.height.get(),
            ),
            dst_size: (
                output.format().resolution.width.get(),
                output.format().resolution.height.get(),
            ),
            src_memory: input.memory_kind(),
            dst_memory: output.memory_kind(),
        };
        let now = Instant::now();
        let mut last_hw_err = None;
        if let Some(hw) = self.hw.as_mut() {
            if !self.backoff.allow(now) {
                self.stats.preflight_skips += 1;
            } else {
                match preflight_ok(hw.kind(), &req) {
                    Ok(()) => match hw.blit(op, input, output) {
                        Ok(()) => {
                            self.backoff.record_success();
                            self.stats.hw_jobs += 1;
                            return Ok(());
                        }
                        Err(e) => {
                            self.backoff.record_failure(now);
                            self.stats.hw_fallbacks += 1;
                            let msg = e.to_string();
                            self.last_reason = Some(msg.clone());
                            last_hw_err = Some(e);
                        }
                    },
                    Err(reason) => {
                        self.stats.preflight_skips += 1;
                        self.last_reason = Some(reason.to_string());
                    }
                }
            }
        }
        if let BlitOp::Rotate(rot) = op
            && rot != Rotation::R0
        {
            return Err(last_hw_err.unwrap_or_else(|| {
                CodecError::Unavailable(format!(
                    "no hardware rotation backend for {}°; caller must run SIMD turn",
                    rot.degrees()
                ))
            }));
        }
        let res = Converter::convert(&mut self.sw, input, output);
        if res.is_ok() {
            self.stats.sw_jobs += 1;
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(
        op: BlitOp,
        src_format: FourCc,
        dst_format: FourCc,
        src_size: (u32, u32),
        dst_size: (u32, u32),
        mem: MemoryKind,
    ) -> BlitRequest {
        BlitRequest {
            op,
            src_format,
            dst_format,
            src_size,
            dst_size,
            src_memory: mem,
            dst_memory: mem,
        }
    }

    #[test]
    fn preflight_skips_k230_gsdma_for_resize_and_csc() {
        assert!(
            preflight_ok(
                BlitterKind::K230Gsdma,
                &req(
                    BlitOp::CopyOrConvert,
                    FourCc::NV12,
                    FourCc::NV12,
                    (640, 480),
                    (640, 480),
                    MemoryKind::Dmabuf
                )
            )
            .is_ok()
        );
        assert!(
            preflight_ok(
                BlitterKind::K230Gsdma,
                &req(
                    BlitOp::Resize,
                    FourCc::NV12,
                    FourCc::NV12,
                    (1280, 720),
                    (640, 360),
                    MemoryKind::Dmabuf
                )
            )
            .is_err()
        );
        assert!(
            preflight_ok(
                BlitterKind::K230Gsdma,
                &req(
                    BlitOp::CopyOrConvert,
                    FourCc::NV12,
                    FourCc::RGB3,
                    (640, 480),
                    (640, 480),
                    MemoryKind::Dmabuf
                )
            )
            .is_err()
        );
        // Quarter turns swap width/height; 180° keeps width/height.
        assert!(
            preflight_ok(
                BlitterKind::K230Gsdma,
                &req(
                    BlitOp::Rotate(Rotation::R90),
                    FourCc::NV12,
                    FourCc::NV12,
                    (640, 480),
                    (480, 640),
                    MemoryKind::Dmabuf
                )
            )
            .is_ok()
        );
        assert!(
            preflight_ok(
                BlitterKind::K230Gsdma,
                &req(
                    BlitOp::Rotate(Rotation::R270),
                    FourCc::NV12,
                    FourCc::NV12,
                    (640, 480),
                    (480, 640),
                    MemoryKind::Dmabuf
                )
            )
            .is_ok()
        );
        assert!(
            preflight_ok(
                BlitterKind::K230Gsdma,
                &req(
                    BlitOp::Rotate(Rotation::R180),
                    FourCc::NV12,
                    FourCc::NV12,
                    (640, 480),
                    (640, 480),
                    MemoryKind::Dmabuf
                )
            )
            .is_ok()
        );
        // Mismatched dimensions for the angle or CSC during rotation must be rejected.
        assert!(
            preflight_ok(
                BlitterKind::K230Gsdma,
                &req(
                    BlitOp::Rotate(Rotation::R90),
                    FourCc::NV12,
                    FourCc::NV12,
                    (640, 480),
                    (640, 480),
                    MemoryKind::Dmabuf
                )
            )
            .is_err()
        );
        assert!(
            preflight_ok(
                BlitterKind::K230Gsdma,
                &req(
                    BlitOp::Rotate(Rotation::R90),
                    FourCc::NV12,
                    FourCc::RGB3,
                    (640, 480),
                    (480, 640),
                    MemoryKind::Dmabuf
                )
            )
            .is_err()
        );
    }

    #[test]
    fn preflight_enforces_rga3_rga2_and_multirga_limits() {
        // RGA3: reject GREY, <128x128, >8x, blend/fill.
        assert!(
            preflight_ok(
                BlitterKind::V4l2Rga3,
                &req(
                    BlitOp::Resize,
                    FourCc::GREY,
                    FourCc::GREY,
                    (640, 480),
                    (320, 240),
                    MemoryKind::Dmabuf
                )
            )
            .is_err()
        );
        assert!(
            preflight_ok(
                BlitterKind::V4l2Rga3,
                &req(
                    BlitOp::Resize,
                    FourCc::NV12,
                    FourCc::NV12,
                    (120, 120),
                    (120, 120),
                    MemoryKind::Dmabuf
                )
            )
            .is_err()
        );
        assert!(
            preflight_ok(
                BlitterKind::V4l2Rga3,
                &req(
                    BlitOp::Resize,
                    FourCc::NV12,
                    FourCc::NV12,
                    (1920, 1080),
                    (200, 120),
                    MemoryKind::Dmabuf
                )
            )
            .is_err()
        );
        assert!(
            preflight_ok(
                BlitterKind::V4l2Rga3,
                &req(
                    BlitOp::Blend,
                    FourCc::NV12,
                    FourCc::NV12,
                    (640, 480),
                    (640, 480),
                    MemoryKind::Dmabuf
                )
            )
            .is_err()
        );
        assert!(
            preflight_ok(
                BlitterKind::V4l2Rga3,
                &req(
                    BlitOp::Resize,
                    FourCc::NV12,
                    FourCc::RGB3,
                    (1280, 720),
                    (640, 360),
                    MemoryKind::Dmabuf
                )
            )
            .is_ok()
        );

        // RGA2: allow 64x64 and 12x, reject <34x34 and >16x.
        assert!(
            preflight_ok(
                BlitterKind::V4l2Rga2,
                &req(
                    BlitOp::Resize,
                    FourCc::NV12,
                    FourCc::NV12,
                    (768, 768),
                    (64, 64),
                    MemoryKind::Dmabuf
                )
            )
            .is_ok()
        );
        assert!(
            preflight_ok(
                BlitterKind::V4l2Rga2,
                &req(
                    BlitOp::Resize,
                    FourCc::NV12,
                    FourCc::NV12,
                    (32, 32),
                    (32, 32),
                    MemoryKind::Dmabuf
                )
            )
            .is_err()
        );
        assert!(
            preflight_ok(
                BlitterKind::V4l2Rga2,
                &req(
                    BlitOp::Resize,
                    FourCc::NV12,
                    FourCc::NV12,
                    (1024, 1024),
                    (60, 60),
                    MemoryKind::Dmabuf
                )
            )
            .is_err()
        );

        // MultiRga (/dev/rga): require DMA-BUF on both ends.
        assert!(
            preflight_ok(
                BlitterKind::MultiRga,
                &req(
                    BlitOp::CopyOrConvert,
                    FourCc::NV12,
                    FourCc::RGB3,
                    (640, 480),
                    (640, 480),
                    MemoryKind::Memfd
                )
            )
            .is_err()
        );
        assert!(
            preflight_ok(
                BlitterKind::MultiRga,
                &req(
                    BlitOp::CopyOrConvert,
                    FourCc::NV12,
                    FourCc::RGB3,
                    (640, 480),
                    (640, 480),
                    MemoryKind::Dmabuf
                )
            )
            .is_ok()
        );
    }

    #[test]
    fn backoff_doubles_and_resets_on_success() {
        let mut b = BlitterBackoff::new(Duration::from_millis(100), Duration::from_millis(400));
        let t0 = Instant::now();
        assert!(b.allow(t0));
        b.record_failure(t0);
        assert!(!b.allow(t0 + Duration::from_millis(50)));
        assert!(b.allow(t0 + Duration::from_millis(100)));
        b.record_failure(t0);
        assert!(!b.allow(t0 + Duration::from_millis(150)));
        assert!(b.allow(t0 + Duration::from_millis(200)));
        b.record_failure(t0);
        b.record_failure(t0);
        assert!(!b.allow(t0 + Duration::from_millis(350)));
        assert!(b.allow(t0 + Duration::from_millis(400)));
        b.record_success();
        assert_eq!(b.failures(), 0);
        assert!(b.allow(t0));
    }
}
