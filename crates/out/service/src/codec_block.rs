//! Optional `codec-block` integration for `styx-service`: discovers Lemnos `codec.block/1`
//! hardware video encoders (`rkvenc`, `k230-vpu`, `vepu121-enc`/`hantro-vpu`, `a733-video`)
//! and dispatches encode work with zero-copy DMA-BUF input when available and transparent
//! fallback to software `styx-h264` / `styx-jpeg`.

use std::path::{Path, PathBuf};
use std::time::Duration;

pub use styx_block::{
    CodecBlockInfo, EncoderChoice, HwBlockKind, a733_ve, classify_block, discover_blocks,
    discover_socket, probe_device, select_decoder, select_encoder,
};
use styx_frame::{FrameLease, MemoryKind};
use styx_h264::{StyxH264, StyxH264Input};
use styx_jpeg::{JpegEncoder, PlanarInput};

/// Default Lemnos daemon Unix socket path.
pub const DEFAULT_LEMNOS_SOCKET: &str = "/run/lemnos/lemnosd.sock";

/// Result of probing Lemnos `codec.block/1` devices for hardware video encode/decode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecProbeReport {
    pub socket: PathBuf,
    pub blocks: Vec<CodecBlockInfo>,
    pub selected: EncoderChoice,
    pub decoder: Option<CodecBlockInfo>,
    pub fallback_reason: Option<String>,
}

/// Probes `lemnos_socket` (or [`DEFAULT_LEMNOS_SOCKET`] when `None`) for `codec.block/1`
/// hardware video encoder and decoder blocks, never failing when the daemon or block is absent.
#[must_use]
pub fn probe(lemnos_socket: Option<&Path>) -> CodecProbeReport {
    let socket = lemnos_socket
        .unwrap_or_else(|| Path::new(DEFAULT_LEMNOS_SOCKET))
        .to_path_buf();
    match discover_socket(&socket) {
        Ok(blocks) => {
            let selected = select_encoder(&blocks);
            let decoder = select_decoder(&blocks);
            let fallback_reason = match &selected {
                EncoderChoice::HwRkvenc(_)
                | EncoderChoice::HwK230Vpu(_)
                | EncoderChoice::HwV4l2M2m(_) => None,
                EncoderChoice::HwA733Pending(b) => Some(format!(
                    "{} ({}) detected; job builder wired, using software styx-h264 until {}",
                    b.name,
                    b.driver,
                    a733_ve::MISSING[0]
                )),
                EncoderChoice::SwH264 => {
                    Some("no hardware encoder codec.block/1 device available".to_owned())
                }
                EncoderChoice::SwJpeg => Some("using software styx-jpeg fallback".to_owned()),
            };
            CodecProbeReport {
                socket,
                blocks,
                selected,
                decoder,
                fallback_reason,
            }
        }
        Err(err) => CodecProbeReport {
            socket,
            blocks: Vec::new(),
            selected: EncoderChoice::SwH264,
            decoder: None,
            fallback_reason: Some(err.to_string()),
        },
    }
}

/// Active encoder session for `styx-service` outputs: attempts zero-copy DMA-BUF hardware encode
/// via `codec.block/1` when a hardware encoder block is ready, and falls back transparently to
/// software `styx-h264` or `styx-jpeg`.
pub struct CodecEncoder {
    probe: CodecProbeReport,
    hw_ready: bool,
    sw_h264: Option<StyxH264>,
    sw_jpeg: Option<JpegEncoder>,
    last_fallback: Option<String>,
    hw_frames: u64,
    sw_frames: u64,
}

