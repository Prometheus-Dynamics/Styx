//! Optional `codec-block` integration for `styx-service`: discovers Lemnos `codec.block/1`
//! hardware video encoders (`rkvenc`, `k230-vpu`, `vepu121-enc`/`hantro-vpu`, `a733-video`) and
//! mainline V4L2 M2M JPEG (`vepu121`/`hantro-vpu`), dispatching encode work with transparent
//! fallback to software `styx-h264` / `styx-jpeg`.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use styx_block::{
    CodecBlockInfo, EncoderChoice, HwBlockKind, V4l2JpegEncoder, a733_ve, classify_block,
    discover_blocks, discover_socket, probe_device, rkvenc, select_decoder, select_encoder,
    v4l2_jpeg,
};
use styx_codec_api::{CodecError, Encoder};
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, FrameLease, FramePool, Layouts, MemoryKind, PlaneLayout};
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
                    "{} ({}) detected; live job wired with TAG_READ_OFFSETS, board verification pending ({})",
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

/// Shared handle letting `RkvencH264` run jobs on the same `LiveSession` whose pool owns the
/// input, output, and scratch leases.
struct SharedSession(Arc<Mutex<styx_block::LiveSession>>);

impl styx_block::Session for SharedSession {
    fn run(&mut self, work: &[u8]) -> Result<u32, CodecError> {
        self.0
            .lock()
            .map_err(|_| CodecError::Failed("codec session mutex poisoned".into()))?
            .run(work)
    }

    fn run_reading(&mut self, work: &[u8], read_back: &mut [u8]) -> Result<u32, CodecError> {
        self.0
            .lock()
            .map_err(|_| CodecError::Failed("codec session mutex poisoned".into()))?
            .run_reading(work, read_back)
    }
}

struct RkvencState {
    _session: Arc<Mutex<styx_block::LiveSession>>,
    pool: FramePool<usize>,
    _scratch: FrameLease<usize>,
    encoder: rkvenc::RkvencH264,
    width: u32,
    height: u32,
    qp: u8,
}

impl RkvencState {
    fn open(
        session: styx_block::LiveSession,
        width: u32,
        height: u32,
        qp: u8,
    ) -> Result<Self, String> {
        let facts = rkvenc::vepu540_facts().map_err(|e| e.to_string())?;
        let scratch_len = rkvenc::scratch_bytes(&facts, width, height)
            .ok_or_else(|| "rkvenc scratch size overflow".to_owned())?;
        let pool = session.pool().clone();
        if pool.buffers() < 5 {
            return Err(format!(
                "rkvenc job stream has {} buffers (need >= 5)",
                pool.buffers()
            ));
        }
        let fmt = MediaFormat::with_defaults(
            FourCc::NV12,
            Resolution::new(width, height).ok_or_else(|| "zero resolution".to_owned())?,
        );
        let scratch_layout =
            Layouts::new(&[PlaneLayout::new(0, scratch_len as usize, scratch_len as usize)])
                .ok_or_else(|| "invalid rkvenc scratch layout".to_owned())?;
        let scratch_lease = pool
            .acquire_at(2, FrameEntry::new(0, 0, fmt, scratch_layout))
            .map_err(|e| format!("acquire rkvenc scratch buf 2: {e:?}"))?;
        let shared = Arc::new(Mutex::new(session));
        let shared_for_enc = Arc::clone(&shared);
        let encoder = rkvenc::RkvencH264::new(
            move || Ok(Box::new(SharedSession(Arc::clone(&shared_for_enc)))),
            facts,
            (2, scratch_len),
            qp,
        )
        .map_err(|e| e.to_string())?;
        Ok(Self {
            _session: shared,
            pool,
            _scratch: scratch_lease,
            encoder,
            width,
            height,
            qp,
        })
    }

    fn encode_nv12(
        &mut self,
        y: &[u8],
        uv: &[u8],
        width: u32,
        height: u32,
        y_stride: usize,
        uv_stride: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        let w = width as usize;
        let h = height as usize;
        let y_bytes = w * h;
        let uv_off = (y_bytes + 15) & !15;
        let uv_bytes = w * (h / 2);
        let out_room = (w * h).max(64 * 1024);
        let fmt = MediaFormat::with_defaults(
            FourCc::NV12,
            Resolution::new(width, height).ok_or_else(|| "zero resolution".to_owned())?,
        );
        let in_layouts = Layouts::new(&[
            PlaneLayout::new(0, w, y_bytes),
            PlaneLayout::new(uv_off, w, uv_bytes),
        ])
        .ok_or_else(|| "invalid rkvenc input layout".to_owned())?;
        let mut in_lease = self
            .pool
            .acquire_at(0, FrameEntry::new(1, 0, fmt, in_layouts))
            .map_err(|e| format!("acquire rkvenc input buf 0: {e:?}"))?;
        {
            let mut wr = in_lease
                .write()
                .ok_or_else(|| "rkvenc input buf 0 not writable".to_owned())?;
            let dst = wr.bytes();
            if dst.len() < uv_off + uv_bytes {
                return Err("rkvenc input buf 0 too small".to_owned());
            }
            for r in 0..h {
                dst[r * w..r * w + w].copy_from_slice(&y[r * y_stride..r * y_stride + w]);
            }
            for r in 0..h / 2 {
                let d = uv_off + r * w;
                dst[d..d + w].copy_from_slice(&uv[r * uv_stride..r * uv_stride + w]);
            }
        }
        let out_layouts = Layouts::new(&[PlaneLayout::new(0, out_room, out_room)])
            .ok_or_else(|| "invalid rkvenc output layout".to_owned())?;
        let mut out_lease = self
            .pool
            .acquire_at(1, FrameEntry::new(2, 0, fmt, out_layouts))
            .map_err(|e| format!("acquire rkvenc output buf 1: {e:?}"))?;

        self.encoder
            .encode(&in_lease, &mut out_lease)
            .map_err(|e| e.to_string())?;
        let n = out_lease.entry().layouts[0].len;
        let rd = out_lease
            .read()
            .ok_or_else(|| "rkvenc output buf 1 not readable".to_owned())?;
        let data = rd
            .bytes()
            .get(..n)
            .ok_or_else(|| "rkvenc output shorter than reported length".to_owned())?;
        out.clear();
        out.extend_from_slice(data);
        Ok(())
    }
}

