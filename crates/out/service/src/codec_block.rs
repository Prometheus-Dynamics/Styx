//! Optional `codec-block` integration for `styx-service`: discovers Lemnos `codec.block/1`
//! hardware video encoders (`rkvenc` VEPU540/VEPU580, `k230-vpu`, `vepu121-enc`/`hantro-vpu`,
//! `a733-video`), hardware stateless video decoders (`H264`, `HEVC`/`H265`, `AV1`/`AV1F`,
//! `VP9`/`VP9F`), and mainline V4L2 M2M JPEG (`vepu121`/`hantro-vpu`), dispatching encode work
//! with transparent fallback to software `styx-h264` / `styx-jpeg`.

use std::fmt;
use std::os::fd::BorrowedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::blitter::{BlitOp, Blitter, BlitterStats};
pub use styx_block::{
    Av1Decoder, CodecBlockInfo, EncoderChoice, HevcDecoder, HwBlockKind, HwRcConfig,
    V4l2JpegEncoder, Vp9Decoder, a733_ve, classify_block, discover_blocks, discover_socket,
    probe_device, rkvenc, select_decoder, select_decoder_for, select_encoder, v4l2_jpeg,
};
use styx_block::h264::H264Decoder;
use styx_codec_api::{CodecError, Decoder, Encoder};
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{
    BufferSize, FrameEntry, FrameLease, FramePool, Layouts, MemoryKind, PlaneLayout,
    packed_layouts,
};
pub use styx_h264::RateTarget;
use styx_h264::{StyxH264, StyxH264Input};
use styx_jpeg::{JpegEncoder, PlanarInput};

/// Default Lemnos daemon Unix socket path.
pub const DEFAULT_LEMNOS_SOCKET: &str = "/run/lemnos/lemnosd.sock";

/// AV1 coded stream FourCC (`AV01`).
pub const FOURCC_AV01: FourCc = FourCc::new(*b"AV01");
/// Stateless V4L2 AV1 frame FourCC (`AV1F`).
pub const FOURCC_AV1F: FourCc = FourCc::new(*b"AV1F");
/// VP9 coded stream FourCC (`VP90`).
pub const FOURCC_VP90: FourCc = FourCc::new(*b"VP90");
/// Stateless V4L2 VP9 frame FourCC (`VP9F`).
pub const FOURCC_VP9F: FourCc = FourCc::new(*b"VP9F");

/// VEPU580 bitstream ring alignment (bytes), matching `rkvenc::vepu580::ALIGN_BS_RING`.
const VEPU580_BS_ALIGN: usize = 128;
/// Default NV12 UV plane alignment when staging host frames into a job stream buffer.
const NV12_UV_ALIGN: usize = 16;

fn align_up_usize(value: usize, align: usize) -> usize {
    let a = align.max(1);
    (value + (a - 1)) & !(a - 1)
}

fn fd_identity(fd: BorrowedFd<'_>) -> Option<(u64, u64)> {
    let dup = fd.try_clone_to_owned().ok()?;
    let meta = std::fs::File::from(dup).metadata().ok()?;
    Some((meta.dev(), meta.ino()))
}

/// Selects Rockchip encoder register facts for `kind`: VEPU580 (`Region::Class(1)`) on RK3588,
/// VEPU540/VEPU541 on RK3566/RK3568 and generic `rkvenc` blocks.
pub fn rkvenc_facts_for(kind: HwBlockKind) -> Result<rkvenc::EncoderFacts, String> {
    match kind {
        HwBlockKind::RkVepu580 => rkvenc::vepu580_facts().map_err(|e| e.to_string()),
        _ => rkvenc::vepu540_facts().map_err(|e| e.to_string()),
    }
}

/// Computes aligned scratch buffer bytes for `kind` and `gop`, honoring VEPU580 `4096 B` RFP and
/// `1024 B` DSP/CMV alignments.
pub fn rkvenc_scratch_bytes(
    kind: HwBlockKind,
    facts: &rkvenc::EncoderFacts,
    width: u32,
    height: u32,
    gop: u32,
) -> Result<u32, String> {
    if gop > 1 {
        match kind {
            HwBlockKind::RkVepu580 => rkvenc::vepu580_inter_scratch_bytes(width, height),
            _ => rkvenc::ping_pong_scratch_bytes(width, height),
        }
    } else {
        rkvenc::scratch_bytes(facts, width, height)
    }
    .ok_or_else(|| format!("rkvenc scratch size overflow for {kind} {width}x{height} gop={gop}"))
}

fn fallback_reason_for(selected: &EncoderChoice) -> Option<String> {
    match selected {
        EncoderChoice::HwRkvenc(_) | EncoderChoice::HwK230Vpu(_) | EncoderChoice::HwV4l2M2m(_) => {
            None
        }
        EncoderChoice::HwA733Pending(b) => Some(format!(
            "{} ({}) detected; live cedar-ve2 job enabled with TAG_READ_OFFSETS (SW H.264 fallback on error; board verification pending: {})",
            b.name,
            b.driver,
            a733_ve::MISSING[0]
        )),
        EncoderChoice::SwH264 => {
            Some("no hardware encoder codec.block/1 device available".to_owned())
        }
        EncoderChoice::SwJpeg => Some("using software styx-jpeg fallback".to_owned()),
    }
}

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
            let fallback_reason = fallback_reason_for(&selected);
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

/// Shared handle letting `RkvencH264` or stateless decoders run jobs on the same `LiveSession`
/// whose pool owns the input, output, and scratch leases.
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
    kind: HwBlockKind,
    facts: rkvenc::EncoderFacts,
    width: u32,
    height: u32,
    qp: u8,
    gop: u32,
}