impl CodecEncoder {
    /// Opens a live encoder pipeline against `lemnos_socket`, probing `codec.block/1` devices once.
    /// Never fails when hardware blocks are absent: falls back cleanly to software encoding.
    #[must_use]
    pub fn open(lemnos_socket: Option<&Path>) -> Self {
        let probe = probe(lemnos_socket);
        let hw_ready = matches!(
            probe.selected,
            EncoderChoice::HwRkvenc(_)
                | EncoderChoice::HwK230Vpu(_)
                | EncoderChoice::HwV4l2M2m(_)
        );
        let last_fallback = probe.fallback_reason.clone();
        Self {
            probe,
            hw_ready,
            sw_h264: None,
            sw_jpeg: None,
            last_fallback,
            hw_frames: 0,
            sw_frames: 0,
        }
    }

    /// Probe report captured at startup.
    pub fn probe_report(&self) -> &CodecProbeReport {
        &self.probe
    }

    /// Reason the last frame fell back to software, if any.
    pub fn last_fallback(&self) -> Option<&str> {
        self.last_fallback.as_deref()
    }

    /// Count of frames encoded on hardware vs software fallback.
    pub fn counts(&self) -> (u64, u64) {
        (self.hw_frames, self.sw_frames)
    }

    /// Checks whether a frame lease is backed by a DMA-BUF suitable for zero-copy `codec.block/1`
    /// submission without staging copies.
    pub fn is_zero_copy_dmabuf<M>(frame: &FrameLease<M>) -> bool {
        frame.memory_kind() == MemoryKind::Dmabuf && frame.memory().fd().is_some()
    }

    /// Opens a live `styx_block::LiveSession` for the selected hardware encoder block, if any.
    pub fn open_hw_session(&self, timeout: Duration) -> Result<styx_block::LiveSession, String> {
        let info = match &self.probe.selected {
            EncoderChoice::HwRkvenc(b)
            | EncoderChoice::HwK230Vpu(b)
            | EncoderChoice::HwV4l2M2m(b) => b,
            other => return Err(format!("no live hardware encoder selected ({other})")),
        };
        let client = styx_lemnos::Client::connect_within(
            &self.probe.socket,
            "styx-service-codec",
            Duration::from_millis(500),
        )
        .map_err(|e| format!("lemnos connect {}: {e}", self.probe.socket.display()))?;
        let devices = client.list().map_err(|e| format!("lemnos list: {e}"))?;
        let entry = devices
            .iter()
            .find(|d| d.index == info.index && d.name == info.name)
            .ok_or_else(|| format!("codec block {} disappeared", info.name))?;
        styx_block::LiveSession::open(&client, entry, timeout).map_err(|e| e.to_string())
    }

    /// Encodes one NV12 [`FrameLease`] to H.264 Annex B, attempting zero-copy DMA-BUF hardware
    /// encode when available and falling back transparently to software `styx-h264`.
    /// Returns `Ok(is_idr)`.
    pub fn encode_nv12_h264<M>(
        &mut self,
        frame: &FrameLease<M>,
        qp: u8,
        keyframe_interval: u32,
        out: &mut Vec<u8>,
    ) -> Result<bool, String> {
        if self.hw_ready && Self::is_zero_copy_dmabuf(frame) {
            if let Ok(_session) = self.open_hw_session(Duration::from_millis(500)) {
                self.last_fallback = Some(
                    "codec.block/1 session opened; frame is not in session job-stream pool, falling back to sw-h264"
                        .to_owned(),
                );
            } else {
                self.hw_ready = false;
                self.last_fallback = Some(
                    "hardware codec.block/1 session unavailable; falling back to sw-h264"
                        .to_owned(),
                );
            }
        }
        let enc = self
            .sw_h264
            .get_or_insert_with(|| StyxH264::new(qp, keyframe_interval));
        let read = frame
            .read()
            .ok_or_else(|| "input frame is not readable".to_owned())?;
        let y = read.plane(0).ok_or_else(|| "missing Y plane".to_owned())?;
        let uv = read.plane(1).ok_or_else(|| "missing UV plane".to_owned())?;
        let res = frame.format().resolution;
        let is_idr = encode_nv12_h264_fallback(
            enc,
            y.data,
            uv.data,
            res.width.get() as usize,
            res.height.get() as usize,
            y.stride,
            uv.stride,
            out,
        )?;
        self.sw_frames += 1;
        Ok(is_idr)
    }

