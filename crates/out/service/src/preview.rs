//! A camera's preview (`[camera.<id>.preview]`, feature `preview`): one processed output's frames,
//! scaled down and encoded as small JPEGs at a capped rate by `styx-preview`, published as an
//! Orion topic. Nothing is encoded while the topic has no subscribers.
//!
//! The preview is made once with the camera's slot and lives as long as the service: a camera
//! that stops and starts again keeps its topic and its viewers. The ISP thread offers each frame
//! it publishes on the chosen output (a share of the frame, no copy); the rate cap drops the rest
//! on arrival. The preview holds at most two of the output's buffers at once (the newest frame
//! waiting, and the one being encoded), at the preview's rate.

use std::sync::Mutex;

use styx_controls::FrameMetadata;
use styx_frame::FrameLease;
use styx_preview::{FrameMeta, OrionAddress, OrionTarget, Preview, PreviewConfig};

use crate::config::{CameraConfig, IspMode, PreviewPlan};
use crate::control::PreviewAnswer;
use crate::slot::PreviewStatus;

/// The largest source frame a preview takes, each way: its scaling planes are made for it
/// once. A larger frame is refused and counted (`preview_failed`).
const MAX_SOURCE: u32 = 4096;

#[derive(Debug, Clone, Copy)]
struct ActiveTuning {
    fps_milli: u32,
    max_width: u32,
    quality: u8,
}

/// Whether the preview reads frames from the ISP thread (`FrameLease<()>`) or directly from the
/// raw capture thread (`FrameLease<FrameMetadata>`, e.g. V4L2 `YUYV`/`MJPG` without an ISP).
#[derive(Debug)]
enum PreviewSource {
    Isp(Preview<()>),
    Raw(Preview<FrameMetadata>),
}

/// A camera's preview and which output it shows.
#[derive(Debug)]
pub(crate) struct CameraPreview {
    source: PreviewSource,
    output: usize,
    topic: String,
    tuning: Mutex<ActiveTuning>,
}

impl CameraPreview {
    /// The preview `settings` ask for camera `id`, `Ok(None)` for none, or why it could not be
    /// made. The config was checked when it was read.
    pub(crate) fn open(id: &str, settings: &CameraConfig) -> Result<Option<Self>, String> {
        let Some(plan) = settings.preview_plan(id)? else {
            return Ok(None);
        };
        let raw = settings.isp.unwrap_or_default() == IspMode::None;
        Self::with_plan(&plan, raw).map(Some)
    }

    fn with_plan(plan: &PreviewPlan, raw: bool) -> Result<Self, String> {
        let address = match &plan.orion {
            Some(text) => text
                .parse::<OrionAddress>()
                .map_err(|_| format!("preview.orion {text:?}: not an Orion address"))?,
            None => OrionAddress::default(),
        };
        let config = PreviewConfig::new(MAX_SOURCE, MAX_SOURCE)
            .max_fps(f64::from(plan.fps_milli) / 1000.0)
            .quality(plan.quality)
            .scale_width(plan.max_width);
        let target = OrionTarget {
            address,
            program: format!("styx-{}", plan.topic),
            topic: plan.topic.clone(),
            max_bytes: plan.max_bytes as usize,
        };
        let source = if raw {
            PreviewSource::Raw(Preview::orion(config, target).map_err(|e| e.to_string())?)
        } else {
            PreviewSource::Isp(Preview::orion(config, target).map_err(|e| e.to_string())?)
        };
        Ok(Self {
            source,
            output: plan.output,
            topic: plan.topic.clone(),
            tuning: Mutex::new(ActiveTuning {
                fps_milli: plan.fps_milli,
                max_width: plan.max_width,
                quality: plan.quality,
            }),
        })
    }