impl RkvencState {
    fn open(
        session: styx_block::LiveSession,
        kind: HwBlockKind,
        width: u32,
        height: u32,
        qp: u8,
        gop: u32,
        rate_control: Option<RateTarget>,
        hw_rc: Option<HwRcConfig>,
    ) -> Result<Self, String> {
        let effective_gop = gop.max(1);
        let facts = rkvenc_facts_for(kind)?;
        let scratch_len = rkvenc_scratch_bytes(kind, &facts, width, height, effective_gop)?;
        let pool = session.pool().clone();
        if pool.buffers() < 5 {
            return Err(format!(
                "rkvenc ({kind}) job stream has {} buffers (need >= 5)",
                pool.buffers()
            ));
        }
        let buf_bytes = pool.buffer_size().payload;
        if buf_bytes < scratch_len as usize {
            return Err(format!(
                "rkvenc ({kind}) job stream buffer size {buf_bytes} < required scratch {scratch_len}"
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
        let mut encoder = rkvenc::RkvencH264::new(
            move || Ok(Box::new(SharedSession(Arc::clone(&shared_for_enc)))),
            facts,
            (2, scratch_len),
            qp,
        )
        .map_err(|e| e.to_string())?;
        if effective_gop > 1 {
            encoder = encoder.with_gop(effective_gop);
        }
        if let Some(target) = rate_control {
            encoder = encoder.with_rate_control(target);
        }
        if let Some(cfg) = hw_rc {
            encoder = encoder.with_hw_rc(cfg);
        }
        Ok(Self {
            _session: shared,
            pool,
            _scratch: scratch_lease,
            encoder,
            kind,
            facts,
            width,
            height,
            qp,
            gop: effective_gop,
        })
    }

    /// Finds a job-stream buffer index matching `frame`'s DMA-BUF `(dev, ino)` and `fd_offset`,
    /// avoiding buffers `1` (output) and `2` (scratch).
    fn match_dmabuf_slot<M>(&self, frame: &FrameLease<M>) -> Option<usize> {
        let fd = frame.memory().fd()?;
        let want_id = fd_identity(fd)?;
        let want_off = frame.memory().fd_offset();
        (0..self.pool.buffers()).find(|&idx| {
            if idx == 1 || idx == 2 || !self.pool.is_free(idx) {
                return false;
            }
            let Some(mem) = self.pool.memory(idx) else {
                return false;
            };
            if mem.fd_offset() != want_off {
                return false;
            }
            mem.fd()
                .and_then(fd_identity)
                .is_some_and(|got| got == want_id)
        })
    }

    /// Encodes one NV12 frame using direct DMA-BUF binding when `frame` is backed by a matching
    /// job-stream DMA-BUF, falling back safely to staging into buffer `0` for host memory or
    /// external DMA-BUFs.
    ///
    /// Returns `Ok((is_idr, used_zero_copy_dmabuf))`.
    fn encode_nv12_frame<M>(
        &mut self,
        frame: &FrameLease<M>,
        y: &[u8],
        uv: &[u8],
        width: u32,
        height: u32,
        y_stride: usize,
        uv_stride: usize,
        out: &mut Vec<u8>,
    ) -> Result<(bool, bool), String> {
        let w = width as usize;
        let h = height as usize;
        let fmt = MediaFormat::with_defaults(
            FourCc::NV12,
            Resolution::new(width, height).ok_or_else(|| "zero resolution".to_owned())?,
        );

        let dmabuf_slot = if CodecEncoder::is_zero_copy_dmabuf(frame) {
            self.match_dmabuf_slot(frame)
        } else {
            None
        };

        let (in_lease, zero_copy) = if let Some(slot) = dmabuf_slot {
            let entry = FrameEntry::new(
                frame.id(),
                frame.timestamp_ns(),
                fmt,
                frame.layouts().clone(),
            );
            let lease = self
                .pool
                .acquire_at(slot, entry)
                .map_err(|e| format!("acquire rkvenc dmabuf slot {slot}: {e:?}"))?;
            (lease, true)
        } else {
            let y_bytes = w * h;
            let uv_off = align_up_usize(y_bytes, NV12_UV_ALIGN);
            let uv_bytes = w * (h / 2);
            let in_layouts = Layouts::new(&[
                PlaneLayout::new(0, w, y_bytes),
                PlaneLayout::new(uv_off, w, uv_bytes),
            ])
            .ok_or_else(|| "invalid rkvenc input layout".to_owned())?;
            let mut lease = self
                .pool
                .acquire_at(0, FrameEntry::new(frame.id(), frame.timestamp_ns(), fmt, in_layouts))
                .map_err(|e| format!("acquire rkvenc input buf 0: {e:?}"))?;
            {
                let mut wr = lease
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
            (lease, false)
        };

        let bs_align = if self.kind == HwBlockKind::RkVepu580 {
            VEPU580_BS_ALIGN
        } else {
            self.facts.bitstream_base.align.max(1) as usize
        };
        let out_room = align_up_usize((w * h).max(64 * 1024), bs_align);
        let out_layouts = Layouts::new(&[PlaneLayout::new(0, out_room, out_room)])
            .ok_or_else(|| "invalid rkvenc output layout".to_owned())?;
        let mut out_lease = self
            .pool
            .acquire_at(1, FrameEntry::new(frame.id(), frame.timestamp_ns(), fmt, out_layouts))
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
        Ok((self.encoder.last_frame_is_idr(), zero_copy))
    }
}

/// Active encoder session for `styx-service` outputs: attempts hardware H.264 (`rkvenc`
/// VEPU540/VEPU580 / `cedar-ve2`) and hardware V4L2 M2M JPEG (`vepu121` / `hantro-vpu`),
/// converting non-NV12 inputs via [`Blitter`] and falling back transparently to software
/// `styx-h264` or `styx-jpeg`.
pub struct CodecEncoder {
    probe: CodecProbeReport,
    hw_h264_enabled: bool,
    hw_jpeg_probed: bool,
    gop: Option<u32>,
    rate_control: Option<RateTarget>,
    hw_rc: Option<HwRcConfig>,
    rkvenc: Option<RkvencState>,
    a733_session: Option<styx_block::LiveSession>,
    a733_sets: styx_h264::ParameterSets,
    a733_idr_pic_id: u32,
    v4l2_jpeg: Option<V4l2JpegEncoder>,
    sw_h264: Option<StyxH264>,
    sw_jpeg: Option<JpegEncoder>,
    csc_blitter: Option<(FourCc, (u32, u32), Blitter)>,
    csc_in_pool: Option<FramePool<()>>,
    csc_out_pool: Option<FramePool<()>>,
    last_fallback: Option<String>,
    hw_frames: u64,
    sw_frames: u64,
    zero_copy_in_frames: u64,
}

impl fmt::Debug for CodecEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodecEncoder")
            .field("selected", &self.probe.selected)
            .field("hw_h264_enabled", &self.hw_h264_enabled)
            .field("gop", &self.gop)
            .field("v4l2_jpeg_open", &self.v4l2_jpeg.is_some())
            .field("hw_frames", &self.hw_frames)
            .field("sw_frames", &self.sw_frames)
            .field("zero_copy_in_frames", &self.zero_copy_in_frames)
            .field("last_fallback", &self.last_fallback)
            .finish_non_exhaustive()
    }
}

impl CodecEncoder {
    /// Opens a live encoder pipeline against `lemnos_socket`, probing `codec.block/1` devices once.
    /// Defaults to intra-only (`gop = 1`) and fixed QP; chain [`Self::with_gop`],
    /// [`Self::with_rate_control`], or [`Self::with_hw_rc`] to enable P-frames or rate control.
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
            gop: None,
            rate_control: None,
            hw_rc: None,
            rkvenc: None,
            a733_session: None,
            a733_sets: styx_h264::ParameterSets::new(),
            a733_idr_pic_id: 0,
            v4l2_jpeg: None,
            sw_h264: None,
            sw_jpeg: None,
            csc_blitter: None,
            csc_in_pool: None,
            csc_out_pool: None,
            last_fallback,
            hw_frames: 0,
            sw_frames: 0,
            zero_copy_in_frames: 0,
        }
    }

