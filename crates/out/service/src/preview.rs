//! A camera's preview (`[camera.<id>.preview]`, feature `preview`): one processed output's frames,
//! scaled down and encoded as small JPEGs at a capped rate by `styx-preview`, published as an
//! Orion topic. Nothing is encoded while the topic has no subscribers.
//!
//! The preview is made once with the camera's slot and lives as long as the service: a camera
//! that stops and starts again keeps its topic and its viewers. The ISP thread offers each frame
//! it publishes on the chosen output (a share of the frame, no copy); the rate cap drops the rest
//! on arrival. The preview holds at most two of the output's buffers at once (the newest frame
//! waiting, and the one being encoded), at the preview's rate.

use styx_controls::FrameMetadata;
use styx_frame::FrameLease;
use styx_preview::{FrameMeta, OrionAddress, OrionTarget, Preview, PreviewConfig};

use crate::config::{CameraConfig, PreviewPlan};
use crate::slot::PreviewStatus;

/// The largest processed frame a preview takes, each way: its scaling planes are made for it
/// once. A larger frame is refused and counted (`preview_failed`).
const MAX_SOURCE: u32 = 4096;

/// A camera's preview and which output it shows.
#[derive(Debug)]
pub(crate) struct CameraPreview {
    preview: Preview<()>,
    output: usize,
    topic: String,
}

impl CameraPreview {
    /// The preview `settings` ask for camera `id`, `Ok(None)` for none, or why it could not be
    /// made. The config was checked when it was read.
    pub(crate) fn open(id: &str, settings: &CameraConfig) -> Result<Option<Self>, String> {
        let Some(plan) = settings.preview_plan(id)? else {
            return Ok(None);
        };
        Self::with_plan(&plan).map(Some)
    }

    fn with_plan(plan: &PreviewPlan) -> Result<Self, String> {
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
        let preview = Preview::orion(
            config,
            OrionTarget {
                address,
                program: format!("styx-{}", plan.topic),
                topic: plan.topic.clone(),
                max_bytes: plan.max_bytes as usize,
            },
        )
        .map_err(|e| e.to_string())?;
        Ok(Self {
            preview,
            output: plan.output,
            topic: plan.topic.clone(),
        })
    }

    /// Offers the frame just published on output `k`, when it is the one shown.
    pub(crate) fn offer(&self, k: usize, lease: &FrameLease<()>, meta: &FrameMetadata) {
        if k != self.output {
            return;
        }
        let _ = self.preview.offer_meta(
            lease,
            FrameMeta {
                delivered_fps_milli: meta.achieved_fps_milli,
                exposure_us: meta.exposure_us,
                gain_milli: meta.analogue_gain_milli,
            },
        );
    }

    /// The counts for the status.
    pub(crate) fn status(&self) -> PreviewStatus {
        let stats = self.preview.stats();
        PreviewStatus {
            topic: Some(self.topic.clone()),
            sent: stats.published,
            idle: stats.idle,
            too_big: stats.too_big,
            failed: stats.refused + stats.failed + stats.no_buffer,
            viewers: stats.readers as u64,
            encode_ns: stats.encode_ns,
            reason: None,
        }
    }
}