    /// Updates runtime preview pacing (`fps_milli`), downscale width (`max_width`), and/or JPEG
    /// `quality`, returning the active preview settings. Passing all `None` reads the current
    /// settings without changing them.
    pub(crate) fn set(
        &self,
        fps_milli: Option<u32>,
        max_width: Option<u32>,
        quality: Option<u8>,
    ) -> Result<PreviewAnswer, String> {
        if let Some(fps) = fps_milli
            && !(1..=PreviewPlan::MAX_FPS_MILLI).contains(&fps)
        {
            return Err(format!(
                "preview.fps_milli must be 1..={}",
                PreviewPlan::MAX_FPS_MILLI
            ));
        }
        if let Some(w) = max_width
            && !(PreviewPlan::MIN_WIDTH..=PreviewPlan::MAX_WIDTH).contains(&w)
        {
            return Err(format!(
                "preview.max_width must be {}..={}",
                PreviewPlan::MIN_WIDTH,
                PreviewPlan::MAX_WIDTH
            ));
        }
        if let Some(q) = quality
            && !(PreviewPlan::MIN_QUALITY..=PreviewPlan::MAX_QUALITY).contains(&q)
        {
            return Err(format!(
                "preview.quality must be {}..={}",
                PreviewPlan::MIN_QUALITY,
                PreviewPlan::MAX_QUALITY
            ));
        }
        let mut active = self
            .tuning
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if fps_milli.is_some() || max_width.is_some() || quality.is_some() {
            let max_fps = fps_milli.map(|fps| f64::from(fps) / 1000.0);
            match &self.source {
                PreviewSource::Isp(preview) => preview.set_params(max_fps, max_width, quality),
                PreviewSource::Raw(preview) => preview.set_params(max_fps, max_width, quality),
            }
            .map_err(|e| e.to_string())?;
            if let Some(fps) = fps_milli {
                active.fps_milli = fps;
            }
            if let Some(w) = max_width {
                active.max_width = w;
            }
            if let Some(q) = quality {
                active.quality = q;
            }
        }
        Ok(PreviewAnswer {
            topic: self.topic.clone(),
            fps_milli: active.fps_milli,
            max_width: active.max_width,
            quality: active.quality,
        })
    }

    /// Whether the preview wants a frame from ISP output `k` at `timestamp_ns` (lock-free check
    /// of both viewer presence and rate-cap schedule).
    pub(crate) fn wants_isp_at(&self, k: usize, timestamp_ns: u64) -> bool {
        k == self.output
            && matches!(&self.source, PreviewSource::Isp(preview) if preview.wants_at(timestamp_ns))
    }

    /// Whether anyone views the preview now (its topic has subscribers): the camera is read.
    pub(crate) fn wanted(&self) -> bool {
        match &self.source {
            PreviewSource::Isp(preview) => preview.is_wanted(),
            PreviewSource::Raw(preview) => preview.is_wanted(),
        }
    }

    /// Whether the preview wants a raw capture frame at `timestamp_ns` (lock-free check of both
    /// viewer presence and rate-cap schedule).
    pub(crate) fn wants_raw_at(&self, timestamp_ns: u64) -> bool {
        matches!(&self.source, PreviewSource::Raw(preview) if preview.wants_at(timestamp_ns))
    }

    /// Offers the frame just published on ISP output `k`, when it is the one shown.
    pub(crate) fn offer(&self, k: usize, lease: &FrameLease<()>, meta: &FrameMetadata) {
        if k != self.output {
            return;
        }
        if let PreviewSource::Isp(preview) = &self.source {
            let _ = preview.offer_meta(
                lease,
                FrameMeta {
                    delivered_fps_milli: meta.achieved_fps_milli,
                    exposure_us: meta.exposure_us,
                    gain_milli: meta.analogue_gain_milli,
                },
            );
        }
    }

    /// Offers a raw capture frame (used when the camera has no ISP, e.g. V4L2 `YUYV`/`MJPG`).
    pub(crate) fn offer_raw(&self, lease: &FrameLease<FrameMetadata>) {
        if let PreviewSource::Raw(preview) = &self.source {
            let meta = lease.meta();
            let _ = preview.offer_meta(
                lease,
                FrameMeta {
                    delivered_fps_milli: meta.achieved_fps_milli,
                    exposure_us: meta.exposure_us,
                    gain_milli: meta.analogue_gain_milli,
                },
            );
        }
    }

    /// The counts for the status.
    pub(crate) fn status(&self) -> PreviewStatus {
        let stats = match &self.source {
            PreviewSource::Isp(preview) => preview.stats(),
            PreviewSource::Raw(preview) => preview.stats(),
        };
        PreviewStatus {
            topic: Some(self.topic.clone()),
            sent: stats.published,
            idle: stats.idle,
            too_big: stats.too_big,
            failed: stats.refused + stats.failed + stats.no_buffer,
            viewers: stats.readers as u64,
            encode_ns: stats.encode_ns,
            bytes_per_sec: stats.bytes_per_sec,
            avg_frame_bytes: stats.avg_frame_bytes,
            achieved_fps_milli: stats.achieved_fps_milli,
            reason: None,
        }
    }
}