/// Active encoder session for `styx-service` outputs: attempts hardware H.264 (`rkvenc` /
/// `cedar-ve2`) and hardware V4L2 M2M JPEG (`vepu121` / `hantro-vpu`), falling back transparently
/// to software `styx-h264` or `styx-jpeg`.
pub struct CodecEncoder {
    probe: CodecProbeReport,
    hw_h264_enabled: bool,
    hw_jpeg_probed: bool,
    rkvenc: Option<RkvencState>,
    a733_session: Option<styx_block::LiveSession>,
    a733_sets: styx_h264::ParameterSets,
    a733_idr_pic_id: u32,
    v4l2_jpeg: Option<V4l2JpegEncoder>,
    sw_h264: Option<StyxH264>,
    sw_jpeg: Option<JpegEncoder>,
    last_fallback: Option<String>,
    hw_frames: u64,
    sw_frames: u64,
}

impl fmt::Debug for CodecEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodecEncoder")
            .field("selected", &self.probe.selected)
            .field("hw_h264_enabled", &self.hw_h264_enabled)
            .field("v4l2_jpeg_open", &self.v4l2_jpeg.is_some())
            .field("hw_frames", &self.hw_frames)
            .field("sw_frames", &self.sw_frames)
            .field("last_fallback", &self.last_fallback)
            .finish_non_exhaustive()
    }
}