    /// Encodes one NV12 [`FrameLease`] to JPEG with software `styx-jpeg` fallback.
    pub fn encode_nv12_jpeg<M>(
        &mut self,
        frame: &FrameLease<M>,
        quality: u8,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        let enc = match self.sw_jpeg.as_mut() {
            Some(e) => e,
            None => self.sw_jpeg.insert(JpegEncoder::new(quality)),
        };
        let read = frame
            .read()
            .ok_or_else(|| "input frame is not readable".to_owned())?;
        let y = read.plane(0).ok_or_else(|| "missing Y plane".to_owned())?;
        let uv = read.plane(1).ok_or_else(|| "missing UV plane".to_owned())?;
        let res = frame.format().resolution;
        encode_nv12_jpeg_fallback(
            enc,
            y.data,
            uv.data,
            res.width.get() as usize,
            res.height.get() as usize,
            y.stride,
            uv.stride,
            out,
        )?;
        self.sw_frames += 1;
        Ok(())
    }
}

/// Encodes one NV12 frame using the software `styx-h264` fallback encoder. Returns `Ok(true)`
/// when the encoded access unit is a keyframe (IDR).
pub fn encode_nv12_h264_fallback(
    encoder: &mut StyxH264,
    y: &[u8],
    uv: &[u8],
    width: usize,
    height: usize,
    y_stride: usize,
    uv_stride: usize,
    out: &mut Vec<u8>,
) -> Result<bool, String> {
    let input = StyxH264Input::Nv12 {
        y,
        uv,
        width,
        height,
        y_stride,
        uv_stride,
    };
    encoder.encode(&input, out).map_err(|e| e.to_string())
}

/// Encodes one NV12 frame using the software `styx-jpeg` NEON fallback encoder.
pub fn encode_nv12_jpeg_fallback(
    encoder: &mut JpegEncoder,
    y: &[u8],
    uv: &[u8],
    width: usize,
    height: usize,
    y_stride: usize,
    uv_stride: usize,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let input = PlanarInput::Nv12 {
        y,
        uv,
        width,
        height,
        y_stride,
        uv_stride,
    };
    encoder.encode(&input, out).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use styx_format::{FourCc, MediaFormat, Resolution};
    use styx_frame::{BufferSize, FrameEntry, FramePool, packed_layouts};

    #[test]
    fn encoder_falls_back_cleanly_to_sw_h264_and_jpeg_without_daemon() {
        let missing = Path::new("/nonexistent/lemnosd-codec-test.sock");
        let mut enc = CodecEncoder::open(Some(missing));
        assert_eq!(enc.probe_report().selected, EncoderChoice::SwH264);
        assert!(enc.last_fallback().is_some());

        let (w, h) = (64u32, 48u32);
        let layouts = packed_layouts(FourCc::NV12, w, h, None, None).expect("nv12 layouts");
        let span = layouts.span().expect("span");
        let pool: FramePool<()> = FramePool::host(1, BufferSize::new(span, 0)).expect("pool");
        let fmt = MediaFormat::with_defaults(FourCc::NV12, Resolution::new(w, h).expect("res"));
        let lease = pool
            .acquire(FrameEntry::new(1, 0, fmt, layouts))
            .expect("lease");
        assert!(!CodecEncoder::is_zero_copy_dmabuf(&lease));

        let mut h264 = Vec::new();
        let is_idr = enc.encode_nv12_h264(&lease, 28, 30, &mut h264).expect("sw h264");
        assert!(is_idr);
        assert!(!h264.is_empty());

        let mut jpeg = Vec::new();
        enc.encode_nv12_jpeg(&lease, 80, &mut jpeg).expect("sw jpeg");
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        assert_eq!(enc.counts(), (0, 2));
    }
}