    /// Configures the GOP length (`<= 1` = intra-only; `> 1` = IDR + P-frames using 2-slot
    /// ping-pong scratch on `rkvenc`).
    #[must_use]
    pub fn with_gop(mut self, gop: u32) -> Self {
        self.gop = Some(gop.max(1));
        self
    }

    /// Enables Phase 1 host rate control on hardware `rkvenc` encoders.
    #[must_use]
    pub fn with_rate_control(mut self, target: RateTarget) -> Self {
        self.rate_control = Some(target);
        self
    }

    /// Enables Phase 2 hardware CTU rate-control registers on `rkvenc`.
    #[must_use]
    pub fn with_hw_rc(mut self, cfg: HwRcConfig) -> Self {
        self.hw_rc = Some(cfg);
        self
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

    /// Count of hardware encode inputs bound via zero-copy DMA-BUF without host staging copy.
    pub fn zero_copy_in_frames(&self) -> u64 {
        self.zero_copy_in_frames
    }

    /// Blitter CSC statistics if a non-NV12 frame has passed through the converter.
    pub fn csc_stats(&self) -> Option<BlitterStats> {
        self.csc_blitter.as_ref().map(|(_, _, b)| b.stats())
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

    fn ensure_csc_blitter(&mut self, src_fmt: FourCc, w: u32, h: u32) -> &mut Blitter {
        let need_new = !matches!(
            &self.csc_blitter,
            Some((f, size, _)) if *f == src_fmt && *size == (w, h)
        );
        if need_new {
            let blitter = Blitter::open(
                Some(&self.probe.socket),
                "styx-service-codec-csc",
                src_fmt,
                FourCc::NV12,
                Some((w, h)),
                Some((w, h)),
            );
            self.csc_blitter = Some((src_fmt, (w, h), blitter));
        }
        &mut self.csc_blitter.as_mut().expect("csc blitter set").2
    }

    fn acquire_nv12_out(&mut self, id: u64, ts_ns: u64, w: u32, h: u32) -> Result<FrameLease<()>, String> {
        let layouts = packed_layouts(FourCc::NV12, w, h, None, None)
            .map_err(|e| format!("nv12 output layout: {e}"))?;
        let span = layouts
            .span()
            .ok_or_else(|| "nv12 output span overflow".to_owned())?;
        let need_pool = !matches!(&self.csc_out_pool, Some(p) if p.buffer_size().payload >= span);
        if need_pool {
            self.csc_out_pool = Some(
                FramePool::host(1, BufferSize::new(span, 0))
                    .map_err(|e| format!("csc nv12 output pool: {e:?}"))?,
            );
        }
        let fmt = MediaFormat::with_defaults(
            FourCc::NV12,
            Resolution::new(w, h).ok_or_else(|| "zero resolution".to_owned())?,
        );
        self.csc_out_pool
            .as_ref()
            .expect("csc out pool set")
            .acquire(FrameEntry::new(id, ts_ns, fmt, layouts))
            .map_err(|e| format!("csc nv12 output lease: {e:?}"))
    }

    fn convert_to_nv12_generic<M>(&mut self, frame: &FrameLease<M>) -> Result<FrameLease<()>, String> {
        let src_fmt = frame.format().code;
        let res = frame.format().resolution;
        let (w, h) = (res.width.get(), res.height.get());
        if !styx_scale::layout::convertible(src_fmt, FourCc::NV12) {
            return Err(format!("unsupported input format {src_fmt} for NV12 encode"));
        }
        let src_read = frame
            .read()
            .ok_or_else(|| "input frame is not readable for CSC".to_owned())?;
        let packed = packed_layouts(src_fmt, w, h, None, None)
            .map_err(|e| format!("csc source layout {src_fmt}: {e}"))?;
        let span = packed
            .span()
            .ok_or_else(|| format!("csc source span overflow for {src_fmt}"))?;
        let need_in = !matches!(&self.csc_in_pool, Some(p) if p.buffer_size().payload >= span);
        if need_in {
            self.csc_in_pool = Some(
                FramePool::host(1, BufferSize::new(span, 0))
                    .map_err(|e| format!("csc source pool: {e:?}"))?,
            );
        }
        let mut src_stage = self
            .csc_in_pool
            .as_ref()
            .expect("csc in pool set")
            .acquire(FrameEntry::new(
                frame.id(),
                frame.timestamp_ns(),
                *frame.format(),
                packed,
            ))
            .map_err(|e| format!("csc source lease: {e:?}"))?;
        {
            let mut wr = src_stage
                .write()
                .ok_or_else(|| "csc source stage not writable".to_owned())?;
            for p_idx in 0..src_read.planes() {
                let src_p = src_read
                    .plane(p_idx)
                    .ok_or_else(|| format!("missing source plane {p_idx}"))?;
                let dst_p = wr
                    .plane(p_idx)
                    .ok_or_else(|| format!("missing stage plane {p_idx}"))?;
                let row_w = src_p.stride.min(dst_p.stride);
                let rows = (src_p.data.len() / src_p.stride.max(1))
                    .min(dst_p.data.len() / dst_p.stride.max(1));
                for r in 0..rows {
                    let s = r * src_p.stride;
                    let d = r * dst_p.stride;
                    dst_p.data[d..d + row_w].copy_from_slice(&src_p.data[s..s + row_w]);
                }
            }
        }
        let mut dst_nv12 = self.acquire_nv12_out(frame.id(), frame.timestamp_ns(), w, h)?;
        let blitter = self.ensure_csc_blitter(src_fmt, w, h);
        blitter
            .blit(BlitOp::CopyOrConvert, &src_stage, &mut dst_nv12)
            .map_err(|e| format!("csc {src_fmt}->NV12 failed: {e}"))?;
        Ok(dst_nv12)
    }

    fn convert_to_nv12_unit(&mut self, frame: &FrameLease<()>) -> Result<FrameLease<()>, String> {
        let src_fmt = frame.format().code;
        let res = frame.format().resolution;
        let (w, h) = (res.width.get(), res.height.get());
        if !styx_scale::layout::convertible(src_fmt, FourCc::NV12) {
            return Err(format!("unsupported input format {src_fmt} for NV12 encode"));
        }
        let mut dst_nv12 = self.acquire_nv12_out(frame.id(), frame.timestamp_ns(), w, h)?;
        let blitter = self.ensure_csc_blitter(src_fmt, w, h);
        blitter
            .blit(BlitOp::CopyOrConvert, frame, &mut dst_nv12)
            .map_err(|e| format!("csc {src_fmt}->NV12 failed: {e}"))?;
        Ok(dst_nv12)
    }

    fn encode_nv12_h264_inner<M>(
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
                EncoderChoice::HwRkvenc(info) => {
                    let kind = info.kind;
                    let effective_gop = self.gop.unwrap_or(1).max(1);
                    let need_open = !matches!(
                        &self.rkvenc,
                        Some(st)
                            if st.width == w
                                && st.height == h
                                && st.qp == qp
                                && st.gop == effective_gop
                                && st.kind == kind
                    );
                    if need_open {
                        self.rkvenc = None;
                        let rate_control = self.rate_control;
                        let hw_rc = self.hw_rc;
                        match self
                            .open_hw_session(Duration::from_millis(500))
                            .and_then(|sess| {
                                RkvencState::open(
                                    sess,
                                    kind,
                                    w,
                                    h,
                                    qp,
                                    effective_gop,
                                    rate_control,
                                    hw_rc,
                                )
                            }) {
                            Ok(st) => self.rkvenc = Some(st),
                            Err(err) => {
                                self.hw_h264_enabled = false;
                                self.last_fallback =
                                    Some(format!("rkvenc ({kind}) unavailable ({err}); using sw-h264"));
                            }
                        }
                    }
                    if let Some(st) = self.rkvenc.as_mut() {
                        match st.encode_nv12_frame(frame, y.data, uv.data, w, h, y.stride, uv.stride, out) {
                            Ok((is_idr, zero_copy)) => {
                                self.last_fallback = None;
                                self.hw_frames += 1;
                                if zero_copy {
                                    self.zero_copy_in_frames += 1;
                                }
                                return Ok(is_idr);
                            }
                            Err(err) => {
                                self.rkvenc = None;
                                self.hw_h264_enabled = false;
                                self.last_fallback = Some(format!(
                                    "rkvenc ({kind}) encode failed ({err}); using sw-h264"
                                ));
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

        let effective_interval = self.gop.unwrap_or(keyframe_interval).max(1);
        let enc = self
            .sw_h264
            .get_or_insert_with(|| StyxH264::new(qp, effective_interval));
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

    fn encode_nv12_jpeg_inner<M>(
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

    /// Encodes one [`FrameLease`] to H.264 Annex B. Non-NV12 frames supported by `styx-scale`
    /// (`NV21`, `YU12`, `I420`) are converted to `NV12` via [`Blitter`] (with SW fallback).
    /// Returns `Ok(is_idr)`.
    pub fn encode_nv12_h264<M>(
        &mut self,
        frame: &FrameLease<M>,
        qp: u8,
        keyframe_interval: u32,
        out: &mut Vec<u8>,
    ) -> Result<bool, String> {
        if frame.format().code == FourCc::NV12 {
            return self.encode_nv12_h264_inner(frame, qp, keyframe_interval, out);
        }
        let nv12 = self.convert_to_nv12_generic(frame)?;
        self.encode_nv12_h264_inner(&nv12, qp, keyframe_interval, out)
    }

    /// Like [`Self::encode_nv12_h264`] for `FrameLease<()>`, passing non-NV12 frames directly to
    /// [`Blitter::blit`] without an extra host staging copy.
    pub fn encode_h264(
        &mut self,
        frame: &FrameLease<()>,
        qp: u8,
        keyframe_interval: u32,
        out: &mut Vec<u8>,
    ) -> Result<bool, String> {
        if frame.format().code == FourCc::NV12 {
            return self.encode_nv12_h264_inner(frame, qp, keyframe_interval, out);
        }
        let nv12 = self.convert_to_nv12_unit(frame)?;
        self.encode_nv12_h264_inner(&nv12, qp, keyframe_interval, out)
    }

    /// Encodes one [`FrameLease`] to JPEG, converting non-NV12 frames via [`Blitter`] when
    /// needed, attempting Rockchip Hantro VEPU121 V4L2 M2M hardware encode first (validating
    /// `ffd8..ffd9`) with clean fallback to `styx-jpeg`.
    pub fn encode_nv12_jpeg<M>(
        &mut self,
        frame: &FrameLease<M>,
        quality: u8,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        if frame.format().code == FourCc::NV12 {
            return self.encode_nv12_jpeg_inner(frame, quality, out);
        }
        let nv12 = self.convert_to_nv12_generic(frame)?;
        self.encode_nv12_jpeg_inner(&nv12, quality, out)
    }

    /// Like [`Self::encode_nv12_jpeg`] for `FrameLease<()>`, passing non-NV12 frames directly to
    /// [`Blitter::blit`] without an extra host staging copy.
    pub fn encode_jpeg(
        &mut self,
        frame: &FrameLease<()>,
        quality: u8,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        if frame.format().code == FourCc::NV12 {
            return self.encode_nv12_jpeg_inner(frame, quality, out);
        }
        let nv12 = self.convert_to_nv12_unit(frame)?;
        self.encode_nv12_jpeg_inner(&nv12, quality, out)
    }
}

/// Coded video family supported by [`CodecDecoder`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DecoderKind {
    H264,
    Hevc,
    Av1,
    Vp9,
}

impl DecoderKind {
    /// Classifies a coded bitstream `FourCc` into a supported [`DecoderKind`].
    #[must_use]
    pub fn from_fourcc(fourcc: FourCc) -> Option<Self> {
        match fourcc {
            FourCc::H264 => Some(Self::H264),
            FourCc::HEVC | FourCc::H265 => Some(Self::Hevc),
            FOURCC_AV01 | FOURCC_AV1F => Some(Self::Av1),
            FOURCC_VP90 | FOURCC_VP9F => Some(Self::Vp9),
            _ => None,
        }
    }

    /// Canonical coded `FourCc` for this decoder family.
    #[must_use]
    pub const fn fourcc(self) -> FourCc {
        match self {
            Self::H264 => FourCc::H264,
            Self::Hevc => FourCc::HEVC,
            Self::Av1 => FOURCC_AV01,
            Self::Vp9 => FOURCC_VP90,
        }
    }
}

enum ActiveDecoder {
    H264(H264Decoder),
    Hevc(HevcDecoder),
    Av1(Av1Decoder),
    Vp9(Vp9Decoder),
}

impl ActiveDecoder {
    fn build(
        kind: DecoderKind,
        open: impl FnMut() -> Result<Box<dyn styx_block::Session>, CodecError> + Send + 'static,
    ) -> Self {
        match kind {
            DecoderKind::H264 => Self::H264(H264Decoder::new(open)),
            DecoderKind::Hevc => Self::Hevc(HevcDecoder::new(open)),
            DecoderKind::Av1 => Self::Av1(Av1Decoder::new(open)),
            DecoderKind::Vp9 => Self::Vp9(Vp9Decoder::new(open)),
        }
    }

    fn is_open(&self) -> bool {
        match self {
            Self::H264(d) => d.is_open(),
            Self::Hevc(d) => d.is_open(),
            Self::Av1(d) => d.is_open(),
            Self::Vp9(d) => d.is_open(),
        }
    }

    fn failures(&self) -> u32 {
        match self {
            Self::H264(d) => d.failures(),
            Self::Hevc(d) => d.failures(),
            Self::Av1(d) => d.failures(),
            Self::Vp9(d) => d.failures(),
        }
    }

    fn last_shown_stamp_ns(&self) -> Option<u64> {
        match self {
            Self::Av1(d) => d.last_shown_stamp_ns(),
            Self::Vp9(d) => d.last_shown_stamp_ns(),
            Self::H264(_) | Self::Hevc(_) => None,
        }
    }

    fn decode<M>(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        match self {
            Self::H264(d) => Decoder::decode(d, input, output),
            Self::Hevc(d) => Decoder::decode(d, input, output),
            Self::Av1(d) => Decoder::decode(d, input, output),
            Self::Vp9(d) => Decoder::decode(d, input, output),
        }
    }
}

/// Hardware stateless decoder wrapper for `styx-service`, mirroring [`CodecEncoder`] over
/// [`select_decoder_for`]. Supports H.264 (`H264`), HEVC (`HEVC`/`H265`), AV1 (`AV01`/`AV1F`),
/// and VP9 (`VP90`/`VP9F`).
pub struct CodecDecoder {
    socket: PathBuf,
    kind: DecoderKind,
    selected: Option<CodecBlockInfo>,
    session: Option<Arc<Mutex<styx_block::LiveSession>>>,
    decoder: Option<ActiveDecoder>,
    last_error: Option<String>,
    decoded_frames: u64,
}

impl fmt::Debug for CodecDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodecDecoder")
            .field("kind", &self.kind)
            .field("selected", &self.selected)
            .field("active", &self.decoder.is_some())
            .field("decoded_frames", &self.decoded_frames)
            .field("last_error", &self.last_error)
            .finish_non_exhaustive()
    }
}

impl CodecDecoder {
    /// Probes `lemnos_socket` once and selects the preferred hardware decoder block for `fourcc`.
    /// Returns `Err` only when `fourcc` is unsupported; missing daemons or blocks leave
    /// [`Self::selected_block`] as `None` with [`Self::last_error`] populated.
    pub fn open(lemnos_socket: Option<&Path>, fourcc: FourCc) -> Result<Self, String> {
        let kind = DecoderKind::from_fourcc(fourcc)
            .ok_or_else(|| format!("unsupported decoder format {fourcc}"))?;
        let socket = lemnos_socket
            .unwrap_or_else(|| Path::new(DEFAULT_LEMNOS_SOCKET))
            .to_path_buf();
        match discover_socket(&socket) {
            Ok(blocks) => Self::from_blocks(socket, &blocks, fourcc),
            Err(err) => Ok(Self {
                socket,
                kind,
                selected: None,
                session: None,
                decoder: None,
                last_error: Some(err.to_string()),
                decoded_frames: 0,
            }),
        }
    }

    /// Constructs a [`CodecDecoder`] by selecting from pre-discovered `codec.block/1` `blocks`.
    pub fn from_blocks(
        socket: PathBuf,
        blocks: &[CodecBlockInfo],
        fourcc: FourCc,
    ) -> Result<Self, String> {
        let kind = DecoderKind::from_fourcc(fourcc)
            .ok_or_else(|| format!("unsupported decoder format {fourcc}"))?;
        let selected = select_decoder_for(blocks, fourcc);
        let last_error = if selected.is_none() {
            Some(format!("no hardware decoder block available for {fourcc}"))
        } else {
            None
        };
        Ok(Self {
            socket,
            kind,
            selected,
            session: None,
            decoder: None,
            last_error,
            decoded_frames: 0,
        })
    }

    /// Constructs a [`CodecDecoder`] wired to a caller-supplied [`styx_block::Session`] factory
    /// (for testing or custom transports).
    pub fn with_session_factory(
        fourcc: FourCc,
        selected: Option<CodecBlockInfo>,
        open_session: impl FnMut() -> Result<Box<dyn styx_block::Session>, CodecError> + Send + 'static,
    ) -> Result<Self, String> {
        let kind = DecoderKind::from_fourcc(fourcc)
            .ok_or_else(|| format!("unsupported decoder format {fourcc}"))?;
        Ok(Self {
            socket: PathBuf::new(),
            kind,
            selected,
            session: None,
            decoder: Some(ActiveDecoder::build(kind, open_session)),
            last_error: None,
            decoded_frames: 0,
        })
    }

    /// Decoder family selected at open time.
    pub fn kind(&self) -> DecoderKind {
        self.kind
    }

    /// Hardware `codec.block/1` block selected for this decoder, if any.
    pub fn selected_block(&self) -> Option<&CodecBlockInfo> {
        self.selected.as_ref()
    }

    /// Whether a hardware block was selected (or a custom session injected).
    pub fn has_hw(&self) -> bool {
        self.selected.is_some() || self.decoder.is_some()
    }

    /// Whether the underlying decoder link currently holds an open session.
    pub fn is_open(&self) -> bool {
        self.decoder.as_ref().is_some_and(ActiveDecoder::is_open)
    }

    /// Consecutive session failure count reported by the underlying decoder.
    pub fn failures(&self) -> u32 {
        self.decoder.as_ref().map_or(0, ActiveDecoder::failures)
    }

    /// Total frames decoded successfully.
    pub fn decoded_frames(&self) -> u64 {
        self.decoded_frames
    }

    /// Most recent probe/open/decode error, if any.
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Stamp (in nanoseconds) of the most recently shown AV1 or VP9 frame (including
    /// `show_existing_frame` re-display). Returns `None` for H.264/HEVC or before any frame is shown.
    pub fn last_shown_stamp_ns(&self) -> Option<u64> {
        self.decoder
            .as_ref()
            .and_then(ActiveDecoder::last_shown_stamp_ns)
    }

    /// Pool owning the active live session's buffers, when a live session is open.
    pub fn hw_pool(&self) -> Option<FramePool<usize>> {
        self.session
            .as_ref()
            .and_then(|s| s.lock().ok().map(|guard| guard.pool().clone()))
    }

    /// Opens a live `styx_block::LiveSession` for the selected hardware decoder block.
    pub fn open_hw_session(&self, timeout: Duration) -> Result<styx_block::LiveSession, String> {
        let info = self
            .selected
            .as_ref()
            .ok_or_else(|| format!("no hardware decoder selected for {:?}", self.kind))?;
        let client = styx_lemnos::Client::connect_within(
            &self.socket,
            "styx-service-decoder",
            Duration::from_millis(500),
        )
        .map_err(|e| format!("lemnos connect {}: {e}", self.socket.display()))?;
        let devices = client.list().map_err(|e| format!("lemnos list: {e}"))?;
        let entry = devices
            .iter()
            .find(|d| d.index == info.index && d.name == info.name)
            .ok_or_else(|| format!("codec block {} disappeared", info.name))?;
        styx_block::LiveSession::open(&client, entry, timeout).map_err(|e| e.to_string())
    }

    fn ensure_decoder(&mut self) -> Result<&mut ActiveDecoder, String> {
        if self.decoder.is_none() {
            let sess = match self.open_hw_session(Duration::from_millis(500)) {
                Ok(s) => s,
                Err(e) => {
                    self.last_error = Some(e.clone());
                    return Err(e);
                }
            };
            let shared = Arc::new(Mutex::new(sess));
            let shared_for_dec = Arc::clone(&shared);
            self.decoder = Some(ActiveDecoder::build(self.kind, move || {
                Ok(Box::new(SharedSession(Arc::clone(&shared_for_dec))))
            }));
            self.session = Some(shared);
        }
        Ok(self.decoder.as_mut().expect("decoder initialized"))
    }

    /// Installs H.264 or HEVC Annex B parameter sets (VPS/SPS/PPS) on the active decoder.
    pub fn set_parameter_sets(&mut self, annexb: &[u8]) -> Result<(), String> {
        let dec = self.ensure_decoder()?;
        let res = match dec {
            ActiveDecoder::H264(d) => d.set_parameter_sets(annexb),
            ActiveDecoder::Hevc(d) => d.set_parameter_sets(annexb),
            ActiveDecoder::Av1(_) | ActiveDecoder::Vp9(_) => {
                return Err(format!(
                    "{:?} decoder does not use Annex B parameter sets",
                    self.kind
                ));
            }
        };
        res.map_err(|e| {
            let msg = e.to_string();
            self.last_error = Some(msg.clone());
            msg
        })
    }

    /// Installs an AV1 `OBU_SEQUENCE_HEADER` on the active decoder.
    pub fn set_sequence_header(&mut self, data: &[u8]) -> Result<(), String> {
        let dec = self.ensure_decoder()?;
        let res = match dec {
            ActiveDecoder::Av1(d) => d.set_sequence_header(data),
            ActiveDecoder::H264(_) | ActiveDecoder::Hevc(_) | ActiveDecoder::Vp9(_) => {
                return Err(format!(
                    "{:?} decoder does not use AV1 sequence headers",
                    self.kind
                ));
            }
        };
        res.map_err(|e| {
            let msg = e.to_string();
            self.last_error = Some(msg.clone());
            msg
        })
    }

    /// Flushes any pending reference frame state (H.264 DPB commit).
    pub fn flush(&mut self) {
        if let Some(ActiveDecoder::H264(d)) = self.decoder.as_mut() {
            d.flush();
        }
    }

    /// Closes the active decoder and releases its underlying `LiveSession`.
    pub fn close(&mut self) {
        self.decoder = None;
        self.session = None;
    }

    /// Decodes one coded frame from `input` into `output` (NV12 or hardware tiled format).
    pub fn decode<M>(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), String> {
        let dec = self.ensure_decoder()?;
        match dec.decode(input, output) {
            Ok(()) => {
                self.last_error = None;
                self.decoded_frames += 1;
                Ok(())
            }
            Err(err) => {
                let msg = err.to_string();
                self.last_error = Some(msg.clone());
                Err(msg)
            }
        }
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

    struct StubSession;

    impl styx_block::Session for StubSession {
        fn run(&mut self, _work: &[u8]) -> Result<u32, CodecError> {
            Ok(0)
        }
    }

    fn mk_block(index: u32, name: &str, driver: &str) -> CodecBlockInfo {
        CodecBlockInfo {
            index,
            name: name.into(),
            driver: driver.into(),
            kind: classify_block(name, driver),
            job_stream: Some("jobs".into()),
            probe_error: None,
        }
    }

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
        assert_eq!(enc.zero_copy_in_frames(), 0);
        assert!(enc.csc_stats().is_none());
    }

    #[test]
    fn rkvenc_facts_and_scratch_distinguish_vepu580_from_vepu540() {
        let f540 = rkvenc_facts_for(HwBlockKind::RkVepu540).expect("vepu540 facts");
        let f580 = rkvenc_facts_for(HwBlockKind::RkVepu580).expect("vepu580 facts");
        assert_ne!(
            format!("{:?}", f540.bitstream_base.region),
            "Class(1)",
            "VEPU540 should not use Class(1)"
        );
        assert_eq!(
            format!("{:?}", f580.bitstream_base.region),
            "Class(1)",
            "VEPU580 must use Class(1)"
        );
        assert_eq!(f580.bitstream_base.word, 173);
        assert!(f580.apply_defaults.is_none());
        assert!(f540.apply_defaults.is_some());

        let intra_580 =
            rkvenc_scratch_bytes(HwBlockKind::RkVepu580, &f580, 640, 480, 1).expect("intra 580");
        let inter_580 =
            rkvenc_scratch_bytes(HwBlockKind::RkVepu580, &f580, 640, 480, 30).expect("inter 580");
        assert_eq!(
            Some(inter_580),
            rkvenc::vepu580_inter_scratch_bytes(640, 480)
        );
        assert!(inter_580 > intra_580);
        assert_eq!(
            rkvenc_scratch_bytes(HwBlockKind::RkVepu540, &f540, 640, 480, 30),
            rkvenc::ping_pong_scratch_bytes(640, 480).ok_or_else(String::new)
        );

        let missing = Path::new("/nonexistent/lemnosd-codec-test.sock");
        let target = RateTarget {
            bits_per_second: 1_000_000,
            fps: 30.0,
        };
        let hw_rc = HwRcConfig::for_target(target, 640, 480, 18, 42);
        let enc = CodecEncoder::open(Some(missing))
            .with_gop(30)
            .with_rate_control(target)
            .with_hw_rc(hw_rc);
        assert_eq!(enc.gop, Some(30));
        assert_eq!(enc.rate_control, Some(target));
        assert_eq!(enc.hw_rc, Some(hw_rc));
    }

    #[test]
    fn encoder_converts_non_nv12_frames_via_blitter_with_sw_fallback() {
        let missing = Path::new("/nonexistent/lemnosd-codec-test.sock");
        let mut enc = CodecEncoder::open(Some(missing));

        let (w, h) = (64u32, 48u32);
        for (idx, src_fmt) in [FourCc::NV21, FourCc::YU12].into_iter().enumerate() {
            let layouts = packed_layouts(src_fmt, w, h, None, None).expect("src layouts");
            let span = layouts.span().expect("span");
            let pool: FramePool<()> = FramePool::host(1, BufferSize::new(span, 0)).expect("pool");
            let fmt = MediaFormat::with_defaults(src_fmt, Resolution::new(w, h).expect("res"));
            let lease = pool
                .acquire(FrameEntry::new(1, 0, fmt, layouts))
                .expect("lease");

            let mut h264 = Vec::new();
            let is_idr = enc.encode_h264(&lease, 28, 30, &mut h264).expect("csc h264");
            assert_eq!(is_idr, idx == 0, "frame {idx} ({src_fmt}) IDR mismatch");
            assert!(!h264.is_empty());

            let mut jpeg = Vec::new();
            enc.encode_jpeg(&lease, 80, &mut jpeg).expect("csc jpeg");
            assert!(jpeg.starts_with(&[0xff, 0xd8]));
            assert!(jpeg.ends_with(&[0xff, 0xd9]));
        }
        assert!(enc.csc_stats().expect("csc stats").sw_jobs >= 2);
        assert_eq!(enc.counts(), (0, 4));
    }

    #[test]
    fn a733_fallback_reason_reflects_live_tag_read_offsets() {
        let a733 = mk_block(0, "video-codec@1c10000", "a733-video");
        let choice = select_encoder(&[a733]);
        assert!(matches!(choice, EncoderChoice::HwA733Pending(_)));
        let reason = fallback_reason_for(&choice).expect("reason");
        assert!(reason.contains("TAG_READ_OFFSETS"));
        assert!(!reason.contains("VE_AVC_VLE_LENGTH"));
    }

    #[test]
    fn decoder_routes_fourccs_and_refuses_unsupported() {
        let blocks = vec![
            mk_block(0, "video-codec@1c10000", "a733-video"),
            mk_block(1, "vepu580", "vepu580"),
            mk_block(2, "rkvdec", "rkvdec"),
            mk_block(3, "hevc-dec", "rpi-hevc-dec"),
            mk_block(4, "av1d", "rkav1d"),
            mk_block(5, "hantro-dec", "hantro-vpu"),
        ];
        let sock = PathBuf::from("/nonexistent/lemnosd.sock");

        let h264 = CodecDecoder::from_blocks(sock.clone(), &blocks, FourCc::H264).expect("h264");
        assert_eq!(h264.kind(), DecoderKind::H264);
        assert_eq!(h264.selected_block().map(|b| b.name.as_str()), Some("rkvdec"));

        let hevc = CodecDecoder::from_blocks(sock.clone(), &blocks, FourCc::HEVC).expect("hevc");
        assert_eq!(hevc.kind(), DecoderKind::Hevc);
        assert_eq!(
            hevc.selected_block().map(|b| b.name.as_str()),
            Some("hevc-dec")
        );

        let h265 = CodecDecoder::from_blocks(sock.clone(), &blocks, FourCc::H265).expect("h265");
        assert_eq!(h265.kind(), DecoderKind::Hevc);

        let av1 = CodecDecoder::from_blocks(sock.clone(), &blocks, FOURCC_AV1F).expect("av1f");
        assert_eq!(av1.kind(), DecoderKind::Av1);
        assert_eq!(av1.selected_block().map(|b| b.name.as_str()), Some("av1d"));

        let av01 = CodecDecoder::from_blocks(sock.clone(), &blocks, FOURCC_AV01).expect("av01");
        assert_eq!(av01.kind(), DecoderKind::Av1);
        assert_eq!(av01.selected_block().map(|b| b.name.as_str()), Some("av1d"));

        let vp9 = CodecDecoder::from_blocks(sock.clone(), &blocks, FOURCC_VP9F).expect("vp9f");
        assert_eq!(vp9.kind(), DecoderKind::Vp9);
        assert_eq!(vp9.selected_block().map(|b| b.name.as_str()), Some("rkvdec"));

        let vp90 = CodecDecoder::from_blocks(sock.clone(), &blocks, FOURCC_VP90).expect("vp90");
        assert_eq!(vp90.kind(), DecoderKind::Vp9);

        assert!(CodecDecoder::from_blocks(sock.clone(), &blocks, FourCc::NV12).is_err());

        let missing = CodecDecoder::open(Some(&sock), FourCc::H264).expect("missing daemon ok");
        assert!(!missing.has_hw());
        assert!(missing.last_error().is_some());
    }

    #[test]
    fn decoder_lifecycle_and_stub_session_checks() {
        for fourcc in [FourCc::H264, FourCc::HEVC, FOURCC_AV01, FOURCC_VP90] {
            let mut dec = CodecDecoder::with_session_factory(
                fourcc,
                Some(mk_block(0, "mock-dec", "rkvdec")),
                || Ok(Box::new(StubSession)),
            )
            .expect("create stub decoder");
            assert!(dec.has_hw());
            assert!(!dec.is_open());
            assert_eq!(dec.failures(), 0);
            assert_eq!(dec.decoded_frames(), 0);
            assert_eq!(dec.last_shown_stamp_ns(), None);

            // Parameter-set / sequence-header APIs reject mismatched families cleanly.
            match dec.kind() {
                DecoderKind::H264 | DecoderKind::Hevc => {
                    assert!(dec.set_sequence_header(&[]).is_err());
                }
                DecoderKind::Av1 => {
                    assert!(dec.set_parameter_sets(&[]).is_err());
                }
                DecoderKind::Vp9 => {
                    assert!(dec.set_parameter_sets(&[]).is_err());
                    assert!(dec.set_sequence_header(&[]).is_err());
                }
            }
            dec.flush();
            dec.close();
            assert!(!dec.has_hw() || dec.selected_block().is_some());
            assert!(!dec.is_open());
        }
    }
}