impl CodecEncoder {
    /// Opens a live encoder pipeline against `lemnos_socket`, probing `codec.block/1` devices once.
    /// Never fails when hardware blocks are absent: falls back cleanly to software encoding.
    #[must_use]
    pub fn open(lemnos_socket: Option<&Path>) -> Self {
        let probe = probe(lemnos_socket);
        let hw_h264_enabled = matches!(
            probe.selected,
            EncoderChoice::HwRkvenc(_)
                | EncoderChoice::HwK230Vpu(_)
                | EncoderChoice::HwV4l2M2m(_)
                | EncoderChoice::HwA733Pending(_)
        );
        let last_fallback = probe.fallback_reason.clone();
        Self {
            probe,
            hw_h264_enabled,
            hw_jpeg_probed: false,
            rkvenc: None,
            a733_session: None,
            a733_sets: styx_h264::ParameterSets::new(),
            a733_idr_pic_id: 0,
            v4l2_jpeg: None,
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
            | EncoderChoice::HwV4l2M2m(b)
            | EncoderChoice::HwA733Pending(b) => b,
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

    /// Encodes one NV12 [`FrameLease`] to H.264 Annex B, attempting `rkvenc` (`RkvencH264`) or
    /// Allwinner A733 `cedar-ve2` (`TAG_READ_OFFSETS`) hardware encode when available, and falling
    /// back transparently to software `styx-h264`.
    /// Returns `Ok(is_idr)`.
    pub fn encode_nv12_h264<M>(
        &mut self,
        frame: &FrameLease<M>,
        qp: u8,
        keyframe_interval: u32,
        out: &mut Vec<u8>,
    ) -> Result<bool, String> {
        let read = frame
            .read()
            .ok_or_else(|| "input frame is not readable".to_owned())?;
        let y = read.plane(0).ok_or_else(|| "missing Y plane".to_owned())?;
        let uv = read.plane(1).ok_or_else(|| "missing UV plane".to_owned())?;
        let res = frame.format().resolution;
        let (w, h) = (res.width.get(), res.height.get());

        if self.hw_h264_enabled {
            match &self.probe.selected {
                EncoderChoice::HwRkvenc(_) => {
                    let need_open = !matches!(
                        &self.rkvenc,
                        Some(st) if st.width == w && st.height == h && st.qp == qp
                    );
                    if need_open {
                        self.rkvenc = None;
                        match self
                            .open_hw_session(Duration::from_millis(500))
                            .and_then(|sess| RkvencState::open(sess, w, h, qp))
                        {
                            Ok(st) => self.rkvenc = Some(st),
                            Err(err) => {
                                self.hw_h264_enabled = false;
                                self.last_fallback =
                                    Some(format!("rkvenc unavailable ({err}); using sw-h264"));
                            }
                        }
                    }
                    if let Some(st) = self.rkvenc.as_mut() {
                        match st.encode_nv12(y.data, uv.data, w, h, y.stride, uv.stride, out) {
                            Ok(()) => {
                                self.last_fallback = None;
                                self.hw_frames += 1;
                                return Ok(true);
                            }
                            Err(err) => {
                                self.rkvenc = None;
                                self.hw_h264_enabled = false;
                                self.last_fallback =
                                    Some(format!("rkvenc encode failed ({err}); using sw-h264"));
                            }
                        }
                    }
                }
                EncoderChoice::HwA733Pending(_) => {
                    if self.a733_session.is_none() {
                        match self.open_hw_session(Duration::from_millis(500)) {
                            Ok(sess) => self.a733_session = Some(sess),
                            Err(err) => {
                                self.hw_h264_enabled = false;
                                self.last_fallback =
                                    Some(format!("a733-ve2 unavailable ({err}); using sw-h264"));
                            }
                        }
                    }
                    if let Some(sess) = self.a733_session.as_mut() {
                        match a733_ve::encode_live_idr_into_with_id(
                            sess,
                            y.data,
                            uv.data,
                            w,
                            h,
                            y.stride,
                            uv.stride,
                            qp,
                            self.a733_idr_pic_id & 1,
                            500,
                            &mut self.a733_sets,
                            out,
                        ) {
                            Ok(_status) => {
                                self.a733_idr_pic_id ^= 1;
                                self.last_fallback = None;
                                self.hw_frames += 1;
                                return Ok(true);
                            }
                            Err(err) => {
                                self.a733_session = None;
                                self.hw_h264_enabled = false;
                                self.last_fallback =
                                    Some(format!("a733-ve2 encode failed ({err}); using sw-h264"));
                            }
                        }
                    }
                }
                EncoderChoice::HwK230Vpu(_) | EncoderChoice::HwV4l2M2m(_) => {
                    self.hw_h264_enabled = false;
                    self.last_fallback = Some(
                        "k230-vpu/v4l2-m2m live H.264 runner not yet bound; using sw-h264"
                            .to_owned(),
                    );
                }
                EncoderChoice::SwH264 | EncoderChoice::SwJpeg => {}
            }
        }

        let enc = self
            .sw_h264
            .get_or_insert_with(|| StyxH264::new(qp, keyframe_interval));
        let is_idr = encode_nv12_h264_fallback(
            enc,
            y.data,
            uv.data,
            w as usize,
            h as usize,
            y.stride,
            uv.stride,
            out,
        )?;
        self.sw_frames += 1;
        Ok(is_idr)
    }

    /// Encodes one NV12 [`FrameLease`] to JPEG, attempting Rockchip Hantro VEPU121 V4L2 M2M
    /// hardware encode first (validating `ffd8..ffd9`) with clean fallback to `styx-jpeg`.
    pub fn encode_nv12_jpeg<M>(
        &mut self,
        frame: &FrameLease<M>,
        quality: u8,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        let read = frame
            .read()
            .ok_or_else(|| "input frame is not readable".to_owned())?;
        let y = read.plane(0).ok_or_else(|| "missing Y plane".to_owned())?;
        let uv = read.plane(1).ok_or_else(|| "missing UV plane".to_owned())?;
        let res = frame.format().resolution;
        let (w, h) = (res.width.get() as usize, res.height.get() as usize);

        if !self.hw_jpeg_probed {
            self.hw_jpeg_probed = true;
            match V4l2JpegEncoder::open_discovered(quality) {
                Ok(enc) => self.v4l2_jpeg = Some(enc),
                Err(err) => {
                    self.last_fallback =
                        Some(format!("v4l2-jpeg unavailable ({err}); using styx-jpeg"));
                }
            }
        }
        if let Some(hw) = self.v4l2_jpeg.as_mut() {
            hw.set_quality(quality);
            match hw.encode_nv12(y.data, uv.data, w, h, y.stride, uv.stride, out) {
                Ok(()) => {
                    self.last_fallback = None;
                    self.hw_frames += 1;
                    return Ok(());
                }
                Err(err) => {
                    self.v4l2_jpeg = None;
                    self.last_fallback =
                        Some(format!("v4l2-jpeg encode failed ({err}); using styx-jpeg"));
                }
            }
        }

        let enc = match self.sw_jpeg.as_mut() {
            Some(e) => e,
            None => self.sw_jpeg.insert(JpegEncoder::new(quality)),
        };
        encode_nv12_jpeg_fallback(enc, y.data, uv.data, w, h, y.stride, uv.stride, out)?;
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
        assert!(jpeg.ends_with(&[0xff, 0xd9]));
        assert_eq!(enc.counts(), (0, 2));
    }
}
